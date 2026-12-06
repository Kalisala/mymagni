use crate::ntfs::{
    MftSnapshot, MftTree, RawMftEntry, UsnDeltaBatch, UsnDeltaStatus, UsnEvent, UsnJournalInfo,
    UsnPathDeltaBatch, reason,
};
use magni_core::{FileRecord, IgnoreRules};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum NtfsError {
    AccessDenied(String),
    JournalInactive(String),
    JournalEntryDeleted(String),
    NotNtfs(String),
    UnsupportedPlatform,
    Io(String),
}

impl fmt::Display for NtfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessDenied(m) => write!(f, "NTFS volume access denied (elevation or magni-usn-svc required): {m}"),
            Self::JournalInactive(m) => write!(f, "USN journal is not active: {m}"),
            Self::JournalEntryDeleted(m) => write!(f, "USN journal entry deleted (resync required): {m}"),
            Self::NotNtfs(m) => write!(f, "volume does not support NTFS USN journal: {m}"),
            Self::UnsupportedPlatform => write!(f, "NTFS MFT/USN is only supported on Windows"),
            Self::Io(m) => write!(f, "NTFS IOCTL error: {m}"),
        }
    }
}

impl std::error::Error for NtfsError {}

#[cfg(not(windows))]
pub fn query_usn_journal_direct(_drive: char) -> Result<UsnJournalInfo, NtfsError> {
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(not(windows))]
pub fn enumerate_mft_direct(
    _drive: char,
    _ignore: &IgnoreRules,
) -> Result<(MftSnapshot, MftTree), NtfsError> {
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(not(windows))]
pub fn read_usn_deltas_direct(
    _drive: char,
    _journal_id: u64,
    _start_usn: i64,
) -> Result<UsnDeltaBatch, NtfsError> {
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(not(windows))]
pub fn read_usn_path_deltas_direct(
    _drive: char,
    _journal_id: u64,
    _start_usn: i64,
    _scope_root: &Path,
    _ignore: &IgnoreRules,
) -> Result<UsnPathDeltaBatch, NtfsError> {
    Err(NtfsError::UnsupportedPlatform)
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_JOURNAL_ENTRY_DELETED,
        ERROR_JOURNAL_NOT_ACTIVE, GENERIC_READ, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY,
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_DESCRIPTOR,
        FILE_ID_DESCRIPTOR_0, FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileIdType, GetFileInformationByHandle, GetFinalPathNameByHandleW,
        OPEN_EXISTING, OpenFileById,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
        READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0, USN_RECORD_V2,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn map_os_error(code: u32, ctx: &str) -> NtfsError {
        let msg = format!("{ctx} (win32 error {code})");
        match code {
            ERROR_ACCESS_DENIED => NtfsError::AccessDenied(msg),
            ERROR_JOURNAL_NOT_ACTIVE => NtfsError::JournalInactive(msg),
            ERROR_JOURNAL_ENTRY_DELETED => NtfsError::JournalEntryDeleted(msg),
            1 | 50 => NtfsError::NotNtfs(msg), // ERROR_INVALID_FUNCTION / ERROR_NOT_SUPPORTED
            _ => NtfsError::Io(msg),
        }
    }

    fn open_volume_handle(drive: char) -> Result<HandleGuard, NtfsError> {
        let drive_up = drive.to_ascii_uppercase();
        let vol_path = format!(r"\\.\{drive_up}:");
        let wide = to_wide_null(&vol_path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            return Err(map_os_error(err, &format!("CreateFileW({vol_path})")));
        }
        Ok(HandleGuard(handle))
    }

    fn query_root_frn(drive: char) -> u64 {
        let drive_up = drive.to_ascii_uppercase();
        let root_path = format!(r"{drive_up}:\");
        let wide = to_wide_null(&root_path);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return crate::ntfs::NTFS_ROOT_FRN_INDEX;
        }
        let _guard = HandleGuard(handle);
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
        if ok == 0 {
            return crate::ntfs::NTFS_ROOT_FRN_INDEX;
        }
        ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64)
    }

    pub fn query_usn_journal_direct(drive: char) -> Result<UsnJournalInfo, NtfsError> {
        let guard = open_volume_handle(drive)?;
        let mut data: USN_JOURNAL_DATA_V0 = unsafe { std::mem::zeroed() };
        let mut bytes_returned: u32 = 0;

        let ok = unsafe {
            DeviceIoControl(
                guard.0,
                FSCTL_QUERY_USN_JOURNAL,
                std::ptr::null(),
                0,
                &mut data as *mut USN_JOURNAL_DATA_V0 as *mut core::ffi::c_void,
                std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        };

        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(map_os_error(err, "FSCTL_QUERY_USN_JOURNAL"));
        }

        Ok(UsnJournalInfo {
            drive: drive.to_ascii_uppercase(),
            journal_id: data.UsnJournalID,
            first_usn: data.FirstUsn,
            next_usn: data.NextUsn,
            lowest_valid_usn: data.LowestValidUsn,
            max_usn: data.MaxUsn,
            maximum_size: data.MaximumSize,
            allocation_delta: data.AllocationDelta,
        })
    }

    pub fn enumerate_mft_direct(
        drive: char,
        ignore: &IgnoreRules,
    ) -> Result<(MftSnapshot, MftTree), NtfsError> {
        let start = Instant::now();
        let journal = query_usn_journal_direct(drive)?;
        let root_frn = query_root_frn(drive);
        let guard = open_volume_handle(drive)?;

        let mut med = MFT_ENUM_DATA_V0 {
            StartFileReferenceNumber: 0,
            LowUsn: 0,
            HighUsn: journal.next_usn,
        };

        // 128 KiB aligned buffer for minimal kernel transitions during MFT enumeration.
        let mut buf = vec![0u8; 128 * 1024];
        let mut raw_entries: Vec<RawMftEntry> = Vec::with_capacity(131_072);

        loop {
            let mut bytes_returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    guard.0,
                    FSCTL_ENUM_USN_DATA,
                    &med as *const MFT_ENUM_DATA_V0 as *const core::ffi::c_void,
                    std::mem::size_of::<MFT_ENUM_DATA_V0>() as u32,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    buf.len() as u32,
                    &mut bytes_returned,
                    std::ptr::null_mut(),
                )
            };

            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_HANDLE_EOF {
                    break;
                }
                return Err(map_os_error(err, "FSCTL_ENUM_USN_DATA"));
            }

            let returned = bytes_returned as usize;
            if returned <= 8 {
                break;
            }

            // First 8 bytes contain the next StartFileReferenceNumber.
            let next_frn = u64::from_le_bytes(buf[0..8].try_into().unwrap());
            parse_usn_v2_buffer(&buf[8..returned], |rec, name| {
                let attrs = rec.FileAttributes;
                raw_entries.push(RawMftEntry {
                    frn: rec.FileReferenceNumber,
                    parent_frn: rec.ParentFileReferenceNumber,
                    name,
                    is_dir: (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0,
                    is_reparse_point: (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0,
                });
            });

            med.StartFileReferenceNumber = next_frn;
        }

        let raw_entry_count = raw_entries.len() as u64;
        let tree = MftTree::from_raw_entries(root_frn, raw_entries);
        let records = tree.build_records(ignore);

        let snap = MftSnapshot {
            drive: drive.to_ascii_uppercase(),
            root_frn,
            journal_id: journal.journal_id,
            next_usn: journal.next_usn,
            raw_entry_count,
            elapsed_ms: start.elapsed().as_millis() as u64,
            records,
        };

        Ok((snap, tree))
    }

    pub fn read_usn_deltas_direct(
        drive: char,
        journal_id: u64,
        start_usn: i64,
    ) -> Result<UsnDeltaBatch, NtfsError> {
        let info = query_usn_journal_direct(drive)?;
        if info.journal_id != journal_id {
            return Ok(UsnDeltaBatch {
                status: UsnDeltaStatus::ResyncRequired {
                    reason: format!(
                        "journal_id changed (saved={journal_id:#x}, current={:#x})",
                        info.journal_id
                    ),
                },
                journal_id: info.journal_id,
                next_usn: info.next_usn,
                events: Vec::new(),
            });
        }
        if start_usn < info.lowest_valid_usn {
            return Ok(UsnDeltaBatch {
                status: UsnDeltaStatus::ResyncRequired {
                    reason: format!(
                        "saved cursor {start_usn} predates lowest_valid_usn {}",
                        info.lowest_valid_usn
                    ),
                },
                journal_id: info.journal_id,
                next_usn: info.next_usn,
                events: Vec::new(),
            });
        }

        let guard = open_volume_handle(drive)?;
        let mut ruj = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: start_usn,
            ReasonMask: 0xFFFF_FFFF,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_id,
        };

        let mut buf = vec![0u8; 64 * 1024];
        let mut events = Vec::new();
        let mut current_usn = start_usn;

        loop {
            let mut bytes_returned: u32 = 0;
            let ok = unsafe {
                DeviceIoControl(
                    guard.0,
                    FSCTL_READ_USN_JOURNAL,
                    &ruj as *const READ_USN_JOURNAL_DATA_V0 as *const core::ffi::c_void,
                    std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                    buf.as_mut_ptr() as *mut core::ffi::c_void,
                    buf.len() as u32,
                    &mut bytes_returned,
                    std::ptr::null_mut(),
                )
            };

            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_JOURNAL_ENTRY_DELETED {
                    return Ok(UsnDeltaBatch {
                        status: UsnDeltaStatus::ResyncRequired {
                            reason: "USN journal wrapped/deleted entries".into(),
                        },
                        journal_id: info.journal_id,
                        next_usn: info.next_usn,
                        events: Vec::new(),
                    });
                }
                return Err(map_os_error(err, "FSCTL_READ_USN_JOURNAL"));
            }

            let returned = bytes_returned as usize;
            if returned <= 8 {
                break;
            }

            let next_usn = i64::from_le_bytes(buf[0..8].try_into().unwrap());
            let before_len = events.len();
            parse_usn_v2_buffer(&buf[8..returned], |rec, name| {
                let attrs = rec.FileAttributes;
                events.push(UsnEvent {
                    usn: rec.Usn,
                    frn: rec.FileReferenceNumber,
                    parent_frn: rec.ParentFileReferenceNumber,
                    name,
                    is_dir: (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0,
                    is_reparse_point: (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0,
                    reason: rec.Reason,
                });
            });

            current_usn = next_usn;
            ruj.StartUsn = next_usn;
            if events.len() == before_len || current_usn >= info.next_usn {
                break;
            }
        }

        Ok(UsnDeltaBatch {
            status: UsnDeltaStatus::Ok,
            journal_id,
            next_usn: current_usn,
            events,
        })
    }

    fn resolve_frn_dir_path(vol_handle: HANDLE, frn: u64) -> Option<String> {
        let fid = FILE_ID_DESCRIPTOR {
            dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
            Type: FileIdType,
            Anonymous: FILE_ID_DESCRIPTOR_0 {
                FileId: frn as i64,
            },
        };
        let handle = unsafe {
            OpenFileById(
                vol_handle,
                &fid,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                FILE_FLAG_BACKUP_SEMANTICS,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }
        let _guard = HandleGuard(handle);

        let mut wide = vec![0u16; 1024];
        let mut len = unsafe {
            GetFinalPathNameByHandleW(handle, wide.as_mut_ptr(), wide.len() as u32, FILE_NAME_NORMALIZED)
        };
        if len == 0 {
            return None;
        }
        if len as usize >= wide.len() {
            wide.resize(len as usize + 16, 0);
            len = unsafe {
                GetFinalPathNameByHandleW(
                    handle,
                    wide.as_mut_ptr(),
                    wide.len() as u32,
                    FILE_NAME_NORMALIZED,
                )
            };
            if len == 0 || len as usize >= wide.len() {
                return None;
            }
        }
        let raw = String::from_utf16_lossy(&wide[..len as usize]);
        let stripped = raw
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .or_else(|| raw.strip_prefix(r"\\?\").map(|s| s.to_string()))
            .unwrap_or(raw);
        Some(stripped)
    }

    fn normalize_scope_prefix(scope_root: &Path) -> String {
        let mut s = scope_root.to_string_lossy().replace('/', "\\");
        while s.len() > 3 && s.ends_with('\\') {
            s.pop();
        }
        if s.len() == 2 && s.as_bytes()[1] == b':' {
            s.push('\\');
        }
        s
    }

    fn extract_rel_under_scope(full_path: &str, scope_norm: &str, scope_lower: &str) -> Option<String> {
        let full_lower = full_path.to_lowercase();
        if scope_lower.ends_with('\\') {
            if !full_lower.starts_with(scope_lower) {
                return None;
            }
            let rel = &full_path[scope_norm.len()..];
            let rel_clean = rel.trim_start_matches('\\').replace('\\', "/");
            if rel_clean.is_empty() {
                None
            } else {
                Some(rel_clean)
            }
        } else {
            if !full_lower.starts_with(scope_lower) {
                return None;
            }
            let rest = &full_path[scope_norm.len()..];
            if !rest.starts_with('\\') {
                return None;
            }
            let rel_clean = rest[1..].replace('\\', "/");
            if rel_clean.is_empty() {
                None
            } else {
                Some(rel_clean)
            }
        }
    }

    fn rel_path_is_ignored(rel_path: &str, is_dir: bool, ignore: &IgnoreRules) -> bool {
        let mut parts = rel_path.split('/').peekable();
        while let Some(seg) = parts.next() {
            let is_last = parts.peek().is_none();
            if (!is_last || is_dir) && ignore.should_skip_dir_name(seg) {
                return true;
            }
        }
        false
    }

    fn metadata_mtime_ms(meta: &std::fs::Metadata) -> i64 {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// Read NTFS USN Journal deltas since `start_usn`, resolve changed paths via `OpenFileById`,
    /// filter to `scope_root` (either a whole drive like `C:\` or a folder like `C:\Users\Me\Docs`),
    /// and coalesce into ready-to-apply upserts, deletes, and moved-in directory rescans.
    pub fn read_usn_path_deltas_direct(
        drive: char,
        journal_id: u64,
        start_usn: i64,
        scope_root: &Path,
        ignore: &IgnoreRules,
    ) -> Result<UsnPathDeltaBatch, NtfsError> {
        let start = Instant::now();
        let raw = read_usn_deltas_direct(drive, journal_id, start_usn)?;
        if !matches!(raw.status, UsnDeltaStatus::Ok) {
            return Ok(UsnPathDeltaBatch {
                status: raw.status,
                journal_id: raw.journal_id,
                next_usn: raw.next_usn,
                raw_events: 0,
                upserts: Vec::new(),
                deleted_files: Vec::new(),
                deleted_dirs: Vec::new(),
                rescan_dirs: Vec::new(),
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
        }

        let raw_events = raw.events.len() as u64;
        if raw.events.is_empty() {
            return Ok(UsnPathDeltaBatch {
                status: UsnDeltaStatus::Ok,
                journal_id: raw.journal_id,
                next_usn: raw.next_usn,
                raw_events: 0,
                upserts: Vec::new(),
                deleted_files: Vec::new(),
                deleted_dirs: Vec::new(),
                rescan_dirs: Vec::new(),
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
        }

        let guard = open_volume_handle(drive)?;
        let scope_norm = normalize_scope_prefix(scope_root);
        let scope_lower = scope_norm.to_lowercase();

        let mut parent_cache: HashMap<u64, Option<String>> = HashMap::new();
        struct Coalesced {
            full_path: String,
            rel_path: String,
            is_dir: bool,
            last_deleted: bool,
            dir_needs_rescan: bool,
        }
        let mut by_key: HashMap<String, Coalesced> = HashMap::new();

        for ev in raw.events {
            if ev.is_reparse_point {
                continue;
            }
            let parent_dir = parent_cache
                .entry(ev.parent_frn)
                .or_insert_with(|| resolve_frn_dir_path(guard.0, ev.parent_frn))
                .clone();
            let Some(parent_dir) = parent_dir else {
                continue;
            };

            let full_path = if parent_dir.ends_with('\\') {
                format!("{parent_dir}{}", ev.name)
            } else {
                format!("{parent_dir}\\{}", ev.name)
            };

            let Some(rel_path) = extract_rel_under_scope(&full_path, &scope_norm, &scope_lower)
            else {
                continue;
            };
            if rel_path_is_ignored(&rel_path, ev.is_dir, ignore) {
                continue;
            }

            let is_del = (ev.reason & (reason::FILE_DELETE | reason::RENAME_OLD_NAME)) != 0;
            let is_dir_arrival = ev.is_dir
                && (ev.reason & (reason::FILE_CREATE | reason::RENAME_NEW_NAME)) != 0;

            let key = rel_path.to_lowercase();
            let entry = by_key.entry(key).or_insert_with(|| Coalesced {
                full_path: full_path.clone(),
                rel_path: rel_path.clone(),
                is_dir: ev.is_dir,
                last_deleted: is_del,
                dir_needs_rescan: is_dir_arrival,
            });
            entry.full_path = full_path;
            entry.rel_path = rel_path;
            entry.is_dir = ev.is_dir;
            entry.last_deleted = is_del;
            if is_dir_arrival {
                entry.dir_needs_rescan = true;
            }
        }

        let mut upserts = Vec::new();
        let mut deleted_files = Vec::new();
        let mut deleted_dirs = Vec::new();
        let mut rescan_dirs = Vec::new();

        for (_k, item) in by_key {
            let full = PathBuf::from(&item.full_path);
            match std::fs::symlink_metadata(&full) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    let is_dir = meta.is_dir();
                    upserts.push(FileRecord {
                        rel_path: item.rel_path.clone(),
                        size: if is_dir { 0 } else { meta.len() },
                        mtime_ms: metadata_mtime_ms(&meta),
                        is_dir,
                    });
                    if is_dir && item.dir_needs_rescan {
                        rescan_dirs.push(item.rel_path);
                    }
                }
                Err(_) => {
                    if item.is_dir {
                        deleted_dirs.push(item.rel_path);
                    } else {
                        deleted_files.push(item.rel_path);
                    }
                }
            }
        }

        Ok(UsnPathDeltaBatch {
            status: UsnDeltaStatus::Ok,
            journal_id: raw.journal_id,
            next_usn: raw.next_usn,
            raw_events,
            upserts,
            deleted_files,
            deleted_dirs,
            rescan_dirs,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    fn parse_usn_v2_buffer<F: FnMut(&USN_RECORD_V2, String)>(slice: &[u8], mut cb: F) {
        let mut offset = 0usize;
        let min_hdr = std::mem::size_of::<USN_RECORD_V2>();

        while offset + min_hdr <= slice.len() {
            // Safety: read unaligned USN_RECORD_V2 header safely from buffer slice.
            let rec = unsafe {
                std::ptr::read_unaligned(slice.as_ptr().add(offset) as *const USN_RECORD_V2)
            };
            let rec_len = rec.RecordLength as usize;
            if rec_len == 0 || offset + rec_len > slice.len() {
                break;
            }
            if rec.MajorVersion == 2 {
                let name_off = rec.FileNameOffset as usize;
                let name_bytes = rec.FileNameLength as usize;
                if name_off + name_bytes <= rec_len && name_bytes % 2 == 0 {
                    let start = offset + name_off;
                    let u16_count = name_bytes / 2;
                    let mut utf16 = Vec::with_capacity(u16_count);
                    for i in 0..u16_count {
                        let lo = slice[start + i * 2];
                        let hi = slice[start + i * 2 + 1];
                        utf16.push(u16::from_le_bytes([lo, hi]));
                    }
                    let name = String::from_utf16_lossy(&utf16);
                    if !name.is_empty() {
                        cb(&rec, name);
                    }
                }
            }
            offset += rec_len;
        }
    }
}

#[cfg(windows)]
pub use win::{
    enumerate_mft_direct, query_usn_journal_direct, read_usn_deltas_direct,
    read_usn_path_deltas_direct,
};
