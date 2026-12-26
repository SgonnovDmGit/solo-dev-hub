// F-000044 / T-000218: git merge driver for the shared MD files.
//
// Each shared clone registers `merge.sdh.driver` in its `.git/config` pointing
// at this very executable with `--merge-driver %O %A %B %P`. Git then calls us
// for `docs/todo.md`, `docs/done.md`, `docs/bug-reports.md` (marked
// `merge=sdh` in `.gitattributes`); we merge the three versions by entity id
// (`sync::merge_by_id`) and write the result over `%A`.
//
// The entry point (`run_from_args`) runs FIRST in `main`, before any database,
// keyring, window or Tauri runtime is touched.

#![allow(dead_code)]

use crate::git_ops::GitBinary;
use crate::git_sync::{config_get, config_set, rev_parse, unique_commit_prefix};
use crate::sync::edit_clocks::ClockLedger;
use crate::sync::merge_by_id::{kind_for_path, merge_shared_bytes};
use crate::sync::shared::merge_shared_with_history;
use std::path::{Path, PathBuf};

const FLAG: &str = "--merge-driver";
/// T-000260: inner merges of the recursive strategy must stay flat — git
/// re-exports the same `GITHEAD_*` env for the virtual-base passes, where
/// the "remote" is a synthetic commit the provenance path cannot read.
/// `merge.sdh.recursive = sdhflat` names this driver for those passes.
const FLAG_FLAT: &str = "--merge-driver-flat";
/// T-000265: union merge driver for the edit-clock ledgers — CRDT per-key
/// max, commutative by construction, never positional.
const FLAG_CLOCKS: &str = "--merge-driver-clocks";

/// Handle a `--merge-driver[-flat|-clocks] O A B P` invocation. `None` when
/// `args` is not a driver call (the app then starts normally); otherwise the
/// process exit code. A malformed call (flag without four paths) is a
/// driver call that failed: 1.
pub fn run_from_args(args: &[String]) -> Option<i32> {
    let pos = args
        .iter()
        .position(|s| matches!(s.as_str(), FLAG | FLAG_FLAT | FLAG_CLOCKS))?;
    let flag = &args[pos];
    let [o, a, b, path, labels @ ..] = &args[pos + 1..] else {
        eprintln!("sdh: {flag}: expected base, ours, theirs and repository path");
        return Some(1);
    };
    let result = if flag == FLAG_CLOCKS {
        run_clocks(a, b, path, labels)
    } else {
        run(o, a, b, path, flag == FLAG_FLAT, labels)
    };
    Some(match result {
        Ok(()) => 0,
        Err(reason) => {
            eprintln!("sdh: {flag}: {path}: {reason}");
            // Git may carry a normal inner conflict into its virtual base.
            // An unreadable base is a driver error, not a conflict result.
            if flag == FLAG_FLAT {
                129
            } else {
                1
            }
        }
    })
}

/// Union-merge an edit-clock ledger: the CRDT makes the base irrelevant —
/// ours ∪ theirs by per-key maximum is the unique correct result whatever
/// the ancestor held. Both sides must parse; a corrupt ledger fails the
/// merge into a manual conflict rather than silently dropping entries.
fn run_clocks(a: &str, b: &str, path: &str, labels: &[String]) -> Result<(), String> {
    let ours = std::fs::read(a).map_err(|e| format!("read {}: {}", a, e))?;
    let theirs = std::fs::read(b).map_err(|e| format!("read {}: {}", b, e))?;
    let lo = ClockLedger::parse_at(&ours, path)?;
    let lt = ClockLedger::parse_at(&theirs, path)?;
    if lo.file != lt.file || lo.format != lt.format {
        return Err(format!(
            "incompatible ledgers for {} and {}",
            lo.file, lt.file
        ));
    }
    let compact = lo.format == crate::sync::edit_clocks::COMPACT_FORMAT_VERSION;
    if compact
        || labels.len() == 3
        || std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("GITHEAD_"))
    {
        let git = GitBinary::new(PathBuf::from("git"));
        let root = std::env::current_dir().map_err(|e| e.to_string())?;
        match driver_inputs(&git, &root, labels, true) {
            Ok((head, remotes, _)) => crate::sync::shared::verify_clock_driver_inputs(
                &git,
                &root,
                path,
                &lo,
                (&head, &ours),
                &remotes,
                &theirs,
            )?,
            Err(e) if compact => return Err(e),
            Err(_) => {} // historical standalone driver inputs had no ref contract
        }
    }
    let merged = lo.merge(&lt).serialize()?;
    write_over(a, merged.as_bytes())
}

/// Write next to `target` and rename into place, so a failure never leaves
/// the merge result half-written.
fn write_over(target: &str, bytes: &[u8]) -> Result<(), String> {
    let tmp = format!("{}.sdh-merge.tmp", target);
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {}", tmp, e))?;
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename onto {}: {}", target, e));
    }
    Ok(())
}

/// Rebase and cherry-pick set neither MERGE_HEAD nor GITHEAD at driver time.
/// The sequencer does pass matching %S/%Y labels. Treat only the object id
/// as data; never pass a commit subject (or a revision expression) to git.
fn labelled_commit<'a>(head: &str, labels: &'a [String]) -> Option<&'a str> {
    let [base, ours, theirs] = labels else {
        return None;
    };
    if ours != "HEAD" && ours != head {
        return None;
    }
    if let Some((id, _)) = theirs.split_once(" (") {
        return (base.strip_prefix("parent of ") == Some(theirs) && theirs.ends_with(')'))
            .then_some(id);
    }
    // `git merge-tree --write-tree HEAD <pinned oid>` has no sequencer env.
    (theirs.len() == head.len() && theirs.bytes().all(|b| b.is_ascii_hexdigit())).then_some(theirs)
}

fn driver_inputs(
    git: &GitBinary,
    root: &Path,
    labels: &[String],
    allow_labels: bool,
) -> Result<(String, Vec<String>, bool), String> {
    let head = rev_parse(git, root, "HEAD")?.ok_or("cannot identify local input commit")?;
    let mut remotes = Vec::new();
    for (key, _) in std::env::vars_os() {
        if let Some(id) = key.to_str().and_then(|s| s.strip_prefix("GITHEAD_")) {
            if id.len() != head.len() || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("invalid incoming commit id in GITHEAD".into());
            }
            if !id.eq_ignore_ascii_case(&head) {
                remotes.push(id.to_ascii_lowercase());
            }
        }
    }
    let has_merge_env = !remotes.is_empty();
    if allow_labels {
        if let Some(label) = labelled_commit(&head, labels) {
            let id = unique_commit_prefix(git, root, label)?;
            if !remotes.is_empty() && !remotes.contains(&id) {
                return Err("incoming label disagrees with GITHEAD".into());
            }
            if remotes.is_empty() {
                remotes.push(id);
            }
        }
    }
    if remotes.is_empty() {
        return Err(
            "cannot identify incoming commit; cannot establish edit clocks or prove pre-activation"
                .into(),
        );
    }
    Ok((head, remotes, has_merge_env))
}

fn run(o: &str, a: &str, b: &str, p: &str, flat: bool, labels: &[String]) -> Result<(), String> {
    let kind = kind_for_path(p).ok_or_else(|| format!("not a shared file: {}", p))?;
    let base = std::fs::read(o).map_err(|e| format!("read {}: {}", o, e))?;
    let ours = std::fs::read(a).map_err(|e| format!("read {}: {}", a, e))?;
    let theirs = std::fs::read(b).map_err(|e| format!("read {}: {}", b, e))?;
    let git = GitBinary::new(PathBuf::from("git"));
    let root = std::env::current_dir().map_err(|e| e.to_string())?;
    let (head, remotes, has_merge_env) = driver_inputs(&git, &root, labels, !flat)?;
    let refs: Vec<_> = std::iter::once(head.as_str())
        .chain(remotes.iter().map(String::as_str))
        .collect();
    let active = crate::sync::shared::protocol_active_in(&git, &root, &refs)?;
    if flat && (active || !crate::sync::shared::legacy_virtual_base(&git, &root, &refs)?) {
        return Err("recursive virtual base has no verifiable edit clocks; run SDH sync".into());
    }
    if !active && !flat && crate::sync::shared::canonical_chronology_recovered(&git, &root, &refs)?
    {
        return Err("merge inputs have no verifiable edit clocks; run SDH sync".into());
    }
    let merged = if active {
        let [oid] = remotes.as_slice() else {
            return Err("multiple incoming commits; cannot bind edit clocks".into());
        };
        let (text, diags) = crate::sync::shared::merge_shared_with_history_clocked(
            &git, &root, p, &base, &ours, &theirs, &head, oid,
        )?;
        for d in diags {
            eprintln!("sdh-clock[{p}]: {d}");
        }
        text
    } else {
        let historical = match remotes.as_slice() {
            [oid] if !flat && has_merge_env => {
                merge_shared_with_history(&git, &root, p, &base, &ours, &theirs, oid).ok()
            }
            _ => None,
        };
        match historical {
            Some(text) => text,
            None => merge_shared_bytes(kind, &base, &ours, &theirs).map_err(|e| e.to_string())?,
        }
    };
    write_over(a, merged.as_bytes())
}

/// The executable the driver command must point at. On a Linux AppImage
/// `current_exe` lives in a temporary mount that disappears on exit, so the
/// `APPIMAGE` path wins when set and non-empty. Backslashes become slashes (git
/// runs the command through its own sh).
pub(crate) fn resolve_exe(appimage: Option<&str>, current_exe: &Path) -> String {
    let chosen = match appimage {
        Some(a) if !a.trim().is_empty() => a.to_string(),
        _ => current_exe.to_string_lossy().into_owned(),
    };
    chosen.replace('\\', "/")
}

/// The `merge.sdh.driver` value for an executable path.
pub(crate) fn driver_command(exe: &str) -> String {
    format!("\"{}\" {} %O %A %B %P %S %X %Y", exe, FLAG)
}

/// The `merge.sdhflat.driver` value — the same executable with the flat
/// flag (T-000260).
fn flat_driver_command(exe: &str) -> String {
    format!("\"{}\" {} %O %A %B %P", exe, FLAG_FLAT)
}

/// The `merge.sdhclocks.driver` value — the same executable with the clocks
/// flag (T-000265).
fn clocks_driver_command(exe: &str) -> String {
    format!("\"{}\" {} %O %A %B %P %S %X %Y", exe, FLAG_CLOCKS)
}

const DRIVER_NAME: &str = "Solo Dev Hub merge by id";
const FLAT_DRIVER_NAME: &str = "Solo Dev Hub merge by id (flat)";
const CLOCKS_DRIVER_NAME: &str = "Solo Dev Hub edit-clock union merge";

/// Register the `sdh` merge driver in the repo's local git config — and the
/// `sdhflat` variant `merge.sdh.recursive` names for the internal merges
/// of the recursive strategy (T-000260: they inherit the top-level
/// `GITHEAD_*` env, whose entries do not describe the virtual bases they
/// merge). Writes only what differs from the current values; returns
/// whether anything was written.
pub fn register_merge_driver(git: &GitBinary, repo: &Path) -> Result<bool, String> {
    let exe_path = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
    let appimage = std::env::var("APPIMAGE").ok();
    let exe = resolve_exe(appimage.as_deref(), &exe_path);
    let command = driver_command(&exe);
    let flat = flat_driver_command(&exe);
    let clocks = clocks_driver_command(&exe);
    register_with(git, repo, &command, &flat, &clocks)
}

fn register_with(
    git: &GitBinary,
    repo: &Path,
    command: &str,
    flat_command: &str,
    clocks_command: &str,
) -> Result<bool, String> {
    let mut wrote = false;
    for (key, value) in [
        ("merge.sdh.name", DRIVER_NAME),
        ("merge.sdh.driver", command),
        ("merge.sdh.recursive", "sdhflat"),
        ("merge.sdhflat.name", FLAT_DRIVER_NAME),
        ("merge.sdhflat.driver", flat_command),
        ("merge.sdhclocks.name", CLOCKS_DRIVER_NAME),
        ("merge.sdhclocks.driver", clocks_command),
    ] {
        if config_get(git, repo, key)?.as_deref() != Some(value) {
            config_set(git, repo, key, value)?;
            wrote = true;
        }
    }
    Ok(wrote)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;
    use tempfile::TempDir;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    const BASE: &str = "## v1\n\n- [ ] T-000001 | one | 1 | low | open | 2026-10-01\n- [ ] T-000002 | two | 1 | low | open | 2026-10-02\n";

    fn setup(dir: &TempDir, base: &[u8], ours: &[u8], theirs: &[u8]) -> (String, String, String) {
        let p = |n: &str| dir.path().join(n).to_string_lossy().into_owned();
        fs::write(p("O"), base).unwrap();
        fs::write(p("A"), ours).unwrap();
        fs::write(p("B"), theirs).unwrap();
        (p("O"), p("A"), p("B"))
    }

    #[test]
    fn not_a_driver_call_is_none() {
        assert_eq!(run_from_args(&args(&["app.exe"])), None);
        assert_eq!(run_from_args(&args(&["app.exe", "--other", "x"])), None);
        assert_eq!(run_from_args(&[]), None);
    }

    #[test]
    fn flag_without_paths_is_failure() {
        assert_eq!(
            run_from_args(&args(&["app.exe", "--merge-driver", "a", "b"])),
            Some(1)
        );
    }

    #[test]
    fn unknown_kind_fails_and_leaves_a_untouched() {
        let dir = TempDir::new().unwrap();
        let ours = BASE.replace("one", "one ours");
        let (o, a, b) = setup(&dir, BASE.as_bytes(), ours.as_bytes(), BASE.as_bytes());
        let code = run_from_args(&args(&[
            "app.exe",
            "--merge-driver",
            &o,
            &a,
            &b,
            "README.md",
        ]));
        assert_eq!(code, Some(1));
        assert_eq!(fs::read_to_string(&a).unwrap(), ours);
    }

    #[test]
    fn missing_input_file_fails() {
        let dir = TempDir::new().unwrap();
        let (o, a, b) = setup(&dir, b"", b"x", b"y");
        fs::remove_file(&o).unwrap();
        let code = run_from_args(&args(&[
            "app.exe",
            "--merge-driver",
            &o,
            &a,
            &b,
            "docs/todo.md",
        ]));
        assert_eq!(code, Some(1));
        assert_eq!(fs::read_to_string(&a).unwrap(), "x");
    }

    #[test]
    fn exe_resolution() {
        let cur = Path::new("C:\\Program Files\\Solo Dev Hub\\app.exe");
        assert_eq!(
            resolve_exe(None, cur),
            "C:/Program Files/Solo Dev Hub/app.exe"
        );
        assert_eq!(
            resolve_exe(Some("/home/u/SoloDevHub.AppImage"), cur),
            "/home/u/SoloDevHub.AppImage"
        );
        // empty / blank APPIMAGE is ignored
        assert_eq!(
            resolve_exe(Some(""), cur),
            "C:/Program Files/Solo Dev Hub/app.exe"
        );
        assert_eq!(
            resolve_exe(Some("  "), cur),
            "C:/Program Files/Solo Dev Hub/app.exe"
        );
        assert_eq!(
            resolve_exe(Some("C:\\x\\y.AppImage"), cur),
            "C:/x/y.AppImage"
        );
    }

    #[test]
    fn driver_command_is_quoted() {
        assert_eq!(
            driver_command("C:/Program Files/App/app.exe"),
            "\"C:/Program Files/App/app.exe\" --merge-driver %O %A %B %P %S %X %Y"
        );
    }

    fn git(dir: &Path, a: &[&str]) {
        let out = Command::new("git")
            .args(a)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            a,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn registration_writes_once_then_is_idempotent() {
        let dir = TempDir::new().unwrap();
        git(dir.path(), &["init", "-q"]);
        let gb = GitBinary::new(PathBuf::from("git"));
        let exe = "C:/Program Files/App/app.exe";
        let cmd = driver_command(exe);
        let flat = flat_driver_command(exe);
        let clocks = clocks_driver_command(exe);
        assert_eq!(
            register_with(&gb, dir.path(), &cmd, &flat, &clocks),
            Ok(true)
        );
        assert_eq!(
            register_with(&gb, dir.path(), &cmd, &flat, &clocks),
            Ok(false)
        );
        for (key, want) in [
            ("merge.sdh.driver", cmd.as_str()),
            ("merge.sdh.name", DRIVER_NAME),
            ("merge.sdh.recursive", "sdhflat"),
            ("merge.sdhflat.driver", flat.as_str()),
            ("merge.sdhflat.name", FLAT_DRIVER_NAME),
            ("merge.sdhclocks.driver", clocks.as_str()),
            ("merge.sdhclocks.name", CLOCKS_DRIVER_NAME),
        ] {
            assert_eq!(
                config_get(&gb, dir.path(), key).unwrap().as_deref(),
                Some(want),
                "{}",
                key
            );
        }
        // a changed exe path rewrites only the three driver commands
        let cmd2 = driver_command("D:/new/app.exe");
        let flat2 = flat_driver_command("D:/new/app.exe");
        let clocks2 = clocks_driver_command("D:/new/app.exe");
        assert_eq!(
            register_with(&gb, dir.path(), &cmd2, &flat2, &clocks2),
            Ok(true)
        );
        assert_eq!(
            register_with(&gb, dir.path(), &cmd2, &flat2, &clocks2),
            Ok(false)
        );
    }

    #[test]
    fn sequencer_labels_must_name_the_same_pick_and_its_parent() {
        let labels = args(&[
            "parent of 15aa0cd (title with spaces)",
            "HEAD",
            "15aa0cd (title with spaces)",
        ]);
        assert_eq!(labelled_commit("unused", &labels), Some("15aa0cd"));
        let mut different = labels.clone();
        different[0] = "parent of 99bb001 (something else)".into();
        assert_eq!(labelled_commit("unused", &different), None);
        different = labels;
        different[1] = "Temporary merge branch 1".into();
        assert_eq!(labelled_commit("unused", &different), None);

        // A bare `git merge-tree` names a full object id. Git without these
        // labels leaves the placeholders in place.
        let (head, theirs) = ("a".repeat(40), "b".repeat(40));
        let bare = args(&["base", "HEAD", &theirs]);
        assert_eq!(labelled_commit(&head, &bare), Some(theirs.as_str()));
        assert_eq!(labelled_commit(&head, &args(&["%S", "%X", "%Y"])), None);
    }
}
