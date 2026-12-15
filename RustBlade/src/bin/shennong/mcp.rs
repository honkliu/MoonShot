use super::{header, Reply};
use serde_json::{json, Value};
use tiny_http::{Method, Request};

// Stateless streamable HTTP MCP: no Mcp-Session-Id, every POST stands alone.
pub(super) struct Endpoint {
    tools: Vec<Value>,
}

fn error(status: u16, id: &Value, code: i32, message: impl Into<String>) -> Reply {
    Reply::mcp(
        status,
        json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.into()}}),
    )
}

impl Endpoint {
    pub fn new(memory: bool) -> Self {
        Self {
            tools: if memory {
                memory_tools()
            } else {
                search_tools()
            },
        }
    }

    pub fn handle(
        &self,
        req: &Request,
        body: &[u8],
        call: impl FnOnce(&str, Value) -> Result<Value, String>,
    ) -> Reply {
        let method = req.method();
        if matches!(method, Method::Get | Method::Delete) {
            return Reply::api_error(super::ApiError::new(
                405,
                "method_not_allowed",
                "method not allowed",
            ))
            .with("Allow", "POST");
        }
        if *method != Method::Post {
            return Reply::not_found();
        }
        let empty = json!({});
        if !header(req, "Content-Type").starts_with("application/json") {
            return error(415, &Value::Null, -32600, "Content-Type must be application/json");
        }
        let body_json: Value = match serde_json::from_slice(body) {
            Ok(body) => body,
            Err(_) => return error(400, &Value::Null, -32700, "Parse error"),
        };
        let has_id = body_json.get("id").is_some();
        let id = &body_json["id"];
        if body_json["jsonrpc"] != "2.0"
            || !body_json["method"].is_string()
            || (has_id && !id.is_string() && !id.is_i64() && !id.is_u64())
        {
            return error(400, &Value::Null, -32600, "Invalid Request");
        }
        let rpc = body_json["method"].as_str().unwrap();
        let params = body_json.get("params").unwrap_or(&empty);
        if !params.is_object() {
            return error(200, id, -32602, "params must be an object");
        }
        if rpc == "initialize" {
            if !has_id
                || !params["protocolVersion"].is_string()
                || !params["capabilities"].is_object()
                || !params["clientInfo"].is_object()
            {
                return error(200, id, -32602, "Invalid initialize parameters");
            }
            let protocol = match params["protocolVersion"].as_str().unwrap() {
                version @ ("2025-06-18" | "2025-11-25") => version,
                _ => "2025-03-26",
            };
            return Reply::mcp(200,json!({"jsonrpc":"2.0","id":id,"result":{
                "protocolVersion":protocol,"capabilities":{"tools":{}},"serverInfo":{"name":"shennong","version":"1.0"}
            }}));
        }
        if !has_id {
            return Reply::empty(202);
        }
        let result = match rpc {
            "ping" => empty.clone(),
            "tools/list" => json!({"tools":self.tools}),
            "tools/call" => {
                let Some(name) = params["name"].as_str() else {
                    return error(200, id, -32602, "Tool name must be a string");
                };
                let Some(tool) = self.tools.iter().find(|tool| tool["name"] == name) else {
                    return error(200, id, -32602, format!("Unknown tool: {name}"));
                };
                let args = params.get("arguments").unwrap_or(&empty);
                if !validate(args, &tool["inputSchema"]) {
                    return error(200, id, -32602, "Arguments do not match tool inputSchema");
                }
                match call(name, args.clone()) {
                    Ok(value) => {
                        json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":{"result":value},"isError":false})
                    }
                    Err(message) => {
                        json!({"content":[{"type":"text","text":message}],"isError":true})
                    }
                }
            }
            _ => return error(200, id, -32601, "Method not found"),
        };
        Reply::mcp(200, json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
}

fn validate(value: &Value, schema: &Value) -> bool {
    if let Some(kind) = schema["type"].as_str() {
        let matches = match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            _ => false,
        };
        if !matches {
            return false;
        }
    }
    if let Some(options) = schema["enum"].as_array() {
        if !options.contains(value) {
            return false;
        }
    }
    if let Some(options) = schema["oneOf"].as_array() {
        if options
            .iter()
            .filter(|option| validate(value, option))
            .count()
            != 1
        {
            return false;
        }
    }
    if let Some(number) = value.as_f64() {
        if schema["minimum"].as_f64().is_some_and(|min| number < min)
            || schema["maximum"].as_f64().is_some_and(|max| number > max)
        {
            return false;
        }
    }
    if let Some(text) = value.as_str() {
        if text.len() < schema["minLength"].as_u64().unwrap_or(0) as usize {
            return false;
        }
    }
    if let Some(array) = value.as_array() {
        if array.len() < schema["minItems"].as_u64().unwrap_or(0) as usize
            || (schema.get("items").is_some()
                && !array.iter().all(|item| validate(item, &schema["items"])))
        {
            return false;
        }
    }
    if let (Some(object), Some(properties)) = (value.as_object(), schema["properties"].as_object())
    {
        for (key, item) in object {
            if let Some(property) = properties.get(key) {
                if !validate(item, property) {
                    return false;
                }
            } else if schema["additionalProperties"] == false {
                return false;
            }
        }
        if schema["required"].as_array().is_some_and(|required| {
            required
                .iter()
                .any(|key| !object.contains_key(key.as_str().unwrap()))
        }) {
            return false;
        }
    }
    true
}

fn tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    read_only: bool,
) -> Value {
    json!({"name":name,"description":description,
        "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
        "annotations":{"readOnlyHint":read_only,"destructiveHint":!read_only,"openWorldHint":false}})
}

fn search_tools() -> Vec<Value> {
    vec![
        tool("search","Search this index using text, vector, or hybrid retrieval. Read originals with read_document using the returned document_id and source. Text query syntax: words (most should match), OR, -word or NOT word to exclude, title:/body:/url:/anchor:/meta: to pick a field, meta:riverbrain to boost memory records, filter:riverbrain to return only memory records, -meta:riverbrain to exclude them.",json!({
            "mode":{"type":"string","enum":["text","vector","hybrid"],"default":"text"},"query":{"type":"string"},
            "vector":{"type":"array","minItems":1,"items":{"type":"number"}},
            "fields":{"type":"array","minItems":1,"items":{"type":"string","enum":["anchor","url","title","body","meta"]}},
            "offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":100},
            "ef_search":{"type":"integer","minimum":1,"maximum":1000000}
        }),&[],true),
        tool("read_document","Read an indexed original document. Supply source from the search hit to retain the correct original across index updates.",
            json!({"document_id":{"type":"string","minLength":1},"source":{"type":"string"}}),&["document_id"],true),
        tool("index_info","Get index metadata, document count, vector availability, and embedding configuration.",json!({}),&[],true),
    ]
}

fn memory_tools() -> Vec<Value> {
    let text = json!({"type":"string","minLength":1});
    let number = json!({"type":"integer","minimum":0});
    let scope = |mut props: Value| {
        props["namespace"] = json!({"type":"array","minItems":1,"items":text,"default":["memory"]});
        props
    };
    vec![
        tool("memory_put","Store a keyed JSON record and publish its searchable revision. Earlier originals are retained. Optional PDF attachments are stored as files under attachment_id, not in the record.",
            scope(json!({"key":text,"value":{"type":"object"},"index":{"oneOf":[{"type":"boolean"},{"type":"array","items":text}]},
                "attachment_id":text,
                "attachments":{"type":"array","minItems":1,"items":{"type":"object",
                    "properties":{"name":text,"data":text},"required":["name","data"],"additionalProperties":false}}})),&["key","value"],false),
        tool("memory_get","Get a keyed record, optionally at a historical revision.",
            scope(json!({"key":text,"revision":{"type":"integer","minimum":1}})),&["key"],true),
        tool("memory_search","Search records in a namespace. Omit query to list recent records. Returns original source locators. The query uses the search syntax and only matches memory records; filter:X additionally requires the meta tag X.",
            scope(json!({"query":{"type":"string"},"filter":{"type":"object"},"limit":number,"offset":number})),&[],true),
        tool("memory_read","Read an original record revision using its packed source locator.",
            scope(json!({"locator":text})),&["locator"],true),
        tool("memory_history","Read revision events, including deletions, in a namespace.",
            scope(json!({"key":text,"after_revision":number,"limit":number})),&[],true),
        tool("memory_delete","Remove a key from active retrieval, preserving its original revision history.",
            scope(json!({"key":text})),&["key"],false),
        tool("memory_info","Get record count, revision, and persistent index and original-log paths.",scope(json!({})),&[],true),
    ]
}
