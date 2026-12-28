import { describe, expect, it } from 'vitest';
import { singleLoad } from '../single-load';

function controlled() {
  const pending: (() => void)[] = [];
  let running = 0;
  let peak = 0;
  let started = 0;
  const run = () => {
    started += 1;
    peak = Math.max(peak, ++running);
    return new Promise<void>((resolve) => pending.push(() => { running -= 1; resolve(); }));
  };
  const finish = async () => {
    pending.shift()!();
    await new Promise((r) => setTimeout(r));
  };
  return { run, finish, state: () => ({ started, peak, running }) };
}

describe('singleLoad', () => {
  it('merges events during a slow load into one repeat', async () => {
    const c = controlled();
    const loader = singleLoad(c.run);
    const first = loader.load();
    const later = [loader.load(), loader.load(), loader.load()];
    expect(c.state()).toEqual({ started: 1, peak: 1, running: 1 });
    await c.finish();
    await first; // the first answer is delivered, not discarded
    expect(c.state()).toEqual({ started: 2, peak: 1, running: 1 });
    await c.finish();
    await Promise.all(later);
    expect(c.state()).toEqual({ started: 2, peak: 1, running: 0 });
  });

  it('a timer never queues behind a slow load', async () => {
    const c = controlled();
    const loader = singleLoad(c.run);
    void loader.poll();
    void loader.poll();
    void loader.poll();
    await c.finish();
    expect(c.state()).toEqual({ started: 1, peak: 1, running: 0 });
    void loader.poll();
    expect(c.state().started).toBe(2);
  });

  it('runs again after a failure', async () => {
    let calls = 0;
    const loader = singleLoad(async () => {
      if (++calls === 1) throw new Error('offline');
    });
    await expect(loader.load()).rejects.toThrow('offline');
    await loader.load();
    expect(calls).toBe(2);
  });
});
