//! 后台读取可见行的大小和修改时间（索引里没有这两项）。
//!
//! 1. 使用 Win32 `MetadataExt::last_write_time()` 直接按 1601 基准 FILETIME 转换，
//!    彻底解决 1970 年以前修改的文件日期丢失问题。
//! 2. 请求槽只保留最新一批可见行，快速滚动时自动丢弃已滚出视野的旧请求，避免队列积压。

use std::io::ErrorKind;
use std::os::windows::fs::MetadataExt;
use std::sync::{Condvar, Mutex};

use ss_ui_model::{format_date, format_size, LocalTime};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowMeta {
    /// 路径已不存在。
    Gone,
    Info { size: String, modified: String },
}

/// 单槽覆盖式请求队列：新批次直接覆盖尚未消费的旧批次。
#[derive(Default)]
struct Batches {
    pending: Vec<String>,
    reading: Vec<String>,
}

#[derive(Default)]
struct LatestBatch {
    batches: Mutex<Batches>,
    wake: Condvar,
}

impl LatestBatch {
    const fn new() -> Self {
        Self {
            batches: Mutex::new(Batches {
                pending: Vec::new(),
                reading: Vec::new(),
            }),
            wake: Condvar::new(),
        }
    }

    fn set(&self, mut visible_missing: Vec<String>) {
        let mut state = self.batches.lock().unwrap_or_else(|p| p.into_inner());
        visible_missing.retain(|path| !state.reading.contains(path));
        state.pending = visible_missing;
        if !state.pending.is_empty() {
            self.wake.notify_one();
        }
    }

    fn take_blocking(&self) -> Vec<String> {
        let state = self.batches.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self
            .wake
            .wait_while(state, |s| s.pending.is_empty())
            .unwrap_or_else(|p| p.into_inner());
        let batch = std::mem::take(&mut state.pending);
        state.reading.clone_from(&batch);
        batch
    }

    fn finish(&self) {
        self.batches
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reading
            .clear();
    }
}

static REQUESTS: LatestBatch = LatestBatch::new();
static RESULTS: Mutex<Vec<(String, RowMeta)>> = Mutex::new(Vec::new());

fn now_local() -> LocalTime {
    let st = unsafe { GetLocalTime() };
    LocalTime {
        year: i32::from(st.wYear),
        month: u32::from(st.wMonth),
        day: u32::from(st.wDay),
        hour: u32::from(st.wHour),
        minute: u32::from(st.wMinute),
    }
}

fn filetime_to_local(ticks: u64) -> Option<LocalTime> {
    if ticks == 0 {
        return None;
    }
    let ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    Some(LocalTime {
        year: i32::from(local.wYear),
        month: u32::from(local.wMonth),
        day: u32::from(local.wDay),
        hour: u32::from(local.wHour),
        minute: u32::from(local.wMinute),
    })
}

fn read_meta(path: &str, now: LocalTime) -> RowMeta {
    match std::fs::metadata(path) {
        Ok(m) => {
            let modified = filetime_to_local(m.last_write_time())
                .map(|t| format_date(now, t))
                .unwrap_or_default();
            let size = if m.is_dir() {
                String::new()
            } else {
                format_size(m.len())
            };
            RowMeta::Info { size, modified }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => RowMeta::Gone,
        Err(_) => RowMeta::Info {
            size: String::new(),
            modified: String::new(),
        },
    }
}

/// 启动读取线程。`on_ready` 在读取线程上调用。
pub fn start(on_ready: fn()) {
    std::thread::spawn(move || loop {
        let batch = REQUESTS.take_blocking();
        let now = now_local();
        let read: Vec<(String, RowMeta)> = batch
            .into_iter()
            .map(|path| {
                let meta = read_meta(&path, now);
                (path, meta)
            })
            .collect();
        RESULTS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(read);
        REQUESTS.finish();
        on_ready();
    });
}

/// 请求读取最新一批可见行；若前一批尚未开始，直接替换以免滚动积压。
pub fn request(paths: Vec<String>) {
    REQUESTS.set(paths);
}

/// 取走已经读好的结果。
pub fn take_results() -> Vec<(String, RowMeta)> {
    std::mem::take(&mut *RESULTS.lock().unwrap_or_else(|p| p.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scrolling_back_requeues_dropped_rows_and_keeps_visible_overlap() {
        let q = LatestBatch::new();
        let paths = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        q.set(paths(&["busy"]));
        assert_eq!(q.take_blocking(), ["busy"]);
        q.set(paths(&["busy", "a", "b"]));
        q.set(paths(&["b", "c"]));
        q.finish();
        assert_eq!(q.take_blocking(), ["b", "c"]);
        q.set(paths(&["a", "b"]));
        q.finish();
        assert_eq!(q.take_blocking(), ["a"]);
    }
}
