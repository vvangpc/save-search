//! 不依赖 Win32 的界面逻辑，可以直接做单元测试。

mod scroll;
mod selection;
mod popup;
mod scope;
mod seq;
mod settings;
mod status;
mod text;

pub use scroll::{ease_toward, scroll_from_thumb, scroll_thumb, ListGeometry};
pub use selection::{moved, reselect, SelMove};
pub use popup::{
    apply_clipboard_entry, extract_clipboard_local_path, initial_entries, leaf_of, mark_dead,
    merge_open, popup_group_heads, popup_parent_hints, without_loading, EntrySource, PopupEntry,
};
pub use scope::{scope_index, scope_key};
pub use seq::RequestSeq;
pub use settings::{index_stats, parse_hotkey, parse_recent_max, parse_result_limit, Hotkey};
pub use text::{
    format_date, format_size, highlight_segments, is_partial_selection, parent_of,
    split_middle_ellipsis, LocalTime, MiddleEllipsis,
};
pub use status::{
    all_drives_label, banner, body, compact, grouped, status_line, Banner, Body, BuildProgress,
    DriveFailure, ScopeProblem, ViewInput,
};
