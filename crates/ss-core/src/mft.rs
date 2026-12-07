//! NTFS MFT 枚举与 USN 日志读取。
//!
//! - 全量：`build_index_for_drive`（`FSCTL_ENUM_USN_DATA`）。
//! - 增量：`read_changes`（`FSCTL_READ_USN_JOURNAL`），配合 `current_usn_state` 校验。
//!
//! 需要管理员权限打开卷句柄 `\\.\X:`。

use std::ffi::c_void;

use ss_platform::wide;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_HANDLE_EOF, ERROR_JOURNAL_NOT_ACTIVE, ERROR_JOURNAL_ENTRY_DELETED,
    ERROR_JOURNAL_DELETE_IN_PROGRESS, GENERIC_READ, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetVolumeInformationW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    FSCTL_CREATE_USN_JOURNAL, FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_VOLUME_DATA,
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0, NTFS_VOLUME_DATA_BUFFER,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
};
use windows::Win32::System::IO::DeviceIoControl;

use crate::index::{Change, Index, IndexBuilder};

const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
const USN_REASON_HARD_LINK_CHANGE: u32 = 0x0001_0000;
const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;

/// 订阅名字、父目录、存在性以及隐藏/系统属性的变化。
/// BASIC_INFO_CHANGE 也包含时间戳变化，但必须订阅才能保持属性筛选正确；
/// 没有实际属性变化的 Upsert 会被索引层去重。
const READ_REASON_MASK: u32 = USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_HARD_LINK_CHANGE
    | USN_REASON_BASIC_INFO_CHANGE;

/// 日志已删除、重建或截断，旧游标无法继续追赶，需要重新建立索引。
pub fn usn_requires_rebuild(error: &windows::core::Error) -> bool {
    [ERROR_JOURNAL_NOT_ACTIVE, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_DELETE_IN_PROGRESS]
        .iter()
        .any(|code| error.code() == code.to_hresult())
}

/// `CREATE_USN_JOURNAL_DATA`（在 windows-rs 的 Wdk 模块下，这里自定义等价布局免开 feature）。
#[repr(C)]
struct CreateUsnJournalData {
    maximum_size: u64,
    allocation_delta: u64,
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open_volume(letter: char) -> windows::core::Result<Handle> {
    let path = format!("\\\\.\\{}:", letter.to_ascii_uppercase());
    let wpath = wide(path.as_str());
    let h = unsafe {
        CreateFileW(
            PCWSTR(wpath.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )?
    };
    Ok(Handle(h))
}

/// 卷序列号（用于缓存校验）。
fn volume_serial(letter: char) -> u32 {
    let root = format!("{}:\\", letter.to_ascii_uppercase());
    let root_w = wide(root.as_str());
    let mut serial: u32 = 0;
    let _ = unsafe {
        GetVolumeInformationW(
            PCWSTR(root_w.as_ptr()),
            None,
            Some(&mut serial),
            None,
            None,
            None,
        )
    };
    serial
}

fn query_journal(h: &Handle) -> windows::core::Result<USN_JOURNAL_DATA_V0> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut br = 0u32;
    unsafe {
        DeviceIoControl(
            h.0,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut data as *mut _ as *mut c_void),
            std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
            Some(&mut br),
            None,
        )?;
    }
    Ok(data)
}

/// 查询 USN 日志；卷上尚无日志（ERROR_JOURNAL_NOT_ACTIVE，常见于从未被 Windows 搜索
/// 索引过的数据盘）则创建一个再查。否则该盘会被整个静默跳过、完全搜不到。
/// 只在「无日志」这一种错误下创建：已有日志时传尺寸会把用户的日志改小。
fn query_or_create_journal(h: &Handle) -> windows::core::Result<USN_JOURNAL_DATA_V0> {
    match query_journal(h) {
        Ok(j) => Ok(j),
        Err(e) if e.code() == ERROR_JOURNAL_NOT_ACTIVE.to_hresult() => {
            let data = CreateUsnJournalData {
                maximum_size: 64 << 20,     // 64 MiB
                allocation_delta: 8 << 20,  // 8 MiB
            };
            let mut br = 0u32;
            unsafe {
                DeviceIoControl(
                    h.0,
                    FSCTL_CREATE_USN_JOURNAL,
                    Some(&data as *const _ as *const c_void),
                    std::mem::size_of::<CreateUsnJournalData>() as u32,
                    None,
                    0,
                    Some(&mut br),
                    None,
                )?;
            }
            query_journal(h)
        }
        Err(e) => Err(e),
    }
}

/// 估算卷上 MFT 记录数（= MFT 有效长度 / 单条记录大小），用于一次性预留索引容量。
/// 取不到返回 0（调用方按 0 处理即退化为动态增长）。
fn estimate_record_count(h: &Handle) -> usize {
    let mut data = NTFS_VOLUME_DATA_BUFFER::default();
    let mut br = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            FSCTL_GET_NTFS_VOLUME_DATA,
            None,
            0,
            Some(&mut data as *mut _ as *mut c_void),
            std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
            Some(&mut br),
            None,
        )
    };
    if ok.is_err() || data.BytesPerFileRecordSegment == 0 || data.MftValidDataLength <= 0 {
        return 0;
    }
    (data.MftValidDataLength as u64 / data.BytesPerFileRecordSegment as u64) as usize
}

/// 查询某盘当前 USN 状态：(卷序列号, 日志ID, FirstUsn, NextUsn)。
pub fn current_usn_state(letter: char) -> windows::core::Result<(u64, u64, i64, i64)> {
    let h = open_volume(letter)?;
    let j = query_journal(&h)?;
    Ok((
        volume_serial(letter) as u64,
        j.UsnJournalID,
        j.FirstUsn,
        j.NextUsn,
    ))
}

/// 把 USN 记录里的 UTF-16LE 名字解码进 `out`（复用 `u16buf`/`out` 的容量，免每条两次分配）。
#[inline]
fn decode_name(name_bytes: &[u8], u16buf: &mut Vec<u16>, out: &mut String) {
    u16buf.clear();
    u16buf.extend(
        name_bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]])),
    );
    out.clear();
    out.extend(
        char::decode_utf16(u16buf.iter().copied()).map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER)),
    );
}

/// 解析一段 USN_RECORD_V2 缓冲（从 offset 8 起），追加到 changes。
fn parse_records(buf: &[u8], end: usize, changes: &mut Vec<Change>) {
    let mut u16buf: Vec<u16> = Vec::with_capacity(256);
    let mut name = String::with_capacity(256);
    let mut offset = 8usize;
    while offset + 60 <= end {
        let rec = &buf[offset..end];
        let record_len = u32::from_le_bytes(rec[0..4].try_into().unwrap()) as usize;
        if record_len < 60 || offset + record_len > end {
            break;
        }
        let major_ver = u16::from_le_bytes(rec[4..6].try_into().unwrap());
        if major_ver != 2 {
            offset += record_len;
            continue;
        }
        let frn = u64::from_le_bytes(rec[8..16].try_into().unwrap());
        let parent_frn = u64::from_le_bytes(rec[16..24].try_into().unwrap());
        let reason = u32::from_le_bytes(rec[40..44].try_into().unwrap());
        let attrs = u32::from_le_bytes(rec[52..56].try_into().unwrap());
        let name_len = u16::from_le_bytes(rec[56..58].try_into().unwrap()) as usize;
        let name_off = u16::from_le_bytes(rec[58..60].try_into().unwrap()) as usize;

        if !IndexBuilder::is_root_frn(frn) {
            if reason & USN_REASON_FILE_DELETE != 0 {
                // 删除只需 frn，不做名字有效性门控——否则名字字段异常的删除记录
                // 被整条跳过，已删文件的陈旧节点仍可被搜到
                changes.push(Change::Delete { frn });
            } else if name_len > 0 && name_off + name_len <= record_len {
                decode_name(&rec[name_off..name_off + name_len], &mut u16buf, &mut name);
                changes.push(Change::Upsert {
                    frn,
                    parent_frn,
                    attrs,
                    name: name.clone(),
                });
            }
        }
        offset += record_len;
    }
}

/// 读取从 `from_usn` 到当前的增量变更。返回 (变更列表, 新的 next_usn)。
pub fn read_changes(
    letter: char,
    journal_id: u64,
    from_usn: i64,
) -> windows::core::Result<(Vec<Change>, i64)> {
    let h = open_volume(letter)?;
    let mut changes = Vec::new();
    const BUF_SIZE: usize = 1 << 18; // 256 KiB
    let mut out = vec![0u8; BUF_SIZE];
    let mut start = from_usn;

    loop {
        let data = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: start,
            ReasonMask: READ_REASON_MASK,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_id,
        };
        let mut br = 0u32;
        let res = unsafe {
            DeviceIoControl(
                h.0,
                FSCTL_READ_USN_JOURNAL,
                Some(&data as *const _ as *const c_void),
                std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                Some(out.as_mut_ptr() as *mut c_void),
                BUF_SIZE as u32,
                Some(&mut br),
                None,
            )
        };
        res?;
        let end = br as usize;
        if end < 8 {
            break;
        }
        let next = i64::from_le_bytes(out[0..8].try_into().unwrap());
        if end > 8 {
            parse_records(&out, end, &mut changes);
        }
        if next <= start {
            break; // 无进展（USN 单调递增，<= 即停，防异常数据死循环）
        }
        start = next;
        if end <= 8 {
            break; // 仅返回了 next usn，已追上
        }
    }
    Ok((changes, start))
}

/// 枚举单个 NTFS 盘，构建索引并记录 USN 状态（供后续增量）。
pub fn build_index_for_drive(letter: char) -> windows::core::Result<Index> {
    build_index_for_drive_with_progress(letter, &|_, _| {})
}

/// 同 [`build_index_for_drive`]，每处理完一批记录调用一次 `on_progress(已处理, 估计总数)`。
/// 估计总数来自 MFT 大小，取不到时为 0；MFT 里有空槽，所以最终数量通常小于估计值。
pub fn build_index_for_drive_with_progress(
    letter: char,
    on_progress: &dyn Fn(usize, usize),
) -> windows::core::Result<Index> {
    let handle = open_volume(letter)?;

    // 先记录当前 USN 高水位，全量扫描后从此处增量追赶（upsert 幂等，重叠无害）。
    let journal = query_or_create_journal(&handle)?;
    let serial = volume_serial(letter) as u64;

    let mut builder = IndexBuilder::new(letter.to_ascii_uppercase() as u8);
    let est = estimate_record_count(&handle);
    if est > 0 {
        builder.reserve(est);
    }
    on_progress(0, est);

    const BUF_SIZE: usize = 1 << 20; // 1 MiB
    let mut out = vec![0u8; BUF_SIZE];
    let mut med = MFT_ENUM_DATA_V0 {
        StartFileReferenceNumber: 0,
        LowUsn: 0,
        HighUsn: i64::MAX,
    };
    let mut u16buf: Vec<u16> = Vec::with_capacity(256);
    let mut name = String::with_capacity(256);

    loop {
        let mut bytes_returned: u32 = 0;
        let res = unsafe {
            DeviceIoControl(
                handle.0,
                FSCTL_ENUM_USN_DATA,
                Some(&med as *const _ as *const c_void),
                std::mem::size_of::<MFT_ENUM_DATA_V0>() as u32,
                Some(out.as_mut_ptr() as *mut c_void),
                BUF_SIZE as u32,
                Some(&mut bytes_returned),
                None,
            )
        };
        if let Err(e) = res {
            if e.code() == ERROR_HANDLE_EOF.to_hresult() {
                break;
            }
            return Err(e);
        }
        if bytes_returned < 8 {
            break;
        }
        med.StartFileReferenceNumber = u64::from_le_bytes(out[0..8].try_into().unwrap());

        let end = bytes_returned as usize;
        let mut offset = 8usize;
        while offset + 60 <= end {
            let rec = &out[offset..end];
            let record_len = u32::from_le_bytes(rec[0..4].try_into().unwrap()) as usize;
            if record_len < 60 || offset + record_len > end {
                break;
            }
            let major_ver = u16::from_le_bytes(rec[4..6].try_into().unwrap());
            if major_ver != 2 {
                offset += record_len;
                continue;
            }
            let frn = u64::from_le_bytes(rec[8..16].try_into().unwrap());
            let parent_frn = u64::from_le_bytes(rec[16..24].try_into().unwrap());
            let attrs = u32::from_le_bytes(rec[52..56].try_into().unwrap());
            let name_len = u16::from_le_bytes(rec[56..58].try_into().unwrap()) as usize;
            let name_off = u16::from_le_bytes(rec[58..60].try_into().unwrap()) as usize;

            if !IndexBuilder::is_root_frn(frn) && name_len > 0 && name_off + name_len <= record_len {
                decode_name(&rec[name_off..name_off + name_len], &mut u16buf, &mut name);
                builder.push(frn, parent_frn, attrs, &name);
            }
            offset += record_len;
        }
        on_progress(builder.node_count(), est);
    }

    let mut index = builder.finish();
    index.set_usn_state(serial, journal.UsnJournalID, journal.NextUsn);
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribute_only_record_updates_existing_node() {
        assert_ne!(READ_REASON_MASK & USN_REASON_BASIC_INFO_CHANGE, 0);
        let mut b = IndexBuilder::new(b'C');
        b.push(100, 5, 0, "a");
        let mut idx = b.finish();
        let mut buf = vec![0u8; 72];
        let rec = &mut buf[8..];
        rec[0..4].copy_from_slice(&64u32.to_le_bytes());
        rec[4..6].copy_from_slice(&2u16.to_le_bytes());
        rec[8..16].copy_from_slice(&100u64.to_le_bytes());
        rec[16..24].copy_from_slice(&5u64.to_le_bytes());
        rec[40..44].copy_from_slice(&USN_REASON_BASIC_INFO_CHANGE.to_le_bytes());
        rec[52..56].copy_from_slice(&2u32.to_le_bytes());
        rec[56..58].copy_from_slice(&2u16.to_le_bytes());
        rec[58..60].copy_from_slice(&60u16.to_le_bytes());
        rec[60..62].copy_from_slice(&(b'a' as u16).to_le_bytes());
        let mut changes = Vec::new();
        parse_records(&buf, buf.len(), &mut changes);
        assert_eq!(changes.len(), 1);
        assert_eq!(idx.apply_all(&changes), 1);
        assert_ne!(idx.flags[1] & crate::index::IS_HIDDEN, 0);
    }

    #[test]
    fn only_broken_journals_require_rebuild() {
        for code in [ERROR_JOURNAL_NOT_ACTIVE, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_DELETE_IN_PROGRESS] {
            assert!(usn_requires_rebuild(&windows::core::Error::from_hresult(code.to_hresult())));
        }
        assert!(!usn_requires_rebuild(&windows::core::Error::from_hresult(
            windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult()
        )));
    }
}
