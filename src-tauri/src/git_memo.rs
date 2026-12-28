//! T-000347: remember what Git can never answer differently.
//!
//! The content behind a full object id is fixed, yet every background pass used
//! to start a process for each such read, and a settled portfolio repeats the
//! same ones around the clock. Only successful answers are kept: a missing
//! object may still arrive with the next fetch.
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

const MAX_TOTAL: usize = 64 * 1024 * 1024;
const MAX_ANSWER: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Memo {
    answers: HashMap<String, Vec<u8>>,
    bytes: usize,
}

static MEMO: LazyLock<Mutex<Memo>> = LazyLock::new(Default::default);

/// The key of a read that names its object by id, or `None` for any command
/// whose answer can change.
pub(crate) fn key<S: AsRef<OsStr>>(git: &Path, root: &Path, args: &[S]) -> Option<String> {
    let args: Vec<&str> = args
        .iter()
        .map(|a| a.as_ref().to_str())
        .collect::<Option<_>>()?;
    let sub = args.iter().position(|a| !a.starts_with('-'))?;
    let known = [
        "--no-optional-locks",
        "--no-replace-objects",
        "--literal-pathspecs",
    ];
    let fixed = args[..sub].iter().all(|a| known.contains(a))
        && match (args[sub], &args[sub + 1..]) {
            ("cat-file", ["blob" | "commit" | "tree" | "-s" | "-t", oid]) => is_full_oid(oid),
            ("rev-parse", ["--verify", "--quiet", spec]) => spec
                .split_once(':')
                .is_some_and(|(oid, _)| is_full_oid(oid)),
            // Without -z the output depends on the user's quoting settings.
            ("ls-tree", rest) => {
                rest.contains(&"-z")
                    && rest
                        .iter()
                        .find(|a| !a.starts_with('-'))
                        .is_some_and(|rev| is_full_oid(rev))
            }
            _ => false,
        };
    fixed.then(|| {
        let place = [git.to_str(), root.to_str()];
        let place = place.into_iter().collect::<Option<Vec<_>>>()?;
        Some([place, args].concat().join("\0"))
    })?
}

pub(crate) fn is_full_oid(rev: &str) -> bool {
    matches!(rev.len(), 40 | 64) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn recall(key: &str) -> Option<Vec<u8>> {
    MEMO.lock().unwrap().answers.get(key).cloned()
}

pub(crate) fn keep(key: String, answer: &[u8]) {
    if answer.len() > MAX_ANSWER {
        return;
    }
    let size = key.len() + answer.len();
    let mut memo = MEMO.lock().unwrap();
    if memo.bytes + size > MAX_TOTAL {
        *memo = Memo::default();
    }
    if memo.answers.insert(key, answer.to_vec()).is_none() {
        memo.bytes += size;
    }
}

/// A blob that arrived in a batch: answer the single reads of it as well.
pub(crate) fn keep_blob(git: &Path, root: &Path, oid: &str, bytes: &[u8]) {
    let size = format!("{}\n", bytes.len());
    for (args, answer) in [
        (["cat-file", "blob", oid], bytes),
        (["cat-file", "-s", oid], size.as_bytes()),
    ] {
        if let Some(key) = key(git, root, &args) {
            keep(key, answer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "0123456789abcdef0123456789abcdef01234567";

    fn known(args: &[&str]) -> bool {
        key(Path::new("git"), Path::new("/repo"), args).is_some()
    }

    #[test]
    fn only_reads_by_object_id_are_remembered() {
        let at = format!("{OID}:.sdh/project.json");
        assert!(known(&["cat-file", "blob", OID]));
        assert!(known(&["--no-replace-objects", "cat-file", "-s", OID]));
        assert!(known(&["ls-tree", "-r", "-z", OID, "--", "docs"]));
        assert!(known(&["rev-parse", "--verify", "--quiet", &at]));

        assert!(!known(&["cat-file", "blob", "HEAD:a"]));
        assert!(!known(&["cat-file", "blob", &OID[..12]]));
        assert!(!known(&["ls-tree", "-z", "HEAD", "--", OID]));
        assert!(!known(&["ls-tree", OID]));
        assert!(!known(&["rev-parse", "--verify", "--quiet", "HEAD:a"]));
        assert!(!known(&["rev-parse", "--verify", "--quiet", OID]));
        assert!(!known(&["-c", "core.x=1", "cat-file", "blob", OID]));
        assert!(!known(&["log", OID]));
        assert!(!known(&["status", "--porcelain"]));
    }

    #[test]
    fn answers_are_kept_per_repository_and_pathspec_mode() {
        let one = |root: &str, args: &[&str]| key(Path::new("git"), Path::new(root), args).unwrap();
        let list = ["ls-tree", "-z", OID, "--", "a"];
        let literal = ["--literal-pathspecs", "ls-tree", "-z", OID, "--", "a"];
        assert_ne!(one("/memo-a", &list), one("/memo-b", &list));
        assert_ne!(one("/memo-a", &list), one("/memo-a", &literal));
        keep(one("/memo-a", &list), b"listing");
        assert_eq!(recall(&one("/memo-a", &list)).unwrap(), b"listing");
        assert!(recall(&one("/memo-b", &list)).is_none());
        keep_blob(Path::new("git"), Path::new("/memo-c"), OID, b"one\ntwo");
        let blob = one("/memo-c", &["cat-file", "blob", OID]);
        assert_eq!(recall(&blob).unwrap(), b"one\ntwo");
        let size = one("/memo-c", &["cat-file", "-s", OID]);
        assert_eq!(recall(&size).unwrap(), b"7\n");
        let big = one("/memo-big", &list);
        keep(big.clone(), &vec![0; MAX_ANSWER + 1]);
        assert!(recall(&big).is_none());
    }
}
