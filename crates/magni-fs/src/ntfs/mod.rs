pub mod cursor;
pub mod ioctl;
pub mod tree;

pub use cursor::{UsnCursor, UsnCursorStore};
pub use ioctl::{
    NtfsError, enumerate_mft_direct, query_usn_journal_direct, read_usn_deltas_direct,
    read_usn_path_deltas_direct,
};
pub use tree::{MftNode, MftTree, UsnApplyAction};

use magni_core::FileRecord;
use serde::{Deserialize, Serialize};

/// Default Named Pipe exposed by the optional elevated `magni-usn-svc` Windows Service.
pub const DEFAULT_USN_PIPE: &str = r"\\.\pipe\mymagni-usn-v1";

/// Mask extracting the 48-bit NTFS MFT record index (ignoring the 16-bit sequence number).
pub const FRN_INDEX_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Standard NTFS root directory MFT record index (`$Root` = 5).
pub const NTFS_ROOT_FRN_INDEX: u64 = 5;

/// USN reason bitflags (matches Win32 `USN_REASON_*`).
pub mod reason {
    pub const DATA_OVERWRITE: u32 = 0x0000_0001;
    pub const DATA_EXTEND: u32 = 0x0000_0002;
    pub const DATA_TRUNCATION: u32 = 0x0000_0004;
    pub const FILE_CREATE: u32 = 0x0000_0100;
    pub const FILE_DELETE: u32 = 0x0000_0200;
    pub const RENAME_OLD_NAME: u32 = 0x0000_1000;
    pub const RENAME_NEW_NAME: u32 = 0x0000_2000;
    pub const CLOSE: u32 = 0x8000_0000;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsnJournalInfo {
    pub drive: char,
    pub journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
    pub max_usn: i64,
    pub maximum_size: u64,
    pub allocation_delta: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawMftEntry {
    pub frn: u64,
    pub parent_frn: u64,
    pub name: String,
    pub is_dir: bool,
    pub is_reparse_point: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MftSnapshot {
    pub drive: char,
    pub root_frn: u64,
    pub journal_id: u64,
    pub next_usn: i64,
    pub raw_entry_count: u64,
    pub elapsed_ms: u64,
    pub records: Vec<FileRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsnEvent {
    pub usn: i64,
    pub frn: u64,
    pub parent_frn: u64,
    pub name: String,
    pub is_dir: bool,
    pub is_reparse_point: bool,
    pub reason: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UsnDeltaStatus {
    Ok,
    /// Saved cursor is older than `lowest_valid_usn` or journal ID changed; caller must re-enumerate MFT.
    ResyncRequired { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsnDeltaBatch {
    pub status: UsnDeltaStatus,
    pub journal_id: u64,
    pub next_usn: i64,
    pub events: Vec<UsnEvent>,
}

/// Resolved path-level delta batch from NTFS USN Journal, scoped to an indexed root directory
/// (either a full drive like `C:\` or a subfolder like `C:\Users\Michael\Documents`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsnPathDeltaBatch {
    pub status: UsnDeltaStatus,
    pub journal_id: u64,
    pub next_usn: i64,
    /// Total raw USN events inspected on the drive before scope filtering.
    pub raw_events: u64,
    /// Files created/modified/renamed inside `scope_root` (relative paths with `/`).
    pub upserts: Vec<FileRecord>,
    /// Files deleted or moved outside `scope_root` (relative paths with `/`).
    pub deleted_files: Vec<String>,
    /// Directories deleted or moved outside `scope_root` (relative paths with `/`).
    pub deleted_dirs: Vec<String>,
    /// Directories created/moved into `scope_root` whose contents should be scanned.
    pub rescan_dirs: Vec<String>,
    pub elapsed_ms: u64,
}
