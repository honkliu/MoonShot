import type { Context } from '@deepseek-ai/cordis';
import { defineTool, type ToolDefinition } from '@deepseek-ai/dsh-tools';
import { MemoryClient, type ClientOptions } from './client.js';

export { MemoryClient } from './client.js';
export type { ClientOptions } from './client.js';

export const name = 'moonshot-memory';
export const inject = ['tools'];

export interface Config extends ClientOptions {
  namespace: string[];
}

export function createMemoryTools(client: MemoryClient, namespace: readonly string[]): ToolDefinition[] {
  if (!namespace.length || namespace.some((part) => typeof part !== 'string' || !part.length)) {
    throw new Error('namespace must contain nonempty strings');
  }
  const scope = [...namespace];
  const output = {
    schema: { type: 'json' as const },
    render: (_args: unknown, value: unknown) => [{ type: 'text' as const, text: JSON.stringify(value) }],
  };
  return [
    defineTool({
      name: 'memory_put',
      description: 'Save or replace durable memory by key. Preserve source references in the value when available. Scope is fixed by the host.',
      parameters: {
        key: { type: 'string', required: true },
        value: { type: 'object', additionalProperties: true, required: true },
      },
      output,
      execute: (args, exec) => client.request({ op: 'put', namespace: scope, key: args.key, value: args.value }, exec.signal),
    }),
    defineTool({
      name: 'memory_get',
      description: 'Read an exact durable memory by key; returns null when absent.',
      parameters: { key: { type: 'string', required: true }, revision: { type: 'integer' } },
      output,
      execute: (args, exec) => client.request({ op: 'get', namespace: scope, key: args.key, revision: args.revision }, exec.signal),
    }),
    defineTool({
      name: 'memory_search',
      description: 'Search durable memory using Moonshot lexical query syntax. Omit query to list recent records. Use offset to read further results.',
      parameters: {
        query: { type: 'string' },
        filter: { type: 'object', additionalProperties: true },
        limit: { type: 'integer' },
        offset: { type: 'integer' },
      },
      output,
      execute: (args, exec) => client.request({
        op: 'search', namespace: scope, query: args.query,
        filter: args.filter, limit: args.limit, offset: args.offset,
      }, exec.signal),
    }),
    defineTool({
      name: 'memory_history',
      description: 'Read original memory revisions and deletion events. Continue using the last revision as after_revision. Scope is fixed by the host.',
      parameters: {
        key: { type: 'string' },
        after_revision: { type: 'integer' },
        limit: { type: 'integer' },
      },
      output,
      execute: (args, exec) => client.request({
        op: 'history', namespace: scope, key: args.key,
        after_revision: args.after_revision, limit: args.limit,
      }, exec.signal),
    }),
    defineTool({
      name: 'memory_read',
      description: 'Read an original packed memory document using a search result source locator. Scope is fixed by the host.',
      parameters: { locator: { type: 'string', required: true } },
      output,
      execute: async (args, exec) => {
        const item = await client.readDocument(args.locator, exec.signal);
        if (!item || typeof item !== 'object' || Array.isArray(item) || JSON.stringify(item.namespace) !== JSON.stringify(scope)) {
          throw new Error('source is outside this plugin namespace');
        }
        return item;
      },
    }),
    defineTool({
      name: 'memory_delete',
      description: 'Remove a memory from active retrieval by key. Original log evidence is retained; this is not physical erasure.',
      parameters: { key: { type: 'string', required: true } },
      output,
      execute: (args, exec) => client.request({ op: 'delete', namespace: scope, key: args.key }, exec.signal),
    }),
  ];
}

export async function apply(ctx: Context, config: Config) {
  const client = new MemoryClient(config);
  ctx.effect(() => () => client.close());
  await client.request({ op: 'info' });
  for (const tool of createMemoryTools(client, config.namespace)) ctx.tools.register(tool);
}
