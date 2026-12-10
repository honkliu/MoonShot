import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process';
import { createConnection } from 'node:net';
import { createInterface } from 'node:readline';
import { createRequire } from 'node:module';

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

export interface ClientOptions {
  directory?: string;
  command?: string[];
  address?: { host: string; port: number };
  timeoutMs?: number;
}

export class MemoryClient {
  private native?: { request(request: string): Promise<string>; close(): void };
  private child?: ChildProcessWithoutNullStreams;
  private queue: Promise<unknown> = Promise.resolve();
  private pending?: { resolve: (value: string) => void; reject: (error: Error) => void };
  private failure?: Error;
  private closed = false;

  constructor(private readonly options: ClientOptions) {
    if (options.timeoutMs !== undefined && (!Number.isFinite(options.timeoutMs) || options.timeoutMs <= 0)) {
      throw new Error('timeoutMs must be a positive finite number');
    }
    if ([options.directory, options.command, options.address].filter((value) => value !== undefined).length !== 1) {
      throw new Error('provide exactly one of directory, command or address');
    }
    if (options.directory !== undefined) {
      const { NativeMemory } = createRequire(import.meta.url)('../native/binding.cjs');
      this.native = new NativeMemory(options.directory);
    } else if (options.command) {
      if (!options.command.length) throw new Error('command must be a nonempty argument array');
      this.child = spawn(options.command[0], options.command.slice(1), { stdio: 'pipe', windowsHide: true });
      this.child.stderr.on('data', (chunk) => process.stderr.write(chunk));
      const reader = createInterface({ input: this.child.stdout });
      reader.on('line', (line) => {
        const pending = this.pending;
        this.pending = undefined;
        if (pending) pending.resolve(line);
        else this.fail(new Error('unexpected memory backend output'));
      });
      this.child.on('error', (error) => this.fail(error));
      this.child.on('exit', () => {
        if (!this.closed) this.fail(new Error('memory backend exited'));
      });
      this.child.stdin.on('error', (error) => this.fail(error));
    }
  }

  private fail(error: Error) {
    this.failure = error;
    this.pending?.reject(error);
    this.pending = undefined;
  }

  request(request: Record<string, unknown>, signal?: AbortSignal): Promise<Json> {
    const run = async () => {
      signal?.throwIfAborted();
      if (this.closed) throw new Error('memory client is closed');
      if (this.failure) throw this.failure;
      const line = JSON.stringify(request) + '\n';
      const raw = await this.exchange(line);
      const response = JSON.parse(raw);
      if (!response.ok) throw new Error(response.error ?? 'memory request failed');
      signal?.throwIfAborted();
      return response.result as Json;
    };
    const result = this.queue.then(run, run);
    this.queue = result.catch(() => undefined);
    return result;
  }

  private exchange(line: string): Promise<string> {
    if (this.native) return this.native.request(line);
    const timeoutMs = this.options.timeoutMs ?? 30_000;
    if (this.options.address) {
      return new Promise((resolve, reject) => {
        const socket = createConnection(this.options.address!);
        let response = '';
        let complete = false;
        socket.setEncoding('utf8');
        socket.setTimeout(timeoutMs, () => socket.destroy(new Error('memory request timed out')));
        socket.on('connect', () => socket.write(line));
        socket.on('data', (chunk) => {
          response += chunk;
          const newline = response.indexOf('\n');
          if (newline >= 0) { complete = true; resolve(response.slice(0, newline)); socket.destroy(); }
        });
        socket.on('error', reject);
        socket.on('close', () => { if (!complete) reject(new Error('memory backend closed the connection')); });
      });
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const error = new Error('memory request timed out');
        this.fail(error);
        this.child?.kill();
      }, timeoutMs);
      this.pending = {
        resolve: (value) => { clearTimeout(timer); resolve(value); },
        reject: (error) => { clearTimeout(timer); reject(error); },
      };
      this.child!.stdin.write(line, (error) => { if (error) this.fail(error); });
    });
  }

  readDocument(locator: string, signal?: AbortSignal): Promise<Json> {
    return this.request({ op: 'read_source', locator }, signal);
  }

  async close(): Promise<void> {
    await this.queue;
    if (this.closed) return;
    this.closed = true;
    this.native?.close();
    const child = this.child;
    if (!child || child.pid === undefined || child.exitCode !== null || child.signalCode !== null) return;
    await new Promise<void>((resolve) => {
      const timer = setTimeout(() => child.kill(), 5000);
      child.once('exit', () => { clearTimeout(timer); resolve(); });
      child.stdin.end();
    });
  }
}
