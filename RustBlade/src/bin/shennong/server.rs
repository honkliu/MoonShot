use rustblade::memory::MemoryStore;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server};

#[path = "mcp.rs"]
mod mcp;
#[path = "search.rs"]
mod search;
use search::{document_id, SearchService};

const MAX_BODY: usize = 2 * 1024 * 1024;
// Base64 PDF attachments travel inside memory_put on /memmcp.
const MAX_MEMORY_BODY: usize = search::MAX_ATTACHMENT_BYTES / 3 * 4 + MAX_BODY;
type ApiResult<T> = Result<T, ApiError>;
type Result<T, E = Box<dyn std::error::Error>> = std::result::Result<T, E>;

#[derive(Debug)]
struct ApiError {
    status: u16,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(500, "internal_error", error.to_string())
    }
}

struct Reply {
    status: u16,
    body: Vec<u8>,
    headers: Vec<Header>,
}

impl Reply {
    fn empty(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            headers: Vec::new(),
        }
    }

    fn with(mut self, name: &str, value: impl AsRef<[u8]>) -> Self {
        self.headers
            .push(Header::from_bytes(name, value.as_ref()).unwrap());
        self
    }

    fn content(status: u16, mime: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            body: body.into(),
            ..Self::empty(status)
        }
        .with("Content-Type", mime)
    }

    fn json(status: u16, value: Value) -> Self {
        Self::content(status, "application/json; charset=utf-8", value.to_string())
    }

    fn mcp(status: u16, value: Value) -> Self {
        Self::content(status, "application/json", value.to_string())
    }

    fn error_with_id(error: ApiError, id: String) -> Self {
        Self::json(
            error.status,
            json!({"request_id":id, "error":{"code":error.code,"message":error.message}}),
        )
    }

    fn api_error(error: ApiError) -> Self {
        Self::error_with_id(error, request_id())
    }

    fn not_found() -> Self {
        Self::api_error(ApiError::new(404, "not_found", "endpoint not found"))
    }

    fn internal() -> Self {
        Self::json(500, json!({"error":"request processing failed"}))
    }

    fn redirect() -> Self {
        Self::empty(302).with("Location", "/ui/")
    }

    fn file(req: &Request, mime: &str, data: Vec<u8>) -> Self {
        if let Some(ranges) = request_ranges(req) {
            if ranges.is_empty() {
                return Self::content(200, mime, data);
            }
            if let Some(ranges) = resolve_ranges(ranges, data.len()) {
                return ranged_file(ranges, mime, &data);
            }
        }
        Self::empty(416).with("Content-Type", mime)
    }

    fn send(mut self, request: Request) {
        if self.status == 404 {
            let error = Self::not_found();
            self.body = error.body;
            self.headers.retain(|h| !h.field.equiv("Content-Type"));
            self.headers.extend(error.headers);
        }
        if (200..206).contains(&self.status) {
            if let Some(ranges) = request_ranges(&request) {
                if !ranges.is_empty() && resolve_ranges(ranges, self.body.len()).is_none() {
                    self.status = 416;
                    self.body.clear();
                }
            }
        }
        if request.method() == &Method::Head {
            self = self.with("Accept-Ranges", "bytes");
        }
        let mime = self
            .headers
            .iter()
            .find(|h| h.field.equiv("Content-Type"))
            .map_or("", |h| h.value.as_str());
        if !self.body.is_empty()
            && header(&request, "Accept-Encoding").contains("br")
            && (mime.starts_with("text/") && mime != "text/event-stream"
                || matches!(
                    mime,
                    "image/svg+xml"
                        | "application/javascript"
                        | "application/json"
                        | "application/xml"
                        | "application/protobuf"
                        | "application/xhtml+xml"
                ))
        {
            let mut input = self.body.as_slice();
            let mut output = Vec::new();
            let params = brotli::enc::BrotliEncoderParams {
                quality: 11,
                lgwin: 22,
                ..Default::default()
            };
            if brotli::BrotliCompress(&mut input, &mut output, &params).is_ok() {
                self.body = output;
                self = self.with("Content-Encoding", "br");
            }
        }
        let reply = self.with("Cache-Control", "no-store");
        let len = reply.body.len();
        let response = Response::new(
            reply.status.into(),
            reply.headers,
            Cursor::new(reply.body),
            Some(len),
            None,
        );
        let _ = request.respond(response);
    }
}

type ByteRange = (Option<usize>, Option<usize>);

fn request_ranges(req: &Request) -> Option<Vec<ByteRange>> {
    let Some(header) = req.headers().iter().find(|h| h.field.equiv("Range")) else {
        return Some(Vec::new());
    };
    let number = |value: &str| {
        if value.is_empty() {
            Some(None)
        } else if value.bytes().all(|b| b.is_ascii_digit()) {
            value
                .parse::<i64>()
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .map(Some)
        } else {
            None
        }
    };
    header
        .value
        .as_str()
        .strip_prefix("bytes=")?
        .split(',')
        .map(|spec| {
            let (start, end) = spec.trim().split_once('-')?;
            let (start, end) = (number(start)?, number(end)?);
            if (start.is_none() && end.is_none()) || start.zip(end).is_some_and(|(a, b)| a > b) {
                return None;
            }
            Some((start, end))
        })
        .collect()
}

fn resolve_ranges(requested: Vec<ByteRange>, size: usize) -> Option<Vec<(usize, usize)>> {
    let last = size.checked_sub(1)?;
    let mut ranges = Vec::<(usize, usize)>::new();
    let mut overlaps = 0;
    for (i, range) in requested.into_iter().enumerate() {
        if i == 1024 {
            return None;
        }
        let (start, end) = match range {
            (None, suffix) => (size.checked_sub(suffix?)?, last),
            (Some(start), end) => (start, last.min(end.unwrap_or(last))),
        };
        if start > end {
            return None;
        }
        if ranges.iter().any(|&(a, b)| start <= b && end >= a) {
            overlaps += 1;
        }
        if overlaps > 2 {
            return None;
        }
        ranges.push((start, end));
    }
    ranges.sort_unstable_by_key(|&(start, _)| start);
    let mut coalesced = Vec::<(usize, usize)>::new();
    for (start, end) in ranges {
        if let Some((a, b)) = coalesced.last_mut() {
            if start <= *b + 1 && (start, end) != (*a, *b) {
                *b = (*b).max(end);
                continue;
            }
        }
        coalesced.push((start, end));
    }
    Some(coalesced)
}

fn ranged_file(coalesced: Vec<(usize, usize)>, mime: &str, data: &[u8]) -> Reply {
    let size = data.len();
    if let [(start, end)] = coalesced.as_slice() {
        return Reply::content(206, mime, data[*start..=*end].to_vec())
            .with("Content-Range", format!("bytes {start}-{end}/{size}"));
    }
    let boundary = format!("shennong-{}", request_id());
    let mut body = Vec::new();
    for (start, end) in coalesced {
        write!(body,"--{boundary}\r\nContent-Type: {mime}\r\nContent-Range: bytes {start}-{end}/{size}\r\n\r\n").unwrap();
        body.extend_from_slice(&data[start..=end]);
        body.extend_from_slice(b"\r\n");
    }
    write!(body, "--{boundary}--\r\n").unwrap();
    Reply::content(
        206,
        &format!("multipart/byteranges; boundary={boundary}"),
        body,
    )
}

fn request_id() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn header<'a>(req: &'a Request, name: &str) -> &'a str {
    req.headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map_or("", |h| h.value.as_str())
}

fn decode(text: &str, query: bool) -> String {
    let mut output = Vec::new();
    let mut remaining = text.as_bytes();
    fn hex(n: u8) -> Option<u8> {
        match n {
            b'0'..=b'9' => Some(n - b'0'),
            b'a'..=b'f' => Some(n - b'a' + 10),
            b'A'..=b'F' => Some(n - b'A' + 10),
            _ => None,
        }
    }
    while let Some((&byte, rest)) = remaining.split_first() {
        if byte == b'%' && rest.len() >= 2 {
            if let (Some(a), Some(b)) = (hex(rest[0]), hex(rest[1])) {
                output.push(a * 16 + b);
                remaining = &rest[2..];
                continue;
            }
        }
        output.push(if query && byte == b'+' { b' ' } else { byte });
        remaining = rest;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn params(query: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    for pair in query.split('&').filter(|s| !s.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        values
            .entry(decode(key, true))
            .or_insert_with(|| decode(value, true));
    }
    values
}

struct Options {
    listen: String,
    port: u16,
    index: PathBuf,
    ui: Option<PathBuf>,
    wiki: Option<PathBuf>,
    bge_host: Ipv4Addr,
    bge_port: u16,
    discovery: Option<PathBuf>,
    token: String,
    stdin_owner: bool,
}

fn home() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .unwrap_or_else(|| "C:/Users/Default".into())
            .into()
    } else {
        std::env::var_os("HOME")
            .unwrap_or_else(|| "/tmp".into())
            .into()
    }
}

fn expand(path: &str) -> PathBuf {
    if path == "~" {
        home()
    } else if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        home().join(rest)
    } else {
        path.into()
    }
}

impl Options {
    fn parse() -> Result<Option<Self>> {
        let mut options = Self {
            listen: "127.0.0.1".into(),
            port: 9000,
            index: home().join("moon.idx"),
            ui: None,
            wiki: None,
            bge_host: Ipv4Addr::LOCALHOST,
            bge_port: 8765,
            discovery: None,
            token: String::new(),
            stdin_owner: false,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let mut next = || {
                args.next()
                    .ok_or_else(|| format!("unknown or incomplete argument: {arg}"))
            };
            let port = |value: String, allow_zero| {
                value
                    .trim_start_matches(|ch: char| ch.is_ascii_whitespace())
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| allow_zero || p != 0)
                    .ok_or_else(|| format!("invalid {arg} value"))
            };
            match arg.as_str() {
                "--listen" => options.listen = next()?,
                "--port" => options.port = port(next()?, true)?,
                "--index" => options.index = expand(&next()?),
                "--ui" => options.ui = Some(expand(&next()?)),
                "--wiki-data" => options.wiki = Some(expand(&next()?)),
                "--service-file" => options.discovery = Some(expand(&next()?)),
                "--token" => {
                    options.token = next()?;
                    if options.token.len() < 32
                        || !options
                            .token
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    {
                        return Err("--token requires at least 32 URL-safe characters".into());
                    }
                }
                "--exit-on-stdin-close" => options.stdin_owner = true,
                "--bge-host" | "--gbe-host" => {
                    options.bge_host = next()?
                        .parse()
                        .map_err(|_| "--bge-host must be a numeric IPv4 address")?
                }
                "--bge-port" | "--gbe-port" => options.bge_port = port(next()?, false)?,
                "-h" | "--help" => {
                    println!("usage: shennong [--listen 127.0.0.1] [--port 9000] [--index ~/moon.idx] [--ui <web-directory>] [--wiki-data <wikiextractor-root>] [--service-file <discovery-json>] [--token <bearer-token>] [--exit-on-stdin-close] [--bge-host 127.0.0.1] [--bge-port 8765]");
                    return Ok(None);
                }
                _ => return Err(format!("unknown or incomplete argument: {arg}").into()),
            }
        }
        if options.discovery.is_some() && options.token.is_empty() {
            return Err("--service-file requires --token".into());
        }
        if options.discovery.is_some() && options.listen != "127.0.0.1" {
            return Err("managed service discovery requires --listen 127.0.0.1".into());
        }
        Ok(Some(options))
    }
}

struct State {
    service: Mutex<SearchService>,
    search_mcp: Mutex<mcp::Endpoint>,
    memory_mcp: Mutex<mcp::Endpoint>,
    ui: Option<PathBuf>,
    token: String,
}

impl State {
    fn access(&self, req: &Request, path: &str, query: &HashMap<String, String>) -> Option<Reply> {
        let origin = header(req, "Origin");
        let host = header(req, "Host");
        if !origin.is_empty()
            && origin != format!("http://{host}")
            && origin != format!("https://{host}")
        {
            return Some(Reply::json(403, json!({"error":"origin is not allowed"})));
        }
        if self.token.is_empty() {
            return None;
        }
        let cookie = format!("shennong_token_{}={}", &self.token[..16], self.token);
        if path == "/" && query.get("token") == Some(&self.token) {
            return Some(
                Reply::redirect()
                    .with(
                        "Set-Cookie",
                        format!("{cookie}; HttpOnly; SameSite=Lax; Path=/"),
                    )
                    .with("Referrer-Policy", "no-referrer"),
            );
        }
        if header(req, "Authorization") == format!("Bearer {}", self.token)
            || header(req, "Cookie")
                .split(';')
                .any(|c| c.trim_start_matches(' ') == cookie)
        {
            return None;
        }
        Some(
            Reply::json(401, json!({"error":"authentication required"}))
                .with("WWW-Authenticate", "Bearer"),
        )
    }

    fn handle(&self, req: &mut Request) -> Reply {
        if request_ranges(req).is_none() {
            return Reply::empty(416);
        }
        let (path, query) = req.url().split_once('?').unwrap_or((req.url(), ""));
        let path = decode(path, false);
        let query = params(query);
        if let Some(reply) = self.access(req, &path, &query) {
            return reply;
        }
        let max_body = if path == "/memmcp" { MAX_MEMORY_BODY } else { MAX_BODY };
        if req.body_length().is_some_and(|size| size > max_body) {
            return Reply::empty(413);
        }
        let mut body = Vec::new();
        if req.method() == &Method::Post {
            if req
                .as_reader()
                .take((max_body + 1) as u64)
                .read_to_end(&mut body)
                .is_err()
            {
                return Reply::empty(400);
            }
            if body.len() > max_body {
                return Reply::empty(413);
            }
        }
        match (req.method(), path.as_str()) {
            (Method::Get | Method::Head, "/" | "/ui") => Reply::redirect(),
            (Method::Get | Method::Head, "/v1/health/live") => {
                Reply::json(200, json!({"status":"alive"}))
            }
            (Method::Get | Method::Head, "/v1/health/ready") => self
                .service
                .lock()
                .unwrap()
                .ready()
                .map_or_else(|_| Reply::internal(), |v| Reply::json(200, v)),
            (Method::Post, "/v1/search") => {
                let id = request_id();
                let value = match serde_json::from_slice(&body) {
                    Ok(value) => value,
                    Err(_) => {
                        return Reply::error_with_id(
                            ApiError::new(400, "invalid_json", "request body is not valid JSON"),
                            id,
                        )
                    }
                };
                self.service.lock().unwrap().search(&value).map_or_else(
                    |e| route_error(e, id, "search failed"),
                    |v| Reply::json(200, v),
                )
            }
            (_, "/mcp" | "/memmcp") => {
                let memory = path == "/memmcp";
                let endpoint = if memory {
                    &self.memory_mcp
                } else {
                    &self.search_mcp
                };
                endpoint
                    .lock()
                    .unwrap()
                    .handle(req, &body, |name, mut args| {
                        let mut service = self.service.lock().unwrap();
                        if memory {
                            return service.memory_tool(name, args);
                        }
                        let result = match name {
                            "index_info" => service.ready(),
                            "read_document" => document_id(args["document_id"].as_str().unwrap())
                                .and_then(|id| {
                                    service.document(id, args["source"].as_str().unwrap_or(""))
                                }),
                            _ => {
                                if args.get("mode").is_none() {
                                    args["mode"] = json!("text");
                                }
                                service.search(&args)
                            }
                        };
                        result.map_err(|e| e.message)
                    })
            }
            (Method::Get | Method::Head, path) if path.starts_with("/ui/") => {
                self.asset(req, &path[4..])
            }
            (Method::Get | Method::Head, path) if path.starts_with("/v1/documents/") => {
                let segment = &path["/v1/documents/".len()..];
                if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
                    return Reply::not_found();
                }
                let id = request_id();
                let result = document_id(segment).and_then(|n| {
                    self.service
                        .lock()
                        .unwrap()
                        .document(n, query.get("source").map_or("", String::as_str))
                });
                match result {
                    Ok(value)
                        if query.get("raw").is_some_and(|v| v == "1")
                            && matches!(value["kind"].as_str(), Some("file" | "memory")) =>
                    {
                        Reply::content(
                            200,
                            "text/plain; charset=utf-8",
                            value["content"].as_str().unwrap(),
                        )
                    }
                    Ok(value) => Reply::json(200, value),
                    Err(error) => route_error(error, id, "document retrieval failed"),
                }
            }
            (Method::Get | Method::Head, path) if path.starts_with("/v1/memory/attachments/") => {
                let Some((id, name)) = attachment_parts(&path["/v1/memory/attachments/".len()..])
                else {
                    return Reply::not_found();
                };
                match self.service.lock().unwrap().attachment(id, name) {
                    Ok(data) => Reply::file(req, "application/pdf", data)
                        .with("X-Content-Type-Options", "nosniff"),
                    Err(e) => Reply::api_error(e),
                }
            }
            _ => Reply::not_found(),
        }
    }

    fn asset(&self, req: &Request, name: &str) -> Reply {
        let name = if name.is_empty() { "index.html" } else { name };
        let data = if let Some(root) = &self.ui {
            root.join(name)
                .canonicalize()
                .ok()
                .filter(|p| p.starts_with(root) && p.is_file())
                .and_then(|p| fs::read(p).ok())
        } else {
            match name {
                "index.html" => {
                    Some(include_bytes!("../../../../Service/web/index.html").as_slice())
                }
                "app.js" => Some(include_bytes!("../../../../Service/web/app.js").as_slice()),
                "style.css" => Some(include_bytes!("../../../../Service/web/style.css").as_slice()),
                "preview.css" => {
                    Some(include_bytes!("../../../../Service/web/preview.css").as_slice())
                }
                _ => None,
            }
            .map(<[u8]>::to_vec)
        };
        let Some(data) = data else {
            return Reply::api_error(ApiError::new(404, "not_found", "UI asset not found"));
        };
        let mime = match Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("")
        {
            "html" => "text/html; charset=utf-8",
            "js" => "text/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            "json" => "application/json",
            "svg" => "image/svg+xml",
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "ico" => "image/x-icon",
            "wasm" => "application/wasm",
            "woff" => "font/woff",
            "woff2" => "font/woff2",
            _ => "application/octet-stream",
        };
        Reply::file(req, mime, data)
    }
}

fn route_error(mut error: ApiError, id: String, internal_message: &str) -> Reply {
    if error.status == 500 {
        eprintln!("request {id} failed: {}", error.message);
        error.message = internal_message.to_owned();
    }
    Reply::error_with_id(error, id)
}

fn attachment_parts(path: &str) -> Option<(&str, &str)> {
    let (id, name) = path.split_once('/')?;
    let part = name.strip_prefix("part-")?.strip_suffix(".pdf")?;
    (id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && part.len() == 2
        && part.bytes().all(|b| b.is_ascii_digit()))
    .then_some((id, name))
}

fn canonical_index(path: &Path) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    if path.exists() {
        return path.canonicalize();
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid index path"))?;
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    Ok(parent.canonicalize()?.join(name))
}

fn publish_service_file(options: &Options, index: &Path, port: u16) -> Result<()> {
    let Some(path) = &options.discovery else {
        return Ok(());
    };
    let mut staging = path.as_os_str().to_owned();
    staging.push(".tmp");
    let staging = PathBuf::from(staging);
    let mut file = OpenOptions::new();
    file.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.mode(0o600);
    }
    let mut file = file.open(&staging)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    writeln!(
        file,
        "{}",
        json!({"version":1,"url":format!("http://{}:{port}",options.listen),
        "index_path":index,"token":options.token,"pid":std::process::id()})
    )?;
    file.flush()?;
    drop(file);
    fs::rename(staging, path)?;
    Ok(())
}

pub(super) fn run() -> Result<()> {
    let Some(options) = Options::parse()? else {
        return Ok(());
    };
    let index = canonical_index(&options.index)?;
    let records = if index.file_name().is_some_and(|name| name == "memory.idx") {
        index.parent().unwrap().to_owned()
    } else {
        let mut name = index.as_os_str().to_owned();
        name.push(".records");
        name.into()
    };
    let directory = |path: &Path, label| {
        path.canonicalize()
            .ok()
            .filter(|p| p.is_dir())
            .ok_or_else(|| format!("{label}: {}", path.display()))
    };
    let wiki = options
        .wiki
        .as_deref()
        .map(|path| directory(path, "wiki data root is not a directory"))
        .transpose()?;
    let sibling_ui = std::env::current_exe()?.with_file_name("web");
    let ui = options
        .ui
        .as_deref()
        .or_else(|| sibling_ui.is_dir().then_some(sibling_ui.as_path()))
        .map(|path| directory(path, "failed to mount web UI directory"))
        .transpose()?;
    println!(
        "ShenNong HTTP service starting\nIndex: {}\nListen: {}:{}",
        index.display(),
        options.listen,
        options.port
    );
    let memory = MemoryStore::open_service(&records, index.clone())?;
    let state = Arc::new(State {
        service: Mutex::new(SearchService {
            index_path: index.clone(),
            records,
            wiki,
            bge: (options.bge_host, options.bge_port),
            memory,
        }),
        search_mcp: Mutex::new(mcp::Endpoint::new(false)),
        memory_mcp: Mutex::new(mcp::Endpoint::new(true)),
        ui,
        token: options.token.clone(),
    });
    let server =
        Arc::new(Server::http((options.listen.as_str(), options.port)).map_err(|e| e.to_string())?);
    let port = server.server_addr().to_ip().unwrap().port();
    publish_service_file(&options, &index, port)?;
    println!(
        "Search UI: http://localhost:{port}/ui/\nReady: http://localhost:{port}/v1/health/ready"
    );
    io::stdout().flush()?;
    let stop = Arc::new(AtomicBool::new(false));
    if options.stdin_owner {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            stop.store(true, Ordering::Release);
        });
    }
    let workers: Vec<_> = (0..thread::available_parallelism()
        .map_or(8, usize::from)
        .saturating_sub(1)
        .max(8))
        .map(|_| {
            let (server, state, stop) =
                (Arc::clone(&server), Arc::clone(&state), Arc::clone(&stop));
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match server.recv_timeout(Duration::from_millis(100)) {
                        Ok(Some(mut request)) => {
                            let reply = state.handle(&mut request);
                            reply.send(request);
                        }
                        Ok(None) => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            })
        })
        .collect();
    for worker in workers {
        worker.join().map_err(|_| "HTTP worker failed")??;
    }
    Ok(())
}
