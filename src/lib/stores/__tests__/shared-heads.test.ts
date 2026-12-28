import { beforeEach, describe, expect, it, vi } from 'vitest';

const graphql = vi.fn();
const targets = vi.fn();
const submit = vi.fn();
vi.mock('@octokit/rest', () => ({ Octokit: class { graphql = graphql; } }));
vi.mock('$lib/api/tauri-commands/sync', () => ({
  listSharedHeadTargets: () => targets(),
  submitSharedHeads: (answers: unknown) => submit(answers),
}));
vi.mock('../settings', async () => {
  const { writable } = await import('svelte/store');
  return { pat: writable<string>('token') };
});

const refresh = vi.fn();
vi.mock('../shared', () => ({ refreshShared: () => refresh() }));

import { pat } from '../settings';
import { refreshSharedHeads } from '../shared-heads';

const refs = (heads: Record<string, string>, hasNextPage = false) => ({
  refs: {
    nodes: Object.entries(heads).map(([name, oid]) => ({ name, target: { oid } })),
    pageInfo: { hasNextPage },
  },
});

describe('refreshSharedHeads', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    pat.set('token');
  });

  it('asks about every repo in one query', async () => {
    targets.mockResolvedValue(['me/a', 'me/b']);
    graphql.mockResolvedValue({ r0: refs({ dev: '1' }), r1: refs({ dev: '2', 'x/dev': '3' }) });
    await refreshSharedHeads();
    expect(graphql).toHaveBeenCalledTimes(1);
    expect(graphql.mock.calls[0][1]).toEqual({ o0: 'me', n0: 'a', o1: 'me', n1: 'b' });
    expect(submit).toHaveBeenCalledWith([
      { repo: 'me/a', heads: { dev: '1' }, public: null },
      { repo: 'me/b', heads: { dev: '2', 'x/dev': '3' }, public: null },
    ]);
  });

  it('keeps the answers next to an unreachable repo and drops a partial list', async () => {
    targets.mockResolvedValue(['me/a', 'gone/b', 'me/c']);
    graphql.mockRejectedValue(
      Object.assign(new Error('NOT_FOUND'), {
        data: { r0: refs({ dev: '1' }), r1: null, r2: refs({ dev: '9' }, true) },
      }),
    );
    await refreshSharedHeads();
    expect(submit).toHaveBeenCalledWith([{ repo: 'me/a', heads: { dev: '1' }, public: null }]);
  });

  it('reports the visibility even next to a partial branch list', async () => {
    targets.mockResolvedValue(['me/a', 'me/b', 'org/c']);
    graphql.mockResolvedValue({
      r0: { visibility: 'PUBLIC', ...refs({ dev: '1' }, true) },
      r1: { visibility: 'PRIVATE', ...refs({ dev: '2' }) },
      r2: { visibility: 'INTERNAL', ...refs({ dev: '3' }) },
    });
    submit.mockResolvedValue(true);
    await refreshSharedHeads();
    expect(submit).toHaveBeenCalledWith([
      { repo: 'me/a', heads: null, public: true },
      { repo: 'me/b', heads: { dev: '2' }, public: false },
      { repo: 'org/c', heads: { dev: '3' }, public: false },
    ]);
    expect(refresh).toHaveBeenCalledTimes(1);
  });

  it('says nothing without a token, an answer or the same account', async () => {
    targets.mockResolvedValue(['me/a']);
    graphql.mockRejectedValue(new Error('offline'));
    await refreshSharedHeads();
    graphql.mockImplementation(async () => {
      pat.set('another');
      return { r0: refs({ dev: '1' }) };
    });
    await refreshSharedHeads();
    pat.set('');
    await refreshSharedHeads();
    expect(submit).not.toHaveBeenCalled();
  });
});
