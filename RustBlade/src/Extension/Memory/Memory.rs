use crate::block_table::{
    IndexBlockTable, IndexFileHeader, INDEX_FILE_HEADER_SIZE, PATH_PREFIX_SIDECAR_BYTES,
};
use crate::index_serializer::IndexSerializer;
use crate::eval_expression::{AndNode, EvalNode, QueryCompileMode, TermNode};
use crate::tokenizer::Tokenizer;
use crate::{index_reader::ReaderDocumentIDValue, Document, IndexContext};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Identity = (Vec<String>, String);

pub struct MemoryStore {
    _lock: File,
    _index_lock: File,
    log: File,
    log_path: PathBuf,
    index_path: PathBuf,
    sources: BTreeMap<u64, (u64, u64)>,
    items: BTreeMap<Identity, Value>,
    revision: u64,
    index: Option<IndexContext>,
    indexed: Vec<Option<Identity>>,
    active_slots: BTreeMap<Identity, usize>,
    pending: BTreeSet<Identity>,
    original_first: u64,
    original_slots: u64,
    original_active: u64,
    delta_documents: u64,
    delta_limit: u64,
    poisoned: bool,
}

fn delta_limit() -> u64 {
    std::env::var("MOONSHOT_MEMORY_DELTA_LIMIT")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1024)
}

fn delta_path(path: &Path) -> PathBuf {
    let extension = path.extension().and_then(|ext| ext.to_str());
    path.with_extension(extension.map_or_else(|| "delta.idx".into(), |ext| format!("delta.{ext}")))
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn workspace_lock(path: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    lock.try_lock()
        .map_err(|_| "workspace is already open; use one shared --listen server")?;
    Ok(lock)
}

fn save_empty(path: &Path) -> Result<()> {
    let end = (INDEX_FILE_HEADER_SIZE + PATH_PREFIX_SIDECAR_BYTES) as u64;
    let header = IndexFileHeader {
        IFH_HeadTermEntryOffset: end,
        IFH_LeafTermBlockOffset: end,
        IFH_DocDataOffset: end,
        IFH_IndexBlockOffset: end,
        IFH_TermMphfHeaderOffset: end,
        IFH_TermMphfDisplacementOffset: end,
        IFH_TermMphfEntryOffset: end,
        ..Default::default()
    };
    IndexSerializer::Save(
        &header,
        &IndexBlockTable::new(0),
        &[],
        &IndexSerializer::EncodePathPrefixSidecar(&[]),
        &path.to_string_lossy(),
    )?;
    Ok(())
}

fn publish_file(staging: &Path, path: &Path) -> Result<()> {
    OpenOptions::new().write(true).open(staging)?.sync_all()?;
    std::fs::rename(staging, path)?;
    #[cfg(unix)]
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

fn load_index(path: &Path, load_delta: bool) -> Result<IndexContext> {
    let mut index = IndexContext::with_path_and_load_delta(None, load_delta);
    index.LoadIndex(&path.to_string_lossy())?;
    Ok(index)
}

fn staging_path(path: &Path) -> PathBuf {
    let mut staging = path.as_os_str().to_owned();
    staging.push(".staging");
    PathBuf::from(staging)
}

fn merge_input_path(path: &Path) -> PathBuf {
    let mut input = path.as_os_str().to_owned();
    input.push(".merge-input");
    PathBuf::from(input)
}

fn namespace(value: &Value, field: &str) -> Result<Vec<String>> {
    let values = value
        .get(field)
        .and_then(Value::as_array)
        .ok_or("namespace must be a string array")?;
    values
        .iter()
        .map(|part| {
            part.as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| "namespace components must be nonempty strings".into())
        })
        .collect()
}

fn identity(value: &Value) -> Result<Identity> {
    let ns = namespace(value, "namespace")?;
    if ns.is_empty() {
        return Err("record namespace must not be empty".into());
    }
    let key = value
        .get("key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("key must be a nonempty string")?;
    Ok((ns, key.to_owned()))
}

fn page(value: &Value, field: &str, default: usize) -> Result<usize> {
    match value.get(field) {
        None => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| format!("{field} must be a nonnegative integer").into()),
    }
}

fn number_order(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    if let (Some(a), Some(b)) = (a.as_i64(), b.as_i64()) {
        return Some(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (a.as_u64(), b.as_u64()) {
        return Some(a.cmp(&b));
    }
    if a.as_i64().is_some() && b.as_u64().is_some() {
        return Some(std::cmp::Ordering::Less);
    }
    if a.as_u64().is_some() && b.as_i64().is_some() {
        return Some(std::cmp::Ordering::Greater);
    }
    a.as_f64()?.partial_cmp(&b.as_f64()?)
}

fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => number_order(a, b).is_some_and(|o| o.is_eq()),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| json_equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| json_equal(value, other)))
        }
        _ => a == b,
    }
}

fn matches_filter(value: &Value, filter: &Value) -> Result<bool> {
    let fields = filter.as_object().ok_or("filter must be an object")?;
    let mut all = true;
    for (field, expected) in fields {
        let actual = value.get(field).unwrap_or(&Value::Null);
        let matched = if let Some(operators) = expected
            .as_object()
            .filter(|m| m.keys().any(|k| k.starts_with('$')))
        {
            let mut matched = true;
            for (op, operand) in operators {
                matched &= match op.as_str() {
                    "$eq" => json_equal(actual, operand),
                    "$ne" => !json_equal(actual, operand),
                    "$in" | "$nin" => {
                        let contains = operand
                            .as_array()
                            .ok_or("membership filter requires an array")?
                            .iter()
                            .any(|value| json_equal(value, actual));
                        if op == "$in" {
                            contains
                        } else {
                            !contains
                        }
                    }
                    "$gt" | "$gte" | "$lt" | "$lte" => {
                        let order = if actual.is_number() && operand.is_number() {
                            number_order(actual, operand)
                        } else if let (Some(a), Some(b)) = (actual.as_str(), operand.as_str()) {
                            Some(a.cmp(b))
                        } else {
                            None
                        };
                        order.is_some_and(|o| match op.as_str() {
                            "$gt" => o.is_gt(),
                            "$gte" => o.is_ge(),
                            "$lt" => o.is_lt(),
                            _ => o.is_le(),
                        })
                    }
                    _ => return Err(format!("unsupported filter operator: {op}").into()),
                };
            }
            matched
        } else {
            json_equal(actual, expected)
        };
        all &= matched;
    }
    Ok(all)
}

fn selected_text(value: &Value, path: &[&str], out: &mut Vec<String>) {
    if path.is_empty() {
        out.push(value.to_string());
        return;
    }
    if path[0] == "*" {
        if let Some(values) = value.as_array() {
            for v in values {
                selected_text(v, &path[1..], out);
            }
        } else if let Some(values) = value.as_object() {
            for v in values.values() {
                selected_text(v, &path[1..], out);
            }
        }
    } else if let Some(values) = value.as_array() {
        if let Ok(index) = path[0].parse::<usize>() {
            if let Some(v) = values.get(index) {
                selected_text(v, &path[1..], out);
            }
        }
    } else if let Some(v) = value.get(path[0]) {
        selected_text(v, &path[1..], out);
    }
}

impl MemoryStore {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self> {
        let directory = directory.as_ref();
        Self::open_workspace(directory, directory.join("memory.idx"))
    }

    #[doc(hidden)]
    pub fn open_service(directory: &Path, index_path: PathBuf) -> Result<Self> {
        Self::open_workspace(directory, index_path)
    }

    fn open_workspace(directory: &Path, index_path: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let lock = workspace_lock(&directory.join("memory.lock"))?;
        let mut lock_path = index_path.as_os_str().to_owned();
        lock_path.push(".memory.lock");
        let index_lock = workspace_lock(Path::new(&lock_path))?;
        let mut log = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("records.jsonl"))?;
        let mut bytes = Vec::new();
        log.read_to_end(&mut bytes)?;
        let committed = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
        let mut store = Self {
            _lock: lock,
            _index_lock: index_lock,
            log,
            log_path: directory.join("records.jsonl"),
            index_path,
            sources: BTreeMap::new(),
            items: BTreeMap::new(),
            revision: 0,
            index: None,
            indexed: Vec::new(),
            active_slots: BTreeMap::new(),
            pending: BTreeSet::new(),
            original_first: 0,
            original_slots: 0,
            original_active: 0,
            delta_documents: 0,
            delta_limit: delta_limit(),
            poisoned: false,
        };
        let mut offset = 0;
        for line in bytes[..committed].split_inclusive(|b| *b == b'\n') {
            let event: Value = serde_json::from_slice(line)?;
            let revision = event
                .get("revision")
                .and_then(Value::as_u64)
                .ok_or("invalid event revision")?;
            if revision != store.revision + 1 {
                return Err("nonsequential event revision".into());
            }
            match event.get("op").and_then(Value::as_str) {
                Some("put") => {
                    let item = event.get("item").ok_or("missing event item")?;
                    let id = identity(item)?;
                    if !item.get("value").is_some_and(Value::is_object)
                        || item.get("revision").and_then(Value::as_u64) != Some(revision)
                        || item.get("created_at").and_then(Value::as_u64).is_none()
                        || item.get("updated_at").and_then(Value::as_u64).is_none()
                    {
                        return Err("invalid stored item".into());
                    }
                    Self::validate_index(item.get("index").unwrap_or(&Value::Null))?;
                    store.items.insert(id, item.clone());
                }
                Some("delete") => {
                    store.items.remove(&identity(&event)?);
                }
                _ => return Err("invalid stored operation".into()),
            }
            store.revision = revision;
            store
                .sources
                .insert(revision, (offset, line.len() as u64 - 1));
            offset += line.len() as u64;
        }
        if committed != bytes.len() {
            store.log.set_len(committed as u64)?;
            store.log.sync_all()?;
        }
        store.log.seek(SeekFrom::End(0))?;
        store.open_index()?;
        Ok(store)
    }

    pub fn read_source(directory: impl AsRef<Path>, locator: &str) -> Result<Value> {
        let (offset, length) = locator
            .strip_prefix("memory:records.jsonl#")
            .and_then(|range| range.split_once(':'))
            .ok_or("invalid memory source locator")?;
        if !offset.bytes().all(|byte| byte.is_ascii_digit())
            || !length.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err("invalid memory source range".into());
        }
        let offset: u64 = offset.parse()?;
        let length: u64 = length.parse()?;
        let mut file = File::open(directory.as_ref().join("records.jsonl"))?;
        if length == 0
            || offset > file.metadata()?.len()
            || length > file.metadata()?.len() - offset
        {
            return Err("invalid memory source range".into());
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut record = vec![0; usize::try_from(length)?];
        file.read_exact(&mut record)?;
        let event: Value = serde_json::from_slice(&record)?;
        let item = event.get("item").ok_or("source is not a memory record")?;
        identity(item)?;
        Ok(item.clone())
    }

    fn locator(&self, item: &Value) -> String {
        let (offset, length) = self.sources[&item["revision"].as_u64().unwrap()];
        format!("memory:records.jsonl#{offset}:{length}")
    }

    fn sourced(&self, item: &Value) -> Value {
        let mut result = item.clone();
        let (offset, length) = self.sources[&item["revision"].as_u64().unwrap()];
        result["source"] = json!({"file":"records.jsonl", "offset":offset,
            "length":length, "locator":self.locator(item)});
        result
    }

    fn reset_index_state(&mut self) {
        self.index = None;
        self.original_first = 0;
        self.original_slots = 0;
        self.original_active = 0;
        self.delta_documents = 0;
        self.indexed.clear();
        self.active_slots.clear();
        self.pending.clear();
    }

    fn remove_temporaries(&self) {
        let merge_input = merge_input_path(&self.index_path);
        let merge_delta = delta_path(&merge_input);
        for path in [
            staging_path(&self.index_path),
            staging_path(&delta_path(&self.index_path)),
            staging_path(&merge_delta),
            merge_delta,
            merge_input,
        ] {
            let _ = std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path));
        }
    }

    fn open_index(&mut self) -> Result<()> {
        if !self.index_path.exists() {
            let staging = staging_path(&self.index_path);
            save_empty(&staging)?;
            publish_file(&staging, &self.index_path)?;
        }
        self.recover_delta()?;
        self.remove_temporaries();
        let mut index = load_index(&self.index_path, true)?;
        self.delta_documents = index
            .GetDeltaContext()
            .map_or(0, |delta| delta.DocumentCount());
        self.index = Some(index);
        let index = self.index.as_ref().unwrap();
        self.original_first = index
            .RawDocData()
            .get(..4)
            .map_or(0, |id| u32::from_le_bytes(id.try_into().unwrap()) as u64);
        while self.original_slots < index.DocumentCount() {
            let id = self.original_first + self.original_slots;
            if index.GetDocPath(id).starts_with("memory:records.jsonl#") {
                break;
            }
            if index.GetDocDataEntry(id).is_some() {
                self.original_active += 1;
            }
            self.original_slots += 1;
        }
        self.reconcile_index();
        Ok(())
    }

    // A delta that continues the main index stays live. A delta already
    // contained in the main index is left over from an interrupted merge.
    fn recover_delta(&self) -> Result<()> {
        let delta_path = delta_path(&self.index_path);
        if !delta_path.exists() {
            return Ok(());
        }
        let delta = load_index(&delta_path, false)?;
        let Some(first) = delta
            .RawDocData()
            .get(..4)
            .map(|id| u32::from_le_bytes(id.try_into().unwrap()) as u64)
        else {
            drop(delta);
            return remove_if_present(&delta_path).map_err(Into::into);
        };
        let base = load_index(&self.index_path, false)?;
        let count = base.DocumentCount();
        let end = first + delta.DocumentCount();
        if first < count {
            if end > count {
                return Err("memory delta overlaps index".into());
            }
            for id in first..end {
                let path = delta.GetDocPath(id);
                if !path.starts_with("memory:records.jsonl#") || base.GetDocPath(id) != path {
                    return Err("memory delta conflicts with index".into());
                }
            }
            drop(base);
            drop(delta);
            return remove_if_present(&delta_path).map_err(Into::into);
        }
        if first != count {
            return Err("memory delta is not contiguous".into());
        }
        let memory_only =
            (first..end).all(|id| delta.GetDocPath(id).starts_with("memory:records.jsonl#"));
        if count > 0 && memory_only {
            return Ok(());
        }
        drop(base);
        drop(delta);
        let staging = staging_path(&self.index_path);
        if count == 0 {
            std::fs::copy(&delta_path, &staging)?;
        } else {
            // A delta written by another Moon tool is folded in once, so the
            // live delta only ever contains memory records rebuildable from the log.
            let mut both = load_index(&self.index_path, true)?;
            if !both.HasDelta() {
                return Err("cannot merge existing index delta".into());
            }
            both.Merge(&staging.to_string_lossy())?;
        }
        publish_file(&staging, &self.index_path)?;
        remove_if_present(&delta_path).map_err(Into::into)
    }

    fn reconcile_index(&mut self) {
        let index = self.index.as_ref().unwrap();
        let mut missing = BTreeMap::new();
        for (id, item) in &self.items {
            if item.get("index") != Some(&Value::Bool(false)) {
                missing.insert(self.locator(item), id.clone());
            }
        }
        self.indexed.clear();
        self.active_slots.clear();
        self.pending.clear();
        let count = index.DocumentCount() + self.delta_documents - self.original_slots;
        for slot in 0..count {
            let id = missing.remove(&index.GetDocPath(self.memory_first() + slot));
            if let Some(id) = &id {
                self.active_slots.insert(id.clone(), self.indexed.len());
            }
            self.indexed.push(id);
        }
        self.pending.extend(missing.into_values());
    }

    fn invalidate(&mut self, id: &Identity) {
        self.pending.remove(id);
        if let Some(slot) = self.active_slots.remove(id) {
            self.indexed[slot] = None;
        }
    }

    fn by_revision(&self, ids: &mut [Identity]) {
        ids.sort_by_key(|id| self.items[id]["revision"].as_u64().unwrap());
    }

    // Rebuilds the existing delta (same docIDs, read back from the log) plus
    // the pending records, so the delta never needs Moon-side appends.
    fn build_delta(&self, first: u64, existing: u64, batch: &[Identity]) -> Result<IndexContext> {
        let index = self.index.as_ref().unwrap();
        let directory = self.log_path.parent().unwrap();
        let vectors = self.original_slots == 0;
        let mut writer = IndexContext::new();
        for doc_id in first..first + existing {
            let item = Self::read_source(directory, &index.GetDocPath(doc_id))?;
            writer.AddDocument(
                &self.memory_document(&identity(&item)?, &item, doc_id),
                vectors,
            );
        }
        for (slot, id) in batch.iter().enumerate() {
            let doc_id = (first + existing)
                .checked_add(slot as u64)
                .filter(|id| *id <= u32::MAX as u64)
                .ok_or("too many indexed documents")?;
            writer.AddDocument(&self.memory_document(id, &self.items[id], doc_id), vectors);
        }
        Ok(writer)
    }

    fn recover(&mut self) {
        self.remove_temporaries();
        self.reset_index_state();
        if self.open_index().is_err() {
            self.poisoned = true;
        }
    }

    fn flush_pending(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut batch: Vec<_> = self.pending.iter().cloned().collect();
        self.by_revision(&mut batch);
        let result = (|| -> Result<()> {
            let main_count = self.index.as_ref().unwrap().DocumentCount();
            let delta_first = self.original_first + main_count;
            let delta_count = self.delta_documents;
            let mut writer = self.build_delta(delta_first, delta_count, &batch)?;
            if main_count == 0 {
                let staging = staging_path(&self.index_path);
                writer.SaveIndex(&staging.to_string_lossy())?;
                drop(writer);
                self.index = None;
                publish_file(&staging, &self.index_path)?;
            } else if delta_count + (batch.len() as u64) < self.delta_limit {
                let delta = delta_path(&self.index_path);
                let staging = staging_path(&delta);
                writer.SaveIndex(&staging.to_string_lossy())?;
                drop(writer);
                self.index = None;
                publish_file(&staging, &delta)?;
            } else {
                let merge_input = merge_input_path(&self.index_path);
                let merge_delta = delta_path(&merge_input);
                let delta_staging = staging_path(&merge_delta);
                let staging = staging_path(&self.index_path);
                self.index = None;
                self.remove_temporaries();
                if std::fs::hard_link(&self.index_path, &merge_input).is_err() {
                    std::fs::copy(&self.index_path, &merge_input)?;
                }
                writer.SaveIndex(&delta_staging.to_string_lossy())?;
                drop(writer);
                publish_file(&delta_staging, &merge_delta)?;
                let mut both = load_index(&merge_input, true)?;
                if !both.HasDelta() {
                    return Err("cannot merge memory delta".into());
                }
                both.Merge(&staging.to_string_lossy())?;
                drop(both);
                // A crash before the old delta is removed leaves a delta already
                // contained in the main index; recover_delta discards it.
                publish_file(&staging, &self.index_path)?;
                remove_if_present(&delta_path(&self.index_path))?;
                self.remove_temporaries();
            }
            let mut index = load_index(&self.index_path, true)?;
            self.delta_documents = index
                .GetDeltaContext()
                .map_or(0, |delta| delta.DocumentCount());
            self.index = Some(index);
            Ok(())
        })();
        if let Err(error) = result {
            self.recover();
            return Err(error);
        }
        for id in batch {
            self.active_slots.insert(id.clone(), self.indexed.len());
            self.indexed.push(Some(id));
        }
        self.pending.clear();
        Ok(())
    }

    // Renumbers active memory documents from zero; only for memory-only indexes.
    fn compact(&mut self) -> Result<Value> {
        if self.original_slots > 0 {
            return Err("compact requires an index that contains only memory records".into());
        }
        let before = self.physical_document_count();
        let mut live: Vec<_> = self
            .items
            .iter()
            .filter(|(_, item)| item.get("index") != Some(&Value::Bool(false)))
            .map(|(id, _)| id.clone())
            .collect();
        self.by_revision(&mut live);
        let result = (|| -> Result<()> {
            let staging = staging_path(&self.index_path);
            if live.is_empty() {
                save_empty(&staging)?;
            } else {
                let mut writer = IndexContext::new();
                for (doc_id, id) in live.iter().enumerate() {
                    writer.AddDocument(
                        &self.memory_document(id, &self.items[id], doc_id as u64),
                        true,
                    );
                }
                writer.SaveIndex(&staging.to_string_lossy())?;
            }
            self.index = None;
            // Remove the delta first: a crash before publishing leaves the old
            // main index, whose missing records are then requeued as pending.
            remove_if_present(&delta_path(&self.index_path))?;
            publish_file(&staging, &self.index_path)?;
            self.reset_index_state();
            self.open_index()
        })();
        if let Err(error) = result {
            self.recover();
            return Err(error);
        }
        Ok(
            json!({"physical_documents_before": before, "physical_documents": self.physical_document_count()}),
        )
    }

    fn index_stats(&self) -> Value {
        let main = self.index.as_ref().map_or(0, IndexContext::DocumentCount);
        let active = self.active_slots.len() as u64;
        json!({
            "main_documents": main,
            "delta_documents": self.delta_documents,
            "physical_documents": main + self.delta_documents,
            "original_documents": self.original_active,
            "active_memory_documents": active,
            "inactive_memory_documents": self.indexed.len() as u64 - active,
            "pending_memory_documents": self.pending.len() as u64,
            "delta_limit": self.delta_limit,
        })
    }

    fn memory_first(&self) -> u64 {
        self.original_first + self.original_slots
    }

    #[doc(hidden)]
    pub fn context(&mut self) -> Result<&mut IndexContext> {
        if self.poisoned {
            return Err("workspace requires reopening after a persistence failure".into());
        }
        self.flush_pending()?;
        self.index
            .as_mut()
            .filter(|_| !self.poisoned)
            .ok_or_else(|| "workspace requires reopening after a persistence failure".into())
    }

    /// Currently published main+delta index without publishing pending records.
    #[doc(hidden)]
    pub fn published_context(&self) -> Result<&IndexContext> {
        self.index
            .as_ref()
            .filter(|_| !self.poisoned)
            .ok_or_else(|| "workspace requires reopening after a persistence failure".into())
    }

    #[doc(hidden)]
    pub fn physical_document_count(&self) -> u64 {
        self.index.as_ref().map_or(0, IndexContext::DocumentCount) + self.delta_documents
    }

    #[doc(hidden)]
    pub fn active_document_count(&self) -> u64 {
        self.original_active + self.active_slots.len() as u64 + self.pending.len() as u64
    }

    #[doc(hidden)]
    pub fn is_active_document(&mut self, id: u64) -> bool {
        if let Some(slot) = id.checked_sub(self.memory_first()) {
            return usize::try_from(slot)
                .ok()
                .and_then(|slot| self.indexed.get(slot))
                .is_some_and(Option::is_some);
        }
        self.index.as_ref().is_some_and(|index| {
            index.GetDocDataEntry(id).is_some() && !index.GetDocPath(id).starts_with("memory:")
        })
    }

    #[doc(hidden)]
    pub fn resolve_memory_document(&self, id: u64) -> Option<Value> {
        let slot = usize::try_from(id.checked_sub(self.memory_first())?).ok()?;
        self.indexed
            .get(slot)
            .and_then(Option::as_ref)
            .map(|key| self.sourced(&self.items[key]))
    }

    fn validate_index(index: &Value) -> Result<()> {
        if index.is_null() || index.is_boolean() {
            return Ok(());
        }
        if index
            .as_array()
            .is_some_and(|a| a.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty())))
        {
            return Ok(());
        }
        Err("index must be null, a boolean, or an array of nonempty field paths".into())
    }

    fn append(&mut self, event: &Value) -> Result<()> {
        let line = format!("{event}\n");
        let offset = self.log.stream_position()?;
        if let Err(error) = self
            .log
            .write_all(line.as_bytes())
            .and_then(|_| self.log.sync_all())
        {
            self.poisoned = true;
            return Err(error.into());
        }
        self.revision += 1;
        self.sources
            .insert(self.revision, (offset, line.len() as u64 - 1));
        Ok(())
    }

    fn memory_document(&self, id: &Identity, item: &Value, doc_id: u64) -> Document {
        let mut doc = Document {
            doc_id,
            path: self.locator(item),
            meta: "riverbrain".into(),
            ..Default::default()
        };
        if let Some(paths) = item.get("index").and_then(Value::as_array) {
            for path in paths {
                let name = path.as_str().unwrap();
                let field = match name {
                    "url" => &mut doc.url,
                    "title" => &mut doc.title,
                    "summary" => &mut doc.anchor,
                    _ => &mut doc.body,
                };
                let selection = name.replace('[', ".").replace(']', "");
                let mut text = Vec::new();
                selected_text(
                    &item["value"],
                    &if selection == "$" {
                        vec![]
                    } else {
                        selection.split('.').collect()
                    },
                    &mut text,
                );
                for part in text {
                    field.push_str(&part);
                    field.push('\n');
                }
            }
        } else {
            doc.body = item["value"].to_string();
        }
        if doc.title.is_empty() {
            doc.title = id.1.clone();
        }
        doc
    }

    fn history(&self, request: &Value) -> Result<Value> {
        let prefix = namespace(request, "namespace")?;
        let after = page(request, "after_revision", 0)? as u64;
        let limit = page(request, "limit", 50)?;
        let key = request
            .get("key")
            .map(|v| v.as_str().ok_or("key must be a string"))
            .transpose()?;
        let mut result = Vec::new();
        for line in BufReader::new(File::open(&self.log_path)?).lines() {
            if result.len() >= limit {
                break;
            }
            let line = line?;
            if line.is_empty() {
                continue;
            }
            let event: Value = serde_json::from_str(&line)?;
            if event["revision"].as_u64().unwrap() <= after {
                continue;
            }
            let item = event.get("item").unwrap_or(&event);
            let id = identity(item)?;
            if id.0.starts_with(&prefix) && key.is_none_or(|key| key == id.1) {
                result.push(event);
            }
        }
        Ok(json!(result))
    }

    pub fn execute(&mut self, request: &Value) -> Result<Value> {
        if self.poisoned {
            return Err("workspace requires reopening after a persistence failure".into());
        }
        let op = request
            .get("op")
            .and_then(Value::as_str)
            .ok_or("op must be a string")?;
        match op {
            "read_source" => {
                let locator = request
                    .get("locator")
                    .and_then(Value::as_str)
                    .ok_or("locator must be a string")?;
                Self::read_source(self.log_path.parent().unwrap(), locator)
            }
            "get" => {
                let id = identity(request)?;
                if request.get("revision").is_some() {
                    let revision = request["revision"]
                        .as_u64()
                        .filter(|r| *r > 0)
                        .ok_or("revision must be a positive integer")?;
                    let events = self.history(&json!({"namespace":id.0,"key":id.1,"after_revision":revision - 1,"limit":1}))?;
                    let event = events.as_array().unwrap().first();
                    Ok(event
                        .filter(|event| event["revision"].as_u64() == Some(revision))
                        .and_then(|event| event.get("item"))
                        .filter(|item| identity(item).is_ok_and(|found| found == id))
                        .map(|item| self.sourced(item))
                        .unwrap_or(Value::Null))
                } else {
                    Ok(self
                        .items
                        .get(&id)
                        .map(|item| self.sourced(item))
                        .unwrap_or(Value::Null))
                }
            }
            "history" => self.history(request),
            "put" => {
                let id = identity(request)?;
                let value = request
                    .get("value")
                    .filter(|v| v.is_object())
                    .ok_or("value must be a JSON object")?;
                let index = request.get("index").unwrap_or(&Value::Null);
                Self::validate_index(index)?;
                let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
                let created = self
                    .items
                    .get(&id)
                    .map_or(now, |item| item["created_at"].as_u64().unwrap());
                let item = json!({"namespace": id.0, "key": id.1, "value": value, "created_at": created, "updated_at": now, "revision": self.revision + 1, "index": index});
                self.append(&json!({"op":"put", "revision":self.revision + 1, "item":item}))?;
                self.invalidate(&id);
                self.items.insert(id.clone(), item.clone());
                if index != &Value::Bool(false) {
                    self.pending.insert(id);
                }
                Ok(self.sourced(&item))
            }
            "delete" => {
                let id = identity(request)?;
                let existed = self.items.contains_key(&id);
                if existed {
                    self.append(&json!({"op":"delete", "revision":self.revision + 1, "namespace": id.0, "key":id.1}))?;
                    self.invalidate(&id);
                    self.items.remove(&id);
                }
                Ok(json!(existed))
            }
            "search" => {
                let prefix = namespace(request, "namespace")?;
                let limit = page(request, "limit", 10)?;
                let offset = page(request, "offset", 0)?;
                let filter = request.get("filter").unwrap_or(&Value::Null);
                if !filter.is_null() {
                    matches_filter(&json!({}), filter)?;
                }
                let query = match request.get("query") {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s,
                    _ => return Err("query must be a string or null".into()),
                };
                let mut candidates: Vec<(Identity, Option<f64>)> = if query.trim().is_empty() {
                    let mut values: Vec<_> = self.items.iter().collect();
                    values.sort_by(|(a, av), (b, bv)| {
                        bv["revision"]
                            .as_u64()
                            .cmp(&av["revision"].as_u64())
                            .then_with(|| a.cmp(b))
                    });
                    values
                        .into_iter()
                        .map(|(id, _)| (id.clone(), None))
                        .collect()
                } else {
                    self.flush_pending()?;
                    if self.active_slots.is_empty() {
                        return Ok(json!([]));
                    }
                    let first = self.memory_first();
                    let count = i32::try_from(self.physical_document_count())
                        .map_err(|_| "too many indexed documents")?;
                    let index = self.index.as_mut().unwrap();
                    let mut text = String::new();
                    let mut required = vec![EvalNode::Term(TermNode::new("riverbrainM".into()))];
                    for word in query.split_whitespace() {
                        match word.strip_prefix("filter:") {
                            Some(value) => required.extend(
                                index.GetTokenizer().Tokenize(value).into_iter().map(|token| EvalNode::Term(TermNode::new(token + "M"))),
                            ),
                            None => {
                                text.push_str(word);
                                text.push(' ');
                            }
                        }
                    }
                    let mut tree =
                        index.CompileWithMode(&text, "TB", QueryCompileMode::WeakAndBigramBoostForDoc);
                    required.extend(tree.root.take());
                    tree.root = (required.len() > 1).then(|| EvalNode::And(AndNode { children: required }));
                    let mut reader = index.GetReader(tree);
                    index
                        .GetExecutor()
                        .Execute(reader.as_mut(), count)
                        .into_iter()
                        .filter_map(|hit| {
                            self.indexed
                                .get(usize::try_from(ReaderDocumentIDValue(hit.doc_id) - first).ok()?)
                                .and_then(Option::as_ref)
                                .map(|id| (id.clone(), Some(f64::from(hit.score))))
                        })
                        .collect()
                };
                candidates.sort_by(|(a, ascore), (b, bscore)| match (ascore, bscore) {
                    (Some(a_score), Some(b_score)) => {
                        b_score.total_cmp(a_score).then_with(|| a.cmp(b))
                    }
                    _ => std::cmp::Ordering::Equal,
                });
                let mut result = Vec::new();
                let mut skipped = 0;
                for (id, score) in candidates {
                    if result.len() >= limit {
                        break;
                    }
                    let item = &self.items[&id];
                    if !id.0.starts_with(&prefix)
                        || (!filter.is_null() && !matches_filter(&item["value"], filter)?)
                    {
                        continue;
                    }
                    if skipped < offset {
                        skipped += 1;
                        continue;
                    }
                    let mut found = self.sourced(item);
                    found["score"] = json!(score);
                    result.push(found);
                }
                Ok(json!(result))
            }
            "list_namespaces" => {
                let prefix = request
                    .get("prefix")
                    .map(|_| namespace(request, "prefix"))
                    .transpose()?
                    .unwrap_or_default();
                let suffix = request
                    .get("suffix")
                    .map(|_| namespace(request, "suffix"))
                    .transpose()?
                    .unwrap_or_default();
                let depth = page(request, "max_depth", usize::MAX)?;
                let limit = page(request, "limit", 100)?;
                let offset = page(request, "offset", 0)?;
                let mut namespaces = BTreeSet::new();
                for (ns, _) in self.items.keys() {
                    if prefix.len() > ns.len() || suffix.len() > ns.len() {
                        continue;
                    }
                    if !prefix.iter().zip(ns).all(|(p, v)| p == "*" || p == v)
                        || !suffix
                            .iter()
                            .rev()
                            .zip(ns.iter().rev())
                            .all(|(p, v)| p == "*" || p == v)
                    {
                        continue;
                    }
                    namespaces.insert(ns[..ns.len().min(depth)].to_vec());
                }
                Ok(json!(namespaces
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .collect::<Vec<_>>()))
            }
            "info" => Ok(
                json!({"engine":"moonshot", "records":self.items.len(), "revision":self.revision,
                    "index_path":self.index_path, "records_path":self.log_path, "index":self.index_stats()}),
            ),
            "compact" => self.compact(),
            _ => Err(format!("unsupported operation: {op}").into()),
        }
    }

    pub fn respond(&mut self, request: &Value) -> Value {
        match self.execute(request) {
            Ok(result) => json!({"ok":true,"result":result}),
            Err(error) => json!({"ok":false,"error":error.to_string()}),
        }
    }
}
