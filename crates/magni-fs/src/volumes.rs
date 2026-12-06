use chrono::Utc;
use magni_core::{DriveKind, FilesystemKind, VolumeId, VolumeInfo};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct VolumeDescriptor {
    pub info: VolumeInfo,
}

/// Discover all currently mounted local/removable volumes on the machine.
pub fn discover_mounted_volumes() -> Vec<VolumeDescriptor> {
    #[cfg(windows)]
    {
        discover_windows_volumes()
    }
    #[cfg(not(windows))]
    {
        let root = PathBuf::from("/");
        vec![VolumeDescriptor {
            info: VolumeInfo {
                id: VolumeId::from_root_path(&root),
                label: "Root".to_string(),
                filesystem: FilesystemKind::Other,
                drive_kind: DriveKind::Fixed,
                serial_number: None,
                mount_point: Some(root.clone()),
                last_mount_point: root,
                online: true,
                indexed_files: 0,
                last_indexed_ms: 0,
            },
        }]
    }
}

/// Build volume metadata for an explicit root path (either a drive root like `E:\` or a folder like `C:\Projects`).
pub fn inspect_root(path: &Path) -> VolumeInfo {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let cleaned = strip_verbatim_prefix(&canonical);

    #[cfg(windows)]
    {
        if is_drive_root(&cleaned) {
            if let Some(info) = inspect_windows_drive(&cleaned) {
                return info;
            }
        }
        // For a subfolder root, still detect underlying filesystem (NTFS/exFAT) for telemetry,
        // while keeping a folder-scoped VolumeId so it won't collide with the full volume.
        let drive_root = extract_drive_root(&cleaned);
        let (fs, drive_kind, serial) = drive_root
            .as_deref()
            .and_then(inspect_windows_drive)
            .map(|v| (v.filesystem, v.drive_kind, v.serial_number))
            .unwrap_or((FilesystemKind::Other, DriveKind::Folder, None));
        let label = cleaned
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| cleaned.to_string_lossy().into_owned());
        return VolumeInfo {
            id: VolumeId::from_root_path(&cleaned),
            label,
            filesystem: fs,
            drive_kind: if drive_kind == DriveKind::Removable {
                DriveKind::Removable
            } else {
                DriveKind::Folder
            },
            serial_number: serial,
            mount_point: Some(cleaned.clone()),
            last_mount_point: cleaned,
            online: true,
            indexed_files: 0,
            last_indexed_ms: Utc::now().timestamp_millis(),
        };
    }

    #[cfg(not(windows))]
    {
        let label = cleaned
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| cleaned.to_string_lossy().into_owned());
        VolumeInfo {
            id: VolumeId::from_root_path(&cleaned),
            label,
            filesystem: FilesystemKind::Other,
            drive_kind: DriveKind::Folder,
            serial_number: None,
            mount_point: Some(cleaned.clone()),
            last_mount_point: cleaned,
            online: true,
            indexed_files: 0,
            last_indexed_ms: Utc::now().timestamp_millis(),
        }
    }
}

pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[cfg(windows)]
fn is_drive_root(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || (bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/'))
}

#[cfg(windows)]
fn extract_drive_root(path: &Path) -> Option<PathBuf> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(PathBuf::from(format!("{}:\\", bytes[0] as char)))
    } else {
        None
    }
}

#[cfg(windows)]
fn discover_windows_volumes() -> Vec<VolumeDescriptor> {
    use windows_sys::Win32::Storage::FileSystem::GetLogicalDriveStringsW;

    let mut buf = vec![0u16; 512];
    let len = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
    if len == 0 || len > buf.len() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut start = 0;
    while start < len {
        let mut end = start;
        while end < len && buf[end] != 0 {
            end += 1;
        }
        if end == start {
            break;
        }
        let drive_str = String::from_utf16_lossy(&buf[start..end]);
        let path = PathBuf::from(&drive_str);
        if let Some(info) = inspect_windows_drive(&path) {
            out.push(VolumeDescriptor { info });
        }
        start = end + 1;
    }

    out
}

#[cfg(windows)]
fn inspect_windows_drive(root: &Path) -> Option<VolumeInfo> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};

    // Normalize drive root to `X:\`
    let mut root_str = root.to_string_lossy().replace('/', "\\");
    if !root_str.ends_with('\\') {
        root_str.push('\\');
    }
    let wide: Vec<u16> = OsStr::new(&root_str)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    // Win32 DRIVE_* constants
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;

    let dtype = unsafe { GetDriveTypeW(wide.as_ptr()) };
    if dtype == 0 || dtype == 1 || dtype == DRIVE_CDROM {
        return None;
    }

    let drive_kind = match dtype {
        DRIVE_FIXED => DriveKind::Fixed,
        DRIVE_REMOVABLE => DriveKind::Removable,
        DRIVE_REMOTE => DriveKind::Remote,
        _ => DriveKind::Other,
    };

    let mut vol_name = [0u16; 261];
    let mut fs_name = [0u16; 261];
    let mut serial: u32 = 0;
    let mut max_comp: u32 = 0;
    let mut fs_flags: u32 = 0;

    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            vol_name.as_mut_ptr(),
            vol_name.len() as u32,
            &mut serial,
            &mut max_comp,
            &mut fs_flags,
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };

    if ok == 0 {
        // Drive letter exists (e.g. empty card reader) but no mounted media.
        return None;
    }

    let label = utf16_cstr_to_string(&vol_name);
    let fs_str = utf16_cstr_to_string(&fs_name);
    let filesystem = if drive_kind == DriveKind::Remote {
        FilesystemKind::Network
    } else {
        FilesystemKind::from_fs_name(&fs_str)
    };

    let mount_path = PathBuf::from(&root_str);
    let id = if serial != 0 {
        VolumeId::from_serial(filesystem.as_str(), serial)
    } else {
        VolumeId::from_root_path(&mount_path)
    };

    Some(VolumeInfo {
        id,
        label,
        filesystem,
        drive_kind,
        serial_number: if serial != 0 { Some(serial) } else { None },
        mount_point: Some(mount_path.clone()),
        last_mount_point: mount_path,
        online: true,
        indexed_files: 0,
        last_indexed_ms: 0,
    })
}

#[cfg(windows)]
fn utf16_cstr_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}
