use super::*;
use std::path::PathBuf;

#[test]
fn memory_store_conforms() {
    conformance::run(&mut || Box::new(MemoryStore::new()));
}

#[test]
fn sqlite_store_conforms() {
    conformance::run(&mut || Box::new(SqliteStore::open_in_memory().unwrap()));
}

#[test]
fn sqlite_file_store_conforms() {
    let dir = tempfile::tempdir().unwrap();
    let mut n = 0;
    conformance::run(&mut || {
        n += 1;
        Box::new(SqliteStore::open(&dir.path().join(format!("{n}.sqlite"))).unwrap())
    });
}

struct Fx {
    dir: tempfile::TempDir,
}

impl Fx {
    fn new() -> Self {
        Self { dir: tempfile::tempdir().unwrap() }
    }
    fn write(&self, rel: &str, body: &str) -> PathBuf {
        let p = self.dir.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        p
    }
}

fn meta<'a>(rel: &'a str, full: &'a Path) -> FileMeta<'a> {
    let md = std::fs::metadata(full).unwrap();
    FileMeta {
        volume_id: "v",
        rel_path: rel,
        full_path: full,
        size: md.len(),
        mtime_ms: 1,
    }
}

fn both() -> Vec<Annotations> {
    vec![
        Annotations::in_memory(),
        Annotations::new(Box::new(SqliteStore::open_in_memory().unwrap())).unwrap(),
    ]
}

#[test]
fn normalize_tags() {
    assert_eq!(normalize_tag("  #Project Alpha "), Some("Project-Alpha".into()));
    assert_eq!(normalize_tag("/a/b/"), Some("a/b".into()));
    assert_eq!(normalize_tag("#"), None);
    assert_eq!(normalize_tag("讀書"), Some("讀書".into()));
}

#[test]
fn tags_notes_highlights_and_gc() {
    for mut a in both() {
        let fx = Fx::new();
        let p = fx.write("docs/report.pdf", "pdf bytes");
        let m = meta("docs/report.pdf", &p);
        let got = a.add_tags(&m, &["#Work".into(), "work".into(), "q3 review".into()]).unwrap();
        assert_eq!(got.tags, vec!["q3-review", "Work"], "{}", a.backend());
        assert!(a.is_annotated("v", "DOCS/report.pdf"));
        assert!(a.add_tags(&m, &["  ".into()]).is_err());

        let got = a.set_note(&m, Some("remember page 4\n")).unwrap();
        assert_eq!(got.note.as_ref().unwrap().body, "remember page 4");
        let h = a
            .add_highlight(&m, HighlightInput { quote: "key result".into(), page: Some(4), ..Default::default() })
            .unwrap();
        assert!(h.id > 0);
        assert!(a.add_highlight(&m, HighlightInput::default()).is_err());

        assert_eq!(a.files_with_tag("work").unwrap().len(), 1);
        a.add_tags(&m, &["proj/x".into()]).unwrap();
        assert_eq!(a.files_with_tag("proj").unwrap().len(), 1, "nested match");
        assert_eq!(a.files_with_tag("pro").unwrap().len(), 0, "no partial match");

        // Removing everything deletes the row.
        a.remove_tags("v", "docs/report.pdf", &["work".into(), "Q3-REVIEW".into(), "proj/x".into()])
            .unwrap();
        a.set_note(&m, Some("   ")).unwrap();
        assert!(a.get("v", "docs/report.pdf").unwrap().is_some(), "highlight left");
        assert!(a.remove_highlight(h.id).unwrap());
        assert!(a.get("v", "docs/report.pdf").unwrap().is_none(), "gc'd");
        assert!(!a.is_annotated("v", "docs/report.pdf"));
    }
}

#[test]
fn moved_file_is_relinked_by_content_hash() {
    for mut a in both() {
        let fx = Fx::new();
        let p = fx.write("a/note.md", "# unique body 123");
        a.add_tags(&meta("a/note.md", &p), &["keep".into()]).unwrap();

        // Unrelated file appears: not interesting (different size), nothing hashed.
        let other = fx.write("b/other.md", "x");
        assert!(!a.interested("v", "b/other.md", 1));
        assert_eq!(a.file_seen(&meta("b/other.md", &other)).unwrap(), None);

        // Move: removal marks missing, appearance under a new name relinks.
        let moved = fx.dir.path().join("b/renamed.md");
        std::fs::rename(&p, &moved).unwrap();
        assert_eq!(a.file_gone("v", "a", true).unwrap(), 1);
        assert_eq!(a.missing().unwrap().len(), 1);
        assert!(a.get("v", "a/note.md").unwrap().unwrap().missing);
        assert!(a.files_with_tag("keep").unwrap().is_empty(), "missing files excluded");

        let same_size_other = fx.write("c/decoy.md", "# unique body 999");
        assert_eq!(a.file_seen(&meta("c/decoy.md", &same_size_other)).unwrap(), None, "hash differs");

        let r = a.file_seen(&meta("b/renamed.md", &moved)).unwrap().expect("relinked");
        assert_eq!((r.from.as_str(), r.to.as_str()), ("a/note.md", "b/renamed.md"));
        let got = a.get("v", "b/renamed.md").unwrap().unwrap();
        assert_eq!(got.tags, vec!["keep"]);
        assert!(!got.missing);
        assert!(a.missing().unwrap().is_empty());
        assert!(!a.has_orphans());
    }
}

#[test]
fn reconcile_marks_missing_and_rehashes_changed() {
    for mut a in both() {
        let fx = Fx::new();
        let p1 = fx.write("one.txt", "1");
        let p2 = fx.write("two.txt", "2");
        a.add_tags(&meta("one.txt", &p1), &["t".into()]).unwrap();
        a.add_tags(&meta("two.txt", &p2), &["t".into()]).unwrap();
        std::fs::write(&p2, "two, edited").unwrap();
        let n = a
            .reconcile_volume("v", fx.dir.path(), &|rel| (rel == "two.txt").then_some((11, 99)))
            .unwrap();
        assert_eq!(n, 2);
        assert!(a.get("v", "one.txt").unwrap().unwrap().missing);
        let exp = a.export().unwrap();
        let two = exp.files.iter().find(|f| f.rel_path == "two.txt").unwrap();
        assert_eq!(two.size, 11);
        assert_eq!(two.content_hash, hash::content_hash(&p2).ok());
        assert_eq!(a.prune_missing(i64::MAX).unwrap(), 1);
        assert!(a.get("v", "one.txt").unwrap().is_none());
    }
}

#[test]
fn saved_searches_keep_created_time() {
    for mut a in both() {
        let s1 = a.put_saved_search("Invoices", "invoice ext:pdf", Some("both".into()), None).unwrap();
        let s2 = a.put_saved_search("Invoices", "invoice", None, Some("D:/".into())).unwrap();
        assert_eq!(s1.created_ms, s2.created_ms);
        assert_eq!(a.saved_searches().unwrap(), vec![s2]);
        assert!(a.put_saved_search(" ", "q", None, None).is_err());
        assert!(a.delete_saved_search("Invoices").unwrap());
    }
}

/// D2: data moves between backends losslessly through the JSON export.
#[test]
fn export_import_round_trips_across_backends() {
    let fx = Fx::new();
    let p = fx.write("x/a.md", "alpha");
    let q = fx.write("x/b.md", "beta!");
    let mut mem = Annotations::in_memory();
    mem.add_tags(&meta("x/a.md", &p), &["one".into(), "兩".into()]).unwrap();
    mem.set_note(&meta("x/a.md", &p), Some("note")).unwrap();
    mem.add_highlight(&meta("x/b.md", &q), HighlightInput { quote: "bet".into(), start: Some(0), end: Some(3), comment: Some("c".into()), ..Default::default() }).unwrap();
    mem.add_tags(&meta("x/b.md", &q), &["gone".into()]).unwrap();
    mem.file_gone("v", "x/b.md", false).unwrap();
    mem.put_saved_search("s", "q", None, None).unwrap();
    let exported = mem.export().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("a.sqlite");
    let mut sql = Annotations::open_sqlite(&db).unwrap();
    let json = mem.export_json().unwrap();
    let st = sql.import_json(&json, ImportMode::Replace).unwrap();
    assert_eq!((st.files, st.tags, st.notes, st.highlights, st.saved_searches), (2, 3, 1, 1, 1));
    drop(sql);
    let sql = Annotations::open_sqlite(&db).unwrap();
    let back = sql.export().unwrap();
    assert_eq!(ExportDoc { exported_ms: 0, ..back }, ExportDoc { exported_ms: 0, ..exported });
}

#[test]
fn merge_import_unions_and_is_idempotent() {
    let fx = Fx::new();
    let p = fx.write("a.md", "a");
    let mut a = Annotations::in_memory();
    a.add_tags(&meta("a.md", &p), &["mine".into()]).unwrap();
    a.set_note(&meta("a.md", &p), Some("local note")).unwrap();
    let mut b = Annotations::in_memory();
    b.add_tags(&meta("a.md", &p), &["theirs".into(), "MINE".into()]).unwrap();
    b.set_note(&meta("a.md", &p), Some("their note")).unwrap();
    b.add_highlight(&meta("a.md", &p), HighlightInput { quote: "a".into(), ..Default::default() }).unwrap();
    let doc = b.export().unwrap();
    a.import(doc.clone(), ImportMode::Merge).unwrap();
    let st = a.import(doc, ImportMode::Merge).unwrap();
    assert_eq!((st.tags, st.notes, st.highlights), (0, 0, 0), "idempotent");
    let got = a.get("v", "a.md").unwrap().unwrap();
    assert_eq!(got.tags, vec!["mine", "theirs"]);
    assert_eq!(got.note.unwrap().body, "local note", "existing note kept");
    assert_eq!(got.highlights.len(), 1);
}

#[test]
fn bad_import_changes_nothing() {
    let fx = Fx::new();
    let p = fx.write("a.md", "a");
    let mut a = Annotations::new(Box::new(SqliteStore::open_in_memory().unwrap())).unwrap();
    a.add_tags(&meta("a.md", &p), &["keep".into()]).unwrap();
    assert!(a.import_json("{\"format\":\"nope\"}", ImportMode::Replace).is_err());
    let mut doc = a.export().unwrap();
    doc.schema_version = SCHEMA_VERSION + 1;
    assert!(a.import(doc, ImportMode::Replace).is_err());
    // Case-variant duplicates inside one export land on one row (paths are case-insensitive).
    let mut doc = a.export().unwrap();
    let mut f2 = doc.files[0].clone();
    f2.rel_path = "B.md".into();
    let mut f3 = f2.clone();
    f3.rel_path = "b.md".into();
    f3.tags = vec!["other".into()];
    doc.files = vec![f2, f3];
    let st = a.import(doc, ImportMode::Replace).unwrap();
    assert_eq!(st.files, 2, "case-variant path merges into one row");
    assert!(a.get("v", "a.md").unwrap().is_none(), "replace wiped old data");
    assert_eq!(a.get("v", "b.md").unwrap().unwrap().tags.len(), 2);
}
