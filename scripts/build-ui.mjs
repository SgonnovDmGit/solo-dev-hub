// Builds the interface: `npm run build`, also called by Tauri.
//
// On Windows Tauri starts it from the path as typed, for example `f:\...`, while
// Node and Vite resolve the same folder as `F:\...`. SvelteKit is then loaded
// twice, and the nested build orders its modules differently from run to run:
// most of the results fail at startup and the window stays white.
import { spawnSync } from 'node:child_process';
import { readdirSync, readFileSync, realpathSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = realpathSync.native(fileURLToPath(new URL('..', import.meta.url)));
const vite = join(root, 'node_modules', 'vite', 'bin', 'vite.js');
const { status, error } = spawnSync(process.execPath, [vite, 'build'], {
  cwd: root,
  stdio: 'inherit',
});
if (error) throw error;
if (status !== 0) process.exit(status ?? 1);

// Each copy of SvelteKit names the build after its own start time.
const out = join(root, 'build');
const files = readdirSync(join(out, '_app'), { recursive: true })
  .filter((name) => name.endsWith('.js'))
  .map((name) => join(out, '_app', name));
const ids = [join(out, 'index.html'), ...files]
  .flatMap((file) => readFileSync(file, 'utf8').match(/__sveltekit_[a-z0-9]+/g) ?? []);
if (new Set(ids).size !== 1) {
  console.error(`The interface mixes several builds: ${[...new Set(ids)].join(', ') || 'no id found'}`);
  process.exit(1);
}
