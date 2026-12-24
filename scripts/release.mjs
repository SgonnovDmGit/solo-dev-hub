import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { parseEnv } from 'node:util';
import { checkBranches, config, platforms, readJson, repository } from './release-assets.mjs';

function git(...args) {
  const env = { ...process.env, GIT_TERMINAL_PROMPT: '0' };
  delete env.GT_TOKEN;
  if (['ls-remote', 'push'].includes(args[0]) && args.includes('gitea') && giteaAuth) {
    const { url, user, token } = giteaAuth;
    assert(remote('gitea') === url, 'Gitea remote changed after preflight');
    const basic = Buffer.from(`${user}:${token}`).toString('base64');
    Object.assign(env, {
      GIT_CONFIG_COUNT: '3',
      GIT_CONFIG_KEY_0: 'credential.helper', GIT_CONFIG_VALUE_0: '',
      GIT_CONFIG_KEY_1: 'http.followRedirects', GIT_CONFIG_VALUE_1: 'false',
      GIT_CONFIG_KEY_2: `http.${url}.git.extraHeader`, GIT_CONFIG_VALUE_2: `Authorization: Basic ${basic}`,
    });
  }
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

let giteaAuth;

export function giteaConnection() {
  assert(git('remote').split('\n').includes('gitea'), 'Configure the gitea remote first (docs/RELEASING.md)');
  // Parse only the three local settings; never export a dotenv file to a runner or build.
  const local = existsSync('.env') ? parseEnv(readFileSync('.env', 'utf8')) : {};
  const { GT_HOST: host, GT_USER: user, GT_TOKEN: token } = process.env.GT_TOKEN ? process.env : local;
  const url = remote('gitea');
  const endpoint = giteaEndpoint(url, host, user);
  assert(token, 'GT_TOKEN required for the Gitea runner check');
  const server = endpoint.split('/api/v1/')[0];
  const repo = `/repos/${user}/solo-dev-hub`;
  async function request(path, method = 'GET') {
    const response = await fetch(`${server}/api/v1${path}`, {
      method, headers: { Authorization: `token ${token}` }, redirect: 'error', signal: AbortSignal.timeout(15000),
    });
    assert(response.ok, `Gitea ${method}: HTTP ${response.status}`);
    return response.json();
  }
  giteaAuth = { url, user, token };
  return { server, repo, user, request };
}

export function checkRunners(runners, account = [], required = platforms) {
  const missing = required.filter(platform => {
    const linux = platform === 'linux';
    const label = linux ? 'ubuntu-latest' : `sdh-${platform}`;
    return !(linux ? account : runners).some(runner =>
      runner.status === 'online' && !runner.disabled &&
      runner.labels.some(item => item.name.split(':')[0] === label));
  });
  assert(!missing.length, `Offline or unavailable Gitea runners: ${missing.join(', ')}. No tag sent.`);
}

async function listRunners(request, scope) {
  const runners = [];
  for (let page = 1; ; page++) {
    const data = await request(`${scope}/actions/runners?page=${page}`);
    runners.push(...data.runners);
    if (runners.length >= data.total_count) break;
    assert(data.runners.length, 'Incomplete runner list');
  }
  return runners;
}

async function preflight(required = platforms) {
  const origin = remote('origin');
  assert([`https://github.com/${repository}`, `git@github.com:${repository}`].includes(origin),
    'Unexpected GitHub repository');
  const { request, repo, user } = giteaConnection();
  const [owner, project, runners, account] = await Promise.all([
    request('/user'), request(repo), listRunners(request, repo), listRunners(request, '/user'),
  ]);
  assert(owner.login.toLowerCase() === user.toLowerCase(), 'Runner account does not own the build repository');
  assert(project.private && project.has_actions && project.permissions.push, 'Expected private Gitea repo, Actions and write access');
  git('ls-remote', 'gitea');
  checkRunners(runners, account, required);
  console.log(`Gitea: ${required.join(', ')} online.`);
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
    if (['--check-pair', '--push-check', '--push-macos-check'].includes(process.argv[2])) {
      const branch = process.argv[2] === '--push-macos-check' ? 'ci/macos-check' : 'ci/runner-check';
      await preflight(checkBranches[branch]);
      if (process.argv[2] !== '--check-pair') {
        assert.equal(git('branch', '--show-current'), 'dev');
        assert.equal(git('status', '--porcelain'), '', 'Commit changes before testing runner builds');
        git('push', '--no-follow-tags', 'gitea', `HEAD:refs/heads/${branch}`);
      }
    } else if (process.argv[2] === '--check') {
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
