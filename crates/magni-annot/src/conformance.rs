//! Conformance suite every [`AnnotationStore`] must pass (decision D2: a future backend replaces
//! SQLite only if it passes this). Call [`run`] from the backend's tests with a factory for empty
//! stores; each check gets a fresh one and panics with the check's name on failure.

use crate::store::{AnnotationStore, FileRow, SCHEMA_VERSION};
use magni_proto::{FileNote, Highlight, SavedSearch};

pub type Factory<'a> = dyn FnMut() -> Box<dyn AnnotationStore> + 'a;

pub fn run(make: &mut Factory<'_>) {
    let checks: &[(&str, fn(&mut dyn AnnotationStore))] = &[
        ("schema_version", schema_version),
        ("file_identity", file_identity),
        ("file_update_and_collision", file_update_and_collision),
        ("delete_cascades", delete_cascades),
        ("tags", tags),
        ("notes", notes),
        ("highlights", highlights),
        ("saved_searches", saved_searches),
        ("transactions", transactions),
        ("clear_never_reuses_ids", clear_never_reuses_ids),
    ];
    for (name, check) in checks {
        let mut store = make();
        let backend = store.backend();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(store.as_mut())));
        if let Err(e) = result {
            let msg = e
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            panic!("conformance check `{name}` failed on backend `{backend}`: {msg}");
        }
    }
}

pub fn file(vol: &str, rel: &str) -> FileRow {
    FileRow {
        id: 0,
        volume_id: vol.into(),
        rel_path: rel.into(),
        content_hash: Some(format!("b3:{rel}")),
        size: 10,
        mtime_ms: 1000,
        missing_since_ms: None,
        created_ms: 5,
    }
}

fn hl(quote: &str) -> Highlight {
    Highlight {
        id: 0,
        quote: quote.into(),
        prefix: "pre".into(),
        suffix: "suf".into(),
        start: Some(3),
        end: Some(9),
        page: Some(2),
        color: Some("yellow".into()),
        comment: Some("c".into()),
        created_ms: 7,
    }
}

fn schema_version(s: &mut dyn AnnotationStore) {
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
}

fn file_identity(s: &mut dyn AnnotationStore) {
    let id = s.insert_file(&file("v1", "Notes/Über.md")).unwrap();
    assert!(id > 0);
    let got = s.file_by_path("v1", "notes/über.MD").unwrap().expect("case-insensitive lookup");
    assert_eq!(got.id, id);
    assert_eq!(got.rel_path, "Notes/Über.md", "display case kept");
    assert_eq!(got.content_hash.as_deref(), Some("b3:Notes/Über.md"));
    assert_eq!(got.size, 10);
    assert!(s.file_by_path("v2", "Notes/Über.md").unwrap().is_none(), "volume scoped");
    assert!(s.insert_file(&file("v1", "NOTES/über.md")).is_err(), "unique path");
    let id2 = s.insert_file(&file("v2", "Notes/Über.md")).unwrap();
    assert_ne!(id, id2);
    assert_eq!(s.files().unwrap().len(), 2);
    assert_eq!(s.file_by_id(id2).unwrap().unwrap().volume_id, "v2");
    assert!(s.file_by_id(9999).unwrap().is_none());
}

fn file_update_and_collision(s: &mut dyn AnnotationStore) {
    let a = s.insert_file(&file("v", "a.md")).unwrap();
    s.insert_file(&file("v", "b.md")).unwrap();
    let mut row = s.file_by_id(a).unwrap().unwrap();
    row.rel_path = "moved/A.md".into();
    row.missing_since_ms = Some(42);
    row.size = u64::from(u32::MAX) + 7;
    s.update_file(&row).unwrap();
    assert_eq!(s.file_by_path("v", "MOVED/a.md").unwrap().unwrap(), row);
    assert!(s.file_by_path("v", "a.md").unwrap().is_none());
    row.rel_path = "B.md".into();
    assert!(s.update_file(&row).is_err(), "path collision");
    let mut ghost = row.clone();
    ghost.id = 9999;
    ghost.rel_path = "ghost.md".into();
    assert!(s.update_file(&ghost).is_err(), "unknown id");
}

fn delete_cascades(s: &mut dyn AnnotationStore) {
    let a = s.insert_file(&file("v", "a.md")).unwrap();
    let b = s.insert_file(&file("v", "b.md")).unwrap();
    s.set_tags(a, &["x".into()]).unwrap();
    s.set_tags(b, &["x".into()]).unwrap();
    s.set_note(a, Some(&FileNote { body: "n".into(), updated_ms: 1 })).unwrap();
    let h = s.insert_highlight(a, &hl("q")).unwrap();
    s.delete_file(a).unwrap();
    assert!(s.file_by_id(a).unwrap().is_none());
    assert!(s.tags_of(a).unwrap().is_empty());
    assert!(s.note_of(a).unwrap().is_none());
    assert!(s.highlight_owner(h).unwrap().is_none());
    assert_eq!(s.all_tags().unwrap(), vec![(b, "x".to_string())]);
}

fn tags(s: &mut dyn AnnotationStore) {
    let a = s.insert_file(&file("v", "a.md")).unwrap();
    let b = s.insert_file(&file("v", "b.md")).unwrap();
    s.set_tags(a, &["zeta".into(), "Alpha".into(), "proj/x".into()]).unwrap();
    assert_eq!(s.tags_of(a).unwrap(), vec!["Alpha", "proj/x", "zeta"], "sorted by key");
    s.set_tags(a, &["beta".into()]).unwrap();
    assert_eq!(s.tags_of(a).unwrap(), vec!["beta"], "replaced");
    s.set_tags(b, &["日本".into()]).unwrap();
    let mut all = s.all_tags().unwrap();
    all.sort();
    assert_eq!(all, vec![(a, "beta".to_string()), (b, "日本".to_string())]);
    s.set_tags(a, &[]).unwrap();
    assert!(s.tags_of(a).unwrap().is_empty());
    assert!(s.set_tags(9999, &["x".into()]).is_err(), "unknown file");
}

fn notes(s: &mut dyn AnnotationStore) {
    let a = s.insert_file(&file("v", "a.md")).unwrap();
    assert!(s.note_of(a).unwrap().is_none());
    let n1 = FileNote { body: "line 1\n第二行".into(), updated_ms: 1 };
    s.set_note(a, Some(&n1)).unwrap();
    assert_eq!(s.note_of(a).unwrap(), Some(n1));
    let n2 = FileNote { body: "v2".into(), updated_ms: 2 };
    s.set_note(a, Some(&n2)).unwrap();
    assert_eq!(s.note_of(a).unwrap(), Some(n2));
    s.set_note(a, None).unwrap();
    assert!(s.note_of(a).unwrap().is_none());
    assert!(s.set_note(9999, Some(&FileNote { body: "x".into(), updated_ms: 0 })).is_err());
}

fn highlights(s: &mut dyn AnnotationStore) {
    let a = s.insert_file(&file("v", "a.md")).unwrap();
    let b = s.insert_file(&file("v", "b.md")).unwrap();
    let h1 = s.insert_highlight(a, &hl("one")).unwrap();
    let h2 = s.insert_highlight(a, &hl("two")).unwrap();
    assert!(h2 > h1);
    let got = s.highlights_of(a).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0], Highlight { id: h1, ..hl("one") }, "all fields round-trip");
    assert_eq!(s.highlight_owner(h2).unwrap(), Some(a));
    // Explicit unused id is kept (lossless import); a used one is replaced.
    let kept = s.insert_highlight(b, &Highlight { id: 500, ..hl("k") }).unwrap();
    assert_eq!(kept, 500);
    let fresh = s.insert_highlight(b, &Highlight { id: h1, ..hl("dup") }).unwrap();
    assert_ne!(fresh, h1);
    assert!(s.delete_highlight(h2).unwrap());
    assert!(!s.delete_highlight(h2).unwrap());
    let after = s.insert_highlight(a, &hl("three")).unwrap();
    assert!(after > 500, "ids never reused, monotonic past explicit ids");
    let mut bare = hl("bare");
    bare.start = None;
    bare.end = None;
    bare.page = None;
    bare.color = None;
    bare.comment = None;
    bare.prefix.clear();
    let bid = s.insert_highlight(a, &bare).unwrap();
    assert_eq!(s.highlights_of(a).unwrap().last().unwrap(), &Highlight { id: bid, ..bare });
    assert!(s.insert_highlight(9999, &hl("x")).is_err(), "unknown file");
}

fn saved_searches(s: &mut dyn AnnotationStore) {
    let mk = |name: &str, q: &str| SavedSearch {
        name: name.into(),
        query: q.into(),
        mode: Some("content".into()),
        scope: None,
        created_ms: 1,
        updated_ms: 2,
    };
    s.put_saved_search(&mk("zz", "a")).unwrap();
    s.put_saved_search(&mk("aa", "b")).unwrap();
    s.put_saved_search(&SavedSearch { scope: Some("C:/x".into()), ..mk("zz", "c") }).unwrap();
    let all = s.saved_searches().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].name, "aa", "ordered by name");
    assert_eq!(all[1].query, "c", "upsert");
    assert_eq!(all[1].scope.as_deref(), Some("C:/x"));
    assert!(s.delete_saved_search("aa").unwrap());
    assert!(!s.delete_saved_search("aa").unwrap());
    assert_eq!(s.saved_searches().unwrap().len(), 1);
}

fn transactions(s: &mut dyn AnnotationStore) {
    let a = s.insert_file(&file("v", "a.md")).unwrap();
    s.begin().unwrap();
    s.set_tags(a, &["t".into()]).unwrap();
    s.insert_file(&file("v", "b.md")).unwrap();
    s.rollback().unwrap();
    assert!(s.tags_of(a).unwrap().is_empty(), "rolled back");
    assert!(s.file_by_path("v", "b.md").unwrap().is_none());
    s.begin().unwrap();
    s.set_tags(a, &["t".into()]).unwrap();
    s.commit().unwrap();
    assert_eq!(s.tags_of(a).unwrap(), vec!["t"]);
}

fn clear_never_reuses_ids(s: &mut dyn AnnotationStore) {
    let a = s.insert_file(&file("v", "a.md")).unwrap();
    let h = s.insert_highlight(a, &hl("q")).unwrap();
    s.put_saved_search(&SavedSearch {
        name: "n".into(),
        query: "q".into(),
        mode: None,
        scope: None,
        created_ms: 0,
        updated_ms: 0,
    })
    .unwrap();
    s.clear().unwrap();
    assert!(s.files().unwrap().is_empty());
    assert!(s.all_tags().unwrap().is_empty());
    assert!(s.saved_searches().unwrap().is_empty());
    let a2 = s.insert_file(&file("v", "a.md")).unwrap();
    assert!(a2 > a);
    assert!(s.insert_highlight(a2, &hl("q")).unwrap() > h);
}
