// Tauri downloads packaging tools while bundling, so one failed download used
// to lose an hour of finished tests and compilation. Repeat only the packaging:
// without a compiled app `bundle` fails at once and the first error is reported.
export function buildWithRetry(run, wait, attempts = 3) {
  let first;
  for (let attempt = 1; attempt <= attempts; attempt++) {
    try {
      return run(attempt === 1 ? 'build' : 'bundle');
    } catch (error) {
      first ??= error;
      if (attempt < attempts) {
        console.error(`Packaging attempt ${attempt} of ${attempts} failed, repeating`);
        wait(attempt * 15_000);
      }
    }
  }
  throw first;
}
