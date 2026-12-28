//! T-000347: the move to compact journals deletes the old ones from Git, but in
//! some checkouts hundreds stayed on disk. As untracked files they were read on
//! every pass and held the documents they describe.
use super::*;

/// Remove untracked journals of the previous format. Each one has to be known to
/// Git byte for byte, so nothing that was never committed is lost.
pub(super) fn sweep(git: &GitBinary, root: &Path) -> Result<(), String> {
    let rel = format!("{}/v2", crate::sync::edit_clocks::CLOCKS_DIR);
    let dir = root.join(&rel);
    if !dir.is_dir() {
        return Ok(());
    }
    let ask = |args: &[&str], input: String| {
        // Old journal names are long; the repository may lack this setting.
        let args = [&["-c", "core.longpaths=true"], args].concat();
        let out = run_with_stdin(git, root, &args, input.into_bytes())?;
        if !out.status.success() {
            let reason = String::from_utf8_lossy(&out.stderr);
            return Err(format!("{rel}: old edit clocks: {}", reason.trim()));
        }
        Ok(out.stdout)
    };
    let listed = ask(&["ls-files", "--others", "-z", "--", &rel], String::new())?;
    let paths = split_nul(&listed);
    if paths.is_empty() || paths.iter().any(|path| path.contains(['\r', '\n'])) {
        return Ok(());
    }
    let hashes = ask(
        &["hash-object", "--no-filters", "--stdin-paths"],
        paths.iter().map(|path| format!("{path}\n")).collect(),
    )?;
    let hashes = String::from_utf8_lossy(&hashes).into_owned();
    if hashes.lines().count() != paths.len() {
        return Err(format!("{rel}: old edit clocks changed while being read"));
    }
    let checked = ask(&["cat-file", "--batch-check"], hashes.clone())?;
    let checked = String::from_utf8_lossy(&checked);
    let known: BTreeSet<&str> = checked
        .lines()
        .filter_map(|line| line.split_once(" blob "))
        .map(|(oid, _)| oid)
        .collect();
    let old = paths.iter().zip(hashes.lines());
    for (path, _) in old.filter(|(_, oid)| known.contains(oid)) {
        let file = root.join(path);
        std::fs::remove_file(&file).map_err(|e| format!("{path}: {e}"))?;
        // Fails, as it should, while the folder still holds something.
        for parent in file.ancestors().skip(1).take_while(|p| p.starts_with(&dir)) {
            if std::fs::remove_dir(parent).is_err() {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{configure, g, gb, write};
    use super::*;

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn only_journals_git_already_has_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        g(root, &["config", "core.longpaths", "true"]);
        // Longer than Windows allows without that setting.
        let deep = format!(
            ".sdh/edit-clocks/v2/{}/{}",
            "a".repeat(120),
            "b".repeat(110)
        );
        let old = &format!("{deep}/old.json");
        let edited = ".sdh/edit-clocks/v2/aa/edited.json";
        let tracked = ".sdh/edit-clocks/v2/cc/tracked.json";
        for path in [old, edited, tracked] {
            write(root, path, path);
        }
        g(root, &["add", "."]);
        g(root, &["commit", "-qm", "old journals"]);
        g(root, &["rm", "-q", "--cached", old, edited]);
        g(root, &["commit", "-qm", "compact journals"]);
        write(root, edited, "never committed");
        let note = ".sdh/edit-clocks/note.json";
        write(root, note, old);
        g(root, &["config", "--unset", "core.longpaths"]);

        sweep(&gb(), root).unwrap();
        assert!(!root.join(old).exists());
        assert!(!root.join(deep).exists());
        for path in [edited, tracked, note] {
            assert!(root.join(path).is_file(), "{path}");
        }
        std::fs::remove_file(root.join(edited)).unwrap();
        g(root, &["rm", "-q", tracked]);
        sweep(&gb(), root).unwrap();
    }
}
