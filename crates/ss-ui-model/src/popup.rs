//! 快选浮窗的条目，顺序是已打开、收藏、最近打开。
//! 已打开的文件夹异步读取，按最新窗口 Z 序与激活标签优先级实时更新。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntrySource {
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

/// 按显示顺序记录三个来源的首行。正在读取的占位与已打开目录属于同一组。
pub fn popup_group_heads(entries: &[PopupEntry]) -> [i32; 3] {
    let mut heads = [-1; 3];
    for (i, e) in entries.iter().enumerate() {
        let group = match e.source {
            EntrySource::Open | EntrySource::Loading => 0,
            EntrySource::Favorite => 1,
            EntrySource::Recent => 2,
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
        assert_eq!(popup_group_heads(&entries), [0, 2, 3]);
        assert_eq!(popup_parent_hints(&entries), [r"滨河\交付", "", r"海桐\交付", ""]);
        assert_eq!(popup_group_heads(&entries[2..]), [-1, 0, 1]);
    }
}
