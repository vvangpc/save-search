//! 显示文字：命中高亮分段、路径拆分、大小和日期格式。

/// 把文件名按命中区间（字节）分段，返回（文字，是否命中）。
/// 区间不在字符边界上时整体不高亮，不会出错。
pub fn highlight_segments<'a>(name: &'a str, ranges: &[(u16, u16)]) -> Vec<(&'a str, bool)> {
    let mut out = Vec::with_capacity(ranges.len() * 2 + 1);
    let mut pos = 0usize;
    for &(start, end) in ranges {
        let (start, end) = (start as usize, end as usize);
        let (Some(before), Some(hit)) = (name.get(pos..start), name.get(start..end)) else {
            return vec![(name, false)];
        };
        if !before.is_empty() {
            out.push((before, false));
        }
        if !hit.is_empty() {
            out.push((hit, true));
        }
        pos = end;
    }
    match name.get(pos..) {
        Some(rest) => {
            if !rest.is_empty() {
                out.push((rest, false));
            }
            out
        }
        None => vec![(name, false)],
    }
}

/// 将完整文件名的命中区间裁剪并映射到 `name[slice_start..slice_end]` 子串上。
fn slice_highlight_segments<'a>(
    name: &'a str,
    ranges: &[(u16, u16)],
    slice_start: usize,
    slice_end: usize,
) -> Vec<(&'a str, bool)> {
    let Some(whole) = name.get(slice_start..slice_end) else {
        return Vec::new();
    };
    if whole.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = slice_start;
    for &(rs, re) in ranges {
        let s = (rs as usize).max(slice_start).min(slice_end);
        let e = (re as usize).max(slice_start).min(slice_end);
        if s >= e {
            continue;
        }
        if !name.is_char_boundary(s) || !name.is_char_boundary(e) {
            return vec![(whole, false)];
        }
        if s > cursor {
            if let Some(before) = name.get(cursor..s) {
                if !before.is_empty() {
                    out.push((before, false));
                }
            }
        }
        if let Some(hit) = name.get(s..e) {
            if !hit.is_empty() {
                out.push((hit, true));
            }
        }
        cursor = e;
    }
    if cursor < slice_end {
        if let Some(rest) = name.get(cursor..slice_end) {
            if !rest.is_empty() {
                out.push((rest, false));
            }
        }
    }
    out
}

/// 超长文件名按中部省略拆分后的分段结果：首尾均保留精确的命中高亮信息，且绝不重字。
#[derive(Debug, PartialEq, Eq)]
pub enum MiddleEllipsis<'a> {
    Full(Vec<(&'a str, bool)>),
    Split {
        head: Vec<(&'a str, bool)>,
        tail: Vec<(&'a str, bool)>,
    },
}

/// 在 `max_width` 内为文件名计算中部省略分段：
/// - 放得下整串时直接返回 `Full`；
/// - 放不下时优先保留末尾 `tail_chars` 个字符（版本号与扩展名），前段按剩余预算严格截在
///   被省略字符之前，确保中间始终至少省略 1 个字符、首尾不重字，且首尾均保留命中高亮。
pub fn split_middle_ellipsis<'a>(
    name: &'a str,
    ranges: &[(u16, u16)],
    tail_chars: usize,
    max_width: i32,
    ellipsis_w: i32,
    mut measure: impl FnMut(&str) -> i32,
) -> MiddleEllipsis<'a> {
    if max_width <= 0 || name.is_empty() || measure(name) <= max_width {
        return MiddleEllipsis::Full(highlight_segments(name, ranges));
    }
    let char_starts: Vec<usize> = name.char_indices().map(|(i, _)| i).collect();
    let total_chars = char_starts.len();
    if total_chars <= 2 || ellipsis_w >= max_width {
        return MiddleEllipsis::Full(highlight_segments(name, ranges));
    }

    // 至少保留 1 个首字符 + 至少省略 1 个中间字符，因此尾部最多保留 total_chars - 2 个字符。
    let mut keep_tail = tail_chars.min(total_chars - 2);
    let mut chosen_tail: Option<(usize, usize, i32)> = None;
    while keep_tail >= 1 {
        let tail_char_idx = total_chars - keep_tail;
        let tail_start = char_starts[tail_char_idx];
        let tail_w = measure(&name[tail_start..]);
        let first_char_end = char_starts[1];
        let min_head_w = measure(&name[..first_char_end]);
        if min_head_w + ellipsis_w + tail_w <= max_width {
            chosen_tail = Some((tail_char_idx, tail_start, tail_w));
            break;
        }
        keep_tail -= 1;
    }

    let Some((tail_char_idx, tail_start, tail_w)) = chosen_tail else {
        return MiddleEllipsis::Full(highlight_segments(name, ranges));
    };

    let head_budget = max_width - ellipsis_w - tail_w;
    // 中间至少省略 1 个字符：head 最多取到 tail_char_idx - 1 个字符。
    let max_head_chars = tail_char_idx - 1;
    let mut head_chars = 1usize;
    while head_chars < max_head_chars {
        let next_end = char_starts[head_chars + 1];
        if measure(&name[..next_end]) <= head_budget {
            head_chars += 1;
        } else {
            break;
        }
    }
    let head_end = char_starts[head_chars];
    MiddleEllipsis::Split {
        head: slice_highlight_segments(name, ranges, 0, head_end),
        tail: slice_highlight_segments(name, ranges, tail_start, name.len()),
    }
}

/// 路径的父目录。`D:\a\b` → `D:\a`，`D:\a` → `D:\`，`D:\` → `D:\`。
pub fn parent_of(path: &str) -> &str {
    let trimmed = path.trim_end_matches('\\');
    match trimmed.rfind('\\') {
        Some(i) if trimmed[..i].ends_with(':') => &path[..=i],
        Some(i) => &path[..i],
        None => path,
    }
}

/// `2_400_000` → `2.3 MB`。
pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < MB {
        format!("{} KB", (bytes + KB / 2) / KB)
    } else if bytes < GB {
        with_tenth(bytes, MB, "MB")
    } else {
        with_tenth(bytes, GB, "GB")
    }
}

/// 保留一位小数，四舍五入。
fn with_tenth(bytes: u64, unit: u64, name: &str) -> String {
    let tenths = (u128::from(bytes) * 10 + u128::from(unit) / 2) / u128::from(unit);
    format!("{}.{} {name}", tenths / 10, tenths % 10)
}

/// 本地日期和时间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
}

fn day_number(t: LocalTime) -> i64 {
    // 公历日期转连续天数
    let y = i64::from(t.year) - i64::from(t.month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(t.month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(t.day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe
}

/// 今天 `今天 09:41`，昨天 `昨天 18:20`，今年 `10月 28日`，更早 `2025年 1月`。
pub fn format_date(now: LocalTime, t: LocalTime) -> String {
    match day_number(now) - day_number(t) {
        0 => format!("今天 {:02}:{:02}", t.hour, t.minute),
        1 => format!("昨天 {:02}:{:02}", t.hour, t.minute),
        _ if t.year == now.year => format!("{}月 {}日", t.month, t.day),
        _ => format!("{}年 {}月", t.year, t.month),
    }
}

/// 输入框的选区是否只选中了部分文字。这时 Ctrl+C 复制文字，否则复制结果路径。
pub fn is_partial_selection(start: u32, end: u32, len: u32) -> bool {
    start != end && !(start == 0 && end >= len)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_cover_whole_name() {
        assert_eq!(
            highlight_segments("report.pdf", &[(0, 6)]),
            vec![("report", true), (".pdf", false)]
        );
        assert_eq!(
            highlight_segments("a报告b", &[(1, 7)]),
            vec![("a", false), ("报告", true), ("b", false)]
        );
        assert_eq!(highlight_segments("abc", &[]), vec![("abc", false)]);
        assert_eq!(
            highlight_segments("abcd", &[(0, 1), (2, 3)]),
            vec![("a", true), ("b", false), ("c", true), ("d", false)]
        );
        // 区间不在字符边界上或超出范围：不高亮
        assert_eq!(highlight_segments("报告", &[(1, 2)]), vec![("报告", false)]);
        assert_eq!(highlight_segments("ab", &[(0, 9)]), vec![("ab", false)]);
    }

    #[test]
    fn parent_paths() {
        assert_eq!(parent_of("D:\\a\\b.txt"), "D:\\a");
        assert_eq!(parent_of("D:\\a"), "D:\\");
        assert_eq!(parent_of("D:\\"), "D:\\");
        assert_eq!(parent_of("D:\\a\\b\\"), "D:\\a");
    }

    #[test]
    fn sizes() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "2 KB");
        assert_eq!(format_size(2_516_582), "2.4 MB");
        assert_eq!(format_size(1_932_735_284), "1.8 GB");
    }

    #[test]
    fn dates() {
        let t = |year, month, day, hour, minute| LocalTime { year, month, day, hour, minute };
        let now = t(2026, 11, 5, 21, 0);
        assert_eq!(format_date(now, t(2026, 11, 5, 9, 41)), "今天 09:41");
        assert_eq!(format_date(now, t(2026, 11, 4, 18, 20)), "昨天 18:20");
        assert_eq!(format_date(now, t(2026, 10, 28, 1, 0)), "10月 28日");
        assert_eq!(format_date(now, t(2025, 1, 2, 1, 0)), "2025年 1月");
        // 跨月和跨年的“昨天”
        assert_eq!(format_date(t(2026, 3, 1, 0, 0), t(2026, 2, 28, 8, 5)), "昨天 08:05");
        assert_eq!(format_date(t(2026, 1, 1, 0, 0), t(2025, 12, 31, 23, 59)), "昨天 23:59");
    }

    #[test]
    fn partial_selection() {
        assert!(!is_partial_selection(0, 0, 3));
        assert!(!is_partial_selection(0, 3, 3));
        assert!(is_partial_selection(0, 2, 3));
        assert!(is_partial_selection(1, 3, 3));
    }

    #[test]
    fn middle_ellipsis_preserves_tail_highlights_without_overlap() {
        let measure = |s: &str| s.chars().count() as i32 * 10;
        let name = "2026年度财务审计报告_最终提交版_v04.12.pdf";
        // 命中 “2026”(0..4) 和尾部 “v04”(尾部版本号) 以及 “.pdf”
        let v_pos = name.find("v04").unwrap() as u16;
        let pdf_pos = name.find(".pdf").unwrap() as u16;
        let ranges = [(0u16, 4u16), (v_pos, v_pos + 3), (pdf_pos, pdf_pos + 4)];

        // 宽度充足时返回完整分段
        assert!(matches!(
            split_middle_ellipsis(name, &ranges, 12, 1000, 10, measure),
            MiddleEllipsis::Full(_)
        ));

        // 宽度受限时保留尾部 12 字且前后两段均带命中高亮、中间无重叠字符
        let split = split_middle_ellipsis(name, &ranges, 12, 200, 10, measure);
        match split {
            MiddleEllipsis::Split { head, tail } => {
                let head_str: String = head.iter().map(|(s, _)| *s).collect();
                let tail_str: String = tail.iter().map(|(s, _)| *s).collect();
                assert_eq!(tail_str.chars().count(), 12);
                assert!(head_str.starts_with("2026"));
                assert!(head.iter().any(|(s, hit)| *s == "2026" && *hit));
                assert!(tail.iter().any(|(s, hit)| *s == "v04" && *hit));
                assert!(tail.iter().any(|(s, hit)| *s == ".pdf" && *hit));
                // 首尾拼接长度严格小于原名（至少省略 1 字符，无重字）
                assert!(head_str.len() + tail_str.len() < name.len());
            }
            other => panic!("expected Split, got {other:?}"),
        }

        // 略超宽的短名（13 字符，尾保留 12 字符无法留出首字+省略）会自动收缩尾部以防重字
        let short = "abcdefghijklm";
        match split_middle_ellipsis(short, &[(10, 13)], 12, 120, 10, measure) {
            MiddleEllipsis::Split { head, tail } => {
                let h: String = head.iter().map(|(s, _)| *s).collect();
                let t: String = tail.iter().map(|(s, _)| *s).collect();
                assert!(h.len() + t.len() < short.len());
                assert!(tail.iter().any(|(s, hit)| *s == "klm" && *hit));
            }
            other => panic!("expected Split, got {other:?}"),
        }
    }
}
