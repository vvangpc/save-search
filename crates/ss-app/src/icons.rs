//! 按扩展名缓存的系统文件类型图标（`SHGetFileInfoW` + `SHGFI_USEFILEATTRIBUTES`，不碰磁盘）。
//!
//! 图标在后台线程加载，加载好后通知界面重绘。
//! 对动态/超长后缀和缓存数量做了上限保护（超限回退通用文件图标），防止长期运行泄漏系统 HICON 句柄；
//! 热路径查询使用栈上 ASCII 小写化，缓存命中时零堆分配。

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGFI_USEFILEATTRIBUTES,
};
use windows::Win32::UI::WindowsAndMessaging::HICON;

use crate::queue::WorkQueue;

const DIR_KEY: &str = "\u{1}dir";
const NO_EXT_KEY: &str = "\u{1}none";
/// 扩展名图标缓存硬上限，防止海量临时/时间戳后缀（如 `.20261105`、`.tmp_1234`）无限泄漏 HICON。
const MAX_EXT_ICONS: usize = 256;
/// 合法扩展名最大长度；超过此长度视为非标准后缀，复用通用文件图标。
const MAX_EXT_LEN: usize = 16;

/// 键 → 图标句柄。0 表示正在加载或加载失败。
static CACHE: OnceLock<Mutex<HashMap<String, isize>>> = OnceLock::new();
static REQUESTS: WorkQueue<String> = WorkQueue::new();

fn cache() -> &'static Mutex<HashMap<String, isize>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(64)))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 在栈缓冲里提取并小写化常见扩展名；异常长/全数字动态后缀直接回退通用文件键。
fn ext_key_buf<'a>(name: &str, buf: &'a mut [u8; MAX_EXT_LEN]) -> &'a str {
    let Some(pos) = name.rfind('.') else {
        return NO_EXT_KEY;
    };
    let raw = &name[pos + 1..];
    if raw.is_empty() || raw.len() > MAX_EXT_LEN || !raw.is_ascii() {
        return NO_EXT_KEY;
    }
    let bytes = raw.as_bytes();
    // 过滤纯数字或含异常符号的后缀（如 `.20261105` / `.1`），这些通常没有专属图标且容易撑爆缓存。
    let all_digits = bytes.iter().all(u8::is_ascii_digit);
    let valid_chars = bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'-' || *b == b'_');
    if all_digits || !valid_chars {
        return NO_EXT_KEY;
    }
    for (dst, &src) in buf[..bytes.len()].iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    // SAFETY: 所有字节均为 ASCII，必然是合法 UTF-8。
    unsafe { std::str::from_utf8_unchecked(&buf[..bytes.len()]) }
}

fn load_icon(key: &str) -> isize {
    let (attrs, sample) = if key == DIR_KEY {
        (FILE_ATTRIBUTE_DIRECTORY, wide("folder"))
    } else if key == NO_EXT_KEY {
        (FILE_ATTRIBUTE_NORMAL, wide("file"))
    } else {
        (FILE_ATTRIBUTE_NORMAL, wide(&format!("a.{key}")))
    };
    let mut sfi = SHFILEINFOW::default();
    let r = unsafe {
        SHGetFileInfoW(
            PCWSTR(sample.as_ptr()),
            attrs,
            Some(&mut sfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if r != 0 {
        sfi.hIcon.0 as isize
    } else {
        0
    }
}

/// 启动加载线程，并预加载文件夹与通用文件图标。`on_loaded` 在加载线程上调用。
pub fn start(on_loaded: fn()) {
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        loop {
            let key = REQUESTS.pop();
            let icon = load_icon(&key);
            let mut map = cache().lock().unwrap_or_else(|p| p.into_inner());
            if let Some(slot) = map.get_mut(&key) {
                *slot = icon;
            }
            drop(map);
            if icon != 0 {
                on_loaded();
            }
        }
    });
    let _ = icon_for("", true);
    let _ = icon_for("file", false);
}

/// 取缓存的文件/文件夹小图标。命中时零堆分配；未加载时安排后台加载，超限时回退通用文件图标。
pub fn icon_for(name: &str, is_dir: bool) -> Option<HICON> {
    let mut buf = [0u8; MAX_EXT_LEN];
    let key = if is_dir {
        DIR_KEY
    } else {
        ext_key_buf(name, &mut buf)
    };
    let mut map = cache().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(&h) = map.get(key) {
        return (h != 0).then_some(HICON(h as *mut c_void));
    }
    // 超过缓存上限时回退到通用无扩展名文件图标，避免句柄无限增长。
    if key != DIR_KEY && key != NO_EXT_KEY && map.len() >= MAX_EXT_ICONS {
        let fallback = map.get(NO_EXT_KEY).copied().unwrap_or(0);
        return (fallback != 0).then_some(HICON(fallback as *mut c_void));
    }
    let owned = key.to_string();
    map.insert(owned.clone(), 0);
    drop(map);
    REQUESTS.push(owned);
    None
}
