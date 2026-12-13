import asyncio
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from langgraph.graph import END, START, StateGraph
from langgraph.store.base import GetOp, PutOp
from typing_extensions import TypedDict

from moonshot_memory import MemoryClient, MoonshotStore
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client


BINARIES = [p for p in (os.environ.get("MOONSHOT_MEMORY_CPP"), os.environ.get("MOONSHOT_MEMORY_RS")) if p]
BACKENDS = [None, *BINARIES]


def open_store(binary, root):
    return MoonshotStore(command=[binary, root]) if binary else MoonshotStore(directory=Path(root))


class MemoryIntegrationTests(unittest.TestCase):
    def test_native_backends_and_langgraph_contract(self):
        for binary in BACKENDS:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with open_store(binary, root) as store:
                    ns = ("users", "one")
                    store.put(ns, "atlas", {"text": "Atlas summaries", "priority": 2, "nested": {"title": "Moonstone"}})
                    first = store.get(ns, "atlas")
                    self.assertEqual(first.value["text"], "Atlas summaries")
                    self.assertIsNotNone(first.created_at.tzinfo)
                    store.put(("users", "two"), "atlas", {"text": "Atlas private", "priority": 1})
                    self.assertEqual([x.key for x in store.search(ns, query="summaries")], ["atlas"])
                    self.assertEqual(len(store.search(("users",), filter={"priority": {"$gte": 2}})), 1)
                    self.assertEqual(store.search(ns, query="private"), [])
                    self.assertEqual(store.list_namespaces(prefix=("users",), max_depth=1), [("users",)])
                    self.assertEqual(store.list_namespaces(suffix=("two",)), [("users", "two")])
                    store.put(ns, "atlas", {"text": "Zephyr new location", "priority": 3})
                    self.assertEqual(store.get(ns, "atlas").created_at, first.created_at)
                    self.assertEqual(store.search(ns, query="summaries"), [])
                    self.assertEqual([x.key for x in store.search(ns, query="Zephyr")], ["atlas"])
                    history = store.client.request({"op": "history", "namespace": ns, "key": "atlas", "limit": 1})
                    self.assertEqual(history[0]["item"]["value"]["text"], "Atlas summaries")
                    old = store.client.request({"op": "get", "namespace": ns, "key": "atlas", "revision": history[0]["revision"]})
                    self.assertEqual(old["value"]["text"], "Atlas summaries")
                    later = store.client.request({"op": "history", "namespace": ns, "key": "atlas", "after_revision": history[0]["revision"]})
                    self.assertEqual(later[0]["item"]["value"]["text"], "Zephyr new location")
                    self.assertEqual([x.key for x in store.search(ns, filter={"priority": 3.0})], ["atlas"])
                    store.put(ns, "large-number", {"number": 9007199254740993})
                    self.assertEqual([x.key for x in store.search(ns, filter={"number": {"$gt": 9007199254740992}})], ["large-number"])
                    child = store.client.request({"op": "put", "namespace": [*ns, "child"], "key": "atlas", "value": {"text": "childrecord"}})
                    self.assertIsNone(store.client.request({"op": "get", "namespace": ns, "key": "atlas", "revision": child["revision"]}))
                    store.put(ns, "not-indexed", {"text": "invisiblequartz"}, index=False)
                    self.assertEqual(store.search(ns, query="invisiblequartz"), [])
                    self.assertEqual(store.get(ns, "not-indexed").value["text"], "invisiblequartz")
                    store.put(ns, "selected", {"title": "chosenword", "ignored": "hiddenword"}, index=["title"])
                    self.assertEqual([x.key for x in store.search(ns, query="chosenword")], ["selected"])
                    self.assertEqual(store.search(ns, query="hiddenword"), [])
                    store.put(ns, "array-fields", {"tags": [{"text": "arrayquartz", "ignored": "arrayhidden"}]}, index=["tags[*].text"])
                    self.assertEqual([x.key for x in store.search(ns, query="arrayquartz")], ["array-fields"])
                    self.assertEqual(store.search(ns, query="arrayhidden"), [])
                    with self.assertRaises(RuntimeError):
                        store.search(ns, filter={"missing": 1, "invalid": {"$unknown": True}})
                    self.assertEqual(len(store.search(ns, limit=1, offset=1)), 1)
                    self.assertEqual(store.batch([PutOp(ns, "batch", {"text": "saved"}), GetOp(ns, "batch")])[1].value, {"text": "saved"})
                    with self.assertRaises(NotImplementedError):
                        store.put(ns, "expires", {"text": "no"}, ttl=10)
                    with self.assertRaises(RuntimeError):
                        store.client.request({"op": "put", "namespace": [], "key": "bad", "value": {}})
                    store.delete(ns, "atlas")
                    self.assertIsNone(store.get(ns, "atlas"))
                    self.assertEqual(store.search(ns, query="Zephyr"), [])
                    self.assertEqual(store.client.request({"op": "history", "namespace": ns, "key": "atlas"})[-1]["op"], "delete")
                with open_store(binary, root) as store:
                    self.assertIsNone(store.get(ns, "atlas"))
                    self.assertEqual(store.get(ns, "selected").value["title"], "chosenword")

    def test_async_and_real_graph_execution(self):
        class State(TypedDict):
            answer: str

        for binary in BACKENDS:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with open_store(binary, root) as store:
                    async def exercise():
                        await store.aput(("preferences",), "format", {"text": "markdown"})
                        return await store.aget(("preferences",), "format")
                    self.assertEqual(asyncio.run(exercise()).value["text"], "markdown")

                    def recall(state, *, store):
                        return {"answer": store.get(("preferences",), "format").value["text"]}

                    builder = StateGraph(State)
                    builder.add_node("recall", recall)
                    builder.add_edge(START, "recall")
                    builder.add_edge("recall", END)
                    self.assertEqual(builder.compile(store=store).invoke({"answer": ""})["answer"], "markdown")

    def test_cpp_rust_share_canonical_log_and_recover_partial_tail(self):
        if not BINARIES:
            self.skipTest("set MOONSHOT_MEMORY_CPP and/or MOONSHOT_MEMORY_RS for cross-backend replay")
        with tempfile.TemporaryDirectory() as root:
            for index in range(2 * len(BACKENDS)):
                binary = BACKENDS[index % len(BACKENDS)]
                with open_store(binary, root) as store:
                    client = store.client
                    if index:
                        self.assertEqual(client.request({"op": "get", "namespace": ["shared"], "key": "record"})["value"]["counter"], index - 1)
                    client.request({"op": "put", "namespace": ["shared"], "key": "record", "value": {"counter": index, "text": "\u8de8\u8bed\u8a00\u5171\u4eab\u8bb0\u5fc6"}})
            with (Path(root) / "records.jsonl").open("ab") as log:
                log.write(b'{"op":"put","unfinished":')
            with MemoryClient(command=[BINARIES[0], root]) as client:
                self.assertEqual(client.request({"op": "info"})["revision"], 2 * len(BACKENDS))
            self.assertTrue((Path(root) / "records.jsonl").read_bytes().endswith(b"\n"))

    def test_cross_backend_writer_lock(self):
        for binary in BACKENDS:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with open_store(binary, root):
                    with self.assertRaisesRegex(RuntimeError, "already open"):
                        MoonshotStore(directory=root)
                    for other in BINARIES:
                        result = subprocess.run([other, root], input="", text=True, capture_output=True, timeout=15)
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("already open", result.stderr)

    def test_directory_mode_needs_no_process_or_socket(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root) / "memory-\u8bb0\u5fc6"
            with patch("moonshot_memory.client.subprocess.Popen", side_effect=AssertionError("no process")), \
                    patch("moonshot_memory.client.socket.create_connection", side_effect=AssertionError("no socket")):
                with MoonshotStore(directory=directory) as store:
                    store.put(("local",), "record", {"text": "nativequartz"})
                    self.assertEqual(store.search(("local",), query="nativequartz")[0].key, "record")
                store.close()
                with self.assertRaisesRegex(RuntimeError, "closed"):
                    store.get(("local",), "record")
                with MoonshotStore(directory=directory) as reopened:
                    self.assertEqual(reopened.get(("local",), "record").value["text"], "nativequartz")

    def test_backend_options_are_exclusive(self):
        for options in ({}, {"directory": "unused", "command": ["unused"]},
                        {"directory": "unused", "address": ("127.0.0.1", 7432)}):
            with self.subTest(options=options), self.assertRaisesRegex(ValueError, "exactly one"):
                MoonshotStore(**options)

    def test_persistent_index_and_original_document_ranges(self):
        for binary in BACKENDS:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with open_store(binary, root) as store:
                    client = store.client
                    info = client.request({"op": "info"})
                    self.assertTrue(Path(info["index_path"]).is_file())
                    saved = client.request({"op": "put", "namespace": ["memory"], "key": "packed",
                                            "value": {"text": "packedquartz", "note": "\u8bb0\u5fc6"}})
                    source = saved["source"]
                    packed = Path(info["records_path"]).read_bytes()
                    original = json.loads(packed[source["offset"]:source["offset"] + source["length"]])["item"]
                    self.assertEqual(original["value"], saved["value"])
                    found = client.request({"op": "search", "namespace": ["memory"], "query": "packedquartz"})
                    self.assertEqual(found[0]["source"], source)
                    self.assertEqual(store.read_document(source["locator"]), original)
                    for locator in ("memory:../outside#0:10", "memory:records.jsonl#0:0",
                                    "memory:records.jsonl#999999999999:100", "memory:records.jsonl#-1:5",
                                    "memory:records.jsonl#0:18446744073709551616", "memory:records.jsonl#0:1x"):
                        with self.assertRaises(RuntimeError):
                            client.request({"op": "read_source", "locator": locator})
                    store.delete(("memory",), "packed")
                    self.assertEqual(client.request({"op": "read_source", "locator": source["locator"]}), original)
                with open_store(binary, root) as store:
                    self.assertIsNone(store.get(("memory",), "packed"))
                    self.assertEqual(store.search(("memory",), query="packedquartz"), [])
                Path(info["index_path"]).unlink()
                with open_store(binary, root) as store:
                    self.assertTrue(Path(info["index_path"]).exists())
                    self.assertEqual(store.client.request({"op": "read_source", "locator": source["locator"]}), original)

    def test_index_publication_failure_recovers_from_owned_originals(self):
        for binary in BACKENDS:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with open_store(binary, root) as store:
                    store.put(("memory",), "record", {"text": "beforequartz"})
                    staging = "memory.idx.staging" if (Path(root) / "memory.base.idx").exists() else "memory.idx.tmp"
                    blocked = Path(root) / staging
                    blocked.mkdir()
                    with self.assertRaises(RuntimeError):
                        store.put(("memory",), "record", {"text": "repairquartz"})
                    with self.assertRaisesRegex(RuntimeError, "reopening"):
                        store.get(("memory",), "record")
                blocked.rmdir()
                with open_store(binary, root) as store:
                    self.assertEqual(store.get(("memory",), "record").value["text"], "repairquartz")
                    self.assertEqual(store.search(("memory",), query="repairquartz")[0].key, "record")
                    self.assertEqual(store.search(("memory",), query="beforequartz"), [])

    def test_moon_inspects_persisted_index_and_original_records(self):
        moons = [p for p in (os.environ.get("MOONSHOT_MOON_CPP"), os.environ.get("MOONSHOT_MOON_RS")) if p]
        if not moons:
            self.skipTest("set MOONSHOT_MOON_CPP and/or MOONSHOT_MOON_RS")
        for binary in BACKENDS:
            for moon in moons:
                with self.subTest(binary=binary, moon=moon), tempfile.TemporaryDirectory() as root:
                    with open_store(binary, root) as store:
                        store.put(("memory",), "packed", {"text": "packedquartz", "note": "\u8bb0\u5fc6", "details": list(range(25))})
                        index = str(Path(root) / "memory.idx")
                        result = subprocess.run([moon, "-idx", index, "-i"], input="packedquartz\n@1\n/q\n",
                                                text=True, encoding="utf-8", capture_output=True, timeout=15, check=True)
                        self.assertIn("1 document(s)", result.stdout)
                        self.assertIn("1 result(s)", result.stdout)
                        self.assertIn("memory:records.jsonl#", result.stdout)
                        self.assertIn('"text": "packedquartz"', result.stdout)
                        self.assertIn('"note": "\u8bb0\u5fc6"', result.stdout)
                        self.assertNotIn("unable to read", result.stdout)
                        self.assertNotIn("-- More --", result.stdout)
                        displayed, _ = json.JSONDecoder().raw_decode(result.stdout[result.stdout.index("{"):])
                        source = store.client.request({"op": "get", "namespace": ["memory"], "key": "packed"})["source"]
                        self.assertEqual(displayed, store.read_document(source["locator"]))
                        records = Path(root) / "records.jsonl"
                        missing = Path(root) / "records.hidden"
                        records.rename(missing)
                        try:
                            result = subprocess.run([moon, "-idx", index, "-i"], input="packedquartz\n@1\n/q\n",
                                                    text=True, encoding="utf-8", capture_output=True, timeout=15, check=True)
                            self.assertIn("unable to read", result.stdout)
                        finally:
                            missing.rename(records)
                        store.delete(("memory",), "packed")
                        result = subprocess.run([moon, "-idx", index, "-i"], input="packedquartz\n/q\n",
                                                text=True, encoding="utf-8", capture_output=True, timeout=15, check=True)
                        self.assertIn("0 document(s)", result.stdout)

    def test_moon_still_displays_ordinary_files(self):
        moons = [p for p in (os.environ.get("MOONSHOT_MOON_CPP"), os.environ.get("MOONSHOT_MOON_RS")) if p]
        if not moons:
            self.skipTest("set MOONSHOT_MOON_CPP and/or MOONSHOT_MOON_RS")
        for moon in moons:
            with self.subTest(moon=moon), tempfile.TemporaryDirectory() as root:
                document = Path(root) / "ordinary.txt"
                text = "plainquartz\n" + "\n".join(f"line {number}" for number in range(30))
                document.write_text(text, encoding="utf-8")
                index = str(Path(root) / "ordinary.idx")
                subprocess.run([moon, "-idx", index, "-file", str(document)],
                               text=True, encoding="utf-8", capture_output=True, timeout=15, check=True)
                result = subprocess.run([moon, "-idx", index, "-i"], input="plainquartz\n@1\n/q\n",
                                        text=True, encoding="utf-8", capture_output=True, timeout=15, check=True)
                self.assertIn(text, result.stdout)
                self.assertNotIn("unable to read", result.stdout)
                self.assertNotIn("-- More --", result.stdout)

    def test_mcp_cli_uses_same_owned_index_and_document_store(self):
        async def exercise(root, private_locator):
            executable = Path(sys.executable).with_name("moonshot-memory-mcp.exe" if os.name == "nt" else "moonshot-memory-mcp")
            self.assertTrue(executable.exists())
            async with stdio_client(StdioServerParameters(command=str(executable), args=[root])) as (read, write):
                async with ClientSession(read, write) as session:
                    await session.initialize()
                    names = {tool.name for tool in (await session.list_tools()).tools}
                    self.assertEqual(names, {"memory_put", "memory_get", "memory_search", "memory_read",
                                             "memory_delete", "memory_history", "memory_info"})

                    async def call(name, arguments):
                        result = await session.call_tool(name, arguments)
                        self.assertFalse(result.isError, result.content)
                        return json.loads(result.content[0].text)

                    saved = await call("memory_put", {"key": "mcp", "value": {"text": "mcpquartz"}, "namespace": ["other"]})
                    self.assertEqual(saved["namespace"], ["memory"])
                    found = await call("memory_search", {"query": "mcpquartz"})
                    self.assertEqual(found[0]["source"], saved["source"])
                    original = await call("memory_read", {"locator": found[0]["source"]["locator"]})
                    self.assertEqual(original["value"]["text"], "mcpquartz")
                    self.assertTrue((await session.call_tool("memory_read", {"locator": private_locator})).isError)
                    self.assertTrue((await session.call_tool("memory_read", {"locator": "memory:../outside#0:10"})).isError)
                    self.assertTrue(Path((await call("memory_info", {}))["index_path"]).exists())
                    await call("memory_put", {"key": "mcp", "value": {"text": "changedquartz"}})
                    self.assertEqual((await call("memory_get", {"key": "mcp", "revision": saved["revision"]}))["value"]["text"], "mcpquartz")
                    self.assertEqual(len(await call("memory_history", {"key": "mcp"})), 2)
                    self.assertTrue(await call("memory_delete", {"key": "mcp"}))
                    self.assertEqual(await call("memory_search", {"query": "changedquartz"}), [])
                    self.assertEqual((await call("memory_read", {"locator": saved["source"]["locator"]}))["value"]["text"], "mcpquartz")

        with tempfile.TemporaryDirectory() as root:
            with MoonshotStore(directory=root) as store:
                private = store.client.request({"op": "put", "namespace": ["private"], "key": "hidden", "value": {"text": "privatequartz"}})
            asyncio.run(exercise(root, private["source"]["locator"]))
            with MoonshotStore(directory=root) as store:
                self.assertIsNone(store.get(("memory",), "mcp"))
                self.assertEqual(len(store.client.request({"op": "history", "namespace": ["memory"]})), 3)

    def test_two_clients_use_one_server(self):
        for binary in BINARIES:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with socket.socket() as reservation:
                    reservation.bind(("127.0.0.1", 0))
                    port = reservation.getsockname()[1]
                server = subprocess.Popen([binary, root, "--listen", f"127.0.0.1:{port}"], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                try:
                    deadline = time.monotonic() + 15
                    while True:
                        try:
                            with socket.create_connection(("127.0.0.1", port), timeout=.2):
                                break
                        except OSError:
                            if time.monotonic() > deadline or server.poll() is not None:
                                self.fail("memory server did not become ready")
                            time.sleep(.05)
                    with MoonshotStore(address=("127.0.0.1", port)) as first, MoonshotStore(address=("127.0.0.1", port)) as second:
                        first.put(("shared",), "atlas", {"text": "sharedquartz"})
                        self.assertEqual([x.key for x in second.search(("shared",), query="sharedquartz")], ["atlas"])
                        client_module = Path(__file__).resolve().parents[2] / "DeepSeek" / "dist" / "client.js"
                        if client_module.exists():
                            script = (
                                f"import {{MemoryClient}} from {json.dumps(client_module.as_uri())};"
                                f"const c=new MemoryClient({{address:{{host:'127.0.0.1',port:{port}}}}});"
                                "try {const r=await c.request({op:'search',namespace:['shared'],query:'sharedquartz'});"
                                "console.log(JSON.stringify(r));}finally{await c.close();}"
                            )
                            result = subprocess.run(["node", "--input-type=module", "-e", script], capture_output=True, text=True, timeout=15, check=True)
                            self.assertEqual(json.loads(result.stdout)[0]["key"], "atlas")
                        second.delete(("shared",), "atlas")
                        self.assertIsNone(first.get(("shared",), "atlas"))
                finally:
                    server.terminate()
                    server.communicate(timeout=10)


if __name__ == "__main__":
    unittest.main()
