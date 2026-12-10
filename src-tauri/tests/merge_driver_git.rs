// F-000044 / T-000218: the real app executable, registered as a git merge
// driver, merges docs/todo.md by entity id in a real `git merge`.
// Run with `cargo test --test merge_driver_git` (builds the bin).

use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

const BASE: &str = "# Todo\n\n## v1.20.0 — режим помощника\n\n- [ ] T-000001 | первая задача | 2 | high | open | 2026-10-01\n- [ ] T-000002 | вторая задача | 1 | low | open | 2026-10-02\n- [ ] T-000003 | третья задача | 3 | medium | open | 2026-10-03\n";

#[test]
fn git_merge_uses_the_registered_driver() {
    let exe = env!("CARGO_BIN_EXE_solo-dev-hub").replace(std::path::MAIN_SEPARATOR, "/");
    let tmp = TempDir::new().unwrap();
    // a directory with a space exercises the quoted command
    let repo = tmp.path().join("my repo");
    fs::create_dir_all(repo.join("docs")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(
        &repo,
        &["config", "merge.sdh.name", "Solo Dev Hub merge by id"],
    );
    git(
        &repo,
        &[
            "config",
            "merge.sdh.driver",
            &format!("\"{}\" --merge-driver %O %A %B %P %S %X %Y", exe),
        ],
    );
    fs::write(repo.join(".gitattributes"), "docs/todo.md merge=sdh\n").unwrap();
    fs::write(repo.join("docs/todo.md"), BASE).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "base"]);

    git(&repo, &["checkout", "-q", "-b", "other"]);
    fs::write(
        repo.join("docs/todo.md"),
        BASE.replace(
            "третья задача | 3 | medium | open",
            "третья задача | 3 | medium | review",
        ),
    )
    .unwrap();
    git(&repo, &["commit", "-q", "-am", "theirs"]);

    git(&repo, &["checkout", "-q", "main"]);
    // adjacent line edit: a textual merge would conflict only if hunks touch
    fs::write(
        repo.join("docs/todo.md"),
        BASE.replace("вторая задача | 1", "вторая задача, правка | 1"),
    )
    .unwrap();
    git(&repo, &["commit", "-q", "-am", "ours"]);

    git(&repo, &["merge", "-q", "--no-edit", "other"]);
    let merged = fs::read_to_string(repo.join("docs/todo.md")).unwrap();
    assert!(merged.contains("вторая задача, правка | 1"), "{}", merged);
    assert!(
        merged.contains("третья задача | 3 | medium | review"),
        "{}",
        merged
    );
    assert!(!merged.contains("<<<<<<<"));
}

const PATH: &str = "docs/todo.md";
const LEDGER: &str = ".sdh/edit-clocks/docs--todo.md.json";

#[test]
fn real_drivers_merge_verified_compact_chronology() {
    let dir = TempDir::new().unwrap();
    let d = dir.path();
    git(d, &["init", "-qb", "dev"]);
    for (key, value) in [
        ("user.name", "Test"),
        ("user.email", "test@example.com"),
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
    ] {
        git(d, &["config", key, value]);
    }
    let exe = env!("CARGO_BIN_EXE_solo-dev-hub").replace('\\', "/");
    for (name, flag) in [
        ("sdh", "--merge-driver"),
        ("sdhclocks", "--merge-driver-clocks"),
    ] {
        git(
            d,
            &[
                "config",
                &format!("merge.{name}.driver"),
                &format!("echo invoked > .git/ran-{name}; \"{exe}\" {flag} %O %A %B %P %S %X %Y"),
            ],
        );
    }
    fs::create_dir(d.join(".sdh")).unwrap();
    fs::write(
        d.join(".gitattributes"),
        format!("{PATH} merge=sdh\n{LEDGER} merge=sdhclocks\n"),
    )
    .unwrap();
    fs::write(
        d.join(".sdh/project.json"),
        r#"{"format":1,"project":{"name":"Fixture","type":"standard"},"main":{"login":"owner","dev_branch":"dev"},"repos":[{"github":"owner/fixture","role":"server"}],"microservices":[],"participants":[{"login":"helper","branch":"incoming","band_start":500000}]}"#,
    )
    .unwrap();
    git(d, &["add", "."]);
    git(d, &["commit", "-qm", "owner structure"]);
    let baseline = git(d, &["rev-parse", "HEAD"]);
    fs::write(
        d.join(".sdh/protocol.json"),
        serde_json::json!({
            "chronology": 3, "activated_at": "2026-10-01T00:00:00Z",
            "baseline_commit": baseline,
        })
        .to_string(),
    )
    .unwrap();
    git(d, &["add", ".sdh/protocol.json"]);
    git(
        d,
        &[
            "commit",
            "-qm",
            "chore(sdh-sync): recover compact chronology",
            "-m",
            "SDH-Participant: owner",
            "--author=Solo Dev Hub <noreply@solodevhub.app>",
        ],
    );
    let origin = git(d, &["rev-parse", "HEAD"]);
    git(d, &["update-ref", "refs/remotes/origin/dev", &origin]);
    git(d, &["config", "sdh.chronologyAuthority", "owner dev"]);
    let stamp = |key: &str, value: &str, seconds: i64| {
        let hash = format!("{:x}", Sha256::digest(value.as_bytes()));
        let time = seconds.to_be_bytes();
        let mut src = Sha256::new();
        src.update(b"sdh-manual-edit-v1\0");
        for field in [
            b"Test".as_slice(),
            b"test@example.com",
            &time,
            PATH.as_bytes(),
            key.as_bytes(),
            hash.as_bytes(),
            &[0],
        ] {
            src.update((field.len() as u64).to_be_bytes());
            src.update(field);
        }
        serde_json::json!({"t":seconds,"h":hash,"src":format!("m:{:x}",src.finalize()),"del":false})
    };
    let commit = |title: &str, seconds: i64| {
        fs::create_dir_all(d.join(".sdh/edit-clocks")).unwrap();
        fs::create_dir_all(d.join("docs")).unwrap();
        let text = doc(title);
        let row = text.lines().last().unwrap();
        let fields = ["T-000001", title, "1", "low", "open", "2026-10-01"];
        let mut entries = serde_json::Map::new();
        for (key, value) in [
            ("h:v1", "## v1"),
            ("__structure__", "H:v1\nE:T-000001\n"),
            ("r:T-000001", row),
            ("r:T-000001.s", "v1"),
            ("r:T-000001.m", "- [ ] "),
        ] {
            entries.insert(key.into(), stamp(key, value, seconds));
        }
        for (index, value) in fields.iter().enumerate() {
            let key = format!("r:T-000001.f{index}");
            entries.insert(key.clone(), stamp(&key, value, seconds));
        }
        fs::write(d.join(PATH), &text).unwrap();
        fs::write(
            d.join(LEDGER),
            serde_json::json!({"format":3,"file":PATH,"entries":entries}).to_string(),
        )
        .unwrap();
        git(d, &["add", PATH, LEDGER]);
        git(
            d,
            &["commit", "-qm", title, &format!("--date=@{seconds} +0000")],
        );
    };
    git(d, &["switch", "-qc", "incoming"]);
    commit("alpha", 1_790_812_830);
    git(d, &["switch", "-q", "dev"]);
    commit("zulu", 1_790_812_800);
    assert_eq!(
        git(d, &["check-attr", "merge", "--", PATH, LEDGER]),
        format!("{PATH}: merge: sdh\n{LEDGER}: merge: sdhclocks"),
    );
    git(d, &["merge", "--no-edit", "incoming"]);
    for name in ["sdh", "sdhclocks"] {
        assert!(d.join(format!(".git/ran-{name}")).is_file());
    }
    assert_eq!(fs::read_to_string(d.join(PATH)).unwrap(), doc("alpha"));
    let journal = |rev: &str| {
        serde_json::from_str::<serde_json::Value>(&git(d, &["show", &format!("{rev}:{LEDGER}")]))
            .unwrap()
    };
    assert_eq!(journal("HEAD"), journal("incoming"),);
}

struct Fork {
    dir: TempDir,
    ours: String,
    theirs: String,
}

fn doc(title: &str) -> String {
    format!("## v1\n\n- [ ] T-000001 | {title} | 1 | low | open | 2026-10-01\n")
}

impl Fork {
    fn new(active: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        git(d, &["init", "-qb", "dev"]);
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("core.autocrlf", "false"),
            ("commit.gpgsign", "false"),
        ] {
            git(d, &["config", key, value]);
        }
        let exe = env!("CARGO_BIN_EXE_solo-dev-hub").replace('\\', "/");
        // Observe the actual %A, not the later conflicted worktree/index.
        for (name, flag, labels) in [
            ("sdh", "--merge-driver", " %S %X %Y"),
            ("sdhflat", "--merge-driver-flat", ""),
        ] {
            git(d,&["config",&format!("merge.{name}.driver"),&format!(
                "printf '%s\\n' %Y > .git/driver-incoming-label; cp %A .git/before && \"{exe}\" {flag} %O %A %B %P{labels}; rc=$?; if test \"$rc\" != 0 && cmp -s %A .git/before; then echo {name} > .git/refused-intact; fi; exit \"$rc\""
            )]);
        }
        git(d, &["config", "merge.sdh.recursive", "sdhflat"]);
        git(
            d,
            &[
                "config",
                "merge.sdhclocks.driver",
                &format!("\"{exe}\" --merge-driver-clocks %O %A %B %P"),
            ],
        );
        fs::create_dir(d.join("docs")).unwrap();
        fs::create_dir_all(d.join(".sdh/edit-clocks")).unwrap();
        fs::write(
            d.join(".gitattributes"),
            "docs/todo.md merge=sdh\n.sdh/edit-clocks/*.json merge=sdhclocks\n",
        )
        .unwrap();
        if active {
            fs::write(d.join(".sdh/protocol.json"),r#"{"chronology":1,"activated_at":"2026-11-28T00:00:00Z","baseline_commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#).unwrap();
        }
        let commit = |title: &str, t: i64| {
            fs::write(d.join(PATH), doc(title)).unwrap();
            if active {
                let h = format!("{:x}", Sha256::digest(title.as_bytes()));
                let value = serde_json::json!({"file":PATH,"format":1,"entries":{"r:T-000001.f1":{"t":t,"h":h,"src":"fixture","del":false}}});
                fs::write(d.join(LEDGER), value.to_string()).unwrap();
            }
            git(d, &["add", "."]);
            git(d, &["commit", "-qm", title]);
            git(d, &["rev-parse", "HEAD"])
        };
        commit("base", 100);
        git(d, &["switch", "-qc", "incoming"]);
        let theirs = commit("alpha", 300); // both the positional and lexical choices would keep zulu
        git(d, &["switch", "-q", "dev"]);
        let ours = commit("zulu", 200);
        Self { dir, ours, theirs }
    }
}

#[test]
fn merge_and_sequencer_bind_clocks_or_leave_the_driver_input_intact() {
    let f = Fork::new(true);
    let d = f.dir.path();
    assert_eq!(
        git(d, &["check-attr", "merge", "--", PATH, LEDGER]),
        format!("{PATH}: merge: sdh\n{LEDGER}: merge: sdhclocks"),
    );
    git(d, &["switch", "-q", "--detach", &f.theirs]);
    // The content is identical at both tips; only the availability of its
    // ledger changes. Pick the original edit as one commit in both cases.
    fs::write(d.join(LEDGER), "broken").unwrap();
    git(d, &["add", LEDGER]);
    let tree = git(d, &["write-tree"]);
    let bad = git(
        d,
        &[
            "commit-tree",
            &tree,
            "-p",
            &format!("{}^", f.theirs),
            "-m",
            "edit with corrupt clocks",
        ],
    );
    git(
        d,
        &["restore", "--source=HEAD", "--staged", "--worktree", LEDGER],
    );
    for (incoming, valid) in [(&f.theirs, true), (&bad, false)] {
        for op in ["merge", "rebase", "cherry-pick"] {
            let (start, target) = if op == "rebase" {
                (incoming, &f.ours)
            } else {
                (&f.ours, incoming)
            };
            git(d, &["switch", "-q", "--detach", start]);
            let marker = d.join(".git/refused-intact");
            if marker.exists() {
                fs::remove_file(&marker).unwrap();
            }
            let out = Command::new("git")
                .args([op, target])
                .current_dir(d)
                .env("GIT_EDITOR", "true")
                .output()
                .unwrap();
            let msg = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let incoming_label = fs::read_to_string(d.join(".git/driver-incoming-label")).unwrap();
            let lacks_labels = op != "merge" && incoming_label.trim() == "%Y";
            // Older Git releases leave the sequencer substitutions literal.
            // Without an input OID the driver must refuse even a valid pair.
            assert_eq!(out.status.success(), valid && !lacks_labels, "{op}: {msg}");
            if lacks_labels {
                assert!(
                    msg.contains("cannot identify incoming commit"),
                    "{op}: {msg}"
                );
                assert_eq!(fs::read_to_string(marker).unwrap().trim(), "sdh", "{op}");
                git(d, &[op, "--abort"]);
            } else if valid {
                assert_eq!(
                    fs::read_to_string(d.join(PATH)).unwrap(),
                    doc("alpha"),
                    "{op}"
                );
            } else {
                assert!(msg.contains(PATH) && msg.contains(LEDGER), "{op}: {msg}");
                assert_eq!(fs::read_to_string(marker).unwrap().trim(), "sdh", "{op}");
                git(d, &[op, "--abort"]);
            }
        }
    }
}

#[test]
fn raw_divergent_merge_with_unchanged_journals_requests_shared_sync() {
    let f = Fork::new(true);
    let d = f.dir.path();
    let base = git(d, &["merge-base", &f.ours, &f.theirs]);
    let unstamped = |tip: &str| {
        git(d, &["switch", "-q", "--detach", tip]);
        git(
            d,
            &[
                "restore",
                "--staged",
                "--worktree",
                "--source",
                &base,
                LEDGER,
            ],
        );
        let tree = git(d, &["write-tree"]);
        let candidate = git(d, &["commit-tree", &tree, "-p", &base, "-m", "manual edit"]);
        git(
            d,
            &[
                "restore",
                "--staged",
                "--worktree",
                "--source",
                "HEAD",
                LEDGER,
            ],
        );
        candidate
    };
    let theirs = unstamped(&f.theirs);
    let ours = unstamped(&f.ours);
    git(d, &["switch", "-q", "--detach", &ours]);
    let merge = Command::new("git")
        .args(["merge", "--no-edit", &theirs])
        .current_dir(d)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&merge.stderr);
    assert!(
        !merge.status.success() && stderr.contains("run SDH sync"),
        "{stderr}"
    );
    assert_eq!(git(d, &["rev-parse", "HEAD"]), ours);
    assert_eq!(
        fs::read_to_string(d.join(".git/refused-intact"))
            .unwrap()
            .trim(),
        "sdh"
    );
}

#[test]
fn identical_journals_allow_bound_independent_rows_but_not_unbound_structure() {
    for unbound_structure in [false, true] {
        let f = Fork::new(true);
        let d = f.dir.path();
        let fork = git(d, &["merge-base", &f.ours, &f.theirs]);
        git(d, &["switch", "-q", "--detach", &fork]);
        let second = "- [ ] T-000002 | first | 1 | low | open | 2026-10-01\n";
        let rows = format!("{}{}", doc("base"), second);
        let slot2 = "\n## v2 — журнал операций\n\nСоседний текст.\n";
        let slot3 = "\n## v3 — дизайн\n\nДругой текст.\n";
        let base = format!("{rows}{slot2}{slot3}");
        let left = rows.replace("| base |", "| left |");
        let right = rows.replace("| first |", "| right |");
        let digest = |s: &str| format!("{:x}", Sha256::digest(s.as_bytes()));
        let left_row = left.lines().find(|l| l.starts_with("- [ ]")).unwrap();
        let right_row = right
            .lines()
            .filter(|l| l.starts_with("- [ ]"))
            .nth(1)
            .unwrap();
        let journal = serde_json::json!({
            "file": PATH, "format": 1,
            "entries": {
                "r:T-000001": { "t":200, "h":digest(left_row), "src":"fixture", "del":false },
                "r:T-000001.f1": { "t":200, "h":digest("left"), "src":"fixture", "del":false },
                "r:T-000002": { "t":300, "h":digest(right_row), "src":"fixture", "del":false },
                "r:T-000002.f1": { "t":300, "h":digest("right"), "src":"fixture", "del":false },
            },
        });
        fs::write(d.join(PATH), &base).unwrap();
        fs::write(d.join(LEDGER), journal.to_string()).unwrap();
        git(d, &["commit", "-qam", "base rows with common journal"]);
        let ancestor = git(d, &["rev-parse", "HEAD"]);
        let side = |text: String, note: &str, incoming: bool| {
            git(d, &["switch", "-q", "--detach", &ancestor]);
            let text = match (unbound_structure, incoming) {
                (true, true) => format!("{slot2}{text}{slot3}"),
                (true, false) => format!("{text}{slot3}{slot2}"),
                _ => format!("{text}{slot2}{slot3}"),
            };
            fs::write(d.join(PATH), text).unwrap();
            git(d, &["commit", "-qam", note]);
            git(d, &["rev-parse", "HEAD"])
        };
        let incoming = side(right, "Новая правка без часов", true);
        let ours = side(left, "Устаревшая копия без часов", false);
        assert_eq!(
            git(d, &["rev-parse", &format!("{ours}:{LEDGER}")]),
            git(d, &["rev-parse", &format!("{incoming}:{LEDGER}")])
        );
        let out = Command::new("git")
            .args(["merge", "--no-edit", &incoming])
            .current_dir(d)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        if unbound_structure {
            assert!(
                !out.status.success() && stderr.contains("identical journals"),
                "{out:?}"
            );
            assert_eq!(git(d, &["rev-parse", "HEAD"]), ours);
            assert_eq!(
                fs::read_to_string(d.join(".git/refused-intact"))
                    .unwrap()
                    .trim(),
                "sdh"
            );
        } else {
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                fs::read_to_string(d.join(PATH)).unwrap(),
                base.replace("| base |", "| left |")
                    .replace("| first |", "| right |")
            );
            assert_eq!(
                git(d, &["rev-parse", &format!("HEAD:{LEDGER}")]),
                git(d, &["rev-parse", &format!("{ours}:{LEDGER}")])
            );
        }
    }
}

#[test]
fn legacy_three_way_prose_deletion_with_independent_row_edit() {
    let f = Fork::new(false);
    let d = f.dir.path();
    assert!(!d.join(".sdh/protocol.json").exists());
    assert_eq!(
        git(d, &["check-attr", "merge", "--", PATH]),
        "docs/todo.md: merge: sdh"
    );
    let extra = "Ordinary paragraph to remove.\n\n";
    let base = git(d, &["merge-base", &f.ours, &f.theirs]);
    git(d, &["switch", "-q", "--detach", &base]);
    let original = format!("{extra}Keep this note.\n\n{}", doc("base"));
    fs::write(d.join(PATH), &original).unwrap();
    git(d, &["commit", "-qam", "add ordinary prose"]);
    let base = git(d, &["rev-parse", "HEAD"]);
    git(d, &["switch", "-qc", "paragraph"]);
    fs::write(d.join(PATH), original.replace(extra, "")).unwrap();
    git(d, &["commit", "-qam", "remove independent paragraph"]);
    let deletion = git(d, &["rev-parse", "HEAD"]);
    git(d, &["switch", "-qc", "task", &base]);
    fs::write(d.join(PATH), original.replace("| base |", "| newer |")).unwrap();
    git(d, &["commit", "-qam", "edit task field only"]);
    let task = git(d, &["rev-parse", "HEAD"]);
    for (from, incoming) in [(&deletion, &task), (&task, &deletion)] {
        git(d, &["switch", "-q", "--detach", from]);
        git(d, &["merge", "-q", "--no-edit", incoming]);
        let merged = fs::read_to_string(d.join(PATH)).unwrap();
        assert!(merged.contains("Keep this note.") && merged.contains("| newer |"));
        assert_eq!(
            !merged.contains(extra.trim()),
            from == &deletion,
            "{from}: {merged}"
        );
    }
}

#[test]
fn duplicate_heading_disagreement_leaves_driver_input_intact() {
    let f = Fork::new(true);
    let d = f.dir.path();
    assert_eq!(
        git(d, &["check-attr", "merge", "--", PATH]),
        "docs/todo.md: merge: sdh"
    );
    assert_eq!(
        git(d, &["check-attr", "merge", "--", LEDGER]),
        format!("{LEDGER}: merge: sdhclocks")
    );
    let base = git(d, &["merge-base", &f.ours, &f.theirs]);
    let heading = "## v1.7.0 — Сравнение\n";
    let duplicate = format!("## v1.6.0\nBefore\n{heading}\nNeighbor\n## v1.6.1\nAfter\n{heading}");
    git(d, &["switch", "-q", "--detach", &base]);
    fs::write(d.join(PATH), format!("{duplicate}{}", doc("base"))).unwrap();
    git(d, &["commit", "-qam", "initial duplicate"]);
    let base = git(d, &["rev-parse", "HEAD"]);
    let side = |text: &str, journal: &str| {
        git(d, &["switch", "-q", "--detach", &base]);
        fs::write(d.join(PATH), text).unwrap();
        // Different journals already bind the changed field. They don't
        // prove the disappearance of a particular occurrence of the title.
        fs::write(
            d.join(LEDGER),
            git(d, &["show", &format!("{journal}:{LEDGER}")]),
        )
        .unwrap();
        git(d, &["commit", "-qam", "edit"]);
        git(d, &["rev-parse", "HEAD"])
    };
    let theirs = side(&format!("{duplicate}{}", doc("alpha")), &f.theirs);
    let ours = side(
        &format!("{}{}", duplicate.replacen(heading, "", 1), doc("zulu")),
        &f.ours,
    );
    let merge = Command::new("git")
        .args(["merge", "--no-edit", &theirs])
        .current_dir(d)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&merge.stderr);
    assert!(
        !merge.status.success() && stderr.contains("duplicate heading occurrences"),
        "{stderr}"
    );
    assert_eq!(git(d, &["rev-parse", "HEAD"]), ours);
    assert_eq!(
        fs::read_to_string(d.join(".git/refused-intact"))
            .unwrap()
            .trim(),
        "sdh"
    );
}

#[test]
fn a_one_sided_git_merge_delivers_the_published_document_and_journal() {
    let f = Fork::new(true);
    let d = f.dir.path();
    let base = git(d, &["merge-base", &f.ours, &f.theirs]);
    git(d, &["switch", "-q", "--detach", &base]);
    fs::write(d.join("README.md"), "unrelated work\n").unwrap();
    git(d, &["add", "README.md"]);
    git(d, &["commit", "-qm", "unrelated work"]);

    // A successful merge must not depend on the drivers running: only the
    // incoming branch changed these paths, so Git takes both blobs directly.
    for driver in ["sdh", "sdhclocks"] {
        git(d, &["config", &format!("merge.{driver}.driver"), "false"]);
    }
    git(d, &["merge", "--no-edit", &f.theirs]);
    assert_eq!(git(d, &["rev-parse", "HEAD^2"]), f.theirs);
    for path in [PATH, LEDGER] {
        assert_eq!(
            git(d, &["rev-parse", &format!("HEAD:{path}")]),
            git(d, &["rev-parse", &format!("{}:{path}", f.theirs)]),
        );
    }
    assert_eq!(
        fs::read_to_string(d.join("README.md")).unwrap(),
        "unrelated work\n"
    );
}

#[test]
fn recursive_virtual_base_is_legacy_only() {
    for (active, remove_from_tips) in [(false, false), (true, false), (true, true)] {
        let f = Fork::new(active);
        let d = f.dir.path();
        let tip = |a: &str, b: &str| {
            let tree = if remove_from_tips {
                // Only the two virtual-base inputs carry the protocol.
                git(d, &["switch", "-q", "--detach", a]);
                git(d, &["rm", "-q", ".sdh/protocol.json"]);
                let t = git(d, &["write-tree"]);
                git(
                    d,
                    &[
                        "restore",
                        "--source=HEAD",
                        "--worktree",
                        "--staged",
                        ".sdh/protocol.json",
                    ],
                );
                t
            } else {
                format!("{a}^{{tree}}")
            };
            git(
                d,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    a,
                    "-p",
                    b,
                    "-m",
                    "parallel merge",
                ],
            )
        };
        let left = tip(&f.ours, &f.theirs);
        let right = tip(&f.theirs, &f.ours);
        assert_eq!(
            git(d, &["merge-base", "--all", &left, &right])
                .lines()
                .count(),
            2
        );
        git(d, &["switch", "-q", "--detach", &left]);
        let out = Command::new("git")
            .args(["merge", "--no-edit", &right])
            .current_dir(d)
            .output()
            .unwrap();
        let msg = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), !active, "{msg}");
        if active {
            assert!(msg.contains("virtual base"), "{msg}");
            assert_eq!(git(d, &["rev-parse", "HEAD"]), left);
            assert_eq!(
                fs::read_to_string(d.join(".git/refused-intact"))
                    .unwrap()
                    .trim(),
                "sdhflat"
            );
        }
    }
}

#[test]
fn unbound_input_never_uses_a_clock_from_another_tree() {
    let f = Fork::new(true);
    let d = f.dir.path();
    for (n, title) in [("O", "base"), ("A", "zulu"), ("B", "alpha")] {
        fs::write(d.join(n), doc(title)).unwrap();
    }
    let run = |remote: Option<&str>, ambiguous: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_solo-dev-hub"));
        cmd.args(["--merge-driver", "O", "A", "B", PATH])
            .current_dir(d);
        if let Some(r) = remote {
            cmd.env(format!("GITHEAD_{r}"), "incoming");
        }
        if ambiguous {
            cmd.env(
                format!("GITHEAD_{}", git(d, &["rev-parse", "HEAD^"])),
                "base",
            );
        }
        cmd.output().unwrap()
    };
    assert!(run(Some(&f.theirs), false).status.success());
    assert_eq!(fs::read_to_string(d.join("A")).unwrap(), doc("alpha"));
    fs::write(d.join("A"), doc("zulu")).unwrap();
    for (remote, multiple, want) in [
        (None, false, "incoming commit"),
        (Some(f.theirs.as_str()), true, "multiple incoming"),
    ] {
        let out = run(remote, multiple);
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains(want));
        assert_eq!(fs::read_to_string(d.join("A")).unwrap(), doc("zulu"));
    }
    fs::write(d.join("B"), doc("unrelated blob")).unwrap();
    let out = run(Some(&f.theirs), false);
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("committed bytes")
    );
    assert_eq!(fs::read_to_string(d.join("A")).unwrap(), doc("zulu"));
    fs::write(d.join("B"), doc("alpha")).unwrap();
    git(d, &["switch", "-q", "--detach", &f.theirs]);
    git(d, &["rm", "-q", LEDGER]);
    git(d, &["commit", "-qm", "missing ledger"]);
    let missing = git(d, &["rev-parse", "HEAD"]);
    git(d, &["switch", "-q", "dev"]);
    // The incoming tree alone activates chronology.
    git(d, &["rm", "-q", ".sdh/protocol.json"]);
    git(d, &["commit", "-qm", "local side without protocol"]);
    let out = run(Some(&missing), false);
    let reason = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && reason.contains(LEDGER) && reason.contains("missing"),
        "{reason}"
    );
    assert_eq!(fs::read_to_string(d.join("A")).unwrap(), doc("zulu"));
    let bad = b"- \xff\xfe\n";
    fs::write(d.join(PATH), bad).unwrap();
    git(d, &["commit", "-qam", "non-UTF8 input"]);
    fs::write(d.join("A"), bad).unwrap();
    let out = run(Some(&f.theirs), false);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("utf-8"));
    assert_eq!(fs::read(d.join("A")).unwrap(), bad);
}
