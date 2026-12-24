import { describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { confirmRequirement, listProjectRequirements } from './sync';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('$lib/stores/proposals', () => ({ refreshProposalsSummary: vi.fn() }));

describe('REQ confirmation', () => {
  it('sends both row IDs and the revision unchanged, even for identical repository labels', async () => {
    const row = {
      filename: 'REQ-1.md',
      source_repo: 'server',
      target_repo: 'server',
      source_repo_id: 17,
      target_repo_id: 41,
      expected_revision: 'revision-1',
    };
    vi.mocked(invoke).mockResolvedValueOnce([row]).mockResolvedValueOnce('queued');
    const [req] = await listProjectRequirements(2);
    const outcome = await confirmRequirement(
      2, req.filename, req.source_repo_id, req.target_repo_id, req.expected_revision!,
    );
    expect(outcome).toBe('queued');
    expect(invoke).toHaveBeenLastCalledWith('confirm_requirement', {
      projectId: 2,
      filename: 'REQ-1.md',
      sourceRepoId: 17,
      targetRepoId: 41,
      expectedRevision: 'revision-1',
    });
  });
});
