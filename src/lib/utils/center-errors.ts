import { t } from '$lib/i18n';

const codes = [
  'center.slot_occupied',
  'center.member_locked',
  'center.invalid_role',
  'center.too_many_repos',
  'center.vertical_link',
  'center.standard_first',
  'center.unlink_first',
  'center.topology_split_required',
  'center.shared_read_only',
] as const;

export function centerErrorMessage(error: unknown): string | undefined {
  const code = codes.find((key) => String(error).includes(key));
  return code ? t(code) : undefined;
}
