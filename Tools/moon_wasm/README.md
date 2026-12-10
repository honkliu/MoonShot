# moon_wasm — MoonShot Index Viewer

Interactive browser-based viewer for `.idx` files, powered by WebAssembly
(compiled from RustBlade).

## Build

```bash
# Install wasm-pack once
cargo install wasm-pack

# Build the WASM package
wasm-pack build --target web --release
```

From the repository root, `cmake --build build --config Debug --target moon_wasm`
builds the WASM bundle and deploys the HTML, worker, packed-record helper, and
server together under `build\x64\Debug\moon_wasm` (for the x64 configuration).

## Run

Because ES modules need HTTP (not `file://`), serve the directory:

```bash
# Viewer only: select local files in the browser
python3 serve.py

# Auto-load an existing memory index and read packed originals beside it
python3 serve.py "C:\Users\shuguanl\AppData\Local\native-browser\memory\memory.idx"
```

Then open `http://localhost:8080`.

## Usage

1. Drag & drop a `.idx` file — or click **Open .idx + records**.
2. For a memory index, select `memory.idx` **and its matching `records.jsonl`**
   together, or select `records.jsonl` later with **Add originals**. Browsers
   cannot read absolute disk paths without selection. `serve.py <index-path>`
   instead reads the original index in place and resolves packed originals
   beside it, without copying or modifying either file. Ordinary source/wiki
   files can also be selected with **Add originals**, or read via `serve.py`.
3. **Left panel** — hex view of the file; bytes coloured by section:
   - Blue = File Header, Green = Head/Leaf term table, Orange = DocData, Gray shades = IndexBlocks
4. **Right panel tabs**:
   - **File Header** — magic, version, section byte offsets
   - **Head/Leaf Terms** — hierarchical physical layout tree: Head/Leaf term table → HeadTermEntry → LeafTermBlock → LeafTermEntry → IndexEntry bytes
   - **DocData** — doc_id, importance, doc_len, original path from the index
   - **IndexBlocks** — click an IndexBlock header → expands decoded terms and highlights block bytes in hex; click a term row → highlights that term's IndexEntry bytes
   - **Search** — real MoonShot document search; results show filename, path, doc id, and score; click a result to display file content in the page
5. **Filter box** (top) — filters visible term rows only; it does not run document search

Packed `memory:records.jsonl#offset:length` locators use UTF-8 **byte** ranges;
opening a document shows only that original JSON record, not the entire log.
Text search works without an embedding service; BGE Hybrid needs that service.

Focused browser-helper tests: `node --test Tools\moon_wasm\test_packed_records.mjs`.
For end-to-end verification with a running server and Chromium CDP endpoint:
`node Tools\moon_wasm\test_browser.mjs http://127.0.0.1:8080 http://127.0.0.1:9222 <memory.idx>`.
Append `--local-only` when the server was started without an index argument.
The test selects the real files and checks search and every packed original;
it never writes to the memory directory.

If opening stalls at “Opening … with Rust cache”, check that `search_worker.js`
was deployed alongside `index.html` and `pkg`. Rebuild/redeploy all viewer assets
and reload the page; the viewer now reports this deployment failure explicitly.
