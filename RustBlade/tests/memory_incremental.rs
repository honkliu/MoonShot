use rustblade::{memory::MemoryStore, Document, IndexContext};
use serde_json::{json, Value};
use std::fs::{File, FileTimes, OpenOptions};
use std::io::Write;
use std::time::{Duration, UNIX_EPOCH};

fn put(store: &mut MemoryStore, key: &str, text: &str) -> Value {
    store
        .execute(&json!({"op":"put", "namespace":["one"], "key":key,
        "value":{"text":text}}))
        .unwrap()
}

fn search(store: &mut MemoryStore, query: &str) -> Value {
    store
        .execute(&json!({"op":"search", "namespace":["one"], "query":query}))
        .unwrap()
}

#[test]
fn incremental_reopen_and_delta_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.idx");
    let delta = dir.path().join("memory.delta.idx");
    let first_source;
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        first_source = put(&mut store, "z-first", "firstzircon")["source"]["locator"]
            .as_str()
            .unwrap()
            .to_owned();
        put(&mut store, "a-second", "secondzircon");
        assert_eq!(store.context().unwrap().GetDocPath(0), first_source);
        assert_eq!(
            search(&mut store, "secondzircon").as_array().unwrap().len(),
            1
        );
    }
    let old_time = UNIX_EPOCH + Duration::from_secs(86_400);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(old_time))
        .unwrap();
    let merge_input = dir.path().join("memory.idx.merge-input");
    let merge_delta = dir.path().join("memory.idx.delta.merge-input");
    let delta_staging = dir.path().join("memory.idx.delta.merge-input.staging");
    std::fs::copy(&path, &merge_input).unwrap();
    std::fs::write(&merge_delta, b"incomplete").unwrap();
    std::fs::write(&delta_staging, b"incomplete").unwrap();
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        assert_eq!(path.metadata().unwrap().modified().unwrap(), old_time);
        assert!(!merge_input.exists() && !merge_delta.exists() && !delta_staging.exists());
        assert_eq!(store.context().unwrap().GetDocPath(0), first_source);
        assert_eq!(
            search(&mut store, "secondzircon").as_array().unwrap().len(),
            1
        );
    }

    let log_path = dir.path().join("records.jsonl");
    let offset = log_path.metadata().unwrap().len();
    let item = json!({"namespace":["one"], "key":"pending", "value":{"text":"pendingzircon"},
        "revision":3, "created_at":1, "updated_at":1, "index":null});
    let event = json!({"op":"put", "revision":3, "item":item}).to_string();
    writeln!(
        OpenOptions::new().append(true).open(&log_path).unwrap(),
        "{event}"
    )
    .unwrap();
    let locator = format!("memory:records.jsonl#{offset}:{}", event.len());
    let write_delta = || {
        let mut writer = IndexContext::new();
        writer.AddDocument(
            &Document {
                doc_id: 2,
                path: locator.clone(),
                title: "pending".into(),
                body: item["value"].to_string(),
                meta: "riverbrain".into(),
                ..Default::default()
            },
            true,
        );
        writer.SaveIndex(&delta.to_string_lossy()).unwrap();
    };
    write_delta();
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        assert_eq!(store.active_document_count(), 3);
        assert_eq!(
            search(&mut store, "pendingzircon")
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(delta.exists());
        assert_eq!(store.context().unwrap().DocumentCount(), 2);
        store.execute(&json!({"op":"compact"})).unwrap();
        assert!(!delta.exists());
        assert_eq!(store.context().unwrap().DocumentCount(), 3);
    }
    write_delta();
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        assert_eq!(store.active_document_count(), 3);
        assert_eq!(
            search(&mut store, "pendingzircon")
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(!delta.exists());
    }
    let missing = json!({"namespace":["one"], "key":"missing", "value":{"text":"missingzircon"},
        "revision":4, "created_at":1, "updated_at":1, "index":null});
    writeln!(
        OpenOptions::new().append(true).open(&log_path).unwrap(),
        "{}",
        json!({"op":"put", "revision":4, "item":missing})
    )
    .unwrap();
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        assert_eq!(store.active_document_count(), 4);
        assert_eq!(store.context().unwrap().GetDocPath(0), first_source);
        assert_eq!(
            search(&mut store, "missingzircon")
                .as_array()
                .unwrap()
                .len(),
            1
        );
        put(&mut store, "z-first", "updatedzircon");
        assert!(search(&mut store, "firstzircon")
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(
            search(&mut store, "updatedzircon")
                .as_array()
                .unwrap()
                .len(),
            1
        );
        store
            .execute(&json!({"op":"delete", "namespace":["one"], "key":"z-first"}))
            .unwrap();
        assert!(search(&mut store, "updatedzircon")
            .as_array()
            .unwrap()
            .is_empty());
    }
    let mut native = IndexContext::new();
    native.LoadIndex(&path.to_string_lossy()).unwrap();
    assert_eq!(native.DocumentCount(), 3);
    assert_eq!(native.GetDeltaContext().unwrap().DocumentCount(), 2);
}

#[test]
fn updates_and_deletes_keep_postings_and_batch_new_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.idx");
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        let initial_index = std::fs::read(&path).unwrap();
        put(&mut store, "pet", "oldcat");
        put(&mut store, "other", "commonquartz");
        assert_eq!(std::fs::read(&path).unwrap(), initial_index);
        assert_eq!(search(&mut store, "oldcat").as_array().unwrap().len(), 1);
        let before_update = std::fs::read(&path).unwrap();
        put(&mut store, "pet", "temporarybird");
        put(&mut store, "pet", "newdog commonquartz");
        assert!(!store.is_active_document(0));
        assert_eq!(std::fs::read(&path).unwrap(), before_update);
        assert!(search(&mut store, "oldcat").as_array().unwrap().is_empty());
        assert!(search(&mut store, "temporarybird")
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(search(&mut store, "newdog").as_array().unwrap().len(), 1);
        assert_eq!(store.physical_document_count(), 3);
        assert!(!store
            .context()
            .unwrap()
            .Enqueue("oldcat", Vec::new(), "TB", 3)
            .Wait()
            .is_empty());
        assert!(store.is_active_document(2));
        let before_delete = std::fs::read(&path).unwrap();
        store
            .execute(&json!({"op":"delete", "namespace":["one"], "key":"pet"}))
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before_delete);
        assert!(!store.is_active_document(2));
        store.execute(&json!({"op":"put", "namespace":["one"], "key":"other", "value":{"text":"privatequartz"}, "index":false})).unwrap();
        assert!(search(&mut store, "commonquartz")
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(
            store
                .execute(&json!({"op":"get", "namespace":["one"], "key":"other"}))
                .unwrap()["value"]["text"],
            "privatequartz"
        );
        put(&mut store, "pet", "laterdog");
    }
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        assert!((0..3).all(|id| !store.is_active_document(id)));
        assert_eq!(search(&mut store, "laterdog").as_array().unwrap().len(), 1);
        assert!(store.is_active_document(3));
        assert_eq!(store.physical_document_count(), 4);
        put(&mut store, "other", "publicquartz");
        assert_eq!(
            search(&mut store, "publicquartz").as_array().unwrap().len(),
            1
        );
        assert!(store.is_active_document(4));
        put(&mut store, "pending-delete", "neverpublished");
        store
            .execute(&json!({"op":"delete", "namespace":["one"], "key":"pending-delete"}))
            .unwrap();
        assert!(search(&mut store, "neverpublished")
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(store.physical_document_count(), 5);
    }
}

#[test]
fn indexed_fields_fill_their_streams() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = MemoryStore::open(dir.path()).unwrap();
    store
        .execute(&json!({"op":"put", "namespace":["one"], "key":"page:1",
        "value":{"url":"https://urlzircon.example/a", "title":"titlezircon", "text":"textzircon", "summary":"summaryzircon"},
        "index":["url", "title", "text", "summary"]}))
        .unwrap();
    put(&mut store, "keyzircon", "notezircon");
    assert_eq!(search(&mut store, "textzircon").as_array().unwrap().len(), 1);
    let mut hits = |query: &str, streams: &str| {
        store
            .context()
            .unwrap()
            .Enqueue(query, Vec::new(), streams, 2)
            .Wait()
            .len()
    };
    assert_eq!((hits("urlzircon.example", "U"), hits("urlzircon.example", "B")), (1, 0));
    assert_eq!((hits("titlezircon", "T"), hits("titlezircon", "B")), (1, 0));
    assert_eq!((hits("summaryzircon", "A"), hits("summaryzircon", "B")), (1, 0));
    assert_eq!((hits("textzircon", "B"), hits("textzircon", "T")), (1, 0));
    assert_eq!((hits("keyzircon", "T"), hits("page", "T")), (1, 0));
}
