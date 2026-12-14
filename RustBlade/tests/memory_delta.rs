// Separate test binary: MOONSHOT_MEMORY_DELTA_LIMIT is process-wide.
use rustblade::{memory::MemoryStore, Document, IndexContext};
use serde_json::{json, Value};

fn put(store: &mut MemoryStore, key: &str, text: &str) {
    store
        .execute(&json!({"op":"put", "namespace":["one"], "key":key, "value":{"text":text}}))
        .unwrap();
}

fn hits(store: &mut MemoryStore, query: &str) -> usize {
    store
        .execute(&json!({"op":"search", "namespace":["one"], "query":query}))
        .unwrap()
        .as_array()
        .unwrap()
        .len()
}

fn stats(store: &mut MemoryStore) -> Value {
    store.execute(&json!({"op":"info"})).unwrap()["index"].clone()
}

#[test]
fn delta_merge_recovery_and_compaction() {
    unsafe { std::env::set_var("MOONSHOT_MEMORY_DELTA_LIMIT", "3") };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.idx");
    let delta = dir.path().join("memory.delta.idx");
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        put(&mut store, "a", "alphaone");
        assert_eq!(hits(&mut store, "alphaone"), 1);
        assert!(!delta.exists());
        let main_time = path.metadata().unwrap().modified().unwrap();
        put(&mut store, "b", "betaone");
        assert_eq!(hits(&mut store, "betaone"), 1);
        put(&mut store, "c", "gammaone");
        assert_eq!(hits(&mut store, "gammaone"), 1);
        assert_eq!(path.metadata().unwrap().modified().unwrap(), main_time);
        assert!(delta.exists());
        let s = stats(&mut store);
        assert_eq!(
            (s["main_documents"].as_u64(), s["delta_documents"].as_u64()),
            (Some(1), Some(2))
        );

        put(&mut store, "b", "betatwo");
        assert_eq!(hits(&mut store, "betatwo"), 1);
        assert_eq!(hits(&mut store, "betaone"), 0);
        assert!(!delta.exists());
        let s = stats(&mut store);
        assert_eq!(s["main_documents"], 4);
        assert_eq!(s["inactive_memory_documents"], 1);

        put(&mut store, "e", "epsilonone");
        assert_eq!(store.published_context().unwrap().DocumentCount(), 4);
        assert_eq!(stats(&mut store)["pending_memory_documents"], 1);

        std::fs::create_dir(dir.path().join("memory.delta.idx.staging")).unwrap();
        assert!(store
            .execute(&json!({"op":"search", "namespace":["one"], "query":"epsilonone"}))
            .is_err());
        let item = store
            .execute(&json!({"op":"get", "namespace":["one"], "key":"e"}))
            .unwrap();
        assert_eq!(item["value"]["text"], "epsilonone");
        assert_eq!(hits(&mut store, "epsilonone"), 1);
        assert_eq!(hits(&mut store, "betatwo"), 1);

        let compacted = store.execute(&json!({"op":"compact"})).unwrap();
        assert_eq!(compacted["physical_documents_before"], 5);
        assert_eq!(compacted["physical_documents"], 4);
        assert!(!delta.exists());
        assert_eq!(stats(&mut store)["inactive_memory_documents"], 0);
        for query in ["alphaone", "betatwo", "gammaone", "epsilonone"] {
            assert_eq!(hits(&mut store, query), 1, "{query}");
        }
        assert_eq!(hits(&mut store, "betaone"), 0);
    }
    {
        let mut store = MemoryStore::open(dir.path()).unwrap();
        let s = stats(&mut store);
        assert_eq!(s["physical_documents"], 4);
        assert_eq!(s["pending_memory_documents"], 0);
        assert_eq!(hits(&mut store, "betatwo"), 1);
        assert_eq!(hits(&mut store, "betaone"), 0);
    }
    compact_rejects_mixed_index();
}

fn compact_rejects_mixed_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = IndexContext::new();
    writer.AddDocument(
        &Document {
            doc_id: 0,
            path: "docs/a.md".into(),
            title: "a".into(),
            body: "importedtext".into(),
            ..Default::default()
        },
        true,
    );
    writer
        .SaveIndex(&dir.path().join("memory.idx").to_string_lossy())
        .unwrap();
    let mut store = MemoryStore::open(dir.path()).unwrap();
    put(&mut store, "a", "memorytext");
    assert_eq!(hits(&mut store, "memorytext"), 1);
    assert!(store.execute(&json!({"op":"compact"})).is_err());
    assert_eq!(hits(&mut store, "memorytext"), 1);
}
