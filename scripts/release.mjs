import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { config, platforms, readJson, repository } from './release-assets.mjs';

function git(...args) {
  const env = { ...process.env, GIT_TERMINAL_PROMPT: '0' };
  delete env.GT_TOKEN;
  return execFileSync('git', args, { encoding: 'utf8', env, stdio: ['ignore', 'pipe', 'inherit'] }).trim();
}

function remote(name) {
  const fetch = git('remote', 'get-url', '--all', name);
  assert(git('remote', 'get-url', '--push', '--all', name) === fetch, `Unexpected ${name} push URL`);
  assert(!fetch.includes('\n'), `Multiple ${name} URLs`);
  return fetch.replace(/\.git$/, '');
}

export function giteaEndpoint(url, host, user) {
  assert(host && user, 'Set GT_HOST (HTTPS base URL) and GT_USER (repository owner)');
  assert(URL.canParse(host), 'GT_HOST must be an HTTPS base URL');
  const base = new URL(host);
  assert(base.protocol === 'https:' && !base.username && !base.password && !base.search && !base.hash,
    'Expected an HTTPS Gitea URL without credentials');
  assert.match(user, /^[A-Za-z0-9_-][A-Za-z0-9_.-]*$/);
  const root = base.href.replace(/\/$/, '');
  const path = `${user}/solo-dev-hub`;
  assert(url === `${root}/${path}`, 'Gitea remote does not match GT_HOST and GT_USER');
  return `${root}/api/v1/repos/${path}/actions/runners`;
}

export function checkRunners(runners) {
  const missing = platforms.filter(platform => !runners.some(runner =>
    runner.status === 'online' && !runner.disabled &&
    runner.labels.some(label => label.name.split(':')[0] === `sdh-${platform}`)));
  assert(!missing.length, `Offline or unavailable Gitea runners: ${missing.join(', ')}. No tag sent.`);
}

async function preflight() {
  const origin = remote('origin');
  assert([`https://github.com/${repository}`, `git@github.com:${repository}`].includes(origin),
    'Unexpected GitHub repository');
  const { GT_HOST, GT_USER, GT_TOKEN } = process.env;
  assert(git('remote').split('\n').includes('gitea'), 'Configure the gitea remote first (docs/RELEASING.md)');
  const endpoint = giteaEndpoint(remote('gitea'), GT_HOST, GT_USER);
  assert(GT_TOKEN, 'GT_TOKEN required for the Gitea runner check');
  const runners = [];
  for (let page = 1; ; page++) {
    const response = await fetch(`${endpoint}?page=${page}`, {
      headers: { Authorization: `token ${GT_TOKEN}` }, redirect: 'error', signal: AbortSignal.timeout(15000),
    });
    assert(response.ok, `Gitea runner check: HTTP ${response.status}`);
    const data = await response.json();
    runners.push(...data.runners);
    if (runners.length >= data.total_count) break;
    assert(data.runners.length, 'Incomplete runner list');
  }
  checkRunners(runners);
  console.log('Gitea: Linux, Windows and macOS runners online.');
}

function refs(name, tag) {
  const rows = git('ls-remote', name, 'refs/heads/dev', 'refs/heads/master', `refs/tags/${tag}`, `refs/tags/${tag}^{}`);
  const byRef = new Map(rows.split('\n').map(row => row.split('\t').reverse()));
  return {
    dev: byRef.get('refs/heads/dev'), master: byRef.get('refs/heads/master'),
    object: byRef.get(`refs/tags/${tag}`), commit: byRef.get(`refs/tags/${tag}^{}`),
  };
}

function assertDelivered(state, receipt) {
  assert(state.master === receipt.merge && state.commit === receipt.merge && state.object === receipt.object,
    'Remote master or annotated tag differs from the recorded release');
}

// The receipt is local to this checkout. A retry only delivers the same Git objects.
export async function release(version, description, check = preflight) {
  assert.match(version, /^\d+\.\d+\.\d+$/);
  const tag = `v${version}`;
  const receiptPath = git('rev-parse', '--git-path', `sdh-release-${tag}.json`);
  assert.equal(git('branch', '--show-current'), 'dev', 'Start on dev');
  assert.equal(git('status', '--porcelain'), '', 'Working tree must be clean');
  await check();
  const dev = git('rev-parse', 'HEAD');
  const remotes = ['origin', 'gitea'];
  const initial = remotes.map(name => refs(name, tag));
  let receipt;
  if (existsSync(receiptPath)) {
    receipt = readJson(receiptPath);
    assert.equal(receipt.dev, dev, 'Return to the recorded dev commit to resume');
  } else {
    assert(!git('tag', '--list', tag) && initial.every(state => !state.object), 'Tag already exists');
    assert(initial.every(state => state.dev === dev), 'Push the same dev commit to origin and gitea first');
    const master = initial[0].master;
    assert(master, 'Missing origin/master');
    git('fetch', '--no-tags', 'origin', 'master');
    assert.equal(git('rev-parse', 'FETCH_HEAD'), master);
    git('merge-base', '--is-ancestor', 'master', master);
    if (initial[1].master) {
      try {
        git('merge-base', '--is-ancestor', initial[1].master, master);
      } catch {
        throw new Error('Unexpected gitea/master. Fetch and inspect both histories before releasing.');
      }
    }
    git('switch', 'master');
    try {
      git('merge', '--ff-only', master);
      git('merge', '--no-ff', '--no-commit', dev);
      assert(existsSync(git('rev-parse', '--git-path', 'MERGE_HEAD')), 'Nothing to release');
      assert.equal(git('write-tree'), git('rev-parse', `${dev}^{tree}`), 'Merge would change the tested dev tree');
      git('commit', '-m', `Release ${tag} — ${description}`);
      const merge = git('rev-parse', 'HEAD');
      assert.equal(git('rev-parse', 'HEAD^2'), dev);
      assert.equal(git('rev-parse', 'HEAD^{tree}'), git('rev-parse', `${dev}^{tree}`), 'Release tree differs from tested dev');
      git('tag', '-a', tag, '-m', tag);
      receipt = { dev, merge, object: git('rev-parse', `refs/tags/${tag}`), before: initial.map(state => state.master ?? null) };
      writeFileSync(receiptPath, JSON.stringify(receipt), { flag: 'wx' });
    } catch (error) {
      if (existsSync(git('rev-parse', '--git-path', 'MERGE_HEAD'))) git('merge', '--abort');
      throw error;
    } finally {
      git('switch', 'dev');
    }
  }
  assert.equal(git('rev-parse', `refs/tags/${tag}`), receipt.object);
  assert.equal(git('rev-parse', `${tag}^{commit}`), receipt.merge);
  assert.equal(git('rev-parse', 'master'), receipt.merge);
  for (const [index, name] of remotes.entries()) {
    const state = refs(name, tag);
    if (!state.object) {
      assert.equal(state.master ?? null, receipt.before[index], `Unexpected ${name}/master`);
      assert.equal(state.dev, dev, `${name}/dev changed during release`);
      git('push', '--atomic', name, `refs/heads/master:refs/heads/master`, `refs/tags/${tag}:refs/tags/${tag}`);
    }
    assertDelivered(refs(name, tag), receipt);
  }
  console.log(`${tag} delivered to GitHub and Gitea. Check Gitea Actions for the build and GitHub Releases for publication.`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    if (process.argv[2] === '--check') {
      await preflight();
    } else {
      assert.equal(process.argv[2], config.version, 'Version differs from tauri.conf.json');
      assert.equal(readJson('package.json').version, config.version);
      assert(process.argv[3], 'Missing release description');
      await release(process.argv[2], process.argv[3]);
    }
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
