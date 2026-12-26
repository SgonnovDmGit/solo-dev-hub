import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { publish } from './publish-release.mjs';
import { buildWithRetry } from './bundle-retry.mjs';
import { bundles, collect, digest, filesFor, identity, repository } from './release-assets.mjs';
import { checkRunners, giteaEndpoint, release } from './release.mjs';

const build = { version: '1.2.3', tag: 'v1.2.3', commit: '1'.repeat(40), publish: true };
const packages = bundles(build.version);
const inventory = version => Object.fromEntries([...filesFor(Object.values(bundles(version)).flat()), 'latest.json']
  .map(name => [name, `hash:${name}`]));
const files = inventory(build.version);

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

test('a failed packaging download repeats only the packaging and keeps the first error', () => {
  const calls = [];
  const waits = [];
  const run = failures => command => {
    calls.push(command);
    if (calls.length <= failures) throw new Error(`failure ${calls.length}`);
    return 'built';
  };
  assert.equal(buildWithRetry(run(0), ms => waits.push(ms)), 'built');
  assert.deepEqual([calls.splice(0), waits.splice(0)], [['build'], []]);
  assert.equal(buildWithRetry(run(2), ms => waits.push(ms)), 'built');
  assert.deepEqual([calls.splice(0), waits.splice(0)], [['build', 'bundle', 'bundle'], [15_000, 30_000]]);
  assert.throws(() => buildWithRetry(run(9), ms => waits.push(ms)), /failure 1/);
  assert.equal(calls.length, 3);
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

const api = `https://api.github.com/repos/${repository}`;
const releases = `${api}/releases`;
const list = `${releases}?per_page=100`;
const pinned = `${releases}/731`;
const uploads = `https://uploads.github.com/repos/${repository}/releases/731/assets?name=`;
const tagSha = '2'.repeat(40);
const names = Object.keys(files).sort();
const uploaded = name => ({ name, state: 'uploaded', digest: files[name] });
const json = (data, status = 200, headers) => Response.json(data, { status, headers });
const lost = () => { throw new Error('private transport details'); };

// Exercise the actual HTTP adapter, including pagination, without network, timers or CI credentials.
function stubGithub(candidate = build) {
  const hashes = inventory(candidate.version);
  const state = {
    calls: [], writes: [], waits: [], release: null, commit: candidate.commit,
    run: () => publish(candidate, hashes, 'notes', client),
  };
  const client = {
    token: 'private-token',
    wait: ms => state.waits.push(ms),
    readFile: path => Buffer.from(path),
    fetch(url, options) {
      url = String(url);
      const { method, body } = options;
      const name = url.startsWith(uploads) ? decodeURIComponent(url.slice(uploads.length)) : null;
      const action = method === 'GET' ? url : method === 'PATCH' ? 'publish' : name ?? 'create';
      state.calls.push({ url, options, action });
      if (method !== 'GET') state.writes.push(action);
      function accept() {
        if (method === 'GET') {
          if (url === `${api}/git/ref/tags/${candidate.tag}`) return json({ object: { type: 'tag', sha: tagSha } });
          if (url === `${api}/git/tags/${tagSha}`) return json({ object: { type: 'commit', sha: state.commit } });
          if (url === list) return json(state.release ? [state.release] : []);
          if (url === pinned && state.release) return json(state.release);
        }
        if (method === 'POST' && url === releases) {
          state.release = { ...JSON.parse(body), id: 731, assets: [], upload_url: 'https://other.example.org/' };
          return json(state.release, 201);
        }
        if (method === 'POST' && name) {
          const asset = { name, state: 'uploaded', digest: hashes[name] };
          state.release.assets.push(asset);
          return json(asset, 201);
        }
        if (method === 'PATCH' && url === pinned) {
          Object.assign(state.release, JSON.parse(body));
          return json(state.release);
        }
        return json('private unexpected route', 400);
      }
      return state.intercept?.(action, accept) ?? accept();
    },
  };
  return state;
}

test('dispatch, runner check, wrong tag and failed or ambiguous searches never create', async () => {
  for (const flags of [{ publish: false }, { runnerCheck: true }]) {
    const s = stubGithub({ ...build, ...flags });
    await assert.rejects(s.run, /tag push/);
    assert.deepEqual(s.calls, []);
  }
  for (const failure of ['moved', 'lightweight', 'ambiguous', 'invalid', 'network', 'forbidden']) {
    const s = stubGithub();
    if (failure === 'moved') s.commit = 'old';
    s.intercept = action => {
      if (failure === 'lightweight') return json({ object: { type: 'commit', sha: build.commit } });
      if (action !== list) return;
      if (failure === 'ambiguous') return json([1, 2].map(id => ({ id, tag_name: build.tag })));
      if (failure === 'invalid') return json([{ tag_name: build.tag, id: '../wrong' }]);
      if (failure === 'network') lost();
      return json('private body', 403);
    };
    await assert.rejects(s.run, error => !String(error).includes('private'));
    assert.deepEqual(s.writes, []);
  }
});

test('a created ID bypasses the stale list, survives temporary 404 and pins every upload and PATCH', async () => {
  const s = stubGithub();
  let reads = 0;
  s.intercept = action => {
    if (action === list) return json([]);
    if (action === pinned && ++reads === 1) return json('not yet', 404);
  };
  await s.run();
  assert.deepEqual(s.writes, ['create', ...names, 'publish']);
  assert.equal(s.calls.filter(c => c.action === list).length, 1);
  assert.equal(s.waits.length, 1);
  for (const { url, options, action } of s.calls) {
    assert.equal(options.redirect, 'error');
    assert.equal(new Headers(options.headers).get('authorization'), 'Bearer private-token');
    assert.ok(options.signal instanceof AbortSignal);
    if (names.includes(action)) {
      assert.equal(url, uploads + encodeURIComponent(action));
      assert.equal(String(options.body), join('dist-ci/verified', action));
    }
  }
  assert.equal(s.release.name, `Solo Dev Hub ${build.tag}`);
  assert.equal(s.release.body, `notes\n\n<!-- sdh:${build.commit} -->`);
  assert.equal(s.release.draft, false);
  assert.deepEqual(s.release.assets, names.map(uploaded));
});

test('a lost create response polls every page for the exact tag, then reads the recovered ID', async () => {
  const s = stubGithub();
  const next = `${list}&page=2`;
  let pages = 0;
  s.intercept = (action, accept) => {
    if (action === list) return json([{ id: 8, tag_name: `${build.tag}0` }], 200, { link: `<${next}>; rel="next"` });
    if (action === next) return json(++pages < 3 ? [] : [s.release]);
    if (action === 'create') { accept(); lost(); }
  };
  await s.run();
  assert.deepEqual(s.calls.slice(2, 10).map(c => c.action), [list, next, 'create', list, next, list, next, pinned]);
  assert.deepEqual(s.writes, ['create', ...names, 'publish']);
});

test('a missing POST ID uses read-only recovery and a foreign marker cannot be adopted', async () => {
  for (const foreign of [false, true]) {
    const s = stubGithub();
    s.intercept = (action, accept) => {
      if (action !== 'create') return;
      accept();
      if (foreign) s.release.body = 'private foreign notes';
      return json({}, 201);
    };
    if (foreign) {
      await assert.rejects(s.run, /731.*Not the SDH release/);
      assert.deepEqual(s.writes, ['create']);
    } else {
      await s.run();
      assert.deepEqual(s.writes, ['create', ...names, 'publish']);
    }
  }
});

test('a failed second page stops search; a Link target never receives credentials', async () => {
  const s = stubGithub();
  s.intercept = action => {
    if (action === list) return json([], 200, { link: '<https://other.example.org/>; rel="next"' });
    if (action === `${list}&page=2`) return json('private body', 503);
  };
  await assert.rejects(s.run, /v1\.2\.3.*search.*503/);
  assert.deepEqual(s.calls.slice(2).map(c => c.url), [list, `${list}&page=2`]);
  assert.deepEqual(s.writes, []);
});

test('exhausting create recovery reports stage, tag, commit and last status without replay or secrets', async () => {
  for (const known of [true, false]) {
    const s = stubGithub();
    s.intercept = action => {
      if (!known && action === 'create') lost();
      if (action === pinned) return json('private body', 404);
    };
    await assert.rejects(s.run, ({ message }) => {
      for (const value of ['create', build.tag, build.commit, known ? '731' : '200', known ? '404' : 'not found'])
        assert.ok(message.includes(value), message);
      assert.doesNotMatch(message, /private/);
      return true;
    });
    assert.deepEqual(s.writes, ['create']);
    assert.equal(s.waits.length, 5);
  }
});

test('accepted uploads survive lost responses, conflicts and starter -> uploaded without repeated POST', async () => {
  const s = stubGithub();
  let pending = false;
  s.intercept = (action, accept) => {
    if (action === names[0]) { accept(); lost(); }
    if (action === names[1]) { accept(); pending = true; return json('conflict', 422); }
    if (action === pinned && pending) {
      pending = false;
      return json({ ...s.release, assets: [uploaded(names[0]), { name: names[1], state: 'starter' }] });
    }
  };
  await s.run();
  assert.deepEqual(s.writes, ['create', ...names, 'publish']);
  assert.deepEqual(s.release.assets, names.map(uploaded));
  assert.equal(s.waits.length, 1);
  await s.run();
  assert.deepEqual(s.writes, ['create', ...names, 'publish']);
  s.release.assets[0].digest = 'different';
  await assert.rejects(s.run, /Different GitHub bytes/);
  s.release.assets.shift();
  await assert.rejects(s.run, /public release/);
  assert.deepEqual(s.writes, ['create', ...names, 'publish']);
});

test('an unaccepted POST stops the draft; a new run sends only missing files', async () => {
  const s = stubGithub();
  s.intercept = action => { if (action === names[1]) lost(); };
  await assert.rejects(s.run, ({ message }) => message.includes(names[1]) && /731/.test(message) && /missing/.test(message));
  assert.deepEqual(s.writes, ['create', names[0], names[1]]);
  assert.deepEqual(s.release.assets, [uploaded(names[0])]);
  assert.equal(s.release.draft, true);
  s.intercept = null;
  await s.run();
  assert.deepEqual(s.writes, ['create', names[0], names[1], ...names.slice(1), 'publish']);
  assert.deepEqual(s.release.assets, names.map(uploaded));
});

test('a stale draft GET cannot make a listed public release writable again', async () => {
  const s = stubGithub();
  await s.run();
  s.intercept = action => {
    if (action === pinned) return json({ ...s.release, draft: true });
  };
  await assert.rejects(s.run, /public release/);
  assert.deepEqual(s.writes, ['create', ...names, 'publish']);
});

test('stuck starter, silent partial upload or moved tag cannot publish', async () => {
  for (const fault of ['starter', 'partial', 'moved']) {
    const s = stubGithub();
    s.intercept = (action, accept) => {
      if (action !== names.at(-1)) return;
      if (fault === 'partial') return json(uploaded(action), 201);
      if (fault === 'moved') { s.commit = 'different'; return; }
      accept();
      s.release.assets.at(-1).state = 'starter';
      lost();
    };
    await assert.rejects(s.run, fault === 'moved' ? /GitHub tag/ : /starter|missing/);
    if (fault === 'starter') await assert.rejects(s.run, /731.*latest\.json.*starter/);
    assert.deepEqual(s.writes, ['create', ...names]);
    assert.equal(s.release.draft, true);
  }
});

test('an ID, tag, marker, prerelease, file or digest mismatch stops immediately, including during polling', async () => {
  for (const change of [
    { id: 732 }, { tag_name: 'v1.2.4' }, { body: 'foreign' }, { prerelease: true },
    { assets: [uploaded('extra')] }, { assets: [uploaded(names[0]), uploaded(names[0])] },
    { assets: [{ ...uploaded(names[0]), digest: 'private bytes' }] },
  ]) {
    const s = stubGithub();
    s.intercept = action => {
      if (action === pinned && s.release.assets.length) return json({ ...s.release, ...change });
    };
    await assert.rejects(s.run, error => !String(error).includes('private'));
    assert.deepEqual(s.writes, ['create', names[0]]);
    assert.deepEqual(s.waits, []);
  }
});

test('lost PATCH requires the same public, complete release and never retries publication', async () => {
  for (const result of ['delayed', 'draft', 'incomplete', 'replaced']) {
    const s = stubGithub();
    let reads = 0;
    s.intercept = (action, accept) => {
      if (action === 'publish') {
        if (result !== 'draft') accept();
        if (result === 'incomplete') s.release.assets.pop();
        if (result === 'replaced') s.release.id++;
        lost();
      }
      if (action === pinned && s.writes.at(-1) === 'publish' && ++reads === 1 && result === 'delayed')
        return json({ ...s.release, draft: true });
    };
    if (result === 'delayed') await s.run();
    else await assert.rejects(s.run, /731/);
    assert.equal(reads, result === 'delayed' ? 2 : result === 'replaced' ? 1 : 6);
    assert.deepEqual(s.writes, ['create', ...names, 'publish']);
  }
});

test('prerelease is marked on creation and excluded from latest at publication', async () => {
  const s = stubGithub({ ...build, version: '1.2.3-rc.1', tag: 'v1.2.3-rc.1' });
  await s.run();
  const body = action => JSON.parse(s.calls.find(c => c.action === action).options.body);
  assert.equal(body('create').prerelease, true);
  assert.equal(body('publish').make_latest, 'false');
  assert.equal(s.release.prerelease, true);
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
