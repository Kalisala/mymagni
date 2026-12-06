use anyhow::{Context, Result};
use chrono::Utc;
use magni_core::VolumeId;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Persisted NTFS USN Journal bookmark enabling millisecond offline-change catch-up across reboots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsnCursor {
    pub volume_id: VolumeId,
    pub drive: char,
    pub journal_id: u64,
    pub next_usn: i64,
    pub root_frn: u64,
    pub updated_ms: i64,
}

pub struct UsnCursorStore {
    dir: PathBuf,
}

impl UsnCursorStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("usn"),
        }
    }

    fn cursor_path(&self, volume_id: &VolumeId) -> PathBuf {
        let safe: String = volume_id
            .as_str()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.dir.join(format!("{safe}.json"))
    }

    pub fn load(&self, volume_id: &VolumeId) -> Result<Option<UsnCursor>> {
        let path = self.cursor_path(volume_id);
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading USN cursor {}", path.display()))?;
        let cursor: UsnCursor = serde_json::from_str(&raw)?;
        Ok(Some(cursor))
    }

    pub fn save(&self, cursor: &UsnCursor) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        let path = self.cursor_path(&cursor.volume_id);
        let tmp = path.with_extension("json.tmp");
        let mut to_save = cursor.clone();
        to_save.updated_ms = Utc::now().timestamp_millis();
        fs::write(&tmp, serde_json::to_vec_pretty(&to_save)?)?;
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn list_all(&self) -> Result<Vec<UsnCursor>> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let Ok(entry) = entry else { continue };
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(raw) = fs::read_to_string(&p) {
                    if let Ok(c) = serde_json::from_str::<UsnCursor>(&raw) {
                        out.push(c);
                    }
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_loads_usn_cursor_atomically() {
        let dir = std::env::temp_dir().join(format!("mymagni-usn-cursor-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let store = UsnCursorStore::new(&dir);
        let vid = VolumeId::from_serial("ntfs", 0x267e49e1);
        let cur = UsnCursor {
            volume_id: vid.clone(),
            drive: 'C',
            journal_id: 0x01DB_0000_1234_5678,
            next_usn: 987_654_320,
            root_frn: 5,
            updated_ms: 0,
        };
        store.save(&cur).unwrap();

        let loaded = store.load(&vid).unwrap().unwrap();
        assert_eq!(loaded.journal_id, cur.journal_id);
        assert_eq!(loaded.next_usn, cur.next_usn);
        assert_eq!(loaded.drive, 'C');
        assert_eq!(store.list_all().unwrap().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
