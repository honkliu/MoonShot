"""Interoperability tests for the Windows C++ and Rust command-line binaries."""

import json
import os
from pathlib import Path
import re
import socket
import subprocess
import tempfile
import time
import unittest


NAMES = ("MOON_CPP", "MOON_RUST", "SHENNONG_CPP", "SHENNONG_RUST",
         "SHENNONG_CLI_CPP", "SHENNONG_CLI_RUST")


@unittest.skipUnless(all(os.environ.get(name) for name in NAMES), "requires both builds")
class CliParityTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="moon-cli-parity-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)

    def run_cli(self, name, *args, text=None):
        result = subprocess.run([os.environ[name], *map(str, args)], input=text,
                                capture_output=True, encoding="utf-8", timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        return result.stdout

    def test_wiki_build_and_read_each_others_indexes(self):
        wiki = self.root / "wiki"
        (wiki / "AA").mkdir(parents=True)
        (wiki / "ZZ").mkdir()
        first = {"id": 12, "revid": "34", "title": "Jupiter", "url": "https://example.com/jupiter",
                 "text": "Telescope observations of Jupiter."}
        second = {"id": "56", "revid": 78, "title": "Saturn", "url": "https://example.com/saturn",
                  "text": "Saturn has rings."}
        (wiki / "AA" / "wiki_00").write_bytes(b"bad record\r\n" + json.dumps(first).encode() + b"\r\n")
        (wiki / "ZZ" / "wiki_01").write_bytes(json.dumps(second).encode())
        (wiki / "wiki_ignored.txt").write_bytes(b"")
        for builder, reader in (("MOON_CPP", "MOON_RUST"), ("MOON_RUST", "MOON_CPP")):
            with self.subTest(builder=builder, reader=reader):
                index = self.root / f"{builder}.idx"
                summary = self.run_cli(builder, "-idx", index, "-wiki-build", "-data", wiki)
                self.assertIn("docs=2 shards=3 batches=1 skipped=1", summary)
                output = self.run_cli(reader, "-idx", index, "-i", "-wiki-data", wiki,
                                      text="telescope\n@1\nsaturn\n@1\n/q\n")
                for record in (first, second):
                    self.assertIn(f'{record["title"]} [page {record["id"]}]', output)
                    self.assertIn(f'{record["title"]}\nPage {record["id"]}\n{record["url"]}\n\n{record["text"]}', output)
                summary = self.run_cli(builder, "-idx", index, "-wiki-build", "-data", wiki, "-limit", 1)
                self.assertIn("docs=1 shards=3 batches=1 skipped=1", summary)

    def test_unqueued_parallel_beir_reads_other_engines_index(self):
        def write_jsonl(name, rows):
            (self.root / name).write_text("".join(json.dumps(row) + "\n" for row in rows), encoding="utf-8")

        write_jsonl("corpus.jsonl", [
            {"_id": "j", "title": "Jupiter", "text": "Telescope images of Jupiter"},
            {"_id": "s", "title": "Saturn", "text": "Observations of Saturn's rings"},
        ])
        write_jsonl("queries.jsonl", [{"_id": "qj", "text": "telescope"}, {"_id": "qs", "text": "rings"}])
        (self.root / "qrels").mkdir()
        (self.root / "qrels" / "test.tsv").write_text("query-id\tcorpus-id\tscore\nqj\tj\t1\nqs\ts\t1\n", encoding="utf-8")

        for builder, reader in (("MOON_CPP", "MOON_RUST"), ("MOON_RUST", "MOON_CPP")):
            index = self.root / (builder + ".idx")
            self.run_cli(builder, "-idx", index, "-beir-build", "-data", self.root)
            for mode in ("bow", "weakandbigram", "compile"):
                with self.subTest(builder=builder, reader=reader, mode=mode):
                    reports = []
                    for threads in (1, 2):
                        run = self.root / f"run-{threads}.txt"
                        output = self.run_cli(reader, "-idx", index, "-beir-eval", "-data", self.root,
                                              "-mode", mode, "-k", 1, "-query-threads", threads, "-run-out", run)
                        self.assertIn("Recall@1 macro=1.0000 micro=1.0000 hits=2/2", output)
                        reports.append(sorted(run.read_text().splitlines()))
                    self.assertEqual(reports[0], reports[1])

    def test_rank_ties_use_document_id_at_the_top_k_cutoff(self):
        corpus = [{"_id": str(i), "title": "Jupiter", "text": "Telescope"} for i in range(8)]
        (self.root / "corpus.jsonl").write_text("\n".join(map(json.dumps, corpus)) + "\n")
        (self.root / "queries.jsonl").write_text('{"_id":"q","text":"telescope"}\n')
        (self.root / "qrels").mkdir()
        (self.root / "qrels" / "test.tsv").write_text("query-id\tcorpus-id\tscore\nq\t0\t1\n")
        index = self.root / "ties.idx"
        self.run_cli("MOON_CPP", "-idx", index, "-beir-build", "-data", self.root)
        reports = []
        for reader in ("MOON_CPP", "MOON_RUST"):
            with self.subTest(reader=reader):
                run = self.root / f"{reader}.run"
                self.run_cli(reader, "-idx", index, "-beir-eval", "-data", self.root,
                             "-mode", "weakandbigram", "-streams", "B", "-k", 4, "-run-out", run)
                self.assertEqual([row.split()[2] for row in run.read_text().splitlines()],
                                 ["0", "1", "2", "3"])
                reports.append(run.read_bytes())
        self.assertEqual(*reports)

    def test_embedded_nul_ends_indexed_text(self):
        (self.root / "corpus.jsonl").write_text(
            json.dumps({"_id": "0", "title": "", "text": "telescope\0observatory"}) + "\n")
        (self.root / "queries.jsonl").write_text(
            '{"_id":"first","text":"telescope"}\n{"_id":"second","text":"observatory"}\n')
        (self.root / "qrels").mkdir()
        (self.root / "qrels" / "test.tsv").write_text("query-id\tcorpus-id\tscore\nfirst\t0\t1\nsecond\t0\t1\n")
        for builder in ("MOON_CPP", "MOON_RUST"):
            with self.subTest(builder=builder):
                index = self.root / f"{builder}.idx"
                run = self.root / f"{builder}.run"
                self.run_cli(builder, "-idx", index, "-beir-build", "-data", self.root)
                self.run_cli("MOON_CPP", "-idx", index, "-beir-eval", "-data", self.root,
                             "-mode", "weakandbigram", "-streams", "B", "-k", 1, "-run-out", run)
                self.assertEqual([row.split()[0] for row in run.read_text().splitlines()], ["first"])

    @unittest.skipUnless(os.environ.get("INSPECT_CPP") and os.environ.get("INSPECT_RUST"),
                         "requires both index inspectors")
    def test_inspectors_emit_the_same_v20_report(self):
        source = self.root / "moon & stars.txt"
        source.write_text("Telescope images of Jupiter and Saturn", encoding="utf-8")
        for builder in ("MOON_CPP", "MOON_RUST"):
            with self.subTest(builder=builder):
                index = self.root / f"{builder}.idx"
                self.run_cli(builder, "-idx", index, "-file", source)
                reference = self.root / "reference.html"
                translation = self.root / "translation.html"
                self.run_cli("INSPECT_CPP", index, "-o", reference)
                self.run_cli("INSPECT_RUST", index, "-o", translation)
                self.assertEqual(reference.read_bytes(), translation.read_bytes())

    def test_shennong_terminal_clients_against_both_services(self):
        for server in ("SHENNONG_CPP", "SHENNONG_RUST"):
            with self.subTest(server=server):
                workspace = self.root / server
                workspace.mkdir()
                index = workspace / "documents.idx"
                for i, text in enumerate(("Jupiter telescope", "Saturn telescope")):
                    source = workspace / f"record{i}.txt"
                    source.write_text(text, encoding="utf-8")
                self.run_cli("MOON_CPP", "-idx", index, "-dir", workspace)
                with socket.socket() as listener:
                    listener.bind(("127.0.0.1", 0))
                    port = listener.getsockname()[1]
                with subprocess.Popen([os.environ[server], "--index", str(index), "--port", str(port),
                                       "--exit-on-stdin-close"],
                                      stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
                                      stderr=subprocess.DEVNULL) as process:
                    try:
                        deadline = time.monotonic() + 15
                        while time.monotonic() < deadline and process.poll() is None:
                            try:
                                with socket.create_connection(("127.0.0.1", port), timeout=0.1):
                                    break
                            except OSError:
                                time.sleep(0.05)
                        else:
                            self.fail(f"{server} did not start")
                        outputs = []
                        for client in ("SHENNONG_CLI_CPP", "SHENNONG_CLI_RUST"):
                            output = self.run_cli(client, "--port", port, "--limit", 1,
                                                  text="/h\ntelescope\n/n\n@1\n/n\n@2\n/q\n")
                            self.assertIn("Type /n for more results.", output)
                            self.assertIn("no more results", output)
                            self.assertIn("Jupiter telescope", output)
                            self.assertIn("Saturn telescope", output)
                            outputs.append(re.sub(r"(\d+ result\(s\), )\d+\.\d+ ms", r"\1<time>", output))
                        self.assertEqual(outputs[0], outputs[1])
                    finally:
                        process.stdin.close()
                        if process.poll() is None:
                            process.wait(timeout=15)


@unittest.skipUnless(os.environ.get("MEMORY_CPP") and os.environ.get("MEMORY_RUST"),
                     "requires both memory implementations")
class MemoryIncrementalParityTests(unittest.TestCase):
    def test_alternating_writers_share_incremental_index(self):
        with tempfile.TemporaryDirectory(prefix="memory-incremental-parity-") as temp:
            workspace = Path(temp)
            index = workspace / "memory.idx"

            def execute(engine, *requests):
                result = subprocess.run([os.environ[engine], str(workspace)],
                    input="".join(json.dumps(request) + "\n" for request in requests),
                    capture_output=True, encoding="utf-8", timeout=30)
                self.assertEqual(result.returncode, 0, result.stderr)
                replies = [json.loads(line) for line in result.stdout.splitlines()]
                self.assertEqual(len(replies), len(requests), result.stdout)
                self.assertTrue(all(reply["ok"] for reply in replies), replies)
                return [reply["result"] for reply in replies]

            def put(key, text):
                return {"op": "put", "namespace": ["one"], "key": key, "value": {"text": text}}

            def search(text):
                return {"op": "search", "namespace": ["one"], "query": text}

            first, = execute("MEMORY_CPP", put("z-first", "firstzircon"))
            initial_index = index.read_bytes()
            original_time = index.stat().st_mtime_ns
            execute("MEMORY_RUST", {"op": "info"})
            self.assertEqual(index.stat().st_mtime_ns, original_time)
            execute("MEMORY_RUST", put("a-second", "secondzircon"))
            self.assertEqual(index.read_bytes(), initial_index)
            first_hits, second_hits = execute("MEMORY_CPP", search("firstzircon"), search("secondzircon"))
            self.assertEqual(first_hits[0]["source"]["locator"], first["source"]["locator"])
            self.assertEqual(len(second_hits), 1)
            execute("MEMORY_CPP", put("third", "thirdzircon"))
            indexed_bytes = index.read_bytes()
            execute("MEMORY_RUST", put("z-first", "updatedzircon"))
            self.assertEqual(index.read_bytes(), indexed_bytes)
            old, updated, third = execute("MEMORY_CPP", search("firstzircon"), search("updatedzircon"), search("thirdzircon"))
            self.assertEqual((len(old), len(updated), len(third)), (0, 1, 1))
            indexed_bytes = index.read_bytes()
            execute("MEMORY_CPP", {"op": "delete", "namespace": ["one"], "key": "z-first"})
            self.assertEqual(index.read_bytes(), indexed_bytes)
            updated, second = execute("MEMORY_RUST", search("updatedzircon"), search("secondzircon"))
            self.assertEqual((len(updated), len(second)), (0, 1))
            execute("MEMORY_RUST", put("z-first", "transientzircon"), put("z-first", "finalzircon"))
            transient, final = execute("MEMORY_CPP", search("transientzircon"), search("finalzircon"))
            self.assertEqual((len(transient), len(final)), (0, 1))


if __name__ == "__main__":
    unittest.main()
