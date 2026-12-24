import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { publish } from './publish-release.mjs';
import { bundles, collect, digest, filesFor, identity } from './release-assets.mjs';
import { checkRunners, giteaEndpoint, release } from './release.mjs';

const build = { version: '1.2.3', tag: 'v1.2.3', commit: '1'.repeat(40), publish: true };
const packages = bundles(build.version);
const files = Object.fromEntries([...filesFor(Object.values(packages).flat()), 'latest.json'].map(name => [name, `hash:${name}`]));

test('Gitea credentials cannot follow a different server, owner or path', () => {
  const root = 'https://git.example.org/team';
  const check = url => giteaEndpoint(url, root, 'owner');
  assert.equal(check(`${root}/owner/solo-dev-hub`), `${root}/api/v1/repos/owner/solo-dev-hub/actions/runners`);
  for (const url of [
    'https://git.example.org.evil.example/team/owner/solo-dev-hub',
    `${root}/another/solo-dev-hub`, `${root}/owner/solo-dev-hub-extra`, 'http://git.example.org/team/owner/solo-dev-hub',
  ]) assert.throws(() => check(url));
});

test('Mac proof is push-only and cannot become a release or run as a rehearsal', () => {
  const env = {
    GITHUB_SHA: git('rev-parse', 'HEAD'),
    GITHUB_EVENT_NAME: 'push',
    GITHUB_REF: 'refs/heads/ci/macos-check',
  };
  const proof = identity(env);
  assert.equal(proof.runnerCheck, true);
  assert.equal(proof.publish, false);
  assert.throws(() => identity({ ...env, GITHUB_EVENT_NAME: 'workflow_dispatch' }), /Unexpected build ref/);
  const tag = identity({ ...env, GITHUB_REF: `refs/tags/${proof.tag}` });
  assert.equal(tag.runnerCheck, false);
  assert.equal(tag.publish, true);
});

test('assembly rejects mixed commits, changed bytes and a missing Linux deb', () => {
  for (const fault of ['commit', 'changed', 'missing', 'runnerCheck']) {
    const root = tempForAssembly(fault);
    try {
      const expected = { commit: /Wrong macos/, changed: /Changed/, missing: /deep-equal/, runnerCheck: /never release/ };
      assert.throws(() => collect(root, build), expected[fault]);
    } finally {
      rmSync(root, { recursive: true, force: true });
    }
  }
});

function tempForAssembly(fault) {
  const root = mkdtempSync(join(tmpdir(), 'sdh-assembly-'));
  for (const [platform, entries] of Object.entries(packages)) {
    const dir = join(root, platform);
    mkdirSync(dir);
    const assets = {};
    for (const name of filesFor(entries)) {
      if (fault === 'missing' && name.endsWith('.deb')) continue;
      const path = join(dir, name);
      writeFileSync(path, name);
      assets[name] = digest(path);
      if (fault === 'changed' && name.endsWith('.AppImage')) writeFileSync(path, 'other');
    }
    const commit = fault === 'commit' && platform === 'macos' ? 'old' : build.commit;
    writeFileSync(join(dir, 'build.json'), JSON.stringify({ commit, version: build.version, files: assets, runnerCheck: fault === 'runnerCheck' }));
  }
  return root;
}

function stubGithub() {
  const state = { writes: [], draft: null, commit: build.commit };
  return {
    state,
    checkTag({ commit }) { assert.equal(state.commit, commit, 'Wrong GitHub tag'); },
    find() { return state.draft; },
    create(tag, body, prerelease) {
      state.writes.push('create');
      state.draft = { id: 1, tag_name: tag, draft: true, assets: [], body, prerelease };
    },
    upload(tag, names) {
      state.writes.push('upload');
      for (const name of names) {
        state.draft.assets.push({ name, state: 'uploaded', digest: files[name] });
        if (state.interrupt) throw new Error('upload interrupted');
      }
    },
    publish() {
      state.writes.push('publish');
      state.draft.draft = false;
    },
  };
}

test('dispatch and mismatched GitHub tags never create a release', () => {
  const client = stubGithub();
  assert.throws(() => publish({ ...build, publish: false }, files, '', client), /tag push/);
  client.state.commit = 'old';
  assert.throws(() => publish(build, files, '', client), /Wrong GitHub tag/);
  assert.deepEqual(client.state.writes, []);
});

test('interrupted draft resumes only missing files and a published release is immutable', () => {
  const client = stubGithub();
  client.state.interrupt = true;
  const run = () => publish(build, files, 'notes', client);
  assert.throws(run, /interrupted/);
  assert.equal(client.state.draft.draft, true);
  client.state.interrupt = false;
  run();
  run();
  assert.equal(client.state.draft.assets.length, 13);
  client.state.draft.assets[0].digest = 'different';
  assert.throws(run, /Different GitHub bytes/);
  assert.deepEqual(client.state.writes, ['create', 'upload', 'upload', 'publish']);
});

test('a silent partial upload or a moved tag cannot publish a draft', () => {
  for (const partial of [true, false]) {
    const client = stubGithub();
    const upload = client.upload;
    client.upload = (tag, names) => {
      upload(tag, partial ? names.slice(1) : names);
      if (!partial) client.state.commit = 'different';
    };
    assert.throws(() => publish(build, files, 'notes', client), /Incomplete|Wrong GitHub tag/);
    assert.equal(client.state.draft.draft, true);
  }
});

const git = (...args) => execFileSync('git', args, { encoding: 'utf8' }).trim();
function checkout(t) {
  const original = process.cwd();
  const dir = mkdtempSync(join(tmpdir(), 'sdh-release-'));
  process.chdir(dir);
  // Restore before cleanup even on Windows, which locks the current directory.
  t.after(() => {
    process.chdir(original);
    rmSync(dir, { recursive: true, force: true });
  });
  git('init', '-q', '-b', 'master');
  git('config', 'user.email', 'release@example.org');
  git('config', 'user.name', 'Release Test');
  git('config', 'commit.gpgSign', 'false');
  git('config', 'tag.gpgSign', 'false');
  git('commit', '-qm', 'base', '--allow-empty');
  git('switch', '-qc', 'dev');
  writeFileSync('version', build.version);
  git('add', 'version');
  git('commit', '-qm', 'candidate');
  for (const name of ['origin', 'gitea']) {
    git('init', '--bare', '-q', `.git/${name}.git`);
    git('remote', 'add', name, join(dir, '.git', `${name}.git`));
    git('push', '-q', name, 'master', 'dev');
  }
}

const runners = ['windows', 'macos'].map(os => ({ status: 'online', labels: [{ name: `sdh-${os}` }] }));
const account = [{ status: 'online', labels: [{ name: 'ubuntu-latest' }] }];
const run = (pool = runners) => release(build.version, 'test', () => checkRunners(pool, account));

test('the Linux job uses the owner runner, Windows and Mac must be repo-scoped', () => {
  checkRunners([runners[0]], account, ['windows', 'linux']);
  assert.throws(() => checkRunners([runners[0]], account), /macos/);
  assert.throws(() => checkRunners([runners[1]], [...account, runners[0]]), /windows/);
  assert.throws(() => checkRunners(runners, [{ ...account[0], disabled: true }]), /linux/);
  assert.throws(() => checkRunners(runners, [{ ...account[0], status: 'offline' }]), /linux/);
  assert.throws(() => checkRunners([...runners, ...account], []), /linux/);
});

test('offline Mac prevents tagging; a normal release sends identical annotated tags', async t => {
  checkout(t);
  const before = git('rev-parse', 'master');
  await assert.rejects(run([runners[0], { ...runners[1], status: 'offline' }]), /macos/);
  assert.equal(git('rev-parse', 'master'), before);
  assert.equal(git('tag'), '');
  await run();
  const refs = git('ls-remote', 'origin', 'refs/heads/master', 'refs/tags/*');
  assert.equal(git('ls-remote', 'gitea', 'refs/heads/master', 'refs/tags/*'), refs);
  assert.equal(git('cat-file', '-t', build.tag), 'tag');
  assert.equal(git('rev-parse', 'master^2'), git('rev-parse', 'dev'));
  assert.equal(git('branch', '--show-current'), 'dev');
});

test('Gitea rejecting a push leaves GitHub intact and retry uses the original tag', async t => {
  checkout(t);
  const hook = '.git/gitea.git/hooks/pre-receive';
  writeFileSync(hook, '#!/bin/sh\nexit 1\n', { mode: 0o755 });
  await assert.rejects(run(), /push --atomic gitea/);
  const before = git('ls-remote', 'origin');
  assert.match(before, /refs\/tags\/v1.2.3/);
  assert.equal(git('ls-remote', '--tags', 'gitea'), '');
  writeFileSync(hook, '#!/bin/sh\nexit 0\n');
  await run();
  assert.equal(git('ls-remote', 'origin'), before);
  assert.equal(git('ls-remote', '--tags', 'origin'), git('ls-remote', '--tags', 'gitea'));
});

test('divergent Gitea master or conflicting remote tag stops before release', async t => {
  checkout(t);
  const before = git('ls-remote', 'origin');
  git('push', '-q', 'gitea', 'dev:master');
  await assert.rejects(run(), /Unexpected gitea\/master/);
  assert.equal(git('ls-remote', 'origin'), before);
  assert.equal(git('tag'), '');
  git('push', '-q', 'gitea', `dev:refs/tags/${build.tag}`);
  await assert.rejects(run(), /Tag already exists/);
  assert.equal(git('ls-remote', 'origin'), before);
  assert.equal(git('tag'), '');
});
