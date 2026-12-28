import { t } from '$lib/i18n';

export interface Project {
  id: number;
  name: string;
  description: string | null;
  created_at: string;
  project_type: string;
  auto_sync_enabled: boolean; // T-000136: per-project background auto-sync opt-in
}

// T-000168: 'codex' — a publishing project type whose product is a practices
// svod broadcast read-only to connected consumers (see docs/flows/codex-broadcast.md).
export type ProjectType = 'standard' | 'microservice' | 'codex' | 'center';

export interface Repository {
  id: number;
  project_id: number | null;
  github_name: string | null;
  github_url: string | null;
  role: string | null;
  description: string | null;
  language: string | null;
  last_pushed_at: string | null;
  local_path: string | null;
  added_at: string;
  updated_at: string;
  github_id: number | null;
  deploy_target: string | null;
}

/** T-000216: contributor-mode state of one repository (F-000044). */
export interface RepoSharedState {
  repo_id: number;
  shared_mode: boolean;
  /** Derived role of this install; null when the repo is not shared. */
  shared_role: 'main' | 'contributor' | 'pending' | null;
  /** Status code, e.g. 'needs_manual_merge'. */
  shared_status: string | null;
  /**
   * What the status code is about (T-000223). `needs_manual_merge`: JSON
   * `{"branch":"dev","current":true}`; `push_rejected`: JSON
   * `{"branch":"dev","message":"..."}`; `remote_file_stale` (T-000260): JSON
   * `{"branch":"dev","paths":["docs/todo.md"]}`; the others: a plain reason
   * text.
   */
  shared_status_detail: string | null;
  /**
   * T-000243: whether `docs/superpowers/` (specs, plans, mockups) travels in
   * shared mode. Default true; settable before shared mode is enabled, so it
   * is independent of `shared_mode`.
   */
  share_specs: boolean;
  /** T-000264: who decides rule proposals — 'auto' (the post-pass machine
   *  accepts conflict-free ones) or 'manual' (every one waits for the
   *  owner's click). Column default is 'auto'; the string is raw because
   *  the CHECK constraint is the DB's business. */
  rule_proposals_mode: string;
  /** T-000345: public on GitHub, the owner has not agreed: nothing is published. */
  public_hold?: boolean;
}

export type RuleProposalHold = 'no_canon' | 'no_provable_base' | 'competing_proposals' | 'canon_diverged';

interface RuleProposalRef {
  repo_id: number;
  rule: string;
  login: string;
  rev: string;
}

export interface PendingRuleProposal extends RuleProposalRef {
  held_reason: RuleProposalHold | null;
}

export interface RuleProposalDecisionNotice extends RuleProposalRef {
  recent_auto: boolean;
  blocked: boolean;
  apply_conflict: boolean;
}

/** Read-only index shared by the titlebar badges and their Rules destinations. */
export interface RuleProposalsSummary {
  /** Manual proposals and auto proposals that need a decision by the owner. */
  pending: PendingRuleProposal[];
  decisions: RuleProposalDecisionNotice[];
  scan_errors: string[];
}

export interface RenderedFile {
  path: string;
  content: string;
}

export interface WriteError {
  path: string;
  error: string;
}

export interface WriteResult {
  written: string[];
  errors: WriteError[];
}

export interface BranchInfo {
  name: string;
  isDefault: boolean;
}

export function getDisplayName(repo: { github_name: string | null; description?: string | null }): string {
  if (repo.github_name) {
    const parts = repo.github_name.split('/');
    return parts[parts.length - 1] || repo.github_name;
  }
  return repo.description ?? '—';
}

export type Role = 'server' | 'client' | 'test_client' | 'admin_client' | 'landing' | 'tool' | 'other' | 'center';

export function getRoleLabel(role: Role | string): string {
  return t(`role.${role}` as any);
}

export function getPriorityLabel(priority: string): string {
  return t(`priority.${priority}` as any);
}

// F-012: 'microservice' removed from Role union (microservice is now a project type).
// Kept in ROLE_ICONS/i18n for graceful degradation of legacy DB values.
export const ROLE_ICONS: Record<string, string> = {
  server: '\u{1F5A5}',
  client: '\u{1F4F1}',
  test_client: '\u{1F9EA}',
  admin_client: '\u{1F6E1}',
  microservice: '\u{2699}',
  codex: '\u{1F4DA}', // 📚 — codex project node in the graph
  landing: '\u{1F310}',
  tool: '\u{1F527}',
  center: '\u25CE',
  other: '\u{1F4E6}',
};

export const PRIORITY_COLORS: Record<string, string> = {
  critical: '#ef4444',
  high: '#f97316',
  medium: '#eab308',
  low: '#6b7280',
};
