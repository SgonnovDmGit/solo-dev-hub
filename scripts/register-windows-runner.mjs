import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { giteaConnection } from './release.mjs';
import { digest } from './release-assets.mjs';

const home = join(process.env.LOCALAPPDATA, 'Programs', 'SoloDevHubRunner');
const binary = join(home, 'gitea-runner.exe');
const name = 'sdh-windows';
const hash = '2a733d13c892166fc1e339d6f23ef68ba09bc47dddc65795d53e1ff96ffba15e';

async function main() {
  const install = process.argv[2] === '--install';
  const { server, repo, request, user } = giteaConnection();
  const [owner, project, pool] = await Promise.all([
    request('/user'), request(repo), request(`${repo}/actions/runners`),
  ]);
  assert(owner.login.toLowerCase() === user.toLowerCase(), 'Unexpected Gitea account');
  assert(project.private && project.permissions.admin && project.has_actions, 'Expected private SDH with Actions and admin access');
  const existing = pool.runners.find(r => r.name === name);
  const state = join(home, '.runner');
  if (existsSync(state)) {
    const local = JSON.parse(readFileSync(state, 'utf8'));
    assert(existing && existing.id === local.id && local.address.replace(/\/$/, '') === server,
      'Local Windows registration does not match the SDH repository');
    console.log(`Existing SDH Windows runner: ${existing.status}`);
    return;
  }
  assert(!existing, 'An SDH Windows runner already exists elsewhere');
  if (!install) {
    console.log('Private Gitea repository ready. Windows runner not registered.');
    return;
  }
  assert(digest(binary) === `sha256:${hash}`, 'Unexpected runner binary');
  const { token } = await request(`${repo}/actions/runners/registration-token`, 'POST');
  assert(token, 'Missing registration token');
  const env = { ...process.env, GITEA_RUNNER_REGISTRATION_TOKEN: token };
  delete env.GT_TOKEN;
  execFileSync(binary, [
    '-c', 'config.yaml', 'register', '--no-interactive',
    '--instance', server, '--name', name, '--labels', `${name}:host`,
  ], { cwd: home, env, stdio: 'pipe' });
  assert(existsSync(state), 'Registration did not create runner state');
  console.log('Registered sdh-windows for Solo Dev Hub.');
}

main().catch(error => {
  // The CLI may echo registration details on failure. Never relay its output.
  console.error(error.code === 'ERR_ASSERTION' ? error.message : 'SDH Windows registration failed; check connectivity and runner state.');
  process.exitCode = 1;
});
