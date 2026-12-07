//! 配置保存已确认的计划任务状态，待执行请求只在进程内显示。
use std::os::windows::process::CommandExt;
use std::sync::OnceLock;

use parking_lot::Mutex;
use windows::core::{BSTR, HRESULT};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
use windows::Win32::System::Variant::VARIANT;

use crate::queue::WorkQueue;

#[derive(Default)]
struct Requests {
    generation: u64,
    pending: Option<bool>,
}

impl Requests {
    fn begin(&mut self, enabled: bool) -> u64 {
        self.generation += 1;
        self.pending = Some(enabled);
        self.generation
    }

    fn finish(&mut self, generation: u64) -> bool {
        if generation != self.generation {
            return false;
        }
        self.pending = None;
        true
    }
}

static REQUESTS: Mutex<Requests> = Mutex::new(Requests {
    generation: 0,
    pending: None,
});
static QUEUE: WorkQueue<(u64, bool)> = WorkQueue::new();

pub(crate) fn displayed() -> bool {
    let state = REQUESTS.lock();
    state
        .pending
        .unwrap_or_else(|| ss_config::load_settings().autostart)
}

fn deleted(result: Result<(), HRESULT>) -> Result<(), String> {
    match result {
        Ok(()) => Ok(()),
        Err(code) if code == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(()),
        Err(code) => Err(format!("删除开机自启任务失败（{code}）")),
    }
}

fn change_task(enable: bool) -> Result<(), String> {
    if !enable {
        // 只将 DeleteTask 自身的“找不到任务”视为成功，连接服务失败应报告。
        unsafe {
            let service: ITaskService =
                CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("无法打开计划任务服务：{e}"))?;
            let empty = VARIANT::default();
            service
                .Connect(&empty, &empty, &empty, &empty)
                .map_err(|e| format!("无法连接计划任务服务：{e}"))?;
            let folder = service
                .GetFolder(&BSTR::from(r"\"))
                .map_err(|e| format!("无法读取计划任务根目录：{e}"))?;
            return deleted(
                folder
                    .DeleteTask(&BSTR::from("SaveSearch"), 0)
                    .map_err(|e| e.code()),
            );
        }
    }
    let exe = std::env::current_exe().map_err(|e| format!("无法获取程序路径：{e}"))?;
    let status = std::process::Command::new("schtasks")
        .args([
            "/Create",
            "/F",
            "/RL",
            "HIGHEST",
            "/SC",
            "ONLOGON",
            "/TN",
            "SaveSearch",
            "/TR",
        ])
        .arg(format!("\"{}\"", exe.display()))
        .creation_flags(0x0800_0000)
        .status()
        .map_err(|e| format!("无法启动计划任务工具：{e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("设置开机自启失败（{status}）"))
    }
}

fn record_outcome(
    s: &mut ss_config::Settings,
    enabled: bool,
    result: Result<(), String>,
    latest: bool,
) {
    if result.is_ok() {
        s.autostart = enabled;
    }
    if latest {
        s.autostart_error = result.err();
    }
}

pub(crate) fn request(enabled: bool) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        std::thread::spawn(|| {
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            loop {
                let (generation, enabled) = QUEUE.pop();
                let result = if !enabled && com.is_err() {
                    Err(format!("无法初始化计划任务服务（{com}）"))
                } else {
                    change_task(enabled)
                };
                let mut state = REQUESTS.lock();
                let latest = state.finish(generation);
                let saved =
                    ss_config::update_settings(|s| record_outcome(s, enabled, result, latest));
                if let Err(e) = saved {
                    let _ = ss_config::update_settings(|s| {
                        let error = s.autostart_error.take().unwrap_or_default();
                        s.autostart_error = Some(format!("{error} 开机自启配置写入失败：{e}"));
                    });
                }
                drop(state);
                if latest {
                    crate::post_autostart_result();
                }
            }
        });
    });
    let mut state = REQUESTS.lock();
    let generation = state.begin(enabled);
    QUEUE.push((generation, enabled));
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_ACCESSDENIED;

    #[test]
    fn absent_task_is_disabled_but_denied_delete_preserves_enabled_and_error() {
        let mut s = ss_config::Settings {
            autostart: true,
            ..Default::default()
        };
        record_outcome(&mut s, false, deleted(Err(E_ACCESSDENIED)), true);
        assert!(s.autostart);
        assert!(s.autostart_error.as_deref().unwrap().contains("删除"));
        record_outcome(
            &mut s,
            false,
            deleted(Err(ERROR_FILE_NOT_FOUND.to_hresult())),
            true,
        );
        assert!(!s.autostart);
        assert!(s.autostart_error.is_none());
    }

    #[test]
    fn later_failed_request_preserves_last_successful_task_state() {
        let mut queue = Requests::default();
        let mut s = ss_config::Settings::default();
        let first = queue.begin(true);
        let last = queue.begin(false);
        record_outcome(&mut s, true, Ok(()), queue.finish(first));
        assert_eq!(queue.pending, Some(false));
        record_outcome(&mut s, false, Err("offline".into()), queue.finish(last));
        assert!(s.autostart);
        assert_eq!(queue.pending, None);
        assert_eq!(s.autostart_error.as_deref(), Some("offline"));
    }
}
