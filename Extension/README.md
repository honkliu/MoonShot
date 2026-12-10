# Moonshot memory extensions

One memory contract, implemented by both Moonshot engines:

| Component | Location |
| --- | --- |
| C++ core and executable | `Extension\Memory` |
| Rust core and executable | `RustBlade\src\Extension\Memory` |
| LangGraph `BaseStore` adapter | `Extension\LangGraph` |
| In-process Python binding | `RustBlade\src\Extension\LangGraph` |
| DeepSeek Harness plugin and TypeScript client | `Extension\DeepSeek` |
| In-process Node binding | `RustBlade\src\Extension\DeepSeek` |

Python and Node call the Rust memory library in-process by supplying a directory.
The Python wheel and npm archive bundle their native library; normal use needs no
executable, subprocess, socket, or running service. C++ and Rust callers use their
native libraries directly. Both adapters retain optional stdio/TCP connections
to either engine for applications that explicitly choose external deployment.
No model or embedding service is required. Retrieval is Moonshot lexical search,
not automatic embedding RAG.

## Build

Build the Python and Node packages from the repository root. Source builds require
Rust/Cargo and the platform's native linker; Python also requires Python >=3.10,
and the Node package requires Node >=24. Native build tools are not needed when
installing a previously built package for the matching platform.

```powershell
python -m pip install -e .\Extension\LangGraph
npm --prefix .\Extension\DeepSeek ci
npm --prefix .\Extension\DeepSeek run build
```

The Python package uses PyO3/maturin with the Python >=3.10 stable ABI. The Node
package uses napi-rs/Node-API, running memory requests on libuv worker threads
rather than blocking JavaScript execution. Neither adapter implements a second
memory engine: both bind `rustblade::memory::MemoryStore` directly. Python releases
the GIL during native operations. Each store serializes calls and releases its
workspace lock on close; use a context manager or close it on application shutdown.

To distribute the bindings, build a Python wheel with
`python -m pip wheel .\Extension\LangGraph --no-deps --wheel-dir .\build\memory-packages`,
or run `npm pack .\Extension\DeepSeek` for the Node archive (which builds
the native addon before packing). Build artifacts for each target OS/architecture;
these commands do not publish packages or download platform builds at runtime.

Only applications opting into a standalone executable need these additional steps,
using the repository's existing native dependencies for C++:

```powershell
cmake -S . -B build
cmake --build build --config Release --target moon_memory
cargo build --manifest-path .\RustBlade\Cargo.toml --release --bin moon_memory_rs
```

The C++ executable is `build\x64\Release\moon_memory.exe` on Windows x64.
Cargo produces `target\release\moon_memory_rs.exe`. The CMake `rustblade` target
also copies the Rust executable alongside the other native applications.
`MOONSHOT_BUILD_EXTENSIONS` defaults on for a top-level CMake build and off when
Moonshot is embedded with `add_subdirectory`; enable it to use `MoonShot::Memory`.

## One Moonshot-owned directory

Library integration and MCP both take the same directory:

```text
personal\
  memory.idx
  records.jsonl
  memory.lock
```

Moonshot owns both the packed original documents (`records.jsonl`) and the native
search index (`memory.idx`), analogous to its Wikipedia source corpus and index.
These are persistent memory, not an adapter-side temporary store. River retains
its own conversations; memory records can reference them without copying an
entire conversation. Callers use explicit put/get/search/read/delete operations;
they do not manage caches, temporary indexing state, or flush/reindex steps.

A successful mutation durably stores the original event and publishes its native
index before returning. Opening the directory repairs a missing/outdated index
from Moonshot's owned originals. `info` reports both paths. Index publication uses
an internal staging file and atomic replacement, never a second memory store.

Inspect the index with `moon`:

```powershell
.\build\x64\Release\moon.exe -idx Q:\memory\personal\memory.idx -i
```

Use the debugger read-only and close its reader before further writes on Windows.
After a search, `@1`, `@2`, and so on display the original packed records. Both the
C++ and Rust debuggers resolve memory locators against `records.jsonl` beside the
loaded index, independently of the current working directory. They use the same
read-only source resolver as their memory library; no writer lock is acquired.

The WASM viewer also opens the same index and its original packed records. Build
`moon_wasm`, then start its server with the actual index path:

```powershell
cd .\build\x64\Debug\moon_wasm
python3 serve.py "C:\Users\you\AppData\Local\native-browser\memory\memory.idx"
```

Alternatively, use the browser's file picker to select both `memory.idx` and
`records.jsonl` together. The index supplies search results; the companion file
supplies their original contents. The browser does not need a memory writer.

## MCP server

Installing the Python package also installs the stdio MCP server. Its only
required argument is the Moonshot-owned directory; it embeds the same native
library rather than starting a backend executable:

```powershell
moonshot-memory-mcp Q:\memory\personal
```

For an MCP host, configure:

```json
{
  "mcpServers": {
    "moonshot-memory": {
      "command": "moonshot-memory-mcp",
      "args": ["Q:\\memory\\personal"]
    }
  }
}
```

The tools are `memory_put`, `memory_get`, `memory_search`, `memory_read`,
`memory_history`, `memory_delete`, and `memory_info`. The host fixes the namespace
(default `['memory']`; optionally pass `--namespace users personal`). Tool
arguments cannot override it, including when reading another record's locator.
Successful tool results contain one JSON text block and structured content
`{"result": value}`. Invalid requests produce MCP tool errors, not protocol output
on stdout. Diagnostics go to stderr. This stdio MCP transport is distinct from
the optional native JSON-line daemon below.

Search hits include a `source` with a relative packed filename, byte `offset`,
byte `length`, and a stable locator such as `memory:records.jsonl#1234:280`.
`memory_read(locator)` returns the original record at that range, including its
original value and revision even after update/delete. It only resolves Moonshot's
owned record file, not arbitrary filesystem paths. Direct clients expose the
same operation through `MemoryClient.read_document(locator)` in Python or
`client.readDocument(locator)` in Node, and native `read_source` requests.
LangGraph's standard `Item` shape is unchanged; native source descriptors are
available through `store.client.request(...)`, with `store.read_document(locator)`
for reading the original document.

## Optional shared service

Choose either engine, not both against the same directory simultaneously:

```powershell
.\build\x64\Release\moon_memory.exe Q:\memory\personal --listen 127.0.0.1:7432
# Alternative implementation, with the same workspace and wire format:
.\target\release\moon_memory_rs.exe Q:\memory\personal --listen 127.0.0.1:7432
```

The daemon owns the workspace and serializes requests from all clients. It binds
only IPv4 loopback; this is a local service, not an authenticated hosted API.
Without `--listen`, the executable reads requests from stdin and writes responses
to stdout. Diagnostics go to stderr. Do not start a separate stdio process per
agent against the same workspace: an OS file lock rejects concurrent writers.

## LangGraph

```python
from moonshot_memory import MoonshotStore

with MoonshotStore(directory=r"Q:\memory\personal") as store:
    store.put(("users", "personal"), "atlas", {
        "text": "Save Atlas summaries under Q:\\Atlas\\Summaries.",
        "source": {"conversation_id": "c_7", "message_id": "r_101"},
    })
    matches = store.search(("users", "personal"), query="Atlas summaries")
    original = store.get(("users", "personal"), matches[0].key)
    # Supply this same store to builder.compile(store=store).
```

Pass the same store to your existing `builder.compile(store=store)`; graph nodes
using `store.put/get/search/delete` do not need a different API. Keep the store
open throughout graph use. Existing backend records are not automatically imported.

Only if you explicitly need an external backend, select one of these alternatives:

```python
store = MoonshotStore(address=("127.0.0.1", 7432))
# Or own a separate process:
store = MoonshotStore(command=[
    r"Q:\gitroot\Moonshot\target\release\moon_memory_rs.exe",
    r"Q:\memory\personal",
])
# Use as a context manager or call store.close().
```

The adapter implements synchronous and asynchronous `BaseStore` operations,
namespace listing, metadata filters, pagination, and per-item indexing choices.
`index=False` excludes a record from lexical search but preserves exact reads and
unqueried listings. A field list selects value fields; keys remain searchable as
titles. Field paths support dotted nesting, array indices, and `[*]` expansion.
TTL is unsupported and explicitly rejected. Batches run in input order;
they are not atomic transactions. This is a long-term store, not a LangGraph
checkpointer or replacement for graph execution state.

## DeepSeek Harness

The plugin targets the published Harness SDK `0.2.3-alpha.3` and Cordis
`4.2.0-alpha.2`. Build the package, add it as a local dependency to the Harness
application, then register it in a composition that already provides `tools`:

```typescript
import * as moonshotMemory from '@moonshot/dsh-memory';

await ctx.plugin(moonshotMemory, {
  directory: 'Q:\\memory\\personal',
  namespace: ['users', 'personal'],
});
```

This loads the bundled native addon into Node; it does not start a child process.
The standalone client likewise accepts `new MemoryClient({ directory })`.
Optionally replace `directory` with `address: { host: '127.0.0.1', port: 7432 }`
or `command: [executable, workspace]` when external deployment is intentional.
Exactly one of `directory`, `address`, or `command` must be supplied.
The host chooses the namespace; model arguments cannot change it. Use a separate
plugin scope/configuration for each memory owner. Namespace prefixes organize
records; they are not an authentication boundary between local service clients.
Do not open the same directory independently from Python and Node at the same
time: each in-process store owns its workspace lock. A shared daemon is an option
only when several processes deliberately need concurrent access to one workspace.

The plugin registers `memory_put`, `memory_get`, `memory_search`, `memory_read`,
`memory_history`, and `memory_delete` with canonical JSON outputs. The Harness
owns argument validation, model tool discovery, execution policy, and rendering.
Plugin disposal unregisters tools and closes an owned process, but does not stop
a shared daemon. Memory calls respect pre-cancellation and settle in-flight
requests before reporting cancellation; an acknowledged write is not rolled back.

The model chooses when and what to remember. This plugin does not automatically
extract facts, copy every Session event, replace the Session log, or replace
compaction. Those policies can be layered over the same store separately.

## Native API and protocol

C++ exposes `moonshot::memory::MemoryStore` in `Memory.h`, through
`MoonShot::Memory`. Rust exposes `rustblade::memory::MemoryStore`.
Both accept the same JSON requests through `Execute` / `execute`.

Each wire request and response is one UTF-8 JSON line. Stdio accepts multiple
requests per process. TCP accepts one newline-terminated request per connection:

```json
{"op":"put","namespace":["users","personal"],"key":"atlas","value":{"text":"Save Atlas summaries under Q:\\Atlas\\Summaries."}}
{"op":"search","namespace":["users","personal"],"query":"Atlas summaries","limit":10,"offset":0}
{"op":"get","namespace":["users","personal"],"key":"atlas"}
{"op":"history","namespace":["users","personal"],"key":"atlas","after_revision":0,"limit":50}
{"op":"get","namespace":["users","personal"],"key":"atlas","revision":1}
{"op":"read_source","locator":"memory:records.jsonl#1234:280"}
{"op":"delete","namespace":["users","personal"],"key":"atlas"}
{"op":"list_namespaces","prefix":["users"],"suffix":["*"],"max_depth":2,"limit":100,"offset":0}
{"op":"info"}
```

Responses are `{"ok":true,"result":...}` or `{"ok":false,"error":"..."}`.
Items contain `namespace`, `key`, `value`, `created_at`, `updated_at`, `revision`,
`index`, and a packed-document `source` descriptor. Timestamps are Unix milliseconds. Search adds `score`; unqueried
listings use null scores and newest-revision-first order. Queries use Moonshot's
query syntax over title/body streams. Namespace and value filters apply before
pagination, not after a capped candidate shortlist. Filters support equality and
`$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`, `$in`, `$nin` on top-level value fields.

## Canonical persistence and boundaries

`records.jsonl` is the canonical append-only log. Both engines read and append
the same put/delete event structure; switching executable requires no conversion.
Each event has a monotonically increasing workspace revision. Writes flush to
durable storage before success is returned. Replay rejects corrupt committed
events and removes only an incomplete, non-newline-terminated trailing write.
After a persistence failure, reopen the workspace before issuing more requests.

Updates preserve creation time and retain old revisions. `history` reads original
events; continue using the last returned revision as `after_revision`. A revision
read retrieves the original value even after update/deletion. Delete removes a
record from active reads/search; it is **not physical erasure** of the source log.

The store replays Moonshot's packed originals at open and loads a matching native
index, rebuilding it when missing or outdated. This initial implementation
publishes a full index snapshot after each mutation; it does not yet batch
base/delta publications, compact the source corpus, or stream binary attachments.
If index publication fails after an original event was committed, the call fails
and the store requires reopening; reopening repairs the index from the owned
originals. Read the key after reopening before retrying an uncertain write.
Keep attachment bytes outside the JSON record and store portable source
references; extracted text may be stored and indexed without discarding originals.

## Integration checks

```powershell
python -m pip install -e '.\Extension\LangGraph[test]'
npm --prefix .\Extension\DeepSeek ci
# Optional: include standalone engine compatibility checks.
$env:MOONSHOT_MEMORY_CPP = (Resolve-Path .\build\x64\Release\moon_memory.exe).Path
$env:MOONSHOT_MEMORY_RS = (Resolve-Path .\target\release\moon_memory_rs.exe).Path
$env:MOONSHOT_MOON_CPP = (Resolve-Path .\build\x64\Release\moon.exe).Path
$env:MOONSHOT_MOON_RS = (Resolve-Path .\target\release\moon_rs.exe).Path
npm --prefix .\Extension\DeepSeek test
python -m unittest discover -s .\Extension\LangGraph\tests -v
```

Without executable environment variables, the checks run against the packaged
in-process bindings. Supplying the variables additionally covers the optional
standalone engines and shared-service clients. Checks cover actual LangGraph
graph execution and Harness plugin/tool dispatch, persistence and close/reopen,
locking, async calls, old revision reads, filters, and indexing choices; optional
compatibility checks also cover cross-engine log replay, tail recovery, actual
MCP client/server initialization and tool calls, packed byte-range reads, and
index inspection and original-record viewing using C++/Rust `moon` executables.
