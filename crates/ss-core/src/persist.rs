//! 索引磁盘缓存（自定义二进制：长度前缀 + 原始字节块 + CRC32 校验和）。
//!
//! v3（SSIDX03）：落盘 `seq` 与 `rec_to_id` 稠密表。
//! v4（SSIDX04）：`flags` 增加隐藏和系统属性。
//! v5（SSIDX05）：重建曾遗漏属性变化的旧缓存。
//! v6（SSIDX06）：末尾追加完整文件 CRC32 校验和，并强化盘符/根节点/自环/EOF 校验；
//! 旧版 v5 缓存将被拒绝并触发一次全量重建。

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use crate::index::{Index, MAX_RECORDS, NO_ID};

/// v6 格式魔数：附带完整 CRC32 校验和。
const MAGIC: &[u8; 8] = b"SSIDX06\0";

/// 生成标准 IEEE 802.3 CRC32 查找表（多项式 0xEDB88320）。
const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

const CRC_TABLE: [u32; 256] = make_crc_table();

#[inline]
fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// 边写入边计算 CRC32 的包装器。
struct CrcWriter<W> {
    inner: W,
    crc: u32,
}

impl<W: Write> CrcWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            crc: 0xFFFF_FFFF,
        }
    }

    fn finish_crc(&self) -> u32 {
        !self.crc
    }
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc = crc32_update(self.crc, &buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// 边读取边计算 CRC32 的包装器。
struct CrcReader<R> {
    inner: R,
    crc: u32,
}

impl<R: Read> CrcReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            crc: 0xFFFF_FFFF,
        }
    }

    fn finish_crc(&self) -> u32 {
        !self.crc
    }

    fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> Read for CrcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.crc = crc32_update(self.crc, &buf[..n]);
        Ok(n)
    }
}

fn write_vec<T: Copy>(w: &mut impl Write, v: &[T]) -> io::Result<()> {
    w.write_all(&(v.len() as u64).to_le_bytes())?;
    let bytes =
        unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, std::mem::size_of_val(v)) };
    w.write_all(bytes)
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn read_vec<T: Copy>(r: &mut impl Read, file_len: u64) -> io::Result<Vec<T>> {
    let mut lenb = [0u8; 8];
    r.read_exact(&mut lenb)?;
    let n = u64::from_le_bytes(lenb) as usize;
    // 防御：声明的字节数不可能超过文件总长，拦住损坏头导致的超大分配
    if (n as u64).saturating_mul(std::mem::size_of::<T>() as u64) > file_len {
        return Err(bad("vec too large"));
    }
    let mut v: Vec<T> = Vec::with_capacity(n);
    unsafe {
        let bytes = std::slice::from_raw_parts_mut(
            v.as_mut_ptr() as *mut u8,
            n * std::mem::size_of::<T>(),
        );
        r.read_exact(bytes)?;
        v.set_len(n);
    }
    Ok(v)
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_i64(r: &mut impl Read) -> io::Result<i64> {
    Ok(read_u64(r)? as i64)
}

/// 已写完但尚未发布的缓存快照。取消重建或写入失败时回收临时文件。
pub struct PreparedIndex {
    published: bool,
    tmp: PathBuf,
    path: PathBuf,
}

impl Drop for PreparedIndex {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

impl PreparedIndex {
    pub fn commit(mut self) -> io::Result<()> {
        let mut delays = [20, 40].into_iter();
        loop {
            match std::fs::rename(&self.tmp, &self.path) {
                Ok(()) => {
                    self.published = true;
                    return Ok(());
                }
                Err(e) => match delays.next() {
                    Some(ms) => std::thread::sleep(std::time::Duration::from_millis(ms)),
                    None => return Err(e),
                },
            }
        }
    }
}

fn prepare_file(
    path: &Path,
    write: impl FnOnce(File) -> io::Result<()>,
) -> io::Result<PreparedIndex> {
    static TMP_SEQ: AtomicU32 = AtomicU32::new(0);
    loop {
        let tmp = path.with_extension(format!(
            "tmp.{}.{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let f = match File::create_new(&tmp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            other => other?,
        };
        let staged = PreparedIndex {
            tmp,
            path: path.to_owned(),
            published: false,
        };
        write(f)?;
        return Ok(staged);
    }
}

pub(crate) fn prepare_index(idx: &Index, path: &Path) -> io::Result<PreparedIndex> {
    prepare_file(path, |f| {
        let mut w = CrcWriter::new(BufWriter::new(f));
        w.write_all(MAGIC)?;
        w.write_all(&[idx.drive_letter])?;
        w.write_all(&idx.volume_serial.to_le_bytes())?;
        w.write_all(&idx.usn_journal_id.to_le_bytes())?;
        w.write_all(&idx.next_usn.to_le_bytes())?;
        write_vec(&mut w, &idx.names_off)?;
        write_vec(&mut w, &idx.names_len)?;
        write_vec(&mut w, &idx.parent)?;
        write_vec(&mut w, &idx.flags)?;
        write_vec(&mut w, &idx.seq)?;
        write_vec(&mut w, &idx.name_pool)?;
        write_vec(&mut w, &idx.rec_to_id)?;
        let checksum = w.finish_crc();
        let mut inner = w.inner;
        inner.write_all(&checksum.to_le_bytes())?;
        inner.flush()?;
        inner.get_ref().sync_all()
    })
}

pub fn save_index(idx: &Index, path: &Path) -> io::Result<()> {
    prepare_index(idx, path)?.commit()
}

pub fn load_index(path: &Path) -> io::Result<Index> {
    let f = File::open(path)?;
    let file_len = f.metadata()?.len();
    if file_len < 12 {
        return Err(bad("cache file too short"));
    }
    let mut r = CrcReader::new(BufReader::new(f));
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(bad("bad magic"));
    }
    let mut one = [0u8; 1];
    r.read_exact(&mut one)?;
    let drive_letter = one[0];
    if !drive_letter.is_ascii_uppercase() {
        return Err(bad("invalid drive letter"));
    }
    let volume_serial = read_u64(&mut r)?;
    let usn_journal_id = read_u64(&mut r)?;
    let next_usn = read_i64(&mut r)?;
    let names_off: Vec<u32> = read_vec(&mut r, file_len)?;
    let names_len: Vec<u16> = read_vec(&mut r, file_len)?;
    let parent: Vec<u32> = read_vec(&mut r, file_len)?;
    let flags: Vec<u16> = read_vec(&mut r, file_len)?;
    let seq: Vec<u16> = read_vec(&mut r, file_len)?;
    let name_pool: Vec<u8> = read_vec(&mut r, file_len)?;
    let rec_to_id: Vec<u32> = read_vec(&mut r, file_len)?;

    let computed_crc = r.finish_crc();
    let mut inner = r.into_inner();
    let stored_crc = read_u32(&mut inner)?;
    if stored_crc != computed_crc {
        return Err(bad("checksum mismatch"));
    }
    // 校验已精确到达 EOF，拒绝尾部多余垃圾字节
    let mut extra = [0u8; 1];
    if inner.read(&mut extra)? != 0 {
        return Err(bad("trailing bytes in cache"));
    }

    // 结构一致性校验：拦截所有可能导致搜索 panic 或成环的异常数据
    let n = names_off.len();
    if n == 0
        || n > u32::MAX as usize
        || names_len.len() != n
        || parent.len() != n
        || flags.len() != n
        || seq.len() != n
        || rec_to_id.len() > MAX_RECORDS
        || parent[0] != u32::MAX
    {
        return Err(bad("inconsistent array lengths or root"));
    }
    let pool = name_pool.len();
    for i in 0..n {
        if names_off[i] as usize + names_len[i] as usize > pool {
            return Err(bad("name range out of pool"));
        }
        let p = parent[i];
        if p != u32::MAX && (p as usize >= n || p == i as u32) {
            return Err(bad("parent out of range or self loop"));
        }
    }
    if rec_to_id.iter().any(|&id| id != NO_ID && id as usize >= n) {
        return Err(bad("record id out of range"));
    }

    let tombstones = flags
        .iter()
        .filter(|f| **f & crate::index::IS_DELETED != 0)
        .count() as u32;

    Ok(Index {
        names_off,
        names_len,
        parent,
        flags,
        seq,
        name_pool,
        rec_to_id,
        drive_letter,
        volume_serial,
        usn_journal_id,
        next_usn,
        tombstones,
        dir_generation: 0,
        ephemeral: false,
    })
}

#[cfg(test)]
mod tests {
    use crate::category::Category;
    use crate::index::{Change, IndexBuilder, IS_DIR, IS_HIDDEN, IS_SYSTEM};

    #[test]
    fn failed_write_and_cancelled_stage_leave_only_original_cache() {
        use std::io::{self, Write};
        let dir = std::env::temp_dir().join(format!("ss-cache-stage-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("index.ssidx");
        std::fs::write(&path, b"old").unwrap();
        let failed = super::prepare_file(&path, |mut f| {
            f.write_all(b"partial")?;
            Err(io::Error::other("injected write failure"))
        });
        assert!(failed.is_err());
        let staged = super::prepare_file(&path, |mut f| f.write_all(b"new")).unwrap();
        drop(staged);
        // 真实的 Windows 独占句柄使最终替换失败，旧缓存与临时文件清理仍应正确。
        use std::os::windows::fs::OpenOptionsExt;
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let staged = super::prepare_file(&path, |mut f| f.write_all(b"blocked")).unwrap();
        assert!(staged.commit().is_err());
        drop(held);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn roundtrip_recomputes_tombstones() {
        let mut b = IndexBuilder::new(b'C');
        b.push(100, 5, 0, "a.txt");
        b.push(200, 5, 0, "b.txt");
        let mut idx = b.finish();
        idx.apply(&Change::Delete { frn: 100 });
        assert_eq!(idx.tombstones, 1);

        let path = std::env::temp_dir().join(format!(
            "ss-core-persist-test-{}.ssidx",
            std::process::id()
        ));
        super::save_index(&idx, &path).unwrap();
        let mut loaded = super::load_index(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(loaded.tombstones, 1);
        assert_eq!(loaded.len(), idx.len());
        loaded.apply(&Change::Upsert {
            frn: 200,
            parent_frn: 5,
            attrs: 0,
            name: "c.txt".into(),
        });
        assert_eq!(loaded.len(), idx.len());
        assert_eq!(loaded.search("c.txt", Category::All, 10).len(), 1);
        assert_eq!(loaded.search("b.txt", Category::All, 10).len(), 0);
    }

    #[test]
    fn attributes_survive_roundtrip() {
        let mut b = IndexBuilder::new(b'C');
        b.push(100, 5, 0x02, "hidden.txt");
        b.push(200, 5, 0x04 | 0x10, "system_dir");
        let idx = b.finish();
        let path = std::env::temp_dir().join(format!(
            "ss-core-persist-attrs-{}.ssidx",
            std::process::id()
        ));
        super::save_index(&idx, &path).unwrap();
        let loaded = super::load_index(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded.flags[1], IS_HIDDEN);
        assert_eq!(loaded.flags[2], IS_SYSTEM | IS_DIR);
    }

    #[test]
    fn old_versions_v3_v4_v5_are_rejected() {
        let idx = IndexBuilder::new(b'C').finish();
        let path = std::env::temp_dir().join(format!(
            "ss-core-persist-oldver-{}.ssidx",
            std::process::id()
        ));
        super::save_index(&idx, &path).unwrap();
        let orig = std::fs::read(&path).unwrap();
        assert!(super::load_index(&path).is_ok());

        for magic in [b"SSIDX03\0", b"SSIDX04\0", b"SSIDX05\0"] {
            let mut bytes = orig.clone();
            bytes[..8].copy_from_slice(magic);
            std::fs::write(&path, &bytes).unwrap();
            let err = super::load_index(&path).err().expect("旧版缓存必须被拒绝");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn bit_flip_and_trailing_bytes_are_rejected_by_crc32() {
        let mut b = IndexBuilder::new(b'C');
        b.push(100, 5, 0, "hello.txt");
        let idx = b.finish();
        let path = std::env::temp_dir().join(format!(
            "ss-core-persist-crc-{}.ssidx",
            std::process::id()
        ));
        super::save_index(&idx, &path).unwrap();
        let orig = std::fs::read(&path).unwrap();

        // 翻转载荷中的 1 个比特
        let mut flipped = orig.clone();
        let mid = flipped.len() / 2;
        flipped[mid] ^= 0x01;
        std::fs::write(&path, &flipped).unwrap();
        assert_eq!(
            super::load_index(&path).err().unwrap().kind(),
            std::io::ErrorKind::InvalidData
        );

        // 末尾追加多余字节
        let mut trailing = orig;
        trailing.push(0xAA);
        std::fs::write(&path, &trailing).unwrap();
        assert_eq!(
            super::load_index(&path).err().unwrap().kind(),
            std::io::ErrorKind::InvalidData
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn old_format_is_rejected() {
        let path = std::env::temp_dir().join(format!(
            "ss-core-persist-old-{}.ssidx",
            std::process::id()
        ));
        std::fs::write(&path, b"SSIDX02\0garbage").unwrap();
        assert!(super::load_index(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
