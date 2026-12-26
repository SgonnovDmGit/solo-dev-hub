import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { buildWithRetry } from './bundle-retry.mjs';
import { bundles, checkBranches, digest, filesFor, identity } from './release-assets.mjs';

const platform = process.argv[2];
const { commit, version, runnerCheck } = identity();
const targets = {
  linux: ['x86_64-unknown-linux-gnu', 'appimage,deb'],
  windows: ['x86_64-pc-windows-msvc', 'nsis'],
  macos: ['x86_64-apple-darwin', 'app,dmg'],
};
assert.equal({ linux: 'linux', darwin: 'macos', win32: 'windows' }[process.platform], platform);
if (runnerCheck) {
  const branch = process.env.GITHUB_REF.slice('refs/heads/'.length);
  assert(checkBranches[branch].includes(platform), 'Unexpected platform for runner check');
  assert(!process.env.TAURI_SIGNING_PRIVATE_KEY, 'Runner checks must not receive signing credentials');
} else {
  assert(process.env.TAURI_SIGNING_PRIVATE_KEY, 'Missing TAURI_SIGNING_PRIVATE_KEY');
}
const out = join('dist-ci', platform);
mkdirSync(out, { recursive: true });
const entries = bundles(version)[platform].map(([name, keys]) => [name, runnerCheck ? [] : keys]);
const files = {};

function build(target, formats) {
  buildWithRetry(command => execFileSync(process.execPath, [
    'node_modules/@tauri-apps/cli/tauri.js', command, '--ci', '--target', target,
    '--bundles', formats,
    ...(runnerCheck ? ['--config', '{"bundle":{"createUpdaterArtifacts":false}}'] : []),
    ...(command === 'build' ? ['--', '--locked'] : []),
  ], { stdio: 'inherit' }), ms => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms));
  return join(process.env.CARGO_TARGET_DIR || 'src-tauri/target', target, 'release/bundle');
}

function stage(dir, [name, keys], source = name.replace('Solo.Dev.Hub', 'Solo Dev Hub')) {
  for (const suffix of keys.length ? ['', '.sig'] : ['']) {
    const dest = join(out, name + suffix);
    copyFileSync(join(dir, source + suffix), dest);
    files[name + suffix] = digest(dest);
  }
}

if (platform === 'macos') {
  for (const arch of ['x86_64', 'aarch64']) {
    const dir = build(`${arch}-apple-darwin`, 'app,dmg');
    const app = join(dir, 'macos', 'Solo Dev Hub.app');
    const expected = arch === 'aarch64' ? 'arm64' : 'x86_64';
    const cpu = execFileSync('lipo', ['-archs', join(app, 'Contents/MacOS/solo-dev-hub')], { encoding: 'utf8' });
    assert.equal(cpu.trim(), expected);
    execFileSync('codesign', ['--verify', '--deep', '--strict', app], { stdio: 'inherit' });
    const index = arch === 'aarch64' ? 2 : 0;
    if (!runnerCheck) stage(join(dir, 'macos'), entries[index], 'Solo Dev Hub.app.tar.gz');
    stage(join(dir, 'dmg'), entries[index + 1]);
  }
} else {
  const dir = build(...targets[platform]);
  if (platform === 'windows') {
    stage(join(dir, 'nsis'), entries[0]);
  } else {
    stage(join(dir, 'appimage'), entries[0]);
    stage(join(dir, 'deb'), entries[1]);
  }
  assert.deepEqual(Object.keys(files), filesFor(entries));
}
writeFileSync(join(out, 'build.json'), JSON.stringify({ version, commit, files, runnerCheck }));
