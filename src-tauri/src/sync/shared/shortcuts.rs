//! Git does not invoke a merge driver for a fast-forward or a one-sided
//! file change. Check the tree it would select against the same UTC clocks
//! as plumbing, before moving a ref or touching a checkout.
use super::*;
use crate::sync::edit_clocks::{
    compact_ledger_path, encoded_ledger_path, ledger_path, read_compact, read_pair, ClockLedger,
    FILE_KEY, MAX_BYTES,
};
use crate::sync::merge_by_id::{parse, Line, SharedFileKind};

#[derive(Default)]
pub(super) struct Shortcuts {
    pub stale: Vec<String>,
    pub corrections: Vec<FileChange>,
    pub keep_absent: BTreeSet<String>,
    pub whole_file_resolutions: BTreeSet<String>,
}

type Tree = BTreeMap<String, (String, String)>;

fn content(node: Option<&(String, String)>) -> Option<FileContent> {
    node.map(|(mode, sha)| FileContent::Blob {
        mode: mode.clone(),
        sha: sha.clone(),
    })
}

pub(super) fn read_ledger(
    git: &GitBinary,
    root: &Path,
    node: Option<&(String, String)>,
    rel: &str,
) -> Result<Option<ClockLedger>, String> {
    let Some((mode, sha)) = node else {
        return Ok(None);
    };
    if mode != "100644" && mode != "100755" {
        return Err(format!("{rel}: not a regular ledger"));
    }
    let bytes = git_sync::blob_capped(git, root, sha, MAX_BYTES as u64)
        .map_err(|e| format!("{rel}: {e}"))?;
    ClockLedger::parse_at(&bytes, rel).map(Some)
}

/// A missing task document carries row deletions, not a whole-file stamp.
/// Only rows with bound evidence override Git's choice for the file.
pub(super) fn single_side(
    kind: SharedFileKind,
    bytes: &[u8],
    l: &ClockLedger,
    keep_unstamped: bool,
) -> Result<Option<Option<Vec<u8>>>, String> {
    use crate::sync::edit_clocks::row_key;
    if l.entries.is_empty() {
        return Ok(None);
    }
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let doc = parse(kind, text);
    let now = unix_now();
    crate::sync::clock_stamp::check_frozen(Some(kind), Some(bytes), None, l, now)?;
    let mut stamped = false;
    let mut kept = 0;
    let mut out = String::new();
    for (line, raw) in doc.lines.iter().zip(text.split_inclusive('\n')) {
        if let Line::Ent(i) = line {
            let row = &doc.ents[*i];
            let key = row_key(&row.key);
            let decision = if l.tombstone(&key, now).is_some() {
                Some(false)
            } else {
                l.live_stamp(&key, row.raw.as_bytes(), now).map(|_| true)
            };
            stamped |= decision.is_some();
            if !decision.unwrap_or(keep_unstamped) {
                continue;
            }
            kept += 1;
        }
        out.push_str(raw);
    }
    if !stamped {
        return Ok(None);
    }
    // When Git retains the document, deleting its last row does not delete
    // independent headings and notes along with it.
    Ok(Some(
        (kept != 0 || keep_unstamped).then(|| out.into_bytes()),
    ))
}

pub(super) fn plan(
    git: &GitBinary,
    root: &Path,
    local: &str,
    remote: &str,
    base: Option<&str>,
    paths: &[String],
) -> Result<Shortcuts, String> {
    let mut compact = false;
    let mut held = BTreeSet::new();
    let recovered = driver_recovered_origin(git, root, &[local, remote])?;
    let legacy = recovered.is_none();
    if let Some((marker, structure, origin)) = recovered {
        let mut scope = plumb_pathspec(Role::Contributor, "", paths.iter().any(|p| p == SPECS_DIR));
        scope.retain(|p| !p.starts_with(".sdh/"));
        verify_recovered_input(
            git,
            root,
            remote,
            &marker,
            scope.clone(),
            &structure,
            &origin,
        )?;
        if base == Some(local) {
            // A stale pre-activation tracking branch can predate even the
            // first copy. Its destination baseline is the pinned remote tip,
            // checked by verify_recovered_input, not this old local tree.
            if !origin.held.is_empty() && protocol_blob(git, root, local)?.is_some() {
                edit_history::require_held_unchanged(git, root, local, remote, &origin.held)?;
            }
            // The verified replacement already reconciles the evidence.
            // Unioning the old local ledger would restore a discarded seed.
            return Ok(Shortcuts::default());
        }
        verify_recovered_input(git, root, local, &marker, scope, &structure, &origin)?;
        compact = origin.compact();
        held = origin.held;
    }
    let active = (
        protocol_blob(git, root, local)?.is_some(),
        protocol_blob(git, root, remote)?.is_some(),
    );
    if !active.0 && !active.1 {
        return Ok(Shortcuts {
            stale: stale_remote_paths(git, root, local, remote, base, paths),
            ..Shortcuts::default()
        });
    }
    // A merge-only helper receives ordinary shared artifacts too, although
    // its publish pathspec may contain only its request and version.
    let mut scope = shared_pathspec(Role::Contributor, "", false);
    scope.extend_from_slice(paths);
    let mut ours = ls_tree_with_modes(git, root, local, &scope)?;
    let mut theirs = ls_tree_with_modes(git, root, remote, &scope)?;
    let mut preserve = Vec::new();
    for path in &held {
        let left = ours.remove(path);
        let right = theirs.remove(path);
        if left != right {
            preserve.push(FileChange {
                rel_path: path.into(),
                content: content(left.as_ref()),
            });
        }
    }
    let mut other;
    let ancestor = match base {
        Some(b) if b == local => &ours,
        Some(b) if b == remote => &theirs,
        _ => {
            other = match base {
                Some(b) => ls_tree_with_modes(git, root, b, &scope)?,
                None => Tree::new(),
            };
            other.retain(|path, _| !held.contains(path));
            &other
        }
    };
    let mut plan = plan_trees(
        git,
        root,
        &ours,
        &theirs,
        ancestor,
        base,
        base == Some(local),
        active,
        compact,
        legacy.then_some((local, remote)),
    )?;
    plan.keep_absent.extend(held);
    plan.corrections.extend(preserve);
    Ok(plan)
}

/// A checked detached writer may use a different parent from its local
/// primary. Git's ledger driver only sees the tuples and would choose a
/// binding lexically. Install the published binding only after checking
/// its introduction on the enrolled histories.
fn proved_legacy_aliases(
    git: &GitBinary,
    root: &Path,
    (local, remote): (&str, &str),
    left: &ClockLedger,
    right: &ClockLedger,
) -> Result<bool, String> {
    if left.format != right.format || !left.entries.keys().eq(right.entries.keys()) {
        return Ok(false);
    }
    let mut aliases = Vec::new();
    for (field, published) in &right.entries {
        let old = &left.entries[field];
        if old != published {
            if !old.same_decision(published)
                || !old.src.starts_with("w:")
                || !published.src.starts_with("w:")
            {
                return Ok(false);
            }
            aliases.push((field, published));
        }
    }
    if aliases.is_empty()
        || !protocol_at(git, root, remote)?
            .is_some_and(|(_, p)| p.chronology == edit_clocks::CHRONOLOGY_VERSION)
    {
        return Ok(false);
    }
    let Some((marker, structure, origin)) =
        driver_origin(git, root, &[local, remote], edit_clocks::CHRONOLOGY_VERSION)?
    else {
        return Ok(false);
    };
    if protocol_blob(git, root, remote)?.as_deref() != Some(&marker)
        || protocol_blob(git, root, local)?.as_deref() != Some(&marker)
    {
        return Ok(false);
    }
    let tips = recovered_proof_heads(git, root, &structure)?
        .into_iter()
        .collect::<BTreeSet<_>>();
    if !tips.contains(remote) {
        return Ok(false);
    }
    let proved = edit_history::published_writer_bindings(
        git,
        root,
        remote,
        tips,
        enrolled_editors(&structure),
        &origin,
        &right.file,
    )?;
    Ok(aliases
        .into_iter()
        .all(|(field, entry)| proved.get(field) == Some(entry)))
}

fn plan_trees(
    git: &GitBinary,
    root: &Path,
    ours: &Tree,
    theirs: &Tree,
    ancestor: &Tree,
    base: Option<&str>,
    ff: bool,
    active: (bool, bool),
    compact: bool,
    legacy_revisions: Option<(&str, &str)>,
) -> Result<Shortcuts, String> {
    let mut plan = Shortcuts::default();
    for p in ours.keys().chain(theirs.keys()).collect::<BTreeSet<_>>() {
        let (o, t, b) = (ours.get(p), theirs.get(p), ancestor.get(p));
        let kind = kind_for_path(p);
        let clock = if compact {
            compact_ledger_path(p)?
        } else {
            ledger_path(p)
        };
        let encoded =
            encoded_ledger_path(p).filter(|e| ours.contains_key(e) || theirs.contains_key(e));
        let mut union = None;
        if (kind.is_some() || uses_whole_file_clock(p))
            && (o != t
                || ours.get(&clock) != theirs.get(&clock)
                || encoded
                    .as_ref()
                    .is_some_and(|e| ours.get(e) != theirs.get(e)))
        {
            let side = |tree: &Tree, present, active, name| match {
                let read = |rel: &str| read_ledger(git, root, tree.get(rel), rel);
                if compact {
                    read_compact(p, read)
                } else {
                    read_pair(p, encoded.as_deref(), read)
                }?
            } {
                None if active && (present || b.is_some()) && !needs_no_clock(p) => {
                    Err(format!("{clock}: missing edit clocks on {name} for {p}"))
                }
                l => Ok(l),
            };
            let left = side(ours, o.is_some(), active.0, "local tip")?;
            let right = side(theirs, t.is_some(), active.1, "remote tip")?;
            union = match (left, right) {
                (Some(l), Some(r)) => Some(l.merge(&r)),
                (l, r) => l.or(r),
            };
            if let Some(l) = &union {
                l.serialize()?;
                if o != t && !l.quarantined_keys(unix_now()).is_empty() {
                    let bytes = |node: Option<&(String, String)>| {
                        node.map(|(_, sha)| cat_blob(git, root, sha)).transpose()
                    };
                    crate::sync::clock_stamp::check_frozen(
                        kind,
                        bytes(o)?.as_deref(),
                        bytes(t)?.as_deref(),
                        l,
                        unix_now(),
                    )
                    .map_err(|e| format!("{p}: {e}"))?;
                }
            }
        }
        let both_changed = o != t && o != b && t != b;
        if both_changed && kind.is_none() && uses_whole_file_clock(p) && !sole_writer(p) {
            let entry = union
                .as_ref()
                .and_then(|l| l.get(FILE_KEY))
                .ok_or_else(|| format!("{p}: no whole-file clock resolves the changed inputs"))?;
            let bytes =
                |n: Option<&(String, String)>| n.map(|(_, s)| cat_blob(git, root, s)).transpose();
            let winner = match file_winner(entry, bytes(o)?.as_deref(), bytes(t)?.as_deref()) {
                FileWinner::OursHolds => content(o),
                FileWinner::TheirsHolds => content(t),
                FileWinner::Tombstone => {
                    plan.keep_absent.insert(p.clone());
                    None
                }
                FileWinner::NeitherHolds => {
                    return Err(format!(
                        "{p}: neither input contains the clocked whole-file winner"
                    ));
                }
            };
            plan.whole_file_resolutions.insert(p.clone());
            plan.corrections.push(FileChange {
                rel_path: p.into(),
                content: winner,
            });
            continue;
        }
        let is_ledger = p.starts_with(".sdh/edit-clocks/");
        if let Some(revisions) = legacy_revisions.filter(|_| {
            is_ledger && !ff && active == (true, true) && o.is_some() && t.is_some() && o != t
        }) {
            if let (Some(left), Some(right)) =
                (read_ledger(git, root, o, p)?, read_ledger(git, root, t, p)?)
            {
                if left.file == right.file
                    && ours.get(&left.file) == theirs.get(&right.file)
                    && proved_legacy_aliases(git, root, revisions, &left, &right)?
                {
                    plan.corrections.push(FileChange {
                        rel_path: p.into(),
                        content: content(t),
                    });
                    continue;
                }
            }
        }
        if o == t || both_changed {
            continue;
        }
        let take_remote = o == b;
        let picked = if take_remote { t } else { o };
        let desired = if is_ledger {
            // A one-sided ledger replacement also bypasses its union driver.
            let (left, right) = (read_ledger(git, root, o, p)?, read_ledger(git, root, t, p)?);
            let result = match (&left, &right) {
                (Some(a), Some(b)) => {
                    if a.file != b.file {
                        return Err(format!("{p}: incompatible ledgers"));
                    }
                    a.merge(&b)
                }
                (Some(l), None) | (None, Some(l)) => l.clone(),
                (None, None) => continue,
            };
            if kind_for_path(&result.file).is_none() && !uses_whole_file_clock(&result.file) {
                continue;
            }
            let chosen = if take_remote { right } else { left };
            if chosen.as_ref().is_some_and(|l| l.entries == result.entries) {
                continue;
            }
            Some(FileContent::Bytes(result.serialize()?.into_bytes()))
        } else {
            if sole_writer(p) || (kind.is_none() && !uses_whole_file_clock(p)) {
                continue;
            }
            let l = union.unwrap_or_else(|| ClockLedger::new(p));
            if kind.is_none() && l.get(FILE_KEY).is_none() {
                continue;
            }
            let bytes =
                |n: Option<&(String, String)>| n.map(|(_, s)| cat_blob(git, root, s)).transpose();
            let (ob, tb) = (bytes(o)?, bytes(t)?);
            if let Some(kind) = kind {
                let normalize_text = |v: &[u8]| {
                    String::from_utf8(normalize(v.to_vec())).map_err(|e| format!("{p}: {e}"))
                };
                let result = match (&ob, &tb) {
                    (Some(ov), Some(tv)) => {
                        let (os, ts) = (normalize_text(ov)?, normalize_text(tv)?);
                        let bs = if take_remote { &os } else { &ts };
                        let ancestors = base
                            .filter(|_| take_remote)
                            .map(|mb| ancestor_states(git, root, mb, p))
                            .unwrap_or_default();
                        let (r, _) = merge_shared_file_clocked(
                            kind,
                            bs,
                            Some(bs),
                            &[],
                            &[],
                            &[],
                            &ancestors,
                            &os,
                            &ts,
                            &l,
                        )
                        .map_err(|e| e.to_string())?;
                        if r == *if take_remote { &ts } else { &os } {
                            continue;
                        }
                        if r == os {
                            content(o)
                        } else if r == ts {
                            content(t)
                        } else {
                            Some(FileContent::Bytes(r.into_bytes()))
                        }
                    }
                    (Some(v), None) | (None, Some(v)) => {
                        let Some(result) = single_side(kind, v, &l, picked.is_some())? else {
                            continue;
                        };
                        if result.is_none() {
                            plan.keep_absent.insert(p.clone());
                        }
                        if result.as_deref()
                            == if picked.is_some() {
                                Some(v.as_slice())
                            } else {
                                None
                            }
                        {
                            continue;
                        }
                        result.map(FileContent::Bytes)
                    }
                    _ => continue,
                };
                result
            } else {
                let Some(e) = l.get(FILE_KEY) else {
                    continue;
                };
                let winner = match file_winner(e, ob.as_deref(), tb.as_deref()) {
                    FileWinner::OursHolds => o,
                    FileWinner::TheirsHolds => t,
                    FileWinner::Tombstone => None,
                    FileWinner::NeitherHolds => continue,
                };
                if winner.is_none() {
                    plan.keep_absent.insert(p.clone());
                }
                if winner == picked {
                    // A true merge can infer a rename and apply an edit
                    // from the old path to this new file. Pin the addition
                    // to its own clocked bytes, independent of that guess.
                    if !ff && b.is_none() && winner.is_some() {
                        plan.whole_file_resolutions.insert(p.clone());
                        plan.corrections.push(FileChange {
                            rel_path: p.into(),
                            content: content(winner),
                        });
                    }
                    continue;
                }
                content(winner)
            }
        };
        if ff || (take_remote && !is_ledger) {
            plan.stale.push(p.clone());
        } else {
            plan.corrections.push(FileChange {
                rel_path: p.into(),
                content: desired,
            });
        }
    }
    Ok(plan)
}
