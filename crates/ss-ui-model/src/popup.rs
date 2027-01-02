//! 快选浮窗的条目，顺序是已打开、收藏、最近打开。
//! 已打开的文件夹异步读取，按最新窗口 Z 序与激活标签优先级实时更新。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntrySource {
    /// 剪贴板感应到的本机目录或文件父目录（自动置顶）。
    Clipboard,
    Favorite,
    Recent,
    Open,
    /// “正在读取”占位行，没有路径。
    Loading,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupEntry {
    pub source: EntrySource,
    pub path: String,
    /// 路径已失效，不可点击。
    pub dead: bool,
}

fn same_path(a: &str, b: &str) -> bool {
    a.trim_end_matches('\\')
        .eq_ignore_ascii_case(b.trim_end_matches('\\'))
}

fn push_unique(out: &mut Vec<PopupEntry>, source: EntrySource, path: &str) {
    if !path.is_empty() && !out.iter().any(|e| same_path(&e.path, path)) {
        out.push(PopupEntry { source, path: path.to_string(), dead: false });
    }
}

/// 立即可用的条目。`open` 是上次读到的已打开文件夹。
pub fn initial_entries(
    favorites: &[String],
    recent: &[String],
    open: &[String],
    loading: bool,
) -> Vec<PopupEntry> {
    let mut out = Vec::new();
    for p in open {
        push_unique(&mut out, EntrySource::Open, p);
    }
    if loading {
        out.push(PopupEntry { source: EntrySource::Loading, path: String::new(), dead: false });
    }
    for p in favorites {
        push_unique(&mut out, EntrySource::Favorite, p);
    }
    for p in recent {
        push_unique(&mut out, EntrySource::Recent, p);
    }
    out
}

/// 用最新读到的已打开文件夹（已按窗口 Z 序与激活标签优先级排好）更新条目。
/// 同一路径优先归已打开组；已关闭的路径按完整的收藏和最近列表恢复归属。
pub fn merge_open(
    entries: &[PopupEntry], open: &[String], favorites: &[String], recent: &[String],
) -> Vec<PopupEntry> {
    let mut out = initial_entries(favorites, recent, open, false);
    let dead: Vec<String> = entries.iter().filter(|e| e.dead).map(|e| e.path.clone()).collect();
    mark_dead(&mut out, &dead);
    out
}

/// 去掉“正在读取”占位行。
pub fn without_loading(entries: &[PopupEntry]) -> Vec<PopupEntry> {
    entries.iter().filter(|e| e.source != EntrySource::Loading).cloned().collect()
}

/// 按后台检查的结果标记失效路径。
pub fn mark_dead(entries: &mut [PopupEntry], dead: &[String]) {
    for e in entries.iter_mut() {
        e.dead = dead.iter().any(|p| same_path(p, &e.path));
    }
}

/// 路径的最后一段。`D:\a\b` → `b`，`D:\` → `D:`。
pub fn leaf_of(path: &str) -> &str {
    let p = path.trim_end_matches('\\');
    match p.rfind('\\') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// 从剪贴板原始文本提取合法的本机 Windows 路径（仅限 `X:\...` 或 `X:/...`，拒绝多行与 UNC 网络路径）。
/// 返回规范化后的路径（正斜杠转反斜杠、去除非盘根末尾反斜杠），供后台线程核验存在性及取父目录。
pub fn extract_clipboard_local_path(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() || s.len() > 1024 || s.contains('\n') || s.contains('\r') {
        return None;
    }
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        if s.len() < 2 {
            return None;
        }
        s = s[1..s.len() - 1].trim();
    }
    let decoded;
    if s.len() >= 8 && s.as_bytes()[..8].eq_ignore_ascii_case(b"file:///") {
        let rest = &s[8..];
        if rest.contains('%') {
            decoded = percent_decode_utf8(rest)?;
            s = &decoded;
        } else {
            s = rest;
        }
    }
    let bytes = s.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    if bytes.len() > 2 && bytes[2] != b'\\' && bytes[2] != b'/' {
        return None;
    }
    let mut normalized = String::with_capacity(s.len().max(3));
    normalized.push(bytes[0].to_ascii_uppercase() as char);
    normalized.push(':');
    let rest = s[2..].replace('/', "\\");
    let trimmed = rest.trim_end_matches('\\');
    if trimmed.is_empty() {
        normalized.push('\\');
    } else {
        normalized.push_str(trimmed);
    }
    Some(normalized)
}

/// 若剪贴板目录有效且当前尚未位于第 1 行，则去重并置顶到第 1 行（`EntrySource::Clipboard`）。
pub fn apply_clipboard_entry(entries: &[PopupEntry], clipboard_dir: Option<&str>) -> Vec<PopupEntry> {
    let Some(clip) = clipboard_dir.filter(|s| !s.is_empty()) else {
        return entries
            .iter()
            .filter(|e| e.source != EntrySource::Clipboard)
            .cloned()
            .collect();
    };
    let base: Vec<PopupEntry> = entries
        .iter()
        .filter(|e| e.source != EntrySource::Clipboard)
        .cloned()
        .collect();
    // 若剪贴板路径本就在首行（非加载占位），无需重复置顶
    if base
        .first()
        .is_some_and(|first| first.source != EntrySource::Loading && same_path(&first.path, clip))
    {
        return base;
    }
    let mut out = Vec::with_capacity(base.len() + 1);
    out.push(PopupEntry {
        source: EntrySource::Clipboard,
        path: clip.to_string(),
        dead: false,
    });
    for e in base {
        if !same_path(&e.path, clip) {
            out.push(e);
        }
    }
    out
}

/// 按显示顺序记录四个来源的首行：剪贴板、已打开（含正在读取占位）、收藏、最近打开。
pub fn popup_group_heads(entries: &[PopupEntry]) -> [i32; 4] {
    let mut heads = [-1; 4];
    for (i, e) in entries.iter().enumerate() {
        let group = match e.source {
            EntrySource::Clipboard => 0,
            EntrySource::Open | EntrySource::Loading => 1,
            EntrySource::Favorite => 2,
            EntrySource::Recent => 3,
        };
        if heads[group] == -1 {
            heads[group] = i as i32;
        }
    }
    heads
}

/// 对同名项，找出足以区分它们的最短父路径后缀。唯一的名称无需额外前缀。
pub fn popup_parent_hints(entries: &[PopupEntry]) -> Vec<String> {
    use std::collections::HashMap;
    let mut same_name = HashMap::<String, Vec<usize>>::new();
    for (i, entry) in entries.iter().enumerate().filter(|(_, e)| !e.path.is_empty()) {
        same_name.entry(leaf_of(&entry.path).to_ascii_lowercase()).or_default().push(i);
    }
    let mut hints = vec![String::new(); entries.len()];
    for indexes in same_name.values().filter(|items| items.len() > 1) {
        let parents: Vec<Vec<&str>> = indexes.iter().map(|&i| {
            let mut parts: Vec<_> = entries[i].path.trim_end_matches('\\').split('\\')
                .filter(|part| !part.is_empty()).collect();
            parts.pop();
            parts
        }).collect();
        for (i, parts) in parents.iter().enumerate() {
            let shared = parents.iter().enumerate().filter(|(j, _)| *j != i)
                .map(|(_, other)| parts.iter().rev().zip(other.iter().rev())
                    .take_while(|(a, b)| a.eq_ignore_ascii_case(b)).count())
                .max().unwrap_or(0);
            hints[indexes[i]] = parts[parts.len().saturating_sub(shared + 1)..].join("\\");
        }
    }
    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn paths(v: &[PopupEntry]) -> Vec<&str> {
        v.iter().map(|e| e.path.as_str()).collect()
    }

    #[test]
    fn initial_order_and_dedup() {
        let e = initial_entries(&s(&["C:\\a"]), &s(&["c:\\A\\", "C:\\b"]), &s(&["C:\\b", "C:\\c"]), true);
        assert_eq!(paths(&e), ["C:\\b", "C:\\c", "", "C:\\a"]);
        assert_eq!(e[0].source, EntrySource::Open);
        assert_eq!(e[1].source, EntrySource::Open);
        assert_eq!(e[2].source, EntrySource::Loading);
        assert_eq!(e[3].source, EntrySource::Favorite);
    }

    #[test]
    fn merge_keeps_groups_and_order() {
        let e = initial_entries(&s(&["C:\\fav"]), &s(&["C:\\rec", "C:\\r2"]), &s(&["C:\\o1", "C:\\o2"]), true);
        let m = merge_open(&e, &s(&["C:\\o3", "C:\\o2", "C:\\REC"]), &s(&["C:\\fav"]), &s(&["C:\\rec", "C:\\r2"]));
        // o1 已关闭；已打开组按最新实时 Z 序与激活标签顺序排列；r2 仍在最近组
        assert_eq!(paths(&m), ["C:\\o3", "C:\\o2", "C:\\REC", "C:\\fav", "C:\\r2"]);
        assert_eq!(m[2].source, EntrySource::Open);
        assert_eq!(m[3].source, EntrySource::Favorite);
        assert_eq!(m[4].source, EntrySource::Recent);
    }

    #[test]
    fn merge_promotes_newly_activated_tab_to_first_row() {
        let tabs = s(&["E:\\t1", "E:\\t2", "E:\\t3", "E:\\t4", "E:\\t5"]);
        let mut e = initial_entries(&s(&["C:\\fav"]), &[], &tabs, false);
        mark_dead(&mut e, &s(&["E:\\t3"]));
        let switched = s(&["E:\\t5", "E:\\t1", "E:\\t2", "E:\\t3", "E:\\t4"]);
        let m = merge_open(&e, &switched, &s(&["C:\\fav"]), &[]);
        assert_eq!(
            paths(&m),
            ["E:\\t5", "E:\\t1", "E:\\t2", "E:\\t3", "E:\\t4", "C:\\fav"]
        );
        assert!(!m[0].dead);
        assert!(m[3].dead);
    }

    #[test]
    fn merge_is_stable_when_nothing_changed() {
        let e = initial_entries(&[], &s(&["C:\\r"]), &s(&["C:\\o"]), false);
        assert_eq!(merge_open(&e, &s(&["C:\\o"]), &[], &s(&["C:\\r"])), e);
    }

    #[test]
    fn open_paths_take_priority_and_restore_their_source_when_closed() {
        let favorites = s(&["C:\\shared", "C:\\fav"]);
        let recent = s(&["C:\\SHARED\\", "C:\\rec"]);
        let mut e = initial_entries(&favorites, &recent, &[], false);
        mark_dead(&mut e, &s(&["C:\\shared"]));
        let opened = merge_open(&e, &s(&["c:\\shared\\", "C:\\rec"]), &favorites, &recent);
        assert_eq!(paths(&opened), ["c:\\shared\\", "C:\\rec", "C:\\fav"]);
        assert_eq!(opened[0].source, EntrySource::Open);
        assert!(opened[0].dead);
        let closed = merge_open(&opened, &[], &favorites, &recent);
        assert_eq!(closed, e);
        assert_eq!(closed[0].source, EntrySource::Favorite);
        assert_eq!(closed[2].source, EntrySource::Recent);
    }

    #[test]
    fn dead_paths_and_loading_row() {
        let mut e = initial_entries(&s(&["C:\\a"]), &s(&["C:\\b"]), &[], true);
        mark_dead(&mut e, &s(&["c:\\b\\"]));
        assert!(!e[0].dead && !e[1].dead && e[2].dead);
        assert_eq!(without_loading(&e).len(), 2);
    }

    #[test]
    fn leaf_names() {
        assert_eq!(leaf_of("D:\\a\\b"), "b");
        assert_eq!(leaf_of("D:\\a\\b\\"), "b");
        assert_eq!(leaf_of("D:\\"), "D:");
    }

    #[test]
    fn groups_and_titles_disambiguate_matching_leaf_names() {
        let entries = initial_entries(
            &s(&[r"D:\海桐\交付\终稿"]), &s(&[r"E:\单独目录"]),
            &s(&[r"D:\滨河\交付\终稿"]), true,
        );
        assert_eq!(popup_group_heads(&entries), [-1, 0, 2, 3]);
        assert_eq!(popup_parent_hints(&entries), [r"滨河\交付", "", r"海桐\交付", ""]);
        assert_eq!(popup_group_heads(&entries[2..]), [-1, -1, 0, 1]);
    }

    #[test]
    fn clipboard_path_extraction_handles_quotes_urls_and_rejects_unc_or_multiline() {
        assert_eq!(
            extract_clipboard_local_path(r#"  "d:\专利\FE261007\"  "#).as_deref(),
            Some(r"D:\专利\FE261007")
        );
        assert_eq!(
            extract_clipboard_local_path("file:///D:/AI/save-search/README.md").as_deref(),
            Some(r"D:\AI\save-search\README.md")
        );
        assert_eq!(
            extract_clipboard_local_path("file:///D:/My%20Folder/%E4%BA%A4%E5%BA%95%E4%B9%A6.docx")
                .as_deref(),
            Some(r"D:\My Folder\交底书.docx")
        );
        // 超过 300 UTF-8 字节的深层中文路径依然合法提取
        let deep_cn = format!(r"D:\{}\交底书.docx", "专利申请案卷目录".repeat(16));
        assert!(deep_cn.len() > 300 && deep_cn.len() < 1024);
        assert_eq!(
            extract_clipboard_local_path(&deep_cn).as_deref(),
            Some(deep_cn.as_str())
        );
        assert_eq!(extract_clipboard_local_path("c:/").as_deref(), Some(r"C:\"));
        assert_eq!(extract_clipboard_local_path(r"\\192.168.1.9\share\doc"), None);
        assert_eq!(extract_clipboard_local_path("D:\\a\nD:\\b"), None);
        assert_eq!(extract_clipboard_local_path("普通剪贴板文字"), None);
    }

    #[test]
    fn clipboard_entry_promotes_and_dedups_unless_already_first() {
        let base = initial_entries(&s(&[r"D:\fav"]), &s(&[r"D:\rec"]), &s(&[r"D:\open"]), false);
        // 已在首行：保持原样不重复置顶
        let same_first = apply_clipboard_entry(&base, Some(r"d:\open\"));
        assert_eq!(paths(&same_first), [r"D:\open", r"D:\fav", r"D:\rec"]);
        assert_eq!(same_first[0].source, EntrySource::Open);

        // 原在靠后位置（最近打开）：置顶到第 1 行并去重
        let promoted = apply_clipboard_entry(&base, Some(r"D:\rec"));
        assert_eq!(paths(&promoted), [r"D:\rec", r"D:\open", r"D:\fav"]);
        assert_eq!(promoted[0].source, EntrySource::Clipboard);
        assert_eq!(popup_group_heads(&promoted), [0, 1, 2, -1]);

        // 全新目录：置顶到第 1 行
        let fresh = apply_clipboard_entry(&base, Some(r"D:\clip"));
        assert_eq!(paths(&fresh), [r"D:\clip", r"D:\open", r"D:\fav", r"D:\rec"]);
        assert_eq!(popup_group_heads(&fresh), [0, 1, 2, 3]);
    }
}
