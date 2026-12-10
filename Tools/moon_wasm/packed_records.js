export function parseMemoryLocator(path) {
  if (!path.startsWith('memory:')) return null;
  const match = /^memory:records\.jsonl#(\d+):(\d+)$/.exec(path);
  if (!match) throw new Error('Invalid packed memory locator: ' + path);
  const offset = Number(match[1]);
  const length = Number(match[2]);
  if (!Number.isSafeInteger(offset) || !Number.isSafeInteger(length) ||
      !Number.isSafeInteger(offset + length)) {
    throw new Error('Packed memory range is too large');
  }
  return { filename: 'records.jsonl', offset, length };
}

export function findSelectedOriginal(files, path) {
  const normalized = path.replaceAll('\\', '/');
  const exact = files.find(file => (file.webkitRelativePath || file.name) === normalized);
  if (exact) return exact;
  const basename = normalized.split('/').pop();
  const matches = files.filter(file => file.name === basename);
  if (matches.length > 1) throw new Error('Multiple selected originals match ' + basename);
  return matches[0] || null;
}

export async function readSelectedOriginal(files, path) {
  const locator = parseMemoryLocator(path);
  const file = findSelectedOriginal(files, locator ? locator.filename : path);
  if (!file) return null;
  if (!locator) return file.text();
  if (locator.offset + locator.length > file.size) {
    throw new Error('Packed memory range exceeds selected records.jsonl; select the matching originals');
  }
  const bytes = await file.slice(locator.offset, locator.offset + locator.length).arrayBuffer();
  return new TextDecoder('utf-8', { fatal: true }).decode(bytes);
}
