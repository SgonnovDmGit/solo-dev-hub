import { get } from 'svelte/store';
import { locale, tf, type Locale } from '$lib/i18n';
import { translations, type TranslationKey } from '$lib/i18n/translations';
import { addToast, toasts, type ToastAction } from '$lib/stores/ui';
import { removeUnknownSkillMarker } from '$lib/api/tauri-commands/templates';
import { fixInoutboxIgnore } from '$lib/api/tauri-commands/sync';
import type { IgnoreProposal, SyncIssue } from '$lib/types';

function ignoreLines(p: IgnoreProposal): string {
  return p.lines.map(l => `${p.source}:${l.line_no} — ${l.text}`).join('\n');
}

/**
 * T-000198: one translated line for one sync issue. The template comes from
 * `syncIssue.<code>`; `{subject}` / `{target}` / `{detail}` are substituted.
 * A non-empty target the template does not place is appended in parentheses,
 * and a detail the template does not place is appended after a colon — it is
 * raw OS / git text and is never translated. A code this build does not know
 * (a newer backend) falls back to English built from the raw fields.
 */
export function formatSyncIssue(issue: SyncIssue, loc: Locale = get(locale)): string {
  const table = translations[loc] as Record<string, string>;
  if (isGitAccessIssue(issue)) {
    const key = issue.code === 'shared_push_failed' ? 'syncIssue.gitPushAccess' : 'syncIssue.gitFetchAccess';
    return fill(table[key], '{subject}', issue.subject);
  }
  const template = table[`syncIssue.${issue.code}`];
  if (!template) {
    let line = `${issue.code}: ${issue.subject}`;
    if (issue.target) line += ` → ${issue.target}`;
    if (issue.detail) line += `: ${issue.detail}`;
    return line;
  }
  let target = issue.target ?? '';
  // A missing role reads better as the role's own label.
  if (issue.code === 'missing_counterpart' && target) {
    target = table[`role.${target}` as TranslationKey] ?? target;
  }
  // `lookup_failed` names what was being read by a fixed token; an unknown
  // token (a newer backend) is shown as is.
  if (issue.code === 'lookup_failed' && target) {
    target = table[`syncIssueLookup.${target}`] ?? target;
  }
  // An empty subject or target leaves a stray space behind; tidy the template
  // part only, so the raw detail stays exactly as it came.
  let line = fill(fill(template, '{subject}', issue.subject), '{target}', target)
    .replace(/ {2,}/g, ' ')
    .trim();
  // A target the template does not place still names something (e.g. the two
  // sides of a peer pair), so it is appended in parentheses — never as "()".
  if (!template.includes('{target}') && target) {
    line += ` (${target})`;
  }
  if (issue.ignore) {
    line = fill(line, '{detail}', ignoreLines(issue.ignore));
    if (!issue.ignore.snapshot_id) line += ` ${table['syncIssue.ignore.manual']}`;
  } else if (template.includes('{detail}')) {
    line = fill(line, '{detail}', issue.detail ?? '');
  } else if (issue.detail) {
    line += `: ${issue.detail}`;
  }
  return line;
}

/** T-000327: the error of a shared-mode button as toast text. An outdated Git
 *  arrives as `git_too_old:<version>` and reads the same as in a sync. */
export function sharedErrorText(err: unknown): string {
  const text = String(err);
  const old = /^git_too_old:(.+)$/.exec(text);
  return old ? formatSyncIssue({ code: 'git_too_old', subject: 'Git', detail: old[1] }) : text;
}

function fill(text: string, placeholder: string, value: string): string {
  return text.split(placeholder).join(value);
}

/** T-000198: the issues as toast text — one translated line per issue. */
export function formatSyncIssues(issues: SyncIssue[], loc: Locale = get(locale)): string {
  return issues.map((i) => formatSyncIssue(i, loc)).join('\n');
}

/** T-000263: a `rule_unknown_skill` issue carrying its repo can be acted on —
 *  the stale marker is deletable from the toast. */
function isMarkerRemovalActionable(issue: SyncIssue): boolean {
  return issue.code === 'rule_unknown_skill' && typeof issue.repo_id === 'number';
}

/** T-000263: the actionable toast of one stale `.approved` marker — the issue
 *  line plus a "Delete marker" action confirming before it invokes the backend. */
function toastUnknownSkillRemoval(issue: SyncIssue): void {
  const file = issue.target ?? '';
  addToast(formatSyncIssue(issue), 'warning', {
    action: {
      label: tf('syncIssue.unknownSkillRemove.button'),
      confirmTitle: tf('syncIssue.unknownSkillRemove.confirmTitle'),
      confirmMessage: tf('syncIssue.unknownSkillRemove.confirmMessage', file, issue.subject),
      run: async () => {
        try {
          await removeUnknownSkillMarker(issue.repo_id as number, file);
          addToast(tf('syncIssue.unknownSkillRemove.done', file), 'success');
          return true;
        } catch (err) {
          if (String(err).includes('rule_marker_now_known')) {
            addToast(tf('syncIssue.unknownSkillRemove.nowKnown'), 'warning');
          } else {
            addToast(tf('syncIssue.unknownSkillRemove.failed', String(err)), 'error');
          }
          return false;
        }
      },
    },
  });
}

function ignoreAction(subject: string, proposal: IgnoreProposal): ToastAction | undefined {
  const { repo_id: repoId, snapshot_id: snapshot } = proposal;
  if (!snapshot) return;
  return {
    label: tf('syncIssue.ignore.button'),
    confirmTitle: tf('syncIssue.ignore.title'),
    confirmMessage: tf('syncIssue.ignore.confirm', subject, ignoreLines(proposal)),
    run: async () => {
      try {
        const result = await fixInoutboxIgnore(repoId, snapshot);
        // Do not replace a more recent Sync's action with a late reply.
        if (!get(toasts).some(t => t.ignore?.repoId === repoId && t.ignore.snapshot === snapshot)) return true;
        toasts.update(list => list.filter(t => t.ignore?.repoId !== repoId));
        if (!result.changed) {
          addToast(tf('syncIssue.ignore.stale', subject), 'info');
        } else if (result.issues.length) {
          addToast(tf('syncIssue.ignore.recheck', subject), 'info');
        } else {
          addToast(tf('syncIssue.ignore.changed', subject), 'success');
        }
        toastSyncIssues('{0}', result.issues, 'warning');
        return true;
      } catch {
        addToast(tf('syncIssue.ignore.failed', subject), 'error');
        return false;
      }
    },
  };
}

/** Unlike a session-long seen set, a closed warning is eligible again. A
 * replacement gets a new toast ID so an open ConfirmDialog never silently
 * changes the action the user was about to confirm. */
function ignoreRepo(issue: SyncIssue): number | undefined {
  return issue.ignore?.repo_id ?? (issue.code === 'inoutbox_ignore_check_failed' ? issue.repo_id : undefined);
}

function toastIgnoreIssues(issues: SyncIssue[]): void {
  const pending = new Map<string, SyncIssue>();
  const repos = new Set<number>();
  for (const issue of issues) {
    const repoId = ignoreRepo(issue);
    if (repoId == null) continue;
    repos.add(repoId);
    const p = issue.ignore;
    pending.set(JSON.stringify([repoId, p?.source, p?.lines.map(l => [l.line_no, l.text])]), issue);
  }
  if (!pending.size) return;
  toasts.update(list => list.filter(t => {
    if (!t.ignore || !repos.has(t.ignore.repoId)) return true;
    const issue = pending.get(t.ignore.key);
    if (!issue || t.ignore.snapshot !== issue.ignore?.snapshot_id || t.message !== formatSyncIssue(issue)) return false;
    pending.delete(t.ignore.key);
    return true;
  }));
  for (const [key, issue] of pending) {
    const p = issue.ignore;
    addToast(formatSyncIssue(issue), 'warning', {
      ignore: { repoId: ignoreRepo(issue)!, key, snapshot: p?.snapshot_id },
      action: p && ignoreAction(issue.subject, p),
    });
  }
}

/**
 * T-000263: the issues of a pass as toasts. Actionable ones (a stale
 * `.approved` marker today) become individual toasts carrying their action;
 * everything else is bundled into one toast of translated lines exactly as
 * before, under `template` whose `{0}` the lines fill. A bundle with nothing
 * in it — every issue was actionable — is not shown at all.
 */
export function toastSyncIssues(template: string, issues: SyncIssue[], type: 'error' | 'warning'): void {
  const visible = visibleSyncIssues(issues);
  toastIgnoreIssues(visible);
  for (const issue of visible.filter(isMarkerRemovalActionable)) {
    toastUnknownSkillRemoval(issue);
  }
  const plain = visible.filter((i) => ignoreRepo(i) == null && !isMarkerRemovalActionable(i));
  if (plain.length === 0) return;
  addToast(template.replace('{0}', formatSyncIssues(plain)), type);
}

export function visibleSyncIssues(issues: SyncIssue[], background = false): SyncIssue[] {
  return issues.filter(issue => {
    switch (issue.code) {
      case 'shared_chronology_deferred':
      case 'shared_clock_degraded':
      case 'shared_pending_approval':
      case 'shared_merge_deferred':
      case 'shared_remote_file_stale':
      case 'rule_held':
        console.debug('Sync diagnostic:', issue);
        return false;
      case 'shared_fetch_failed':
      case 'shared_push_failed':
        if (!background && isGitAccessIssue(issue)) return true;
        console.debug('Git transfer diagnostic:', issue);
        return false;
      case 'lookup_failed':
      case 'rule_failed':
      case 'req_auto_close_failed':
      case 'peer_channel_failed':
      case 'migration_left_in_place':
        console.warn('Sync diagnostic:', issue);
        return false;
      case 'inoutbox_ignored':
      case 'inoutbox_ignore_risk':
      case 'inoutbox_ignore_check_failed':
        if (background) console.debug('InOutBox ignore diagnostic:', issue);
        return !background;
      case 'git_too_old':
      case 'no_local_path':
      case 'center_lane_conflict':
      case 'missing_counterpart':
        return !background;
      default:
        return true;
    }
  });
}

function isGitAccessIssue(issue: SyncIssue): boolean {
  // NetError's serialized kind, not a match on Git's OS-dependent stderr.
  return ['shared_fetch_failed', 'shared_push_failed', 'clone_failed'].includes(issue.code)
    && issue.detail?.startsWith('Auth:') === true;
}
