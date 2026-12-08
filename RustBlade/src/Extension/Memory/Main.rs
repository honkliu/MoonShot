use rustblade::memory::MemoryStore;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

fn respond(store: &mut MemoryStore, line: &str) -> Value {
    match serde_json::from_str(line) {
        Ok(request) => store.respond(&request),
        Err(error) => json!({"ok":false,"error":error.to_string()}),
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 1 && (args.len() != 3 || args[1] != "--listen") {
        return Err("usage: moon_memory_rs <workspace> [--listen 127.0.0.1:<port>]".into());
    }
    let mut store = MemoryStore::open(&args[0])?;
    if args.len() == 3 {
        let address: std::net::SocketAddr = args[2].parse()?;
        if address.ip() != std::net::Ipv4Addr::LOCALHOST || address.port() == 0 {
            return Err("listen address must be 127.0.0.1".into());
        }
        let listener = TcpListener::bind(address)?;
        eprintln!("Moonshot memory listening on {}", listener.local_addr()?);
        for stream in listener.incoming() {
            let mut stream = stream?;
            stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
            stream.set_write_timeout(Some(std::time::Duration::from_secs(30)))?;
            let mut line = String::new();
            let response = match BufReader::new(&stream).read_line(&mut line) {
                Ok(0) => continue,
                Ok(_) if line.ends_with('\n') => respond(&mut store, &line),
                Ok(_) => json!({"ok":false,"error":"request must end with a newline"}),
                Err(error) => json!({"ok":false,"error":error.to_string()}),
            };
            let _ = writeln!(stream, "{response}");
        }
    } else {
        for line in std::io::stdin().lock().lines() {
            writeln!(std::io::stdout().lock(), "{}", respond(&mut store, &line?))?;
        }
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
