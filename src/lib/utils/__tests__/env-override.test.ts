import { describe, expect, it, vi } from 'vitest';
import { withoutOverride } from '../env-override';

describe('withoutOverride', () => {
  it('switches off only after GitHub deleted the secret', async () => {
    const order: string[] = [];
    await withoutOverride(async () => { order.push('github'); }, async () => { order.push('db'); });
    expect(order).toEqual(['github', 'db']);
  });

  it('counts a missing secret as deleted', async () => {
    const commit = vi.fn(async () => {});
    await withoutOverride(async () => { throw Object.assign(new Error('gone'), { status: 404 }); }, commit);
    expect(commit).toHaveBeenCalledOnce();
  });

  it('leaves the switch alone when GitHub refuses', async () => {
    const commit = vi.fn(async () => {});
    const refused = Object.assign(new Error('forbidden'), { status: 403 });
    await expect(withoutOverride(async () => { throw refused; }, commit)).rejects.toBe(refused);
    expect(commit).not.toHaveBeenCalled();
  });
});
