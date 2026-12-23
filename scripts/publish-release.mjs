import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { bundles, digest, filesFor, identity, readJson, repository } from './release-assets.mjs';

const directory = 'dist-ci/verified';

function gh(...args) {
  return execFileSync('gh', args, {
    encoding: 'utf8', maxBuffer: 16 * 1024 * 1024,
    env: { ...process.env, GH_HOST: 'github.com', GH_PROMPT_DISABLED: '1' },
  }).trim();
}

const github = {
  checkTag({ tag, commit }) {
    const api = path => JSON.parse(gh('api', `repos/${repository}/git/${path}`)).object;
    const ref = api(`ref/tags/${tag}`);
    assert.equal(ref.type, 'tag', 'Expected an annotated GitHub tag');
    const target = api(`tags/${ref.sha}`);
    assert.equal(target.type, 'commit');
    assert.equal(target.sha, commit, 'GitHub tag points to a different commit');
  },
  find(tag) {
    // The public by-tag endpoint alone cannot distinguish a draft from a missing release.
    const ids = gh('api', '--paginate', `repos/${repository}/releases?per_page=100`,
      '--jq', `.[] | select(.tag_name == "${tag}") | .id`);
    if (!ids) return null;
    assert.match(ids, /^\d+$/, 'Ambiguous GitHub release');
    return JSON.parse(gh('api', `repos/${repository}/releases/${ids}`));
  },
  create(tag, notes, prerelease) {
    execFileSync('gh', [
      'release', 'create', tag, '--repo', repository, '--verify-tag', '--draft',
      '--title', `Solo Dev Hub ${tag}`, '--notes-file', '-', ...(prerelease ? ['--prerelease'] : []),
    ], { input: notes, env: { ...process.env, GH_HOST: 'github.com', GH_PROMPT_DISABLED: '1' } });
  },
  upload(tag, files) {
    gh('release', 'upload', tag, '--repo', repository, ...files.map(file => join(directory, file)));
  },
  publish(tag, prerelease) {
    gh('release', 'edit', tag, '--repo', repository, '--draft=false', ...(prerelease ? ['--latest=false'] : []));
  },
};

export function publish(build, files, notes, client = github) {
  assert(build.publish && !build.runnerCheck, 'Only a tag push can publish');
  const { tag, commit, version } = build;
  const expected = [...filesFor(Object.values(bundles(version)).flat()), 'latest.json'].sort();
  assert.deepEqual(Object.keys(files).sort(), expected);
  const marker = `<!-- sdh:${commit} -->`;
  const prerelease = version.includes('-');
  client.checkTag(build);
  if (!client.find(tag)) client.create(tag, `${notes}\n\n${marker}`, prerelease);

  function inspect() {
    const release = client.find(tag);
    assert(release && release.tag_name === tag && release.body?.trimEnd().endsWith(marker),
      'Not the SDH release for this commit');
    assert.equal(release.prerelease, prerelease);
    const missing = new Set(expected);
    for (const asset of release.assets) {
      assert(missing.delete(asset.name), `Unexpected GitHub asset: ${asset.name}`);
      assert.equal(asset.state, 'uploaded');
      assert.equal(asset.digest, files[asset.name], `Different GitHub bytes: ${asset.name}`);
    }
    return { draft: release.draft, missing: [...missing], id: release.id };
  }

  const start = inspect();
  if (!start.draft) {
    assert.equal(start.missing.length, 0, 'Refusing to modify a public release');
    return;
  }
  if (start.missing.length) client.upload(tag, start.missing);
  const ready = inspect();
  assert(ready.id === start.id && ready.draft && !ready.missing.length, 'Incomplete or changed draft');
  client.checkTag(build);
  client.publish(tag, prerelease);
  const result = inspect();
  assert(result.id === start.id && !result.draft && !result.missing.length, 'Release not visible');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const build = identity();
  assert(process.env.GH_TOKEN, 'Missing GH_RELEASE_TOKEN');
  const { files, ...record } = readJson('dist-ci/verified.json');
  assert.deepEqual(record, build);
  for (const [name, hash] of Object.entries(files)) assert.equal(digest(join(directory, name)), hash);
  publish(build, files, readJson(join(directory, 'latest.json')).notes);
  console.log(`Verified https://github.com/${repository}/releases/tag/${build.tag}`);
}
