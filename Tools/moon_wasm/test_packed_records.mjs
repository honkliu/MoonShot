import assert from 'node:assert/strict';
import { test } from 'node:test';
import { parseMemoryLocator, readSelectedOriginal } from './packed_records.js';

test('packed records use UTF-8 byte offsets, not character offsets', async () => {
  const first = '{"text":"河流"}\n';
  const second = '{"text":"MoonShot memory"}\n';
  const file = new File([first, second], 'records.jsonl');
  const offset = new TextEncoder().encode(first).length;
  const length = new TextEncoder().encode(second).length;
  assert.equal(await readSelectedOriginal([file], `memory:records.jsonl#${offset}:${length}`), second);
  assert.equal(await readSelectedOriginal([], `memory:records.jsonl#${offset}:${length}`), null);
  await assert.rejects(readSelectedOriginal([file], `memory:records.jsonl#${offset}:${length + 1}`), /exceeds/);
});

test('invalid memory locators cannot fall through as ordinary paths', () => {
  for (const locator of ['memory:../records.jsonl#0:1', 'memory:records.jsonl#-1:2',
    'memory:records.jsonl#0:2extra', 'memory:records.jsonl#9007199254740991:1']) {
    assert.throws(() => parseMemoryLocator(locator));
  }
  assert.equal(parseMemoryLocator('Q:\\wiki\\page.md'), null);
});

test('selected ordinary originals still open, ambiguous basenames fail', async () => {
  const file = new File(['# Ordinary wiki page'], 'page.md');
  assert.equal(await readSelectedOriginal([file], 'Q:\\wiki\\page.md'), '# Ordinary wiki page');
  await assert.rejects(readSelectedOriginal([file, file], 'Q:\\wiki\\page.md'), /Multiple/);
});
