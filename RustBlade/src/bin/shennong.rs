//! Native Rust Shennong service.

#[cfg(not(target_arch = "wasm32"))]
#[path = "shennong/server.rs"]
mod server;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    if let Err(error) = server::run() {
        eprintln!("shennong: {error}");
        std::process::exit(1);
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {}
