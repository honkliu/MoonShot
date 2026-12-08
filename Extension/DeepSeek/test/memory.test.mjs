import assert from 'node:assert/strict';
import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { Context } from '@deepseek-ai/cordis';
import ToolsService from '@deepseek-ai/dsh-tools';
import { NativeToolRegistry } from '@deepseek-ai/dsh-tools/pipeline';
import SystemPrompt from '@deepseek-ai/dsh-system-prompt';
import SessionProjections from '@deepseek-ai/dsh-session-projection';
import * as plugin from '../dist/index.js';

const binaries = [process.env.MOONSHOT_MEMORY_CPP, process.env.MOONSHOT_MEMORY_RS].filter(Boolean);

for (const binary of binaries) {
  test(`Harness plugin uses the real tool execution pipeline: ${binary}`, async () => {
    const root = await mkdtemp(join(tmpdir(), 'moonshot-harness-'));
    const ctx = new Context();
    try {
      await ctx.plugin(SessionProjections);
      await ctx.plugin(SystemPrompt, { includeHarnessIdentity: false, includeRuntimeContext: false });
      await ctx.plugin(ToolsService);
      await ctx.plugin({
        name: 'native-root', inject: ['tools'],
        apply(ctx) { ctx.tools.setRoot(new NativeToolRegistry()); },
      });
      const fiber = await ctx.plugin(plugin, { command: [binary, root], namespace: ['users', 'one'] });
      assert.deepEqual(ctx.tools.getAll().map((t) => t.name).sort(), ['memory_delete', 'memory_get', 'memory_history', 'memory_put', 'memory_search']);
      let counter = 0;
      const call = async (name, args) => {
        const batch = await ctx.tools.execute({
          calls: [{ type: 'tool-call', id: `test-${counter++}`, name, arguments: JSON.stringify(args) }],
          signal: new AbortController().signal,
        });
        const result = batch.results[0].result;
        assert.ok(!result.isError, JSON.stringify(result));
        return result.value;
      };
      const saved = await call('memory_put', { key: 'atlas', value: { text: 'harnessquartz' }, namespace: ['other'] });
      assert.deepEqual(saved.namespace, ['users', 'one']);
      const found = await call('memory_search', { query: 'harnessquartz', namespace: ['other'], op: 'delete' });
      assert.equal(found.length, 1);
      assert.equal((await call('memory_get', { key: 'atlas' })).value.text, 'harnessquartz');
      assert.equal(await call('memory_delete', { key: 'atlas' }), true);
      assert.equal(await call('memory_get', { key: 'atlas' }), null);
      assert.equal((await call('memory_get', { key: 'atlas', revision: saved.revision })).value.text, 'harnessquartz');
      assert.equal((await call('memory_history', { key: 'atlas' })).length, 2);
      await fiber.dispose();
      assert.equal(ctx.tools.getAll().length, 0);
    } finally {
      await ctx.fiber.dispose();
      await rm(root, { recursive: true, force: true });
    }
  });

  test(`client serialization and cancellation: ${binary}`, async () => {
    const root = await mkdtemp(join(tmpdir(), 'moonshot-client-'));
    const client = new plugin.MemoryClient({ command: [binary, root] });
    try {
      await Promise.all(Array.from({ length: 8 }, (_, i) => client.request({ op: 'put', namespace: ['parallel'], key: String(i), value: { text: 'concurrentmemory' } })));
      const found = await client.request({ op: 'search', namespace: ['parallel'], query: 'concurrentmemory', limit: 20 });
      assert.equal(found.length, 8);
      const controller = new AbortController();
      controller.abort();
      await assert.rejects(client.request({ op: 'delete', namespace: ['parallel'], key: '0' }, controller.signal), { name: 'AbortError' });
      assert.notEqual(await client.request({ op: 'get', namespace: ['parallel'], key: '0' }), null);
      await assert.rejects(client.request({ op: 'unknown' }));
      assert.equal((await client.request({ op: 'info' })).records, 8);
    } finally {
      await client.close();
      await rm(root, { recursive: true, force: true });
    }
  });
}

test('native backend was supplied', () => assert.ok(binaries.length, 'set MOONSHOT_MEMORY_CPP and/or MOONSHOT_MEMORY_RS'));
