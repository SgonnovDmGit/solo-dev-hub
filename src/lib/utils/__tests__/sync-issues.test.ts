/**
 * T-000198: sync issues arrive as codes and are translated here, one line per
 * issue. The raw detail (OS / git text) is never translated.
 */
import { describe, it, expect, vi } from 'vitest';
import { get } from 'svelte/store';
import { addToast, dismissToast, toasts } from '$lib/stores/ui';
import { fixInoutboxIgnore } from '$lib/api/tauri-commands/sync';
import { formatSyncIssue, formatSyncIssues, sharedErrorText, toastSyncIssues, visibleSyncIssues } from '../sync-issues';
import { SYNC_ISSUE_CODES, SYNC_ISSUE_LOOKUPS, type SyncIssue } from '$lib/types';
import { translations } from '$lib/i18n/translations';

vi.mock('$lib/api/tauri-commands/sync', () => ({ fixInoutboxIgnore: vi.fn() }));

describe('outdated Git', () => {
  it('names the installed version after a button and after a manual sync only', () => {
    const issue: SyncIssue = { code: 'git_too_old', subject: 'Git', detail: '2.34.1' };
    expect(formatSyncIssue(issue, 'ru')).toBe(
      'Для общего режима нужен Git 2.38 или новее, установлен 2.34.1. Обновите Git и перезапустите SDH.');
    expect(formatSyncIssue(issue, 'en')).toBe(
      'Shared mode needs Git 2.38 or newer, 2.34.1 is installed. Update Git and restart SDH.');
    expect(sharedErrorText('git_too_old:2.34.1')).toBe(formatSyncIssue(issue));
    expect(sharedErrorText('no local checkout')).toBe('no local checkout');
    expect(visibleSyncIssues([issue])).toEqual([issue]);
    expect(visibleSyncIssues([issue], true)).toEqual([]);
  });
});

describe('InOutBox warnings', () => {
  const issue = (snapshot_id?: string): SyncIssue => ({
    code: 'inoutbox_ignored',
    subject: 'example',
    ignore: { repo_id: 7, source: '.gitignore', lines: [{ line_no: 26, text: '/docs/InOutBox/' }], snapshot_id },
  });

  it('shows the exact reason in both languages and distinguishes risk from real files', () => {
    expect(formatSyncIssue(issue('v1'), 'ru')).toContain('Причина: .gitignore:26 — /docs/InOutBox/');
    expect(formatSyncIssue(issue('v1'), 'en')).toContain('Reason: .gitignore:26 — /docs/InOutBox/');
    expect(formatSyncIssue(issue(), 'ru')).toContain('вручную');
    expect(formatSyncIssue({ ...issue(), code: 'inoutbox_ignore_risk' }, 'en')).toContain('could hide');
  });

  it('does not consume a background warning; replaces stale consent and reopens after close', async ({ onTestFinished }) => {
    onTestFinished(() => toasts.set([]));
    const warn = (version?: string) => toastSyncIssues('{0}', [issue(version)], 'warning');
    addToast('unrelated', 'warning');
    expect(visibleSyncIssues([issue('v1')], true)).toEqual([]);
    warn('v1');
    const first = get(toasts)[1];
    expect(first.action?.confirmMessage).toContain('.gitignore:26 — /docs/InOutBox/');
    warn('v1');
    expect(get(toasts)).toHaveLength(2);
    expect(get(toasts)[1].id).toBe(first.id);
    // Cancel leaves the toast intact. Closing it removes its dedup key.
    dismissToast(first.id);
    warn('v1');
    const reopened = get(toasts)[1];
    expect(reopened.id).not.toBe(first.id);
    expect(fixInoutboxIgnore).not.toHaveBeenCalled();
    warn('v2');
    expect(get(toasts)).toHaveLength(2);
    expect(get(toasts)[1].id).not.toBe(reopened.id);
    vi.mocked(fixInoutboxIgnore).mockResolvedValueOnce({ changed: false, issues: [issue('v3')] });
    await get(toasts)[1].action!.run();
    expect(fixInoutboxIgnore).toHaveBeenCalledWith(7, 'v2');
    const next = get(toasts).find(t => t.ignore);
    expect(next?.ignore?.snapshot).toBe('v3');
    vi.mocked(fixInoutboxIgnore).mockResolvedValueOnce({ changed: true, issues: [issue('v4')] });
    await next!.action!.run();
    expect(fixInoutboxIgnore).toHaveBeenCalledWith(7, 'v3');
    expect(get(toasts).some(t => t.type === 'success')).toBe(false);
    vi.mocked(fixInoutboxIgnore).mockResolvedValueOnce({ changed: true, issues: [] });
    await get(toasts).find(t => t.ignore)!.action!.run();
    expect(fixInoutboxIgnore).toHaveBeenCalledWith(7, 'v4');
    expect(get(toasts).filter(t => t.ignore)).toEqual([]);
    expect(get(toasts)[0].message).toBe('unrelated');
    warn();
    expect(get(toasts).find(t => t.ignore)?.action).toBeUndefined();
  });
});

describe('formatSyncIssue', () => {
  const copy: SyncIssue = {
    code: 'copy_failed',
    subject: 'REQ-001_x.md',
    target: 'backend',
    detail: 'Access is denied. (os error 5)',
  };

  it('translates a known code in Russian and keeps the raw detail', () => {
    expect(formatSyncIssue(copy, 'ru')).toBe(
      'Не удалось скопировать REQ-001_x.md → backend: Access is denied. (os error 5)',
    );
  });

  it('translates a known code in English', () => {
    expect(formatSyncIssue(copy, 'en')).toBe(
      'Could not copy REQ-001_x.md → backend: Access is denied. (os error 5)',
    );
  });

  it('places the detail where the template asks for it', () => {
    const collision: SyncIssue = {
      code: 'rename_collision',
      subject: 'old',
      target: 'new',
      detail: 'client-requirements/',
    };
    expect(formatSyncIssue(collision, 'ru')).toBe(
      'Переименование old/ → new/: обе папки уже есть в client-requirements/ — объедините вручную',
    );
  });

  it('shows a missing role by its label', () => {
    const issue: SyncIssue = { code: 'missing_counterpart', subject: 'Lensa', target: 'server' };
    expect(formatSyncIssue(issue, 'ru')).toBe('В проекте Lensa нет репозитория с ролью «Сервер»');
  });

  it('translates what a lookup was reading, with or without a subject', () => {
    const renames: SyncIssue = {
      code: 'lookup_failed',
      subject: 'alpha',
      target: 'renames',
      detail: 'database is locked',
    };
    expect(formatSyncIssue(renames, 'ru')).toBe(
      'Внутренняя ошибка чтения: история переименований alpha: database is locked',
    );
    const home: SyncIssue = { code: 'lookup_failed', subject: '', target: 'home_dir' };
    expect(formatSyncIssue(home, 'en')).toBe('Internal read failed: home directory');
    const unknown: SyncIssue = { code: 'lookup_failed', subject: 'x', target: 'new_token' };
    expect(formatSyncIssue(unknown, 'en')).toBe('Internal read failed: new_token x');
  });

  it('reports a stale flat file as left in place, without prose in detail', () => {
    const issue: SyncIssue = { code: 'migration_left_in_place', subject: 'REQ-009.md' };
    expect(formatSyncIssue(issue, 'ru')).toBe(
      'Файл REQ-009.md оставлен в server-requirements/: у родителей нет такой же копии — возможно, устарел',
    );
  });

  it('appends a target the template does not place, in parentheses', () => {
    const issue: SyncIssue = {
      code: 'peer_channel_failed',
      subject: 'PACT-001_x.md',
      target: 'alpha, beta',
      detail: 'Access is denied. (os error 5)',
    };
    expect(formatSyncIssue(issue, 'ru')).toBe(
      'Канал между равными: сбой на PACT-001_x.md (alpha, beta): Access is denied. (os error 5)',
    );
  });

  it('never renders an empty target as "()"', () => {
    const issue: SyncIssue = { code: 'peer_channel_failed', subject: 'alpha', target: '' };
    expect(formatSyncIssue(issue, 'en')).toBe('Peer channel failed at alpha');
  });

  // F-000045: `clone_repo_to` rejects with these codes — one line per code,
  // placeholders {subject} / {target} / {detail} as in every other template.
  it('translates the clone codes in Russian and English', () => {
    const target: SyncIssue = {
      code: 'clone_target_invalid',
      subject: 'owner/repo',
      target: 'D:\\repos\\target',
    };
    expect(formatSyncIssue(target, 'ru')).toBe(
      'owner/repo: папка D:\\repos\\target не подходит для клонирования — там другой репозиторий или чужие файлы',
    );
    expect(formatSyncIssue(target, 'en')).toBe(
      'owner/repo: folder D:\\repos\\target cannot be used for cloning — it holds another repository or foreign files',
    );

    const failed: SyncIssue = {
      code: 'clone_failed',
      subject: 'owner/repo',
      detail: 'fatal: Authentication failed for https://github.com/',
    };
    expect(formatSyncIssue(failed, 'ru')).toBe(
      'owner/repo: не удалось клонировать — fatal: Authentication failed for https://github.com/',
    );
    expect(formatSyncIssue(failed, 'en')).toBe(
      'owner/repo: clone failed — fatal: Authentication failed for https://github.com/',
    );

    const attach: SyncIssue = {
      code: 'clone_attach_failed',
      subject: 'owner/repo',
      detail: 'database is locked',
    };
    expect(formatSyncIssue(attach, 'ru')).toBe(
      'owner/repo: клон готов, но не удалось привязать папку — database is locked',
    );
    expect(formatSyncIssue(attach, 'en')).toBe(
      'owner/repo: the clone is ready, but binding the folder failed — database is locked',
    );
  });

  it('explains a token refused while cloning, not the raw Git output', () => {
    const refused: SyncIssue = {
      code: 'clone_failed',
      subject: 'owner/repo',
      target: 'D:\\repos\\target',
      detail: 'Auth: git clone failed: remote: Permission denied',
    };
    expect(formatSyncIssue(refused, 'ru')).toBe(
      'owner/repo: не удалось прочитать ветки через GitHub. Проверьте токен в настройках SDH и его доступ к репозиторию.',
    );
    expect(formatSyncIssue(refused, 'en')).toBe(
      'owner/repo: Could not read branches from GitHub. Check the token in SDH settings and its access to the repository.',
    );
    expect(visibleSyncIssues([refused])).toEqual([refused]);
  });

  it('appends a target the clone templates do not place, keeping the raw detail', () => {
    const failed: SyncIssue = {
      code: 'clone_failed',
      subject: 'owner/repo',
      target: 'D:\\repos\\target',
      detail: 'exit code 128',
    };
    expect(formatSyncIssue(failed, 'ru')).toBe(
      'owner/repo: не удалось клонировать — exit code 128 (D:\\repos\\target)',
    );
  });

  it('renders the clone codes through formatSyncIssues, one line per issue', () => {
    expect(
      formatSyncIssues(
        [
          { code: 'clone_target_invalid', subject: 'a/b', target: 'C:\\t' },
          { code: 'clone_attach_failed', subject: 'a/b', detail: 'database is locked' },
        ],
        'en',
      ),
    ).toBe(
      'a/b: folder C:\\t cannot be used for cloning — it holds another repository or foreign files\n' +
        'a/b: the clone is ready, but binding the folder failed — database is locked',
    );
  });

  it('has a ru and en line for every code and lookup token', () => {
    for (const loc of ['ru', 'en'] as const) {
      const table = translations[loc] as Record<string, string>;
      for (const code of SYNC_ISSUE_CODES) {
        expect(table[`syncIssue.${code}`], `${loc} syncIssue.${code}`).toBeTruthy();
      }
      for (const token of SYNC_ISSUE_LOOKUPS) {
        expect(table[`syncIssueLookup.${token}`], `${loc} syncIssueLookup.${token}`).toBeTruthy();
      }
    }
  });

  it('falls back to English from the raw fields for an unknown code', () => {
    const issue = {
      code: 'from_a_newer_backend',
      subject: 'alpha',
      target: 'beta',
      detail: 'boom',
    } as unknown as SyncIssue;
    expect(formatSyncIssue(issue, 'ru')).toBe('from_a_newer_backend: alpha → beta: boom');
  });

  it('renders one line per issue', () => {
    const held: SyncIssue = { code: 'rule_held', subject: 'alpha', target: 'sdh-retro' };
    expect(formatSyncIssues([copy, held], 'en').split('\n')).toEqual([
      'Could not copy REQ-001_x.md → backend: Access is denied. (os error 5)',
      'alpha: sdh-retro.md copy left as is — unresolved hand-back',
    ]);
  });
});
