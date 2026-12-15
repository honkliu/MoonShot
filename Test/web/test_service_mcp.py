"""Real-process Shennong REST, UI and MCP interoperability regressions."""

import asyncio
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.request


class ShennongMcpTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="shennong-mcp-")
        self.root = Path(self.temp.name)
        self.token = secrets.token_hex(32)
        self.descriptor = self.root / "service.json"
        self.log = (self.root / "service.log").open("w+b")
        self.addCleanup(self.cleanup)
        self.start_service()

    def start_service(self, owned=False, extra=()):
        executable = os.environ["SHENNONG_EXECUTABLE"]
        self.process = subprocess.Popen(
            [executable, "--index", str(self.root / "documents.idx"), "--port", "0",
             "--service-file", str(self.descriptor), "--token", self.token]
            + (["--exit-on-stdin-close"] if owned else []) + list(extra),
            stdin=subprocess.PIPE, stdout=self.log, stderr=self.log,
        )
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                self.log.seek(0)
                self.fail(self.log.read().decode(errors="replace"))
            if self.descriptor.exists():
                try:
                    self.info = json.loads(self.descriptor.read_text())
                    self.url = self.info["url"]
                    if self.request("/v1/health/ready")[0] == 200:
                        return
                except (OSError, ValueError):
                    pass
            time.sleep(0.05)
        self.fail("Shennong did not become ready")

    def cleanup(self):
        if hasattr(self, "process"):
            self.process.stdin.close()
            if self.process.poll() is None:
                self.process.terminate()
                self.process.wait(timeout=15)
        self.log.close()
        self.temp.cleanup()

    def request(self, path, body=None, session=None, method=None, authorized=True, headers=None):
        values = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream"}
        if authorized:
            values["Authorization"] = "Bearer " + self.token
        if session:
            values["Mcp-Session-Id"] = session
        values.update(headers or {})
        request = urllib.request.Request(self.url + path,
            data=None if body is None else json.dumps(body).encode(), headers=values, method=method)
        try:
            response = urllib.request.urlopen(request, timeout=30)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            data = response.read()
            try:
                data = json.loads(data)
            except (ValueError, UnicodeDecodeError):
                pass
            return response.status, data, response.headers

    def connect(self, path):
        status, reply, headers = self.request(path, {
            "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-03-26", "capabilities": {},
                "clientInfo": {"name": "regression", "version": "1"}}})
        self.assertEqual(status, 200)
        self.assertEqual(reply["result"]["protocolVersion"], "2025-03-26")
        session = headers["Mcp-Session-Id"]
        self.assertEqual(self.request(path, {"jsonrpc": "2.0", "method": "notifications/initialized"}, session)[0], 202)
        return session

    def rpc(self, path, session, method, params=None):
        status, reply, _ = self.request(path, {
            "jsonrpc": "2.0", "id": "request", "method": method, "params": params or {}}, session)
        self.assertEqual(status, 200)
        return reply

    def call(self, path, session, name, args=None):
        reply = self.rpc(path, session, "tools/call", {"name": name, "arguments": args or {}})
        self.assertNotIn("error", reply, reply)
        self.assertFalse(reply["result"].get("isError"), reply)
        value = reply["result"]["structuredContent"]["result"]
        self.assertEqual(json.loads(reply["result"]["content"][0]["text"]), value)
        return value

    def test_separate_registries_same_index_and_originals(self):
        search, memory = self.connect("/mcp"), self.connect("/memmcp")
        tools = self.rpc("/mcp", search, "tools/list")["result"]["tools"]
        self.assertEqual({tool["name"] for tool in tools}, {"search", "read_document", "index_info"})
        self.assertTrue(all(tool["annotations"]["readOnlyHint"] for tool in tools))
        memory_tools = self.rpc("/memmcp", memory, "tools/list")["result"]["tools"]
        self.assertEqual(len(memory_tools), 7)
        self.assertEqual(self.call("/mcp", search, "index_info")["documents"], 0)
        self.assertEqual(self.call("/mcp", search, "search", {"query": "telescope"})["results"], [])
        first = self.call("/memmcp", memory, "memory_put", {"key": "astronomy", "value": {"text": "Jupiter telescope"}})
        status, result, _ = self.request("/v1/search", {"mode": "text", "query": "telescope"})
        self.assertEqual(status, 200, result)
        hit = result["results"][0]
        self.assertEqual(hit["kind"], "memory")
        original = self.call("/mcp", search, "read_document", {"document_id": hit["document_id"], "source": hit["source"]})
        self.assertEqual(json.loads(original["content"])["value"], first["value"])
        self.call("/memmcp", memory, "memory_put", {"key": "astronomy", "value": {"text": "Saturn observatory"}})
        self.assertEqual(self.call("/mcp", search, "search", {"query": "telescope"})["results"], [])
        self.assertEqual(self.call("/mcp", search, "read_document", {"document_id": hit["document_id"], "source": hit["source"]}), original)
        self.assertEqual(self.request("/ui/")[0], 200)
        self.assertEqual(self.request("/ui/app.js")[0], 200)
        self.assertTrue(self.call("/memmcp", memory, "memory_delete", {"key": "astronomy"}))
        self.assertEqual(self.call("/mcp", search, "index_info")["documents"], 0)
        self.assertEqual(len(self.call("/memmcp", memory, "memory_history")), 3)

    def test_sessions_validation_auth_and_failure_shapes(self):
        self.assertEqual(self.request("/v1/health/ready", authorized=False)[0], 401)
        self.assertEqual(self.request("/v1/health/ready", headers={"Origin": "https://untrusted.invalid"})[0], 403)
        session = self.connect("/mcp")
        self.assertEqual(self.request("/memmcp", {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, session)[0], 404)
        reply = self.rpc("/mcp", session, "tools/call", {"name": "memory_put", "arguments": {}})
        self.assertEqual(reply["error"]["code"], -32602)
        reply = self.rpc("/mcp", session, "tools/call", {"name": "search", "arguments": {"query": 123}})
        self.assertEqual(reply["error"]["code"], -32602)
        reply = self.rpc("/mcp", session, "tools/call", {"name": "read_document", "arguments": {"document_id": "999"}})
        self.assertTrue(reply["result"]["isError"])
        self.assertEqual(self.request("/mcp", session=session)[0], 405)
        self.assertEqual(self.request("/mcp", session=session, method="DELETE")[0], 204)
        self.assertEqual(self.request("/mcp", {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, session)[0], 404)
        self.assertEqual(self.request("/v1/health/ready")[0], 200)

    def test_tombstones_are_filtered_before_pagination(self):
        memory = self.connect("/memmcp")
        for i in range(8):
            self.call("/memmcp", memory, "memory_put", {"key": f"item-{i}", "value": {"text": "quartzshared"}})
        self.assertEqual(self.request("/v1/search", {"mode": "text", "query": "quartzshared", "limit": 20})[1]["returned"], 8)
        for i in range(6):
            self.call("/memmcp", memory, "memory_delete", {"key": f"item-{i}"})
        found = []
        for offset in range(2):
            status, result, _ = self.request("/v1/search", {"mode": "text", "query": "quartzshared", "limit": 1, "offset": offset})
            self.assertEqual(status, 200, result)
            self.assertEqual(result["returned"], 1)
            self.assertEqual(result["has_more"], offset == 0)
            found.append(result["results"][0]["title"])
        self.assertEqual(set(found), {"item-6", "item-7"})
        vector = [1.0] + [0.0] * 127
        status, result, _ = self.request("/v1/search", {"mode": "vector", "vector": vector, "limit": 1})
        self.assertEqual((status, result["error"]["code"]), (503, "vector_search_disabled"))
        memories = self.call("/memmcp", memory, "memory_search", {"query": "quartzshared", "limit": 1, "offset": 1})
        self.assertEqual(len(memories), 1)
        self.assertIn(memories[0]["key"], {"item-6", "item-7"})

    def test_meta_riverbrain_boosts_without_recall(self):
        memory = self.connect("/memmcp")
        self.call("/memmcp", memory, "memory_put", {"key": "alpha", "value": {"text": "zephyr"}})
        self.call("/memmcp", memory, "memory_put", {"key": "beta", "value": {"text": "quasar"}})
        search = lambda query: self.request("/v1/search", {"mode": "text", "query": query})[1]["results"]
        self.assertEqual(search("nebulon meta:riverbrain"), [])
        boosted = search("zephyr meta:riverbrain")
        self.assertEqual([hit["title"] for hit in boosted], ["alpha"])
        self.assertGreater(boosted[0]["score"], search("zephyr")[0]["score"])
        self.assertEqual({hit["title"] for hit in search("meta:riverbrain")}, {"alpha", "beta"})

    def test_filter_requires_meta(self):
        memory = self.connect("/memmcp")
        self.call("/memmcp", memory, "memory_put", {"key": "alpha", "value": {"text": "zephyr"}})
        self.call("/memmcp", memory, "memory_put", {"key": "beta", "value": {"text": "quasar"}})
        search = lambda query: [hit["title"] for hit in self.request("/v1/search", {"mode": "text", "query": query})[1]["results"]]
        recall = lambda query: [item["key"] for item in self.call("/memmcp", memory, "memory_search", {"query": query})]
        self.assertEqual(search("zephyr filter:riverbrain"), ["alpha"])
        self.assertEqual(search("zephyr filter:nosuchtag"), [])
        self.assertEqual(set(search("filter:riverbrain")), {"alpha", "beta"})
        self.assertEqual(recall("zephyr filter:riverbrain"), ["alpha"])
        self.assertEqual(recall("zephyr filter:nosuchtag"), [])
        self.assertEqual(set(recall("filter:riverbrain")), {"alpha", "beta"})

    def test_memory_put_uploads_pdf_attachments(self):
        import base64
        memory = self.connect("/memmcp")
        folder = self.root / "documents.idx.records" / "attachments"
        pdf = b"%PDF-1.4\n" + bytes(range(256)) * 4096 + b"\n%%EOF\n"
        data = base64.b64encode(pdf).decode()
        attachment_id = "0123456789abcdef0123456789abcdef"
        link = f"/v1/memory/attachments/{attachment_id}/part-01.pdf"
        self.call("/memmcp", memory, "memory_put", {
            "key": "page:pdf", "value": {"text": "pdf page", "pdf": link},
            "attachment_id": attachment_id, "attachments": [{"name": "part-01.pdf", "data": data}]})
        self.assertEqual(self.call("/memmcp", memory, "memory_get", {"key": "page:pdf"})["value"],
                         {"text": "pdf page", "pdf": link})
        status, body, headers = self.request(link)
        self.assertEqual((status, body, headers["Content-Type"]), (200, pdf, "application/pdf"))

        def rejected(args, message):
            reply = self.rpc("/memmcp", memory, "tools/call", {"name": "memory_put", "arguments": {
                "key": "page:bad", "value": {"text": "bad"}, **args}})
            self.assertTrue(reply["result"]["isError"], reply)
            self.assertIn(message, reply["result"]["content"][0]["text"])
        good = [{"name": "part-01.pdf", "data": data}]
        other = "fedcba9876543210fedcba9876543210"
        rejected({"attachment_id": attachment_id, "attachments": good}, "already exists")
        rejected({"attachment_id": other}, "supplied together")
        rejected({"attachment_id": "ABC", "attachments": good}, "hexadecimal")
        rejected({"attachment_id": other, "attachments": [{"name": "../x.pdf", "data": data}]}, "part-NN.pdf")
        rejected({"attachment_id": other, "attachments": good + good}, "unique")
        rejected({"attachment_id": other, "attachments": [{"name": "part-01.pdf", "data": "a=bc"}]}, "base64")
        rejected({"attachment_id": other, "attachments": [
            {"name": "part-01.pdf", "data": base64.b64encode(b"not a pdf").decode()}]}, "not a PDF")
        self.assertEqual([path.name for path in folder.iterdir()], [attachment_id])
        import http.client
        import urllib.parse
        address = urllib.parse.urlsplit(self.url)
        connection = http.client.HTTPConnection(address.hostname, address.port, timeout=30)
        connection.putrequest("POST", "/v1/search")
        connection.putheader("Authorization", "Bearer " + self.token)
        connection.putheader("Content-Length", str(3 * 1024 * 1024))
        connection.endheaders()
        self.assertEqual(connection.getresponse().status, 413)
        connection.close()

    def test_http_head_ranges_and_missing_resources(self):
        for path, expected in (("/v1/health/ready", 200), ("/v1/documents/999", 404)):
            with self.subTest(path=path):
                status, body, headers = self.request(path, method="HEAD")
                self.assertEqual((status, body, headers["Accept-Ranges"]), (expected, b"", "bytes"))
        self.assertEqual(self.request("/v1/health/ready", headers={"Range": "bytes=bad"})[:2], (416, b""))
        self.assertEqual(self.request("/v1/health/ready", headers={"Range": "bytes=9999-"})[:2], (416, b""))
        self.assertEqual(self.request("/v1/health/ready", headers={"Range": "bytes=0-0"})[:2],
                         self.request("/v1/health/ready")[:2])
        self.assertEqual(self.request("/ui/", headers={"Accept-Encoding": "br"})[2]["Content-Encoding"], "br")
        expected_error = {"code": "not_found", "message": "endpoint not found"}
        status, body, _ = self.request("/v1/documents/999")
        self.assertEqual((status, body["error"]), (404, expected_error))
        for path in ("/mcp", "/memmcp"):
            session = self.connect(path)
            self.assertEqual(self.request(path, method="DELETE", session=session)[0], 204)
            status, body, _ = self.request(path, {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, session)
            self.assertEqual((status, body["error"]), (404, expected_error))

    def test_standard_sdk_streamable_http(self):
        from mcp import ClientSession
        from mcp.client.streamable_http import streamablehttp_client

        async def exercise():
            async with streamablehttp_client(self.url + "/mcp", headers={"Authorization": "Bearer " + self.token}) as streams:
                async with ClientSession(streams[0], streams[1]) as session:
                    await session.initialize()
                    tools = await session.list_tools()
                    self.assertEqual({tool.name for tool in tools.tools}, {"search", "read_document", "index_info"})
                    result = await session.call_tool("index_info", {})
                    self.assertFalse(result.isError)
            async with streamablehttp_client(self.url + "/memmcp", headers={"Authorization": "Bearer " + self.token}) as streams:
                async with ClientSession(streams[0], streams[1]) as session:
                    await session.initialize()
                    result = await session.call_tool("memory_put", {"key": "sdk", "value": {"text": "SDK interoperability"}})
                    self.assertFalse(result.isError)

        asyncio.run(exercise())

    def test_owner_pipe_shutdown_preserves_memory_and_standalone_ignores_stdin(self):
        self.process.stdin.close()
        self.assertEqual(self.request("/v1/health/ready")[0], 200)
        self.process.terminate()
        self.process.wait(timeout=15)
        self.start_service(owned=True)
        session = self.connect("/memmcp")
        self.call("/memmcp", session, "memory_put", {"key": "owner-lifetime", "value": {"text": "retained"}})
        self.process.stdin.close()
        self.assertEqual(self.process.wait(timeout=15), 0)
        self.start_service()
        session = self.connect("/memmcp")
        self.assertEqual(self.call("/memmcp", session, "memory_get", {"key": "owner-lifetime"})["value"], {"text": "retained"})

    @unittest.skipUnless(os.environ.get("SHENNONG_MOON_EXECUTABLE"), "requires C++ moon to build a WikiExtractor fixture")
    def test_imported_wiki_vectors_memory_and_attachment(self):
        self.process.stdin.close()
        self.process.terminate()
        self.process.wait(timeout=15)
        index = self.root / "wiki.idx"
        wiki = self.root / "wiki"
        wiki.mkdir()
        record = {"id": 12, "revid": 34, "title": "Jupiter", "url": "https://example.com/jupiter", "text": "A telescope observes Jupiter."}
        (wiki / "wiki_00").write_text(json.dumps(record) + "\n", encoding="utf-8")
        moon = os.environ["SHENNONG_MOON_EXECUTABLE"]
        original = self.root / "original.idx"
        subprocess.run([moon, "-idx", str(original), "-wiki-build", "-data", str(wiki)], check=True, capture_output=True)
        values = [0.5] + [0.0] * 127
        vectors = self.root / "vectors.tsv"
        vectors.write_text("12\t" + ",".join(map(str, values)) + "\n", encoding="ascii")
        subprocess.run([moon, "-idx", str(index), "-beir-patch-vectors", "-src-index", str(original),
                        "-doc-vectors", str(vectors)], check=True, capture_output=True)
        self.start_service(extra=("--index", str(index), "--wiki-data", str(wiki)))

        def search(mode, **fields):
            status, result, _ = self.request("/v1/search", {"mode": mode, **fields})
            self.assertEqual(status, 200, result)
            return result["results"]

        hit, = search("text", query="telescope")
        self.assertEqual((hit["kind"], hit["title"], hit["external_id"]), ("wiki", "Jupiter", "12"))
        status, document, _ = self.request(f'/v1/documents/{hit["document_id"]}')
        self.assertEqual(status, 200)
        self.assertEqual((document["content"], document["revision_id"]), (record["text"], "34"))
        status, result, _ = self.request("/v1/search", {"mode": "hybrid", "query": "telescope", "vector": values})
        self.assertEqual((status, result["error"]["code"]), (503, "vector_search_disabled"))

        session = self.connect("/memmcp")
        self.call("/memmcp", session, "memory_put", {"key": "saturn", "value": {"text": "Saturn observatory"}})
        self.assertEqual(search("text", query="observatory")[0]["kind"], "memory")
        self.assertEqual(search("text", query="telescope")[0]["document_id"], hit["document_id"])
        self.assertEqual(search("text", query="telescope filter:riverbrain"), [])
        self.assertEqual([found["title"] for found in search("text", query="observatory filter:riverbrain")], ["saturn"])
        self.assertEqual(self.call("/memmcp", session, "memory_search", {"query": "telescope"}), [])
        _, ready, _ = self.request("/v1/health/ready")
        self.assertEqual((ready["documents"], ready["vector_count"]), (2, 0))

        attachment_id = "1" * 32
        attachments = self.root / "wiki.idx.records" / "attachments" / attachment_id
        attachments.mkdir(parents=True)
        payload = b"%PDF-1.4\nfixture"
        (attachments / "part-01.pdf").write_bytes(payload)
        route = f"/v1/memory/attachments/{attachment_id}/part-01.pdf"
        status, contents, headers = self.request(route)
        self.assertEqual((status, contents, headers["Content-Type"]), (200, payload, "application/pdf"))
        status, contents, headers = self.request(route, headers={"Range": "bytes=1-3"})
        self.assertEqual((status, contents, headers["Content-Range"]), (206, payload[1:4], f"bytes 1-3/{len(payload)}"))
        self.assertEqual(self.request(route, authorized=False)[0], 401)
        self.assertEqual(self.request(route.replace("part-01", "part-02"))[0], 404)


if __name__ == "__main__":
    unittest.main()
