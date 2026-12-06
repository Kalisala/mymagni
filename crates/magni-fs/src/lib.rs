pub mod ntfs;
pub mod scanner;
pub mod volumes;
pub mod watcher;

pub use scanner::{ScanStats, scan_root};
pub use volumes::{VolumeDescriptor, discover_mounted_volumes, inspect_root};
pub use watcher::{FsChange, FsChangeKind, VolumeWatchManager};
