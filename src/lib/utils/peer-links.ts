import { getDisplayName, type PeerLink, type Project, type Repository } from '$lib/types';

export interface PeerLinkRow {
  self_repo_id: number;
  peer_repo_id: number;
  self_repo: string;
  peer_repo: string;
  peer_project: string;
  folder: string;
}

/** Mirrors `Repository::canonical_folder_name` in Rust. */
function folderName(repo: Repository): string {
  return repo.github_name || repo.description ? getDisplayName(repo) : `local-${repo.id}`;
}

/**
 * T-000350: the links of one project straight from the stored pairs. Checking
 * what each side has published takes minutes on a busy portfolio, and this list
 * never showed the outcome, so a new link must not wait for it.
 */
export function peerLinkRows(
  links: PeerLink[],
  projectId: number,
  repos: Repository[],
  projects: Project[],
): PeerLinkRow[] {
  const repoById = new Map(repos.map((r) => [r.id, r]));
  const projectName = new Map(projects.map((p) => [p.id, p.name]));
  const peersOf = (id: number): Repository[] =>
    links
      .flatMap((l) => (l.repo_a_id === id ? [l.repo_b_id] : l.repo_b_id === id ? [l.repo_a_id] : []))
      .flatMap((peer) => repoById.get(peer) ?? [])
      .sort((a, b) => a.id - b.id);
  return repos
    .filter((self) => self.project_id === projectId)
    .flatMap((self) =>
      peersOf(self.id).map((peer) => ({
        self_repo_id: self.id,
        peer_repo_id: peer.id,
        self_repo: getDisplayName(self),
        peer_repo: getDisplayName(peer),
        peer_project: peer.project_id === null ? '' : (projectName.get(peer.project_id) ?? ''),
        folder: `docs/InOutBox/…/${folderName(peer)}/`,
      })),
    );
}
