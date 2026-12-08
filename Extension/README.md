# Moonshot memory extensions

One memory contract, implemented by both Moonshot engines:

| Component | Location |
| --- | --- |
| C++ core and executable | `Extension\Memory` |
| Rust core and executable | `RustBlade\src\Extension\Memory` |
| LangGraph `BaseStore` adapter | `Extension\LangGraph` |
| DeepSeek Harness plugin and TypeScript client | `Extension\DeepSeek` |

Both adapters work with either native executable. They can own an executable over
stdio or connect to the same loopback daemon. No model or embedding service is
required. Retrieval is Moonshot lexical search, not automatic embedding RAG.

## Build

Run from the repository root, using the repository's existing native dependencies:

```powershell
cmake -S . -B build
cmake --build build --config Release --target moon_memory
cargo build --manifest-path .\RustBlade\Cargo.toml --release --bin moon_memory_rs

python -m pip install -e .\Extension\LangGraph
npm --prefix .\Extension\DeepSeek ci
npm --prefix .\Extension\DeepSeek run build
```

The C++ executable is `build\x64\Release\moon_memory.exe` on Windows x64.
Cargo produces `target\release\moon_memory_rs.exe`. The CMake `rustblade` target
also copies the Rust executable alongside the other native applications.
`MOONSHOT_BUILD_EXTENSIONS` defaults on for a top-level CMake build and off when
Moonshot is embedded with `add_subdirectory`; enable it to use `MoonShot::Memory`.

## Shared service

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

with MoonshotStore(address=("127.0.0.1", 7432)) as store:
    store.put(("users", "personal"), "atlas", {
        "text": "Save Atlas summaries under Q:\\Atlas\\Summaries.",
        "source": {"conversation_id": "c_7", "message_id": "r_101"},
    })
    matches = store.search(("users", "personal"), query="Atlas summaries")
    original = store.get(("users", "personal"), matches[0].key)
    # Supply this same store to builder.compile(store=store).
```

For an owned stdio backend:

```python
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
  address: { host: '127.0.0.1', port: 7432 },
  namespace: ['users', 'personal'],
});
```

Alternatively pass `command: [executable, workspace]` instead of `address`.
The host chooses the namespace; model arguments cannot change it. Use a separate
plugin scope/configuration for each memory owner. Namespace prefixes organize
records; they are not an authentication boundary between local service clients.

The plugin registers `memory_put`, `memory_get`, `memory_search`,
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
{"op":"delete","namespace":["users","personal"],"key":"atlas"}
{"op":"list_namespaces","prefix":["users"],"suffix":["*"],"max_depth":2,"limit":100,"offset":0}
{"op":"info"}
```

Responses are `{"ok":true,"result":...}` or `{"ok":false,"error":"..."}`.
Items contain `namespace`, `key`, `value`, `created_at`, `updated_at`, `revision`,
and `index`. Timestamps are Unix milliseconds. Search adds `score`; unqueried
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

This initial implementation replays the source log at open and lazily builds an
in-memory Moonshot index of current records. The index is cached until the next
mutation, then rebuilt on the next lexical query. It does not yet publish durable
base/delta index files, compact the log, or stream original binary attachments.
Keep attachment bytes outside the JSON record and store portable source
references; extracted text may be stored and indexed without discarding originals.

## Integration checks

```powershell
python -m pip install -e '.\Extension\LangGraph[test]'
$env:MOONSHOT_MEMORY_CPP = (Resolve-Path .\build\x64\Release\moon_memory.exe).Path
$env:MOONSHOT_MEMORY_RS = (Resolve-Path .\target\release\moon_memory_rs.exe).Path
npm --prefix .\Extension\DeepSeek test
python -m unittest discover -s .\Extension\LangGraph\tests -v
```

The checks cover actual LangGraph graph execution and Harness plugin/tool
dispatch, both native engines, cross-engine log replay and locking, old revision
reads, tail recovery, filters, indexing choices, and shared-service clients.
