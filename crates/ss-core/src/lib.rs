//! 索引引擎：MFT 枚举、紧凑索引、子串搜索、多盘目录。
//!
//! 阶段1：单盘全量枚举 + 内存索引 + 大小写不敏感子串搜索。
//! 阶段2：多盘（指定盘符过滤）。后续：USN 增量、rkyv 持久化、非 NTFS 降级。

mod catalog;
mod category;
mod drives;
mod index;
mod mft;
mod persist;
mod pinyin;
mod pool;
mod walk;

pub use catalog::{
    Catalog, DriveState, DriveStatus, Scope, ScopeStatus, SearchRequest, SearchResponse,
};
pub use category::{classify, Category, CategoryCounts};
pub use drives::{list_volumes, ntfs_fixed_drives, removable_walk_drives, DriveKind, VolumeInfo};
pub use index::{Change, Index, IndexBuilder, SearchResult, IS_DIR, ROOT_ID};
pub use mft::{
    build_index_for_drive, build_index_for_drive_with_progress, current_usn_state, read_changes,
    usn_requires_rebuild,
};
pub use walk::{build_walk_index_for_drive, build_walk_index_from_root};

pub use persist::PreparedIndex;
