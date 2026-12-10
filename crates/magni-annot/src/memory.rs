//! In-memory [`AnnotationStore`]: the reference implementation of the canonical schema, used in
//! tests and as proof that callers never depend on SQLite.

use crate::store::{AnnotationStore, FileId, FileRow, SCHEMA_VERSION, path_key, tag_key};
use anyhow::{Result, anyhow, bail};
use magni_proto::{FileNote, Highlight, SavedSearch};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
struct Data {
    files: BTreeMap<FileId, FileRow>,
    /// file -> tag_key -> display tag
    tags: BTreeMap<FileId, BTreeMap<String, String>>,
    notes: BTreeMap<FileId, FileNote>,
    highlights: BTreeMap<i64, (FileId, Highlight)>,
    saved: BTreeMap<String, SavedSearch>,
    next_file: FileId,
    next_highlight: i64,
}

#[derive(Debug, Default)]
pub struct MemoryStore {
    data: Data,
    tx: Option<Data>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn path_taken(&self, row: &FileRow, except: Option<FileId>) -> bool {
        let key = path_key(&row.rel_path);
        self.data.files.values().any(|f| {
            Some(f.id) != except && f.volume_id == row.volume_id && path_key(&f.rel_path) == key
        })
    }
}

impl AnnotationStore for MemoryStore {
    fn backend(&self) -> &'static str {
        "memory"
    }

    fn schema_version(&self) -> Result<u32> {
        Ok(SCHEMA_VERSION)
    }

    fn begin(&mut self) -> Result<()> {
        if self.tx.is_some() {
            bail!("transaction already open");
        }
        self.tx = Some(self.data.clone());
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.tx.take().ok_or_else(|| anyhow!("no open transaction"))?;
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        self.data = self.tx.take().ok_or_else(|| anyhow!("no open transaction"))?;
        Ok(())
    }

    fn file_by_path(&self, volume_id: &str, rel_path: &str) -> Result<Option<FileRow>> {
        let key = path_key(rel_path);
        Ok(self
            .data
            .files
            .values()
            .find(|f| f.volume_id == volume_id && path_key(&f.rel_path) == key)
            .cloned())
    }

    fn file_by_id(&self, id: FileId) -> Result<Option<FileRow>> {
        Ok(self.data.files.get(&id).cloned())
    }

    fn files(&self) -> Result<Vec<FileRow>> {
        Ok(self.data.files.values().cloned().collect())
    }

    fn insert_file(&mut self, row: &FileRow) -> Result<FileId> {
        if self.path_taken(row, None) {
            bail!("file {}:{} already exists", row.volume_id, row.rel_path);
        }
        self.data.next_file += 1;
        let id = self.data.next_file;
        let mut row = row.clone();
        row.id = id;
        self.data.files.insert(id, row);
        Ok(id)
    }

    fn update_file(&mut self, row: &FileRow) -> Result<()> {
        if !self.data.files.contains_key(&row.id) {
            bail!("no file with id {}", row.id);
        }
        if self.path_taken(row, Some(row.id)) {
            bail!("file {}:{} already exists", row.volume_id, row.rel_path);
        }
        self.data.files.insert(row.id, row.clone());
        Ok(())
    }

    fn delete_file(&mut self, id: FileId) -> Result<()> {
        self.data.files.remove(&id);
        self.data.tags.remove(&id);
        self.data.notes.remove(&id);
        self.data.highlights.retain(|_, (f, _)| *f != id);
        Ok(())
    }

    fn tags_of(&self, id: FileId) -> Result<Vec<String>> {
        Ok(self
            .data
            .tags
            .get(&id)
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default())
    }

    fn set_tags(&mut self, id: FileId, tags: &[String]) -> Result<()> {
        if !self.data.files.contains_key(&id) {
            bail!("no file with id {id}");
        }
        if tags.is_empty() {
            self.data.tags.remove(&id);
        } else {
            let map = tags.iter().map(|t| (tag_key(t), t.clone())).collect();
            self.data.tags.insert(id, map);
        }
        Ok(())
    }

    fn all_tags(&self) -> Result<Vec<(FileId, String)>> {
        Ok(self
            .data
            .tags
            .iter()
            .flat_map(|(id, m)| m.values().map(move |t| (*id, t.clone())))
            .collect())
    }

    fn note_of(&self, id: FileId) -> Result<Option<FileNote>> {
        Ok(self.data.notes.get(&id).cloned())
    }

    fn set_note(&mut self, id: FileId, note: Option<&FileNote>) -> Result<()> {
        if !self.data.files.contains_key(&id) {
            bail!("no file with id {id}");
        }
        match note {
            Some(n) => self.data.notes.insert(id, n.clone()),
            None => self.data.notes.remove(&id),
        };
        Ok(())
    }

    fn highlights_of(&self, id: FileId) -> Result<Vec<Highlight>> {
        Ok(self
            .data
            .highlights
            .values()
            .filter(|(f, _)| *f == id)
            .map(|(_, h)| h.clone())
            .collect())
    }

    fn insert_highlight(&mut self, file: FileId, h: &Highlight) -> Result<i64> {
        if !self.data.files.contains_key(&file) {
            bail!("no file with id {file}");
        }
        let id = if h.id > 0 && !self.data.highlights.contains_key(&h.id) {
            h.id
        } else {
            self.data.next_highlight + 1
        };
        self.data.next_highlight = self.data.next_highlight.max(id);
        let mut h = h.clone();
        h.id = id;
        self.data.highlights.insert(id, (file, h));
        Ok(id)
    }

    fn highlight_owner(&self, id: i64) -> Result<Option<FileId>> {
        Ok(self.data.highlights.get(&id).map(|(f, _)| *f))
    }

    fn delete_highlight(&mut self, id: i64) -> Result<bool> {
        Ok(self.data.highlights.remove(&id).is_some())
    }

    fn saved_searches(&self) -> Result<Vec<SavedSearch>> {
        Ok(self.data.saved.values().cloned().collect())
    }

    fn put_saved_search(&mut self, s: &SavedSearch) -> Result<()> {
        self.data.saved.insert(s.name.clone(), s.clone());
        Ok(())
    }

    fn delete_saved_search(&mut self, name: &str) -> Result<bool> {
        Ok(self.data.saved.remove(name).is_some())
    }

    fn clear(&mut self) -> Result<()> {
        // Keep id counters so ids are never reused.
        let (nf, nh) = (self.data.next_file, self.data.next_highlight);
        self.data = Data {
            next_file: nf,
            next_highlight: nh,
            ..Default::default()
        };
        Ok(())
    }
}
