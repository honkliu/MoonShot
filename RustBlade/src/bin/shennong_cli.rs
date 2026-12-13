use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

struct Options {
    host: String,
    port: u16,
    mode: String,
    limit: usize,
}

fn number_prefix(input: &str) -> &str {
    let input = input.trim_start();
    let sign = usize::from(input.starts_with(['+', '-']));
    let digits = input[sign..].bytes().take_while(u8::is_ascii_digit).count();
    &input[..sign + digits]
}

fn options() -> Result<Option<Options>, String> {
    let mut host = "127.0.0.1".to_owned();
    let mut port = "9000".to_owned();
    let mut mode = "text".to_owned();
    let mut limit = "20".to_owned();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let target = match arg.as_str() {
            "--host" => &mut host,
            "--port" => &mut port,
            "--mode" => &mut mode,
            "--limit" => &mut limit,
            "--help" | "-h" => {
                println!("usage: shennong_cli [--host 127.0.0.1] [--port 9000] [--mode text|vector|hybrid] [--limit 20]");
                return Ok(None);
            }
            _ => return Err(format!("unknown or incomplete argument: {arg}")),
        };
        *target = args
            .next()
            .ok_or_else(|| format!("unknown or incomplete argument: {arg}"))?;
    }
    let port = number_prefix(&port)
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .ok_or("port is out of range")?;
    if !matches!(mode.as_str(), "text" | "vector" | "hybrid") {
        return Err("mode must be text, vector, or hybrid".into());
    }
    let limit = number_prefix(&limit)
        .parse()
        .ok()
        .filter(|n| (1..=100).contains(n))
        .ok_or("limit must be between 1 and 100")?;
    Ok(Some(Options {
        host,
        port,
        mode,
        limit,
    }))
}

#[derive(Deserialize)]
struct Hit {
    rank: usize,
    document_id: String,
    path: Option<String>,
    score: Option<f64>,
}

#[derive(Deserialize)]
struct Search {
    results: Vec<Hit>,
    returned: usize,
    took_ms: f64,
    has_more: bool,
}

struct Client {
    url: String,
    agent: ureq::Agent,
}

impl Client {
    fn request(
        &self,
        path: &str,
        body: Option<Value>,
    ) -> Result<Result<String, String>, Box<dyn std::error::Error>> {
        let url = format!("{}{path}", self.url);
        let response = match body {
            None => self.agent.get(url).call(),
            Some(value) => self
                .agent
                .post(url)
                .header("Content-Type", "application/json")
                .send(value.to_string()),
        };
        let mut response = match response {
            Ok(response) => response,
            Err(err) => {
                return Ok(Err(match err {
                    ureq::Error::Timeout(_) => "ConnectionTimeout",
                    ureq::Error::Io(ref io) if io.kind() == io::ErrorKind::ConnectionRefused => {
                        "Connection"
                    }
                    ureq::Error::Io(_) => "Read",
                    _ => "Unknown",
                }
                .into()))
            }
        };
        let status = response.status();
        let body = response
            .body_mut()
            .with_config()
            .limit(u64::MAX)
            .read_to_string()?;
        if status.as_u16() != 200 {
            let message = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
            return Ok(Err(message));
        }
        Ok(Ok(body))
    }
}

fn line() -> io::Result<Option<String>> {
    let mut value = String::new();
    if io::stdin().read_line(&mut value)? == 0 {
        return Ok(None);
    }
    if value.ends_with('\n') {
        value.pop();
    }
    #[cfg(windows)]
    if value.ends_with('\r') {
        value.pop();
    }
    Ok(Some(value))
}

fn page(text: &str) -> io::Result<()> {
    let mut lines = text.split_terminator('\n').peekable();
    let mut count = 0usize;
    while let Some(value) = lines.next() {
        println!("{value}");
        count += 1;
        if count.is_multiple_of(20) && lines.peek().is_some() {
            print!("-- More -- (Enter to continue, q to stop) ");
            io::stdout().flush()?;
            if matches!(line()?.as_deref(), Some("q" | "Q")) {
                break;
            }
        }
    }
    Ok(())
}

fn render_markdown(text: &str) -> bool {
    #[cfg(windows)]
    let pager = "more.com";
    #[cfg(not(windows))]
    let pager = {
        let Some(pager) = ["less", "more"].into_iter().find(|pager| {
            Command::new("sh")
                .args(["-c", "command -v \"$1\"", "sh", pager])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }) else {
            return false;
        };
        pager
    };
    let Ok(mut renderer) = Command::new("glow")
        .args(["-p", "-"])
        .env("PAGER", pager)
        .stdin(Stdio::piped())
        .spawn()
    else {
        return false;
    };
    let wrote = renderer
        .stdin
        .take()
        .is_some_and(|mut pipe| pipe.write_all(text.as_bytes()).is_ok());
    renderer.wait().is_ok_and(|status| status.success()) && wrote
}

fn show_document(client: &Client, hit: &Hit) -> Result<(), Box<dyn std::error::Error>> {
    let body = match client.request(&format!("/v1/documents/{}", hit.document_id), None)? {
        Ok(body) => serde_json::from_str::<Value>(&body)?,
        Err(error) => {
            println!("document failed: {error}");
            return Ok(());
        }
    };
    if body["kind"] == "url" {
        println!("{}", body["url"].as_str().ok_or("missing document URL")?);
        return Ok(());
    }
    let text = body["content"].as_str().ok_or("missing document content")?;
    if body["content_type"]
        .as_str()
        .unwrap_or("text/plain")
        .starts_with("text/markdown")
    {
        if !render_markdown(text) {
            println!("[Rendered Markdown unavailable; showing paged source]");
            page(text)?;
        }
    } else {
        page(text)?;
    }
    if body["truncated"] == true {
        println!("[preview truncated]");
    }
    Ok(())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let Some(options) = options()? else {
        return Ok(());
    };
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(2)))
        .timeout_recv_response(Some(Duration::from_secs(10)))
        .timeout_recv_body(Some(Duration::from_secs(10)))
        .build();
    let authority = if options.host.contains(':') && !options.host.starts_with('[') {
        format!("[{}]", options.host)
    } else {
        options.host.clone()
    };
    let client = Client {
        url: format!("http://{authority}:{}", options.port),
        agent: config.into(),
    };
    let ready = client
        .request("/v1/health/ready", None)?
        .map_err(|error| format!("Shennong is unavailable: {error}"))?;
    let ready: Value = serde_json::from_str(&ready)?;
    println!("Shennong search \u{2014} {} document(s) at http://{}:{}\nMode: {}\nType a query, @N to show a result, /n for more, /h for help, or /q to quit.",
        ready["documents"], options.host, options.port, options.mode);
    let mut query = String::new();
    let mut hits: Vec<Hit> = Vec::new();
    let mut more = false;
    loop {
        print!("> ");
        io::stdout().flush()?;
        let Some(input) = line()? else { break };
        let offset = match input.as_str() {
            "" => continue,
            "/q" => break,
            "/h" => {
                println!("query  Search\n@N     Show result N\n/n     Next page\n/q     Quit");
                continue;
            }
            "/n" if query.is_empty() || !more => {
                println!("no more results");
                continue;
            }
            "/n" => hits.len(),
            input if input.starts_with('@') => {
                let hit = input[1..]
                    .trim_start()
                    .parse::<usize>()
                    .ok()
                    .and_then(|rank| rank.checked_sub(1))
                    .and_then(|index| hits.get(index));
                if let Some(hit) = hit {
                    show_document(&client, hit)?;
                } else {
                    println!("usage: @N for a result from the latest page");
                }
                continue;
            }
            _ => {
                query = input;
                hits.clear();
                0
            }
        };
        let reply = client.request(
            "/v1/search",
            Some(json!({
                "query": query, "mode": options.mode, "offset": offset, "limit": options.limit
            })),
        )?;
        let reply: Search = match reply {
            Ok(body) => serde_json::from_str(&body)?,
            Err(error) => {
                println!("search failed: {error}");
                continue;
            }
        };
        println!("{} result(s), {:.2} ms", reply.returned, reply.took_ms);
        for hit in &reply.results {
            println!(
                "{} {:.2} {}",
                hit.rank,
                hit.score.unwrap_or_default(),
                hit.path
                    .as_deref()
                    .filter(|path| !path.is_empty())
                    .unwrap_or("[unknown]")
            );
        }
        hits.extend(reply.results);
        more = reply.has_more;
        if more {
            println!("Type /n for more results.");
        }
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("shennong_cli: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
