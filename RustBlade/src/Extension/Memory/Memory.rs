use crate::block_table::{
    IndexBlockTable, IndexFileHeader, INDEX_FILE_HEADER_SIZE, PATH_PREFIX_SIDECAR_BYTES,
};
use crate::index_serializer::IndexSerializer;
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
    indexed: Vec<Identity>,
    base: Option<BaseIndex>,
    poisoned: bool,
}

struct BaseIndex {
    path: PathBuf,
    first: u64,
    slots: u64,
    active: u64,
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
            base: None,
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
        store.open_index(directory)?;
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

    fn open_index(&mut self, directory: &Path) -> Result<()> {
        let path = directory.join("memory.base.idx");
        if path == self.index_path || delta_path(&path) == self.index_path {
            return Err("index path conflicts with the memory base index".into());
        }
        if !path.exists() {
            let staging = path.with_extension("idx.staging");
            if self.index_path.exists() {
                let mut original = IndexContext::new();
                original.LoadIndex(&self.index_path.to_string_lossy())?;
                if original.HasDelta() && original.DocumentCount() != 0 {
                    original.Merge(&staging.to_string_lossy())?;
                } else {
                    let source = if original.HasDelta() {
                        delta_path(&self.index_path)
                    } else {
                        self.index_path.clone()
                    };
                    std::fs::copy(source, &staging)?;
                }
            } else {
                save_empty(&staging)?;
            }
            publish_file(&staging, &path)?;
        }
        let mut base = IndexContext::with_path_and_load_delta(None, false);
        base.LoadIndex(&path.to_string_lossy())?;
        let slots = base.DocumentCount();
        let first = base
            .RawDocData()
            .get(..4)
            .map_or(0, |id| u32::from_le_bytes(id.try_into().unwrap()) as u64);
        let active = (first..first + slots)
            .filter(|&id| {
                base.GetDocDataEntry(id).is_some() && !base.GetDocPath(id).starts_with("memory:")
            })
            .count() as u64;
        self.base = Some(BaseIndex {
            path,
            first,
            slots,
            active,
        });
        remove_if_present(&delta_path(&self.index_path))?;
        self.publish_index()
    }

    fn memory_first(&self) -> u64 {
        self.base.as_ref().map_or(0, |base| base.first + base.slots)
    }

    #[doc(hidden)]
    pub fn context(&mut self) -> Result<&mut IndexContext> {
        self.index
            .as_mut()
            .filter(|_| !self.poisoned)
            .ok_or_else(|| "workspace requires reopening after a persistence failure".into())
    }

    #[doc(hidden)]
    pub fn active_document_count(&self) -> u64 {
        self.base.as_ref().map_or(0, |base| base.active) + self.indexed.len() as u64
    }

    #[doc(hidden)]
    pub fn is_active_document(&mut self, id: u64) -> bool {
        if let Some(slot) = id.checked_sub(self.memory_first()) {
            return slot < self.indexed.len() as u64;
        }
        self.context().is_ok_and(|index| {
            index.GetDocDataEntry(id).is_some() && !index.GetDocPath(id).starts_with("memory:")
        })
    }

    #[doc(hidden)]
    pub fn resolve_memory_document(&self, id: u64) -> Option<Value> {
        let slot = usize::try_from(id.checked_sub(self.memory_first())?).ok()?;
        self.indexed
            .get(slot)
            .map(|key| self.sourced(&self.items[key]))
    }

    fn rebuild_index(&mut self) -> Result<()> {
        self.index = None;
        let base = self.base.as_ref().unwrap();
        let base_path = base.path.clone();
        let has_base = base.slots != 0;
        let first = self.memory_first();
        let mut next = IndexContext::with_path_and_load_delta(None, false);
        if has_base {
            next.LoadIndex(&base_path.to_string_lossy())?;
        }
        self.add_memory_documents(&mut next, first, !has_base);
        let mut staging = self.index_path.as_os_str().to_owned();
        staging.push(".staging");
        let staging = PathBuf::from(staging);
        if self.indexed.is_empty() {
            std::fs::copy(&base_path, &staging)?;
        } else if has_base {
            let delta = delta_path(&base_path);
            let merged = next
                .SaveIndex(&delta.to_string_lossy())
                .and_then(|()| next.Merge(&staging.to_string_lossy()));
            drop(next);
            remove_if_present(&delta)?;
            merged?;
        } else {
            next.SaveIndex(&staging.to_string_lossy())?;
        }
        publish_file(&staging, &self.index_path)?;
        let mut index = IndexContext::with_path_and_load_delta(None, false);
        index.LoadIndex(&self.index_path.to_string_lossy())?;
        index.VectorSearch(&[], 0, crate::VectorMetric::Cosine, 0);
        self.index = Some(index);
        Ok(())
    }

    fn publish_index(&mut self) -> Result<()> {
        if let Err(error) = self.rebuild_index() {
            self.poisoned = true;
            return Err(format!("cannot publish memory index; reopen workspace: {error}").into());
        }
        Ok(())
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
        self.index = None;
        Ok(())
    }

    fn add_memory_documents(&mut self, index: &mut IndexContext, first: u64, vectors: bool) {
        self.indexed.clear();
        for (id, item) in &self.items {
            if item.get("index") == Some(&Value::Bool(false)) {
                continue;
            }
            let mut text = Vec::new();
            if let Some(paths) = item.get("index").and_then(Value::as_array) {
                for path in paths {
                    let path = path.as_str().unwrap().replace('[', ".").replace(']', "");
                    selected_text(
                        &item["value"],
                        &if path == "$" {
                            vec![]
                        } else {
                            path.split('.').collect()
                        },
                        &mut text,
                    );
                }
            } else {
                text.push(item["value"].to_string());
            }
            let doc = Document {
                doc_id: first + self.indexed.len() as u64,
                path: self.locator(item),
                title: id.1.clone(),
                body: if item["index"].is_array() && !text.is_empty() {
                    text.join("\n") + "\n"
                } else {
                    text.join("\n")
                },
                ..Default::default()
            };
            index.AddDocument(&doc, vectors);
            self.indexed.push(id.clone());
        }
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
                self.items.insert(id, item.clone());
                self.publish_index()?;
                Ok(self.sourced(&item))
            }
            "delete" => {
                let id = identity(request)?;
                let existed = self.items.contains_key(&id);
                if existed {
                    self.append(&json!({"op":"delete", "revision":self.revision + 1, "namespace": id.0, "key":id.1}))?;
                    self.items.remove(&id);
                    self.publish_index()?;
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
                    if self.indexed.is_empty() {
                        return Ok(json!([]));
                    }
                    let first = self.memory_first();
                    let count = i32::try_from(self.index.as_ref().unwrap().DocumentCount())
                        .map_err(|_| "too many indexed documents")?;
                    self.index
                        .as_mut()
                        .unwrap()
                        .Enqueue(query, Vec::new(), "TB", count)
                        .Wait()
                        .into_iter()
                        .filter_map(|hit| {
                            self.indexed
                                .get(
                                    usize::try_from(
                                        ReaderDocumentIDValue(hit.doc_id).checked_sub(first)?,
                                    )
                                    .ok()?,
                                )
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
                    "index_path":self.index_path, "records_path":self.log_path}),
            ),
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
