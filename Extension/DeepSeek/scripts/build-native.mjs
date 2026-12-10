import { spawnSync } from 'node:child_process';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
const cli = fileURLToPath(new URL('dist/cli.js', import.meta.resolve('@napi-rs/cli/package.json')));
const result = spawnSync(process.execPath, [
  cli, 'build', '--platform', '--release',
  '--manifest-path', resolve(root, '..', '..', 'RustBlade', 'src', 'Extension', 'DeepSeek', 'Cargo.toml'),
  '--output-dir', resolve(root, 'native'),
  '--js', 'binding.cjs', '--dts', 'binding.d.cts',
], { cwd: root, stdio: 'inherit' });
if (result.error) throw result.error;
process.exitCode = result.status ?? 1;
