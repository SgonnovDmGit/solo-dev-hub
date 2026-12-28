import { describe, expect, it } from 'vitest';
import type { PeerLink, Project, Repository } from '$lib/types';
import { peerLinkRows } from '../peer-links';

const repo = (id: number, github_name: string | null, project_id: number | null, description: string | null = null) =>
  ({ id, github_name, project_id, description }) as Repository;
const link = (repo_a_id: number, repo_b_id: number) =>
  ({ id: repo_a_id * 100 + repo_b_id, repo_a_id, repo_b_id, created_at: '' }) as PeerLink;
const projects = [{ id: 1, name: 'LenSA' }, { id: 2, name: 'DM LAB' }] as Project[];
const repos = [repo(5, 'o/console', 1), repo(3, 'o/assistant', 1), repo(9, 'o/lab', 2), repo(7, null, null)];

describe('peerLinkRows', () => {
  it('shows a pair stored in either order from the project side', () => {
    const rows = peerLinkRows([link(5, 9), link(3, 5)], 1, repos, projects);
    expect(rows.map((r) => [r.self_repo_id, r.peer_repo_id])).toEqual([[5, 3], [5, 9], [3, 5]]);
    expect(rows[1]).toMatchObject({
      self_repo: 'console', peer_repo: 'lab', peer_project: 'DM LAB', folder: 'docs/InOutBox/…/lab/',
    });
    expect(peerLinkRows([link(5, 9)], 2, repos, projects).map((r) => r.peer_repo)).toEqual(['console']);
  });

  it('names a local repository without a project and skips a missing one', () => {
    const rows = peerLinkRows([link(5, 7), link(5, 404)], 1, repos, projects);
    expect(rows).toHaveLength(1);
    expect(rows[0]).toMatchObject({ peer_project: '', folder: 'docs/InOutBox/…/local-7/' });
  });
});
