use anyhow::Result;
use magni_core::{FileRecord, IgnoreRules};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    pub files: u64,
    pub dirs: u64,
    pub skipped_errors: u64,
    pub elapsed_ms: u64,
}

/// Fast parallel recursive scanner.
/// On Windows, uses Win32 `FindFirstFileExW` with `FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`
/// which works natively on NTFS, exFAT, FAT32, and SMB while skipping reparse-point loops.
pub fn scan_root(root: &Path, ignore: &IgnoreRules) -> Result<(Vec<FileRecord>, ScanStats)> {
    let start = Instant::now();
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let clean_root = crate::volumes::strip_verbatim_prefix(&canonical);

    let files_count = AtomicU64::new(0);
    let dirs_count = AtomicU64::new(0);
    let skipped_errors = AtomicU64::new(0);
    let results: Mutex<Vec<FileRecord>> = Mutex::new(Vec::with_capacity(16_384));

    rayon::scope(|scope| {
        scan_dir_task(
            scope,
            clean_root,
            String::new(),
            ignore,
            &results,
            &files_count,
            &dirs_count,
            &skipped_errors,
        );
    });

    let records = results.into_inner();
    let stats = ScanStats {
        files: files_count.load(Ordering::Relaxed),
        dirs: dirs_count.load(Ordering::Relaxed),
        skipped_errors: skipped_errors.load(Ordering::Relaxed),
        elapsed_ms: start.elapsed().as_millis() as u64,
    };

    Ok((records, stats))
}

#[allow(clippy::too_many_arguments)]
fn scan_dir_task<'scope>(
    scope: &rayon::Scope<'scope>,
    dir_path: PathBuf,
    rel_prefix: String,
    ignore: &'scope IgnoreRules,
    results: &'scope Mutex<Vec<FileRecord>>,
    files_count: &'scope AtomicU64,
    dirs_count: &'scope AtomicU64,
    skipped_errors: &'scope AtomicU64,
) {
    let mut local_records = Vec::with_capacity(64);
    let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
    let mut local_files = 0u64;
    let mut local_dirs = 0u64;

    let read_res = read_dir_entries(&dir_path, |entry| {
        if entry.is_dir {
            if ignore.should_skip_dir_name(&entry.name) {
                return;
            }
            let rel_path = if rel_prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{rel_prefix}/{}", entry.name)
            };
            local_dirs += 1;
            local_records.push(FileRecord {
                rel_path: rel_path.clone(),
                size: 0,
                mtime_ms: entry.mtime_ms,
                is_dir: true,
            });
            // Skip symlinks / junctions (reparse points) to avoid infinite recursion on Windows.
            if !entry.is_reparse_point {
                subdirs.push((dir_path.join(&entry.name), rel_path));
            }
        } else {
            let rel_path = if rel_prefix.is_empty() {
                entry.name
            } else {
                format!("{rel_prefix}/{}", entry.name)
            };
            local_files += 1;
            local_records.push(FileRecord {
                rel_path,
                size: entry.size,
                mtime_ms: entry.mtime_ms,
                is_dir: false,
            });
        }
    });

    if read_res.is_err() {
        skipped_errors.fetch_add(1, Ordering::Relaxed);
        return;
    }

    if !local_records.is_empty() {
        let mut guard = results.lock();
        guard.extend(local_records);
    }
    if local_files > 0 {
        files_count.fetch_add(local_files, Ordering::Relaxed);
    }
    if local_dirs > 0 {
        dirs_count.fetch_add(local_dirs, Ordering::Relaxed);
    }

    for (sub_path, sub_rel) in subdirs {
        scope.spawn(move |s| {
            scan_dir_task(
                s,
                sub_path,
                sub_rel,
                ignore,
                results,
                files_count,
                dirs_count,
                skipped_errors,
            );
        });
    }
}

struct DirEntryData {
    name: String,
    size: u64,
    mtime_ms: i64,
    is_dir: bool,
    is_reparse_point: bool,
}

#[cfg(windows)]
fn read_dir_entries<F: FnMut(DirEntryData)>(dir: &Path, mut cb: F) -> std::io::Result<()> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{INVALID_HANDLE_VALUE, MAX_PATH};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH,
        FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
        WIN32_FIND_DATAW,
    };

    // Use extended-length path `\\?\...` so deep paths >260 chars never fail.
    let dir_str = dir.to_string_lossy();
    let trimmed = dir_str.trim_end_matches(['\\', '/']);
    let pattern = if trimmed.starts_with(r"\\?\") {
        format!(r"{trimmed}\*")
    } else if let Some(unc) = trimmed.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}\*")
    } else {
        format!(r"\\?\{trimmed}\*")
    };

    let wide: Vec<u16> = OsStr::new(&pattern)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = unsafe {
        FindFirstFileExW(
            wide.as_ptr(),
            FindExInfoBasic,
            &mut data as *mut WIN32_FIND_DATAW as *mut core::ffi::c_void,
            FindExSearchNameMatch,
            std::ptr::null(),
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }

    struct FindHandleGuard(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for FindHandleGuard {
        fn drop(&mut self) {
            unsafe {
                FindClose(self.0);
            }
        }
    }
    let _guard = FindHandleGuard(handle);

    loop {
        let name_len = data
            .cFileName
            .iter()
            .take(MAX_PATH as usize)
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());

        let is_dot = (name_len == 1 && data.cFileName[0] == b'.' as u16)
            || (name_len == 2
                && data.cFileName[0] == b'.' as u16
                && data.cFileName[1] == b'.' as u16);

        if !is_dot && name_len > 0 {
            let name = String::from_utf16_lossy(&data.cFileName[..name_len]);
            let attrs = data.dwFileAttributes;
            let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
            let is_reparse_point = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
            let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
            let mtime_ms = filetime_to_unix_ms(
                data.ftLastWriteTime.dwLowDateTime,
                data.ftLastWriteTime.dwHighDateTime,
            );

            cb(DirEntryData {
                name,
                size,
                mtime_ms,
                is_dir,
                is_reparse_point,
            });
        }

        let ok = unsafe { FindNextFileW(handle, &mut data) };
        if ok == 0 {
            break;
        }
    }

    Ok(())
}

#[cfg(windows)]
fn filetime_to_unix_ms(low: u32, high: u32) -> i64 {
    const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let ticks = ((high as u64) << 32) | (low as u64);
    if ticks <= WINDOWS_EPOCH_DIFF_100NS {
        return 0;
    }
    ((ticks - WINDOWS_EPOCH_DIFF_100NS) / 10_000) as i64
}

#[cfg(not(windows))]
fn read_dir_entries<F: FnMut(DirEntryData)>(dir: &Path, mut cb: F) -> std::io::Result<()> {
    use std::time::UNIX_EPOCH;

    for entry_res in std::fs::read_dir(dir)? {
        let Ok(entry) = entry_res else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_reparse_point = ft.is_symlink();
        let is_dir = ft.is_dir();
        let meta = entry.metadata().ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime_ms = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let name = entry.file_name().to_string_lossy().into_owned();
        cb(DirEntryData {
            name,
            size,
            mtime_ms,
            is_dir,
            is_reparse_point,
        });
    }
    Ok(())
}
