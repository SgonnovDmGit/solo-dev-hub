import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { copyFileSync, lstatSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

export const repository = 'SgonnovDmGit/solo-dev-hub';
export const platforms = ['windows', 'linux', 'macos'];
export const checkBranches = { 'ci/runner-check': ['windows', 'linux'], 'ci/macos-check': ['macos'] };
export const config = JSON.parse(readFileSync('src-tauri/tauri.conf.json', 'utf8'));
export const readJson = file => JSON.parse(readFileSync(file, 'utf8'));

// The two Tauri macOS builds produce identically named archives in separate target trees.
export function bundles(version) {
  const prefix = `Solo.Dev.Hub_${version}`;
  return {
    windows: [
      [`${prefix}_x64-setup.exe`, ['windows-x86_64', 'windows-x86_64-nsis']],
    ],
    linux: [
      [`${prefix}_amd64.AppImage`, ['linux-x86_64', 'linux-x86_64-appimage']],
      [`${prefix}_amd64.deb`, ['linux-x86_64-deb']],
    ],
    macos: [
      ['Solo.Dev.Hub_x64.app.tar.gz', ['darwin-x86_64', 'darwin-x86_64-app']],
      [`${prefix}_x64.dmg`, []],
      ['Solo.Dev.Hub_aarch64.app.tar.gz', ['darwin-aarch64', 'darwin-aarch64-app']],
      [`${prefix}_aarch64.dmg`, []],
    ],
  };
}

export function filesFor(entries) {
  return entries.flatMap(([name, keys]) => keys.length ? [name, `${name}.sig`] : [name]);
}

export function digest(path) {
  const stat = lstatSync(path);
  assert(stat.isFile() && stat.size > 0, `Missing or empty asset: ${path}`);
  return 'sha256:' + createHash('sha256').update(readFileSync(path)).digest('hex');
}

export function identity(env = process.env) {
  const { GITHUB_SHA: sha, GITHUB_EVENT_NAME: event, GITHUB_REF: ref } = env;
  assert.match(sha, /^[0-9a-f]{40}$/);
  const git = (...args) => execFileSync('git', args, { encoding: 'utf8' }).trim();
  const commit = git('rev-parse', 'HEAD');
  assert.equal(git('rev-parse', `${sha}^{commit}`), commit, 'Unexpected checkout');
  const version = config.version;
  assert.match(version, /^\d+\.\d+\.\d+(?:-(?:alpha|beta|rc)[.\d]*)?$/);
  assert.equal(readJson('package.json').version, version);
  const tag = `v${version}`;
  assert(['workflow_dispatch', 'push'].includes(event), 'Unsupported trigger');
  const manualMaster = event === 'workflow_dispatch' && ref === 'refs/heads/master';
  const runnerCheck = event === 'push' && Object.keys(checkBranches).some(branch => ref === `refs/heads/${branch}`);
  assert(manualMaster || runnerCheck || ref === 'refs/heads/dev' || ref === `refs/tags/${tag}`, 'Unexpected build ref');
  return { commit, version, tag, runnerCheck, publish: event === 'push' && ref === `refs/tags/${tag}` };
}

export function collect(root, { commit, version }) {
  const out = join(root, 'verified');
  mkdirSync(out);
  for (const [platform, entries] of Object.entries(bundles(version))) {
    const dir = join(root, platform);
    const record = readJson(join(dir, 'build.json'));
    assert(!record.runnerCheck, 'Runner checks are never release candidates');
    const names = filesFor(entries);
    assert.deepEqual(readdirSync(dir).sort(), [...names, 'build.json'].sort());
    assert.equal(record.commit, commit, `Wrong ${platform} commit`);
    assert.equal(record.version, version, `Wrong ${platform} version`);
    for (const file of names) {
      const src = join(dir, file);
      assert.equal(digest(src), record.files[file], `Changed ${file}`);
      copyFileSync(src, join(out, file));
    }
  }
  return out;
}

export function manifest(dir, { version, notes, date }) {
  const entries = Object.values(bundles(version)).flat();
  const files = filesFor(entries);
  assert.deepEqual(readdirSync(dir).sort(), files.sort(), 'Incomplete release');
  const signed = [];
  const platforms = {};
  for (const [name, keys] of entries) {
    const file = join(dir, name);
    if (!keys.length) continue;
    signed.push(file);
    const signature = readFileSync(`${file}.sig`, 'utf8').trim();
    const url = `https://github.com/${repository}/releases/download/v${version}/${name}`;
    for (const key of keys) platforms[key] = { signature, url };
  }
  execFileSync('cargo', [
    'run', '--quiet', '--locked', '--manifest-path', 'scripts/verify-updater/Cargo.toml',
    '--', config.plugins.updater.pubkey, ...signed,
  ], { stdio: 'inherit' });
  return { version, notes, pub_date: date, platforms };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const build = identity();
  const dir = collect('dist-ci', build);
  const notes = execFileSync(process.execPath, ['scripts/extract-changelog.mjs', build.version], { encoding: 'utf8' }).trim();
  assert(notes, 'Empty release notes');
  const date = execFileSync('git', ['show', '-s', '--format=%cI', 'HEAD'], { encoding: 'utf8' }).trim();
  const data = manifest(dir, { ...build, notes, date: new Date(date).toISOString() });
  writeFileSync(join(dir, 'latest.json'), JSON.stringify(data, null, 2) + '\n');
  const files = Object.fromEntries(readdirSync(dir).map(name => [name, digest(join(dir, name))]));
  writeFileSync('dist-ci/verified.json', JSON.stringify({ ...build, files }));
  console.log(`Verified ${build.commit}: ${Object.keys(files).length} files, ${Object.keys(data.platforms).length} updater entries`);
}
