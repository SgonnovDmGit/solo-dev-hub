export interface SingleLoad {
  /** Load now, or once more after the running load: the caller gets fresh data. */
  load(): Promise<void>;
  /** A timer tick: does nothing while a load is running. */
  poll(): Promise<void>;
}

/**
 * T-000347: one load at a time. A slow load used to be started again by every
 * background event and its answer thrown away, so the screen never settled.
 * `run` handles its own errors.
 */
export function singleLoad(run: () => Promise<void>): SingleLoad {
  let current: Promise<void> | null = null;
  let repeat: Promise<void> | null = null;
  const start = (): Promise<void> => {
    current = run().finally(() => {
      current = null;
    });
    return current;
  };
  const load = (): Promise<void> => {
    if (!current) return start();
    repeat ??= current
      .catch(() => {})
      .then(() => {
        repeat = null;
        return load();
      });
    return repeat;
  };
  return { load, poll: () => current ?? start() };
}
