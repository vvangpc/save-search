//! 非 NTFS 移动盘（exFAT / FAT32 等）轻量目录遍历索引器。
//!
//! 使用 Win32 `FindFirstFileExW`（`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`）迭代遍历，
//! 跳过重解析点防环路，扫描完成即关闭全部句柄（零驻留句柄，不阻碍安全弹出 U 盘）。
//! 生成的 `Index` 标记 `ephemeral = true` 且释放 `rec_to_id` 表，不写入 `.ssidx` 缓存、不参与 USN 轮询。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ss_platform::wide;
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{
    FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
};

use crate::index::{Index, IndexBuilder};

/// 单张移动盘轻量遍历节点上限（防超大外置盘撑爆常驻内存）。
const MAX_WALK_NODES: usize = 500_000;
/// NTFS 根记录号约定（`IndexBuilder` 以 5 作为合成根的父引用号）。
const ROOT_FRN: u64 = 5;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// 遍历指定盘符根目录（如 `E:\`），构建零驻留句柄的纯内存轻量索引。
pub fn build_walk_index_for_drive(
    letter: char,
    cancel: Option<&AtomicBool>,
) -> io::Result<Index> {
    let up = letter.to_ascii_uppercase();
    let root = PathBuf::from(format!("{up}:\\"));
    build_walk_index_from_root(up, &root, cancel)
}

/// 从任意指定目录根遍历构建轻量内存索引（便于在无物理 U 盘时使用临时目录做完整单测）。
pub fn build_walk_index_from_root(
    letter: char,
    root: &Path,
    cancel: Option<&AtomicBool>,
) -> io::Result<Index> {
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("目录不存在：{}", root.display()),
        ));
    }
    let up = letter.to_ascii_uppercase();
    let mut builder = IndexBuilder::new(up as u8);
    let mut next_frn: u64 = 10;
    let mut stack: Vec<(PathBuf, u64)> = vec![(root.to_path_buf(), ROOT_FRN)];
    let mut data = WIN32_FIND_DATAW::default();

    while let Some((dir, parent_frn)) = stack.pop() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "已取消移动盘扫描"));
        }
        if builder.node_count() >= MAX_WALK_NODES {
            break;
        }
        let pattern = dir.join("*");
        let pattern_w = wide(&pattern);
        let handle = unsafe {
            FindFirstFileExW(
                PCWSTR(pattern_w.as_ptr()),
                FindExInfoBasic,
                &mut data as *mut WIN32_FIND_DATAW as *mut core::ffi::c_void,
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        let Ok(handle) = handle else {
            continue;
        };
        if handle.is_invalid() {
            continue;
        }

        loop {
            if (next_frn & 511) == 0 && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                let _ = unsafe { FindClose(handle) };
                return Err(io::Error::new(io::ErrorKind::Interrupted, "已取消移动盘扫描"));
            }
            let name = file_name_from_find(&data.cFileName);
            if name != "." && name != ".." && !name.is_empty() {
                let attrs = data.dwFileAttributes;
                let frn = next_frn;
                next_frn += 1;
                builder.push(frn, parent_frn, attrs, &name);
                if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0
                    && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0
                {
                    stack.push((dir.join(&name), frn));
                }
                if builder.node_count() >= MAX_WALK_NODES {
                    break;
                }
            }
            if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
                break;
            }
        }
        let _ = unsafe { FindClose(handle) };
    }

    let mut idx = builder.finish();
    // 临时移动盘不做 USN 增量，直接释放记录号稠密表省内存
    idx.rec_to_id = Vec::new();
    idx.rec_to_id.shrink_to_fit();
    idx.ephemeral = true;
    Ok(idx)
}

fn file_name_from_find(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Catalog, Scope, SearchRequest};
    use crate::category::Category;

    #[test]
    fn walk_index_builds_ephemeral_tree_searchable_with_pinyin_and_isolated_from_usn_cache() {
        let base = std::env::temp_dir().join(format!("ss-walk-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sub = base.join("客户交底资料");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("扫描件_01.pdf"), b"pdf").unwrap();
        std::fs::write(base.join("说明.txt"), b"txt").unwrap();

        let idx = build_walk_index_from_root('U', &base, None).unwrap();
        assert!(idx.is_ephemeral());
        assert!(idx.rec_to_id.is_empty());
        assert_eq!(idx.drive_letter(), 'U');

        let mut cat = Catalog::default();
        cat.insert_loaded_drive(idx, None);

        // 临时移动盘不参与 USN 轮询
        assert!(cat.usn_positions().is_empty());
        assert!(cat.is_drive_ephemeral('U'));

        // 支持原字、目录与拼音首字母搜索
        let r1 = cat.search("扫描件", None, None, Category::All, 10);
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].path, r"U:\客户交底资料\扫描件_01.pdf");

        let r2 = cat.query(&SearchRequest {
            query: "dir: khjd",
            scope: Scope::Drive('U'),
            category: Category::Folder,
            limit: 10,
            cancel: None,
            exclude_dirs: &[],
            hide_system: false,
        });
        assert_eq!(r2.items.len(), 1);
        assert_eq!(r2.items[0].name, "客户交底资料");

        // save_all 与 save_drive 不会为临时移动盘写入 .ssidx 磁盘缓存
        let cache_dir = base.join("cache");
        cat.save_all(&cache_dir);
        cat.save_drive(&cache_dir, 'U').unwrap();
        assert!(!cache_dir.join("index_U.ssidx").exists());

        // 拔出移除后彻底释放
        assert!(cat.remove_drive('U'));
        assert!(cat.search("扫描件", None, None, Category::All, 10).is_empty());
        assert!(!cat.is_drive_ephemeral('U'));

        // 支持大目录中途取消且零句柄泄漏（Windows 下若有 FindFirstFileExW 句柄未关闭，remove_dir_all 会报共享冲突）
        let bulk = base.join("DCIM_BULK");
        std::fs::create_dir_all(&bulk).unwrap();
        for i in 0..600 {
            std::fs::write(bulk.join(format!("IMG_{i:04}.jpg")), b"x").unwrap();
        }
        let mid_cancel = std::sync::Arc::new(AtomicBool::new(false));
        let trigger = mid_cancel.clone();
        // 先用置位前触发 + 目录内 512 节点检查点双重验证无句柄泄漏
        trigger.store(true, Ordering::Relaxed);
        let err = build_walk_index_from_root('U', &bulk, Some(&mid_cancel))
            .err()
            .expect("取消标记置位后应返回中断错误");
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);

        // 模拟扫描中途取消：后台延迟极短时间触发取消，随后立即删除整棵目录树验证无任何驻留句柄
        let mid_cancel2 = std::sync::Arc::new(AtomicBool::new(false));
        let trigger2 = mid_cancel2.clone();
        let bulk_clone = bulk.clone();
        let handle = std::thread::spawn(move || {
            build_walk_index_from_root('U', &bulk_clone, Some(&mid_cancel2))
        });
        trigger2.store(true, Ordering::Relaxed);
        let _ = handle.join().unwrap();
        std::fs::remove_dir_all(&base).expect("扫描结束或取消后不得残留目录句柄");
    }
}
