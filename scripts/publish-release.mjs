import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { bundles, digest, filesFor, identity, readJson, repository } from './release-assets.mjs';

const directory = 'dist-ci/verified';

const api = `https://api.github.com/repos/${repository}`;
const releases = `${api}/releases`;
const uploads = `https://uploads.github.com/repos/${repository}/releases`;
const validId = id => Number.isSafeInteger(id) && id > 0;

// A failed write may have reached GitHub. Never retry it, follow redirects, or
// expose response bodies / transport exceptions (which can include credentials).
async function request(client, method, url, payload) {
  const binary = Buffer.isBuffer(payload);
  const headers = {
    Authorization: `Bearer ${client.token}`, Accept: 'application/vnd.github+json',
    'User-Agent': 'solo-dev-hub-release',
  };
  if (payload) headers['Content-Type'] = binary ? 'application/octet-stream' : 'application/json';
  let status = 'network error';
  try {
    const response = await client.fetch(url, {
      method, headers, redirect: 'error', signal: AbortSignal.timeout(binary ? 300_000 : 30_000),
      body: binary ? payload : JSON.stringify(payload),
    });
    status = response.status;
    if (status !== (method === 'POST' ? 201 : 200)) {
      await response.body?.cancel();
      return { status };
    }
    return { status, data: await response.json(), link: response.headers.get('link') };
  } catch {
    return { status };
  }
}

class Pending extends Error {}

export async function publish(build, files, notes, client) {
  assert(build.publish && !build.runnerCheck, 'Only a tag push can publish');
  assert(client.token, 'Missing GH_RELEASE_TOKEN');
  const { tag, commit, version } = build;
  const expected = [...filesFor(Object.values(bundles(version)).flat()), 'latest.json'].sort();
  assert.deepEqual(Object.keys(files).sort(), expected);
  const marker = `<!-- sdh:${commit} -->`;
  const prerelease = version.includes('-');
  let id;
  let stage = 'check tag';

  const diagnostic = reason => `${tag} ${commit} id=${id ?? 'unknown'} ${stage}: ${reason}`;
  function fail(reason) { throw new Error(diagnostic(reason)); }
  function pending(reason) { throw new Pending(diagnostic(reason)); }

  async function get(url) {
    const result = await request(client, 'GET', url);
    const { status, data } = result;
    if (status === 'network error' || status === 404 || status >= 500)
      pending(`GET ${status}, state unknown`);
    if (status !== 200 || !data) fail(`GET ${status}, invalid response`);
    return result;
  }

  // The only retry loop. Callers supply reads, never the preceding POST/PATCH.
  async function observe(read) {
    const delays = [1000, 2000, 4000, 8000, 16000];
    for (let attempt = 0; ; attempt++) {
      try {
        return await read();
      } catch (error) {
        if (!(error instanceof Pending) || attempt === delays.length) throw error;
        await client.wait(delays[attempt]);
      }
    }
  }

  async function checkTag() {
    stage = 'check tag';
    const ref = (await get(`${api}/git/ref/tags/${encodeURIComponent(tag)}`)).data.object;
    if (ref?.type !== 'tag' || !/^[0-9a-f]{40}$/.test(ref.sha)) fail('Expected an annotated GitHub tag');
    const target = (await get(`${api}/git/tags/${ref.sha}`)).data.object;
    if (target?.type !== 'commit' || target.sha !== commit) fail('GitHub tag points to a different commit');
  }

  // Authenticated listing includes drafts. Use Link only as a continuation
  // indicator: neither it nor upload_url controls the destination of the token.
  async function find() {
    let match;
    for (let page = 1; ; page++) {
      if (page > 1000) fail('Incomplete release search');
      const { data, link } = await get(`${releases}?per_page=100${page === 1 ? '' : `&page=${page}`}`);
      if (!Array.isArray(data)) fail('Invalid GitHub release list');
      for (const entry of data) {
        if (!validId(entry?.id) || typeof entry.tag_name !== 'string') fail('Invalid GitHub release');
        if (entry.tag_name !== tag) continue;
        if (match) fail('Ambiguous GitHub release');
        match = entry;
      }
      if (!link || !/;\s*rel\s*=\s*"?next\b/i.test(link)) return match;
    }
  }

  const observed = new Set();
  function checkAsset(asset, name) {
    if (!asset || asset.name !== name) fail(`Unexpected GitHub asset for ${name}`);
    if (asset.state !== 'uploaded' && asset.state !== 'starter') fail(`${name} unknown asset state`);
    if ((asset.state === 'uploaded' || asset.digest != null) && asset.digest !== files[name])
      fail(`Different GitHub bytes: ${name}`);
    observed.add(name);
  }

  function inspect(release) {
    if (release?.id !== id || release.tag_name !== tag || typeof release.body !== 'string' ||
        !release.body.trimEnd().endsWith(marker) || release.prerelease !== prerelease ||
        typeof release.draft !== 'boolean' || !Array.isArray(release.assets))
      fail('Not the SDH release for this ID, tag and commit');
    const missing = new Set(expected);
    let starter;
    for (const asset of release.assets) {
      if (!missing.delete(asset?.name)) fail('Unexpected or duplicate GitHub asset');
      checkAsset(asset, asset.name);
      if (asset.state === 'starter') starter = asset.name;
    }
    return { draft: release.draft, missing: [...missing], starter };
  }

  // No later observation may turn a previously seen or attempted file into
  // permission to upload it again, even if a stale snapshot omits it.
  function readRelease(phase) {
    return observe(async () => {
      const { data } = await get(`${releases}/${id}`);
      const { draft, missing, starter } = inspect(data);
      if (phase === 'upload' && !draft) fail('Draft published during upload');
      if (phase === 'start' && !draft && (starter || missing.length)) fail('Refusing to modify a public release');
      if (phase === 'start' && !release.draft && draft) pending('GET 200 public release still shown as draft');
      if (starter) pending(`GET 200 ${starter} starter`);
      const absent = phase === 'publish' ? missing[0] : missing.find(name => observed.has(name));
      if (absent) pending(`GET 200 ${absent} missing`);
      if (phase === 'publish' && draft) pending('GET 200 still draft');
      return { draft, missing };
    });
  }

  await checkTag();
  stage = 'search';
  let release = await find();
  if (!release) {
    stage = 'create';
    const result = await request(client, 'POST', releases, {
      tag_name: tag, name: `Solo Dev Hub ${tag}`, body: `${notes}\n\n${marker}`, draft: true, prerelease,
    });
    stage = `create (POST ${result.status})`;
    release = result.data?.id != null ? result.data : await observe(async () => {
      const found = await find();
      if (!found) pending('GET 200 release not found');
      return found;
    });
  }
  if (!validId(release.id)) fail('Invalid GitHub release ID');
  id = release.id;
  inspect(release);
  let current = await readRelease('start');
  if (!current.draft) return;

  while (current.missing.length) {
    const name = current.missing[0];
    const bytes = client.readFile(join(directory, name));
    const result = await request(client, 'POST', `${uploads}/${id}/assets?name=${encodeURIComponent(name)}`, bytes);
    stage = `upload ${name} (POST ${result.status})`;
    observed.add(name);
    if (result.data) checkAsset(result.data, name);
    current = await readRelease('upload');
  }
  await checkTag();
  const result = await request(client, 'PATCH', `${releases}/${id}`, {
    draft: false, ...(prerelease ? { make_latest: 'false' } : {}),
  });
  stage = `publish (PATCH ${result.status})`;
  if (result.data) inspect(result.data);
  await readRelease('publish');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const build = identity();
  assert(process.env.GH_TOKEN, 'Missing GH_RELEASE_TOKEN');
  const { files, ...record } = readJson('dist-ci/verified.json');
  assert.deepEqual(record, build);
  for (const [name, hash] of Object.entries(files)) assert.equal(digest(join(directory, name)), hash);
  await publish(build, files, readJson(join(directory, 'latest.json')).notes, {
    fetch, wait, readFile: readFileSync, token: process.env.GH_TOKEN,
  });
  console.log(`Verified https://github.com/${repository}/releases/tag/${build.tag}`);
}
