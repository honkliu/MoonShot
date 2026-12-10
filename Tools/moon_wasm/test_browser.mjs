// Run against an already-running deployed serve.py and an owned CDP browser.
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';

const [server = 'http://127.0.0.1:18082', cdp = 'http://127.0.0.1:19228', indexPath, mode] = process.argv.slice(2);
assert.ok(indexPath, 'Pass server URL, browser CDP URL, and the actual memory.idx path');
const recordsPath = join(dirname(indexPath), 'records.jsonl');
const records = await readFile(recordsPath);
const target = await fetch(`${cdp}/json/new?${encodeURIComponent(server)}`, { method: 'PUT' }).then(r => r.json());
const socket = new WebSocket(target.webSocketDebuggerUrl);
await new Promise((resolve, reject) => { socket.onopen = resolve; socket.onerror = reject; });
let nextId = 0;
const pending = new Map();
const browserErrors = [];
socket.onmessage = event => {
  const message = JSON.parse(event.data);
  if (message.method === 'Runtime.exceptionThrown') browserErrors.push(message.params.exceptionDetails.text);
  const request = pending.get(message.id);
  if (!request) return;
  pending.delete(message.id);
  if (message.error) request.reject(new Error(JSON.stringify(message.error)));
  else request.resolve(message.result);
};
function send(method, params = {}) {
  return new Promise((resolve, reject) => {
    const id = ++nextId;
    pending.set(id, { resolve, reject });
    socket.send(JSON.stringify({ id, method, params }));
  });
}
async function evaluate(expression) {
  const response = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
  if (response.exceptionDetails) throw new Error(JSON.stringify(response.exceptionDetails));
  return response.result.value;
}
async function waitFor(expression) {
  const deadline = Date.now() + 30000;
  while (Date.now() < deadline) {
    if (await evaluate(expression)) return;
    await new Promise(resolve => setTimeout(resolve, 100));
  }
  throw new Error('Timed out: ' + expression + '; status: ' + await evaluate('document.querySelector("#status").textContent'));
}
async function selectFiles(selector, files) {
  const { root } = await send('DOM.getDocument');
  const { nodeId } = await send('DOM.querySelector', { nodeId: root.nodeId, selector });
  await send('DOM.setFileInputFiles', { nodeId, files });
}
async function search() {
  await evaluate(`document.querySelector('#doc-search').value = 'moonshot'; runDocumentSearch()`);
  const count = await evaluate(`document.querySelectorAll('#srch-out .sres').length`);
  assert.ok(count > 0, 'Actual index should return MoonShot text-search results');
  return count;
}
try {
  await send('Runtime.enable');
  await send('Page.enable');
  await send('Page.navigate', { url: server + '/index.html' });
  if (mode === '--local-only') {
    await waitFor(`typeof window._wasm !== 'undefined' && typeof window.runDocumentSearch === 'function'`);
    await selectFiles('#file-input', [indexPath, recordsPath]);
  }
  await waitFor(`document.querySelector('#status')?.textContent.includes('full parse')`);
  const encodedIndex = (await readFile(indexPath)).toString('base64');
  const metadata = await evaluate(`(async () => {
    const bytes = Uint8Array.from(atob(${JSON.stringify(encodedIndex)}), char => char.charCodeAt(0));
    const parsed = JSON.parse(window._wasm.parse_index(bytes));
    if (parsed.error) throw new Error(parsed.error);
    return { docs: parsed.header.num_docs, terms: parsed.header.num_terms, paths: parsed.docdata.map(doc => doc.path) };
  })()`);
  assert.equal(metadata.docs, metadata.paths.length);
  assert.ok(metadata.docs > 0);
  const remoteHits = await search();
  for (const path of metadata.paths) {
    const match = /^memory:records\.jsonl#(\d+):(\d+)$/.exec(path);
    assert.ok(match, 'Expected actual packed memory locator');
    const expected = records.subarray(Number(match[1]), Number(match[1]) + Number(match[2])).toString('utf8');
    JSON.parse(expected);
    await evaluate(`openFile(${JSON.stringify(path)})`);
    assert.equal(await evaluate(`document.querySelector('#file-viewer-body').textContent`), expected);
  }
  if (mode !== '--local-only') {
    assert.equal((await fetch(server + '/file?path=' + encodeURIComponent('memory:records.jsonl#0:999999999'))).status, 416);
    assert.equal((await fetch(server + '/file?path=' + encodeURIComponent('memory:../records.jsonl#0:1'))).status, 400);
  }
  await selectFiles('#file-input', [indexPath, recordsPath]);
  await waitFor(`document.querySelector('#status').textContent.includes('full parse')`);
  const localHits = await search();
  assert.equal(localHits, remoteHits);
  for (const path of metadata.paths) {
    const [, offset, length] = /^memory:records\.jsonl#(\d+):(\d+)$/.exec(path);
    await evaluate(`openFile(${JSON.stringify(path)})`);
    assert.equal(await evaluate(`document.querySelector('#file-viewer-body').textContent`),
      records.subarray(Number(offset), Number(offset) + Number(length)).toString('utf8'));
  }
  await selectFiles('#file-input', [indexPath]);
  await waitFor(`document.querySelector('#status').textContent.includes('full parse')`);
  await evaluate(`openFile(${JSON.stringify(metadata.paths[0])})`);
  assert.match(await evaluate(`document.querySelector('#file-viewer-body').textContent`), /Select the matching records.jsonl/);
  await selectFiles('#originals-input', [recordsPath]);
  await evaluate(`openFile(${JSON.stringify(metadata.paths[0])})`);
  assert.doesNotMatch(await evaluate(`document.querySelector('#file-viewer-body').textContent`), /Cannot open original/);
  const wikiPath = join(process.cwd(), 'Tools', 'moon_wasm', 'README.md');
  await selectFiles('#originals-input', [wikiPath]);
  await evaluate(`openFile(${JSON.stringify(wikiPath)})`);
  assert.ok(await evaluate(`document.querySelector('#file-viewer-body').classList.contains('markdown')`));
  assert.match(await evaluate(`document.querySelector('#file-viewer-body').textContent`), /MoonShot Index Viewer/);
  assert.deepEqual(browserErrors, []);
  console.log(JSON.stringify({ docs: metadata.docs, terms: metadata.terms, remoteHits, localHits,
    packedOriginalsVerified: metadata.paths.length, missingCompanionHint: true, addOriginals: true,
    ordinaryMarkdownOriginal: true, browserErrors }));
} finally {
  await fetch(`${cdp}/json/close/${target.id}`);
  socket.close();
}
