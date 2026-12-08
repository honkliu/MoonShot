import asyncio
import json
import os
import socket
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

from langgraph.graph import END, START, StateGraph
from langgraph.store.base import GetOp, PutOp
from typing_extensions import TypedDict

from moonshot_memory import MemoryClient, MoonshotStore


BINARIES = [p for p in (os.environ.get("MOONSHOT_MEMORY_CPP"), os.environ.get("MOONSHOT_MEMORY_RS")) if p]


@unittest.skipUnless(BINARIES, "set MOONSHOT_MEMORY_CPP and/or MOONSHOT_MEMORY_RS")
class MemoryIntegrationTests(unittest.TestCase):
    def test_native_backends_and_langgraph_contract(self):
        for binary in BINARIES:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with MoonshotStore(command=[binary, root]) as store:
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
                with MoonshotStore(command=[binary, root]) as store:
                    self.assertIsNone(store.get(ns, "atlas"))
                    self.assertEqual(store.get(ns, "selected").value["title"], "chosenword")

    def test_async_and_real_graph_execution(self):
        class State(TypedDict):
            answer: str

        for binary in BINARIES:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with MoonshotStore(command=[binary, root]) as store:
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
        if len(BINARIES) < 2:
            self.skipTest("both native backends are required")
        with tempfile.TemporaryDirectory() as root:
            for index in range(4):
                binary = BINARIES[index % len(BINARIES)]
                with MemoryClient(command=[binary, root]) as client:
                    if index:
                        self.assertEqual(client.request({"op": "get", "namespace": ["shared"], "key": "record"})["value"]["counter"], index - 1)
                    client.request({"op": "put", "namespace": ["shared"], "key": "record", "value": {"counter": index, "text": "\u8de8\u8bed\u8a00\u5171\u4eab\u8bb0\u5fc6"}})
            with (Path(root) / "records.jsonl").open("ab") as log:
                log.write(b'{"op":"put","unfinished":')
            with MemoryClient(command=[BINARIES[0], root]) as client:
                self.assertEqual(client.request({"op": "info"})["revision"], 4)
            self.assertTrue((Path(root) / "records.jsonl").read_bytes().endswith(b"\n"))

    def test_cross_backend_writer_lock(self):
        for binary in BINARIES:
            with self.subTest(binary=binary), tempfile.TemporaryDirectory() as root:
                with MemoryClient(command=[binary, root]):
                    for other in BINARIES:
                        result = subprocess.run([other, root], input="", text=True, capture_output=True, timeout=15)
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("already open", result.stderr)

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
