use super::{request_id, ApiError, ApiResult};
use rustblade::eval_expression::{AndNode, EvalNode, TermNode};
use rustblade::tokenizer::Tokenizer;
use rustblade::{index_reader::ReaderDocumentIDValue, memory::MemoryStore, QueryCompileMode};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_EMBED_TEXT: usize = 65536;
const MAX_DOCUMENT: u64 = 1024 * 1024;
pub(super) const MAX_ATTACHMENT_BYTES: usize = 64 * 1024 * 1024;

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let padding = if text.ends_with("==") {
        2
    } else if text.ends_with('=') {
        1
    } else {
        0
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (i, quad) in bytes.chunks(4).enumerate() {
        let mut bits = 0;
        for (j, &c) in quad.iter().enumerate() {
            let pad = i * 4 + j >= bytes.len() - padding;
            bits = bits << 6 | if pad { 0 } else { value(c)? };
        }
        out.extend_from_slice(&[(bits >> 16) as u8, (bits >> 8) as u8, bits as u8]);
    }
    out.truncate(out.len() - padding);
    Some(out)
}

pub(super) struct SearchService {
    pub index_path: PathBuf,
    pub records: PathBuf,
    pub wiki: Option<PathBuf>,
    pub bge: (Ipv4Addr, u16),
    pub memory: MemoryStore,
}

fn invalid(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(422, code, message)
}

fn read_size(body: &Value, name: &str, default: usize, min: usize, max: usize) -> ApiResult<usize> {
    let Some(value) = body.get(name) else {
        return Ok(default);
    };
    if !value.is_u64() && !value.is_i64() {
        return Err(invalid(
            "invalid_pagination",
            format!("{name} must be an integer"),
        ));
    }
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (*n >= min) && (*n <= max))
        .ok_or_else(|| invalid("invalid_pagination", format!("{name} is out of range")))
}

fn fields(body: &Value) -> ApiResult<String> {
    let Some(fields) = body.get("fields") else {
        return Ok("AUTB".into());
    };
    let fields = fields
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| invalid("invalid_fields", "fields must be a non-empty array"))?;
    let mut streams = String::new();
    for field in fields {
        let field = field
            .as_str()
            .ok_or_else(|| invalid("invalid_fields", "every field must be a string"))?;
        let stream = match field {
            "anchor" => 'A',
            "url" => 'U',
            "title" => 'T',
            "body" => 'B',
            "meta" => 'M',
            _ => {
                return Err(invalid(
                    "invalid_fields",
                    format!("unknown search field: {field}"),
                ))
            }
        };
        if !streams.contains(stream) {
            streams.push(stream);
        }
    }
    Ok(streams)
}

fn vector(body: &Value) -> ApiResult<Vec<f32>> {
    let Some(vector) = body.get("vector") else {
        return Ok(vec![]);
    };
    vector
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| invalid("invalid_vector", "vector must be a non-empty array"))?
        .iter()
        .map(|value| {
            let n = value.as_f64().ok_or_else(|| {
                invalid("invalid_vector", "every vector component must be numeric")
            })?;
            if !n.is_finite() || n.abs() > f32::MAX as f64 {
                return Err(invalid(
                    "invalid_vector",
                    "every vector component must be finite",
                ));
            }
            Ok(n as f32)
        })
        .collect()
}

fn embed(text: &str, address: SocketAddr) -> io::Result<Vec<f32>> {
    let timeout = Duration::from_secs(2);
    let deadline = Instant::now() + timeout;
    let mut stream = TcpStream::connect_timeout(&address, timeout)?;
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or(io::ErrorKind::TimedOut)
    };
    let mut payload = (text.len() as u32).to_le_bytes().to_vec();
    payload.extend_from_slice(text.as_bytes());
    let mut sent = 0;
    while sent < payload.len() {
        stream.set_write_timeout(Some(remaining()?))?;
        match stream.write(&payload[sent..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => sent += count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    let mut read = |mut data: &mut [u8]| -> io::Result<()> {
        while !data.is_empty() {
            stream.set_read_timeout(Some(remaining()?))?;
            match stream.read(data) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(size) => data = &mut data[size..],
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    };
    let mut dim = [0; 4];
    read(&mut dim)?;
    let mut encoded = [0; rustblade::block_table::DOC_VECTOR_DIM];
    if u32::from_le_bytes(dim) as usize != encoded.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    read(&mut encoded)?;
    Ok(encoded
        .into_iter()
        .map(|v| v as i8 as f32 / 128.0)
        .collect())
}

fn optional(text: &str) -> Option<&str> {
    (!text.is_empty()).then_some(text)
}

pub(super) fn document_id(text: &str) -> ApiResult<u64> {
    let invalid = || {
        ApiError::new(
            400,
            "invalid_document_id",
            "document ID must be an unsigned integer",
        )
    };
    let text = text.trim_start_matches(|ch: char| ch.is_ascii_whitespace());
    if let Some(magnitude) = text.strip_prefix('-') {
        return magnitude
            .parse::<u64>()
            .map(u64::wrapping_neg)
            .map_err(|_| invalid());
    }
    text.parse().map_err(|_| invalid())
}

impl SearchService {
    pub fn ready(&mut self) -> ApiResult<Value> {
        let documents = self.memory.active_document_count();
        let ctx = self
            .memory
            .published_context()
            .map_err(ApiError::internal)?;
        Ok(json!({
            "status":"ready", "index":self.index_path, "documents":documents, "avg_doc_len":ctx.AvgDocLen(),
            "vector_count":ctx.VectorCount(), "vector_dim":ctx.VectorDimension(), "wiki_data_configured":self.wiki.is_some(),
            "embedding":{"configured":true,"host":self.bge.0.to_string(),"port":self.bge.1}
        }))
    }

    pub fn search(&mut self, body: &Value) -> ApiResult<Value> {
        let object = body.as_object().ok_or_else(|| {
            ApiError::new(400, "invalid_request", "request body must be a JSON object")
        })?;
        for key in object.keys() {
            if ![
                "mode",
                "query",
                "vector",
                "fields",
                "offset",
                "limit",
                "ef_search",
            ]
            .contains(&key.as_str())
            {
                return Err(ApiError::new(
                    400,
                    "unknown_property",
                    format!("unknown request property: {key}"),
                ));
            }
        }
        let mode = body["mode"]
            .as_str()
            .filter(|s| ["text", "vector", "hybrid"].contains(s))
            .ok_or_else(|| invalid("invalid_mode", "mode must be text, vector, or hybrid"))?;
        if mode != "text" {
            return Err(ApiError::new(
                503,
                "vector_search_disabled",
                "vector and hybrid search are disabled",
            ));
        }
        let query = match body.get("query") {
            Some(query) => query
                .as_str()
                .ok_or_else(|| invalid("invalid_query", "query must be a string"))?,
            None => "",
        };
        let mut vector = vector(body)?;
        let offset = read_size(
            body,
            "offset",
            0,
            0,
            (self.memory.active_document_count() as usize).saturating_sub(1),
        )?;
        let limit = read_size(body, "limit", 20, 1, 100)?;
        let needed = offset + limit + 1;
        let mut ef = 0;
        let streams = match mode {
            "text" => {
                if query.is_empty() || !vector.is_empty() {
                    return Err(invalid(
                        "invalid_text_request",
                        "text mode requires query and rejects vector",
                    ));
                }
                if body.get("ef_search").is_some() {
                    return Err(invalid(
                        "invalid_text_request",
                        "ef_search is only valid in vector mode",
                    ));
                }
                fields(body)?
            }
            "vector" => {
                if query.is_empty() == vector.is_empty() {
                    return Err(invalid(
                        "invalid_vector_request",
                        "vector mode requires exactly one of query or vector",
                    ));
                }
                if body.get("fields").is_some() {
                    return Err(invalid(
                        "invalid_vector_request",
                        "fields are not valid in vector mode",
                    ));
                }
                ef = read_size(body, "ef_search", 200.max(needed), 1, 1_000_000)?;
                if ef < needed {
                    return Err(invalid(
                        "invalid_ef_search",
                        "ef_search must cover the requested result window",
                    ));
                }
                "AUTB".into()
            }
            _ => {
                if query.is_empty() {
                    return Err(invalid(
                        "invalid_hybrid_request",
                        "hybrid mode requires query",
                    ));
                }
                if body.get("ef_search").is_some() {
                    return Err(invalid(
                        "invalid_hybrid_request",
                        "ef_search does not affect current hybrid retrieval",
                    ));
                }
                fields(body)?
            }
        };
        let started = Instant::now();
        if mode != "text" && vector.is_empty() {
            if query.len() > MAX_EMBED_TEXT {
                return Err(invalid(
                    "query_too_long",
                    "query is too large for embedding",
                ));
            }
            vector = embed(query, self.bge.into()).map_err(|_| {
                ApiError::new(
                    503,
                    "embedding_unavailable",
                    "query embedding is unavailable",
                )
            })?;
        }
        let ctx = self.memory.context().map_err(ApiError::internal)?;
        if !vector.is_empty() {
            let dimension = ctx.VectorDimension();
            if dimension > 0 && vector.len() != dimension {
                return Err(invalid(
                    "invalid_vector_dimension",
                    format!(
                        "expected {dimension} dimensions but received {}",
                        vector.len()
                    ),
                ));
            }
            let magnitude: f64 = vector.iter().map(|&v| (v as f64) * (v as f64)).sum();
            if magnitude <= 0.0 || !magnitude.is_finite() {
                return Err(invalid(
                    "invalid_vector",
                    "vector must have a finite non-zero magnitude",
                ));
            }
            if dimension == 0 || (mode == "vector" && ctx.VectorCount() == 0) {
                return Err(ApiError::new(
                    503,
                    "vector_search_unavailable",
                    "the loaded index has no vector index",
                ));
            }
        }
        let count = self.memory.physical_document_count() as usize;
        let mut window = count.min(needed);
        let ctx = self.memory.context().map_err(ApiError::internal)?;
        let mut text = String::new();
        let mut required = Vec::new();
        for word in (if mode == "vector" { "" } else { query }).split_whitespace() {
            match word.strip_prefix("filter:") {
                Some(value) => required.extend(
                    ctx.GetTokenizer().Tokenize(value).into_iter().map(|token| EvalNode::Term(TermNode::new(token + "M"))),
                ),
                None => {
                    text.push_str(word);
                    text.push(' ');
                }
            }
        }
        let mut tree = ctx
            .GetCompiler()
            .CompileWithMode(&text, &streams, QueryCompileMode::WeakAndBigramBoostForDoc);
        if !required.is_empty() {
            required.extend(tree.root.take());
            tree.root = Some(EvalNode::And(AndNode { children: required }));
        }
        tree.vector_query = vector;
        let hits = loop {
            let top = i32::try_from(window).map_err(|_| {
                invalid(
                    "result_window_too_large",
                    "requested result window is too large",
                )
            })?;
            tree.vector_ef_search = if mode == "vector" { ef.max(window) } else { ef };
            let vector_query = (tree.HasTextQuery() && tree.HasVectorQuery()).then(|| tree.vector_query.clone());
            let ctx = self.memory.context().map_err(ApiError::internal)?;
            let mut reader = ctx.GetReader(tree.clone());
            let mut hits = ctx
                .GetExecutor()
                .ExecuteWithVector(reader.as_mut(), top, vector_query.as_deref());
            let returned = hits.len();
            hits.retain(|hit| {
                self.memory
                    .is_active_document(ReaderDocumentIDValue(hit.doc_id))
            });
            if hits.len() >= needed || returned < window || window >= count {
                break hits;
            }
            window = count.min(window.saturating_add(window.max(1)));
        };
        let has_more = hits.len() > offset + limit;
        let mut results = Vec::new();
        for (rank, hit) in hits.into_iter().enumerate().skip(offset).take(limit) {
            let id = ReaderDocumentIDValue(hit.doc_id);
            let path = self
                .memory
                .context()
                .map_err(ApiError::internal)?
                .GetDocPath(id);
            let (mut kind, mut title, mut external, mut url) =
                (None, Value::Null, Value::Null, Value::Null);
            if path.starts_with("memory:") {
                if let Some(item) = self.memory.resolve_memory_document(id) {
                    kind = Some("memory");
                    title = match item["value"]["title"].as_str() {
                        Some(text) if !text.is_empty() => json!(text),
                        _ => item["key"].clone(),
                    };
                    url = json!(item["value"]["url"].as_str().and_then(optional));
                }
            } else if path.starts_with("wiki:") {
                kind = Some("wiki");
                if let Ok(record) = self.wiki_document(&path) {
                    title = json!(optional(record["title"].as_str().unwrap()));
                    external = json!(optional(record["external_id"].as_str().unwrap()));
                    url = json!(optional(record["url"].as_str().unwrap()));
                }
            }
            results.push(json!({"rank":rank+1,"document_id":id.to_string(),"score":hit.score,
                "path":optional(&path),"source":optional(&path),"kind":kind,"title":title,"external_id":external,"url":url}));
        }
        Ok(
            json!({"request_id":request_id(),"mode":mode,"took_ms":started.elapsed().as_secs_f64()*1000.0,
            "offset":offset,"limit":limit,"returned":results.len(),"has_more":has_more,
            "next_offset":has_more.then_some(offset+results.len()),"results":results}),
        )
    }

    pub fn memory_tool(&mut self, name: &str, mut args: Value) -> Result<Value, String> {
        let attachments = if name == "memory_put" {
            self.put_attachments(&mut args)?
        } else {
            None
        };
        args["op"] = json!(match name {
            "memory_read" => "read_source",
            _ => name.strip_prefix("memory_").unwrap(),
        });
        if args.get("namespace").is_none() {
            args["namespace"] = json!(["memory"]);
        }
        let result = self.memory.execute(&args).map_err(|error| {
            if let Some(folder) = &attachments {
                let _ = fs::remove_dir_all(folder);
            }
            error.to_string()
        })?;
        if name == "memory_read" && result["namespace"] != args["namespace"] {
            return Err("source is outside requested namespace".into());
        }
        Ok(result)
    }

    // Writes the PDFs to attachments/<attachment_id>/ before the record that links to them.
    // Returns the new directory so a failed put can remove it.
    fn put_attachments(&self, args: &mut Value) -> Result<Option<PathBuf>, String> {
        let Some(object) = args.as_object_mut() else {
            return Ok(None);
        };
        let (id, items) = match (object.remove("attachment_id"), object.remove("attachments")) {
            (None, None) => return Ok(None),
            (Some(Value::String(id)), Some(Value::Array(items))) => (id, items),
            _ => return Err("attachment_id and attachments must be supplied together".into()),
        };
        if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err("attachment_id must be 32 lowercase hexadecimal characters".into());
        }
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let mut total = 0;
        for item in items {
            let name = item["name"].as_str().unwrap_or("").to_owned();
            let b = name.as_bytes();
            if !(b.len() == 11
                && name.starts_with("part-")
                && name.ends_with(".pdf")
                && b[5].is_ascii_digit()
                && b[6].is_ascii_digit())
            {
                return Err("attachment name must be part-NN.pdf".into());
            }
            if files.iter().any(|(existing, _)| *existing == name) {
                return Err("attachment names must be unique".into());
            }
            let data = decode_base64(item["data"].as_str().unwrap_or(""))
                .ok_or("attachment data must be base64")?;
            total += data.len();
            if total > MAX_ATTACHMENT_BYTES {
                return Err("attachments exceed 64 MiB".into());
            }
            if !data.windows(5).take(1024).any(|window| window == b"%PDF-") {
                return Err("attachment is not a PDF".into());
            }
            files.push((name, data));
        }
        let directory = self
            .records
            .canonicalize()
            .map_err(|_| "memory directory is unavailable")?;
        let root = directory.join("attachments");
        match fs::create_dir(&root) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err("attachment directory is unavailable".into()),
        }
        if root.canonicalize().ok().as_ref() != Some(&root) {
            return Err("attachment directory is unavailable".into());
        }
        let folder = root.join(&id);
        match fs::create_dir(&folder) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err("attachment_id already exists".into())
            }
            Err(_) => return Err("attachment directory could not be created".into()),
        }
        for (name, data) in &files {
            if fs::write(folder.join(name), data).is_err() {
                let _ = fs::remove_dir_all(&folder);
                return Err("attachment could not be written".into());
            }
        }
        Ok(Some(folder))
    }

    pub fn document(&mut self, id: u64, source: &str) -> ApiResult<Value> {
        let preview = |item: Value| {
            json!({"document_id":id.to_string(),"kind":"memory","title":item["key"],
            "content_type":"application/json; charset=utf-8","content":serde_json::to_string_pretty(&item).unwrap(),"truncated":false})
        };
        if source.starts_with("memory:") {
            return MemoryStore::read_source(&self.records, source)
                .map(preview)
                .map_err(ApiError::internal);
        }
        let path = if self.memory.is_active_document(id) {
            self.memory
                .context()
                .map_err(ApiError::internal)?
                .GetDocPath(id)
        } else {
            String::new()
        };
        if !source.is_empty() && source != path {
            return Err(ApiError::new(
                409,
                "document_changed",
                "document changed; search again",
            ));
        }
        if path.is_empty() {
            return Err(ApiError::new(
                404,
                "document_not_found",
                "document was not found",
            ));
        }
        if path.starts_with("memory:") {
            return self
                .memory
                .resolve_memory_document(id)
                .map(preview)
                .ok_or_else(|| ApiError::new(404, "document_not_found", "document was not found"));
        }
        if path.starts_with("wiki:") {
            let mut doc = self.wiki_document(&path)?;
            doc["document_id"] = json!(id.to_string());
            return Ok(doc);
        }
        if path.starts_with("http://") || path.starts_with("https://") {
            return Ok(json!({"document_id":id.to_string(),"kind":"url","url":path}));
        }
        let meta = fs::metadata(&path)
            .ok()
            .filter(|m| m.is_file())
            .ok_or_else(|| {
                ApiError::new(404, "document_not_found", "document file is unavailable")
            })?;
        let mut data = Vec::new();
        File::open(&path)
            .map_err(|_| ApiError::new(403, "document_unreadable", "document file cannot be read"))?
            .take(MAX_DOCUMENT)
            .read_to_end(&mut data)
            .map_err(ApiError::internal)?;
        if data.contains(&0) {
            return Err(ApiError::new(
                415,
                "unsupported_document_type",
                "document is not a text file",
            ));
        }
        let ext = Path::new(&path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mime = match ext.as_str() {
            "md" | "markdown" => "text/markdown; charset=utf-8",
            "html" | "htm" => "text/html; charset=utf-8",
            _ => "text/plain; charset=utf-8",
        };
        Ok(
            json!({"document_id":id.to_string(),"kind":"file","path":path,"content_type":mime,
            "content":String::from_utf8_lossy(&data),"truncated":meta.len()>MAX_DOCUMENT}),
        )
    }

    fn wiki_document(&self, locator: &str) -> ApiResult<Value> {
        let root = self.wiki.as_ref().ok_or_else(|| {
            ApiError::new(
                503,
                "wiki_data_unconfigured",
                "wiki data root is not configured",
            )
        })?;
        let invalid = || {
            ApiError::new(
                404,
                "document_not_found",
                "wiki document locator is invalid",
            )
        };
        let (relative, range) = locator
            .strip_prefix("wiki:")
            .and_then(|s| s.rsplit_once('#'))
            .ok_or_else(invalid)?;
        let (offset, length) = range.split_once(':').ok_or_else(invalid)?;
        let decimal = |s: &str| {
            if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
                s.parse::<u64>().ok()
            } else {
                None
            }
        };
        let offset = decimal(offset).ok_or_else(invalid)?;
        let length = decimal(length).filter(|n| *n != 0).ok_or_else(invalid)?;
        if relative.is_empty()
            || relative.starts_with('/')
            || relative.contains(['\\', ':'])
            || relative.split('/').any(|p| p == "." || p == "..")
        {
            return Err(invalid());
        }
        let unavailable = || {
            ApiError::new(
                404,
                "document_not_found",
                "wiki document shard is unavailable",
            )
        };
        let file = root
            .join(relative)
            .canonicalize()
            .ok()
            .filter(|p| p.starts_with(root) && p.is_file())
            .ok_or_else(unavailable)?;
        let size = fs::metadata(&file).map_err(|_| unavailable())?.len();
        if offset > size || length > size - offset || length > isize::MAX as u64 {
            return Err(ApiError::new(
                404,
                "document_not_found",
                "wiki document locator is out of bounds",
            ));
        }
        let mut file = File::open(file).map_err(|_| {
            ApiError::new(
                403,
                "document_unreadable",
                "wiki document shard cannot be read",
            )
        })?;
        let mut data = Vec::new();
        file.seek(SeekFrom::Start(offset))
            .and_then(|_| file.take(length).read_to_end(&mut data))
            .ok()
            .filter(|&count| count as u64 == length)
            .ok_or_else(|| {
                ApiError::new(
                    404,
                    "document_not_found",
                    "wiki document record is incomplete",
                )
            })?;
        let invalid = || {
            ApiError::new(
                415,
                "invalid_wiki_document",
                "wiki document record is invalid",
            )
        };
        let record: Value = serde_json::from_slice(&data).map_err(|_| invalid())?;
        let identifier = |key: &str| {
            record[key]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    (record[key].is_i64() || record[key].is_u64()).then(|| record[key].to_string())
                })
                .ok_or_else(invalid)
        };
        let field = |key: &str| record[key].as_str().ok_or_else(invalid);
        Ok(
            json!({"kind":"wiki","external_id":identifier("id")?,"revision_id":identifier("revid")?,
            "title":field("title")?,"url":field("url")?,"content":field("text")?}),
        )
    }

    pub fn attachment(&self, id: &str, name: &str) -> ApiResult<Vec<u8>> {
        let missing = || ApiError::new(404, "not_found", "PDF attachment not found");
        let root = self
            .records
            .canonicalize()
            .map_err(|_| missing())?
            .join("attachments");
        let expected = root.join(id).join(name);
        if root.canonicalize().ok().as_ref() != Some(&root)
            || expected.canonicalize().ok().as_ref() != Some(&expected)
            || !expected.is_file()
        {
            return Err(missing());
        }
        let file = File::open(expected).map_err(|_| missing())?;
        let size = file.metadata().map_err(|_| missing())?.len();
        if size > 64 * 1024 * 1024 {
            return Err(missing());
        }
        let mut data = vec![0; size as usize];
        file.take(size)
            .read_exact(&mut data)
            .map_err(|_| missing())?;
        if !data.windows(5).take(1024).any(|window| window == b"%PDF-") {
            return Err(missing());
        }
        Ok(data)
    }
}
