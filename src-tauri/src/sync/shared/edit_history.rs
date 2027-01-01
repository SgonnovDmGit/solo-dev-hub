//! Read-only evidence for committed edits, independent of transport order.

use super::{git_sync, path_in_specs, uses_whole_file_clock, FileChange, FileContent, GitBinary};
use crate::sync::clock_stamp::committed_edit_delta;
use crate::sync::edit_clocks::{
    compact_ledger_path, encoded_ledger_path, header_key, ledger_locations, ledger_path,
    pick_winner, prose_key, read_compact, row_key, value_hash, ClockEntry, ClockLedger,
    DisputedReqs, COMPACT_FORMAT_VERSION, FILE_KEY, MAX_BYTES, STRUCTURE_KEY,
};
use crate::sync::heading_occurrences::{self, Occurrence, OccurrenceEdit};
use crate::sync::merge_by_id::{kind_for_path, merge_shared_file_projection, parse, Line};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Instant;

const BATCH_COMMITS: usize = 200;
pub(super) const REPLAY_PENDING: &str = "shared edit history pending; checked";
pub(super) const SEED_HOLD: &str = "activation observation needs a v2 repair";
pub(super) const COMPACT_SUBJECT: &str = "chore(sdh-sync): compact edit-clock journals";
pub(super) const COMPACT_RECOVERY_SUBJECT: &str = "chore(sdh-sync): recover compact chronology";
const LEGACY_CLOSURE_SOURCE: &str = "z:legacy-closure:";

#[cfg(test)]
thread_local! {
    pub(in crate::sync) static TEST_BATCH: std::cell::Cell<usize> = const { std::cell::Cell::new(BATCH_COMMITS) };
    /// Full checks of a commit made by this thread.
    pub(in crate::sync) static TEST_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn batch_commits() -> usize {
    #[cfg(test)]
    return TEST_BATCH.get();
    #[cfg(not(test))]
    BATCH_COMMITS
}

pub(super) fn is_recovered_entry(entry: &ClockEntry) -> bool {
    entry.src.starts_with("m:") || entry.src.starts_with(LEGACY_CLOSURE_SOURCE)
}

#[derive(Debug)]
pub(super) struct HistoryCommit {
    pub(super) oid: String,
    pub(super) parents: Vec<String>,
    pub(super) author_time: i64,
    author_name: Vec<u8>,
    author_email: Vec<u8>,
    pub(super) subject: String,
    pub(super) participant: String,
    pub(super) changes: BTreeMap<String, Change>,
    /// Files a merge left different from some of its parents.
    merged: BTreeMap<String, Merged>,
}

#[derive(Debug, Default)]
struct Merged {
    /// The file in each of those parents.
    before: Vec<Option<GitBlob>>,
    after: Option<GitBlob>,
}

impl Merged {
    fn regular(&self) -> bool {
        let mut blobs = self.before.iter().chain([&self.after]).flatten();
        blobs.all(|blob| matches!(blob.mode.as_str(), "100644" | "100755"))
    }
}

#[derive(Debug)]
pub(super) struct Change {
    pub(super) before: Option<GitBlob>,
    pub(super) after: Option<GitBlob>,
}

#[derive(Debug)]
pub(super) struct GitBlob {
    pub(super) mode: String,
    pub(super) oid: String,
}

#[derive(Clone, Debug)]
pub(super) struct EditEvent {
    pub(super) entry: ClockEntry,
    pub(super) commit: String,
    pub(super) value_blob: Option<String>,
}

/// A seed can be suppressed only if the owner activation itself introduced
/// precisely this entry, not if it merely had a matching value in its tree.
fn activation_seeds(
    inherited: &ClockLedger,
    activated: &ClockLedger,
    parent: &str,
    activated_at: i64,
) -> BTreeMap<String, ClockEntry> {
    let marker = super::stamp_src_marker(parent, "activation");
    activated
        .entries
        .iter()
        .filter(|(key, entry)| {
            !entry.del
                && entry.src == marker
                // v1 stamped the baseline before rendering the marker;
                // on large repos the two operations span several seconds.
                && entry.t <= activated_at
                && inherited.get(key) != Some(*entry)
        })
        .map(|(key, entry)| (key.clone(), entry.clone()))
        .collect()
}

#[derive(Clone, Default)]
pub(super) struct RecoveredPath {
    winners: BTreeMap<String, EditEvent>,
    newest_manual: BTreeMap<String, Vec<EditEvent>>,
    occurrences: BTreeMap<Occurrence, (OccurrenceEdit, EditEvent)>,
    independent_values: BTreeSet<(String, String, bool)>,
}

#[derive(Default)]
struct PathEdits {
    keys: BTreeMap<String, EditEvent>,
    occurrences: Vec<OccurrenceEdit>,
    occurrence_event: Option<EditEvent>,
}

impl RecoveredPath {
    fn add_delta(&mut self, delta: PathEdits) {
        if let Some(structure) = delta
            .keys
            .get(STRUCTURE_KEY)
            .or(delta.occurrence_event.as_ref())
        {
            for edit in delta.occurrences {
                let wins = self.occurrences.get(&edit.slot).is_none_or(|(_, old)| {
                    if old.entry == structure.entry {
                        structure.commit < old.commit
                    } else {
                        pick_winner(&old.entry, &structure.entry) == &structure.entry
                    }
                });
                if wins {
                    self.occurrences
                        .insert(edit.slot.clone(), (edit, structure.clone()));
                }
            }
        }
        self.add(delta.keys);
    }

    pub(super) fn add(&mut self, events: BTreeMap<String, EditEvent>) {
        for (key, event) in events {
            if event.entry.src.starts_with("m:") {
                let observations = self.newest_manual.entry(key.clone()).or_default();
                match observations
                    .first()
                    .map(|old| event.entry.t.cmp(&old.entry.t))
                {
                    Some(std::cmp::Ordering::Less) => {}
                    Some(std::cmp::Ordering::Equal) => {
                        if !observations.iter().any(|old| old.commit == event.commit) {
                            observations.push(event.clone());
                        }
                    }
                    _ => {
                        observations.clear();
                        observations.push(event.clone());
                    }
                }
            }
            let replaces = self.winners.get(&key).is_none_or(|old| {
                if old.entry == event.entry {
                    event.commit < old.commit
                } else {
                    pick_winner(&old.entry, &event.entry) == &event.entry
                }
            });
            if replaces {
                self.winners.insert(key, event);
            }
        }
    }

    fn require_unambiguous(
        &self,
        path: &str,
        ledger: &ClockLedger,
        is_ancestor: impl Fn(&str, &str) -> Result<bool, String>,
    ) -> Result<(), String> {
        for (key, aliases) in &self.newest_manual {
            if aliases.len() < 2 || ledger.get(key).is_some_and(|e| e.t > aliases[0].entry.t) {
                continue;
            }
            for (i, first) in aliases.iter().enumerate() {
                for second in &aliases[i + 1..] {
                    if (&first.entry.h, first.entry.del) == (&second.entry.h, second.entry.del) {
                        continue;
                    }
                    if is_ancestor(&first.commit, &second.commit)?
                        || is_ancestor(&second.commit, &first.commit)?
                    {
                        return Err(format!(
                            "{path}: ambiguous same-second edits for {key}: {} and {}",
                            first.commit, second.commit
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn value_blobs(&self) -> impl Iterator<Item = &str> {
        self.winners
            .values()
            .filter_map(|e| e.value_blob.as_deref())
    }

    /// Decide what can be put on the wire. Filtering is tuple-exact and
    /// precedes union so an old seed from either path layout cannot win back
    /// authority. Without the protocol transition the whole pair is held.
    pub(super) fn select(
        &self,
        path: &str,
        sources: &[ClockLedger],
        seeds: &BTreeMap<String, ClockEntry>,
        allow_seed_suppression: bool,
        now: i64,
        is_ancestor: impl Fn(&str, &str) -> Result<bool, String>,
    ) -> Result<ClockLedger, String> {
        let mut result = ClockLedger::new(path);
        let mut contradicted = BTreeMap::new();
        for source in sources {
            if source.file != path {
                return Err(format!("{path}: foreign ledger for {}", source.file));
            }
            source.require_unfrozen(now)?;
            for (key, entry) in &source.entries {
                let contradicted_seed = seeds.get(key) == Some(entry)
                    && self
                        .winners
                        .get(key)
                        .is_some_and(|e| e.entry.del != entry.del || e.entry.h != entry.h);
                if contradicted_seed {
                    contradicted.insert(key, entry);
                    continue;
                }
                result.stamp(key, entry.clone());
            }
        }
        for (key, event) in &self.winners {
            if event.entry.is_quarantined(now) {
                return Err(format!(
                    "{path}: edit {} has a far-future time for {key}",
                    event.commit
                ));
            }
            // Legacy detached copies can carry a private parent binding for
            // exactly the same writer decision. Prefer the introduction
            // proved in enrolled history over a copied binding for that edit.
            if event.entry.src.starts_with("w:")
                && result
                    .get(key)
                    .is_some_and(|old| old.src.starts_with("w:") && old.same_decision(&event.entry))
            {
                result.entries.insert(key.clone(), event.entry.clone());
            } else {
                result.stamp(key, event.entry.clone());
            }
        }
        if !allow_seed_suppression {
            for (key, seed) in contradicted {
                if result
                    .get(key)
                    .is_none_or(|edit| pick_winner(seed, edit) == seed)
                {
                    return Err(format!("{path}: {SEED_HOLD}: {key}"));
                }
            }
        }
        self.require_unambiguous(path, &result, is_ancestor)?;
        result.serialize()?;
        Ok(result)
    }

    /// Project a whole file from any hash-bound candidate, or compose the
    /// existing by-id representation. A historical blob is value evidence,
    /// not a new snapshot: require its selected keys to survive projection.
    pub(super) fn project<'a>(
        path: &str,
        current: Option<&[u8]>,
        alternatives: impl IntoIterator<Item = Result<Cow<'a, [u8]>, String>>,
        ledger: &ClockLedger,
        now: i64,
    ) -> Result<Option<Vec<u8>>, String> {
        Self::default().project_recovered(path, current, alternatives, ledger, now)
    }

    fn project_recovered<'a>(
        &self,
        path: &str,
        current: Option<&[u8]>,
        alternatives: impl IntoIterator<Item = Result<Cow<'a, [u8]>, String>>,
        ledger: &ClockLedger,
        now: i64,
    ) -> Result<Option<Vec<u8>>, String> {
        let projected = self.compose(path, current, alternatives, ledger, now)?;
        if kind_for_path(path).is_some() {
            Self::verify_document(
                path,
                projected.as_deref().unwrap_or_default(),
                ledger,
                now,
                false,
            )?;
        }
        Ok(projected)
    }

    /// The projection before its keys are checked against the ledger.
    fn compose<'a>(
        &self,
        path: &str,
        current: Option<&[u8]>,
        alternatives: impl IntoIterator<Item = Result<Cow<'a, [u8]>, String>>,
        ledger: &ClockLedger,
        now: i64,
    ) -> Result<Option<Vec<u8>>, String> {
        use crate::sync::edit_clocks::FILE_KEY;
        let Some(kind) = kind_for_path(path) else {
            if ledger.tombstone(FILE_KEY, now).is_some() {
                return Ok(None);
            }
            if let Some(current) = current.filter(|b| ledger.live_stamp(FILE_KEY, b, now).is_some())
            {
                return Ok(Some(current.to_vec()));
            }
            for value in alternatives {
                let value = value?;
                if ledger.live_stamp(FILE_KEY, &value, now).is_some() {
                    return Ok(Some(value.into_owned()));
                }
            }
            return Err(format!(
                "{path}: no blob matches the winning whole-file stamp"
            ));
        };
        let decode = |value: &[u8]| {
            String::from_utf8(super::normalize(value.to_vec()))
                .map_err(|e| format!("{path}: invalid shared text: {e}"))
        };
        let apply_occurrences = |mut text: String| -> Result<String, String> {
            for (slot, (edit, event)) in &self.occurrences {
                let header = header_key(&slot.section);
                if event.entry.is_quarantined(now) {
                    return Err(format!("{path}: edit {} freezes {header}", event.commit));
                }
                if ledger.tombstone(&header, now).is_some() {
                    continue;
                }
                if let Some(projected) = heading_occurrences::project(kind, &text, edit)
                    .map_err(|e| format!("{path}: {e}"))?
                {
                    text = projected;
                }
            }
            Ok(text)
        };
        if let Some(current) = current {
            if Self::verify_document(path, current, ledger, now, false).is_ok() {
                if self.occurrences.is_empty() {
                    return Ok(Some(current.to_vec()));
                }
                let decoded = decode(current)?;
                let projected = apply_occurrences(decoded.clone())?;
                if projected == decoded {
                    return Ok(Some(current.to_vec()));
                }
            }
        }
        let mut text = decode(current.unwrap_or_default())?;
        // Even when every tip has the same bytes, the winning ledger may
        // contain tombstones for rows, headers or prose in those bytes.
        let merge = |ours: &str, theirs: &str| {
            merge_shared_file_projection(kind, ours, theirs, ledger)
                .map(|(text, _)| text)
                .map_err(|e| format!("{path}: {e}"))
        };
        text = merge(&text, &text)?;
        for other in alternatives {
            let other = other?;
            if Some(other.as_ref()) != current {
                text = merge(&text, &decode(&other)?)?;
            }
        }
        text = apply_occurrences(text)?;
        if current == Some(text.as_bytes()) {
            Ok(current.map(<[u8]>::to_vec))
        } else if current.is_none() && text.is_empty() {
            Ok(None)
        } else {
            Ok(Some(text.into_bytes()))
        }
    }

    /// A reader of an already projected pair must not import stale bytes
    /// alongside a recovered tombstone. Legacy v1 entries keep their
    /// existing validation rules until their provenance is established.
    pub(super) fn verify_document(
        path: &str,
        content: &[u8],
        ledger: &ClockLedger,
        now: i64,
        recovered_only: bool,
    ) -> Result<(), String> {
        match Self::unbound_keys(path, content, ledger, now, recovered_only)?.first() {
            Some(key) => Err(format!(
                "{path}: bytes do not bind edit clock for {key}; run shared sync"
            )),
            None => Ok(()),
        }
    }

    fn unbound_keys(
        path: &str,
        content: &[u8],
        ledger: &ClockLedger,
        now: i64,
        recovered_only: bool,
    ) -> Result<Vec<String>, String> {
        use crate::sync::edit_clocks::STRUCTURE_KEY;
        let mut unbound = Vec::new();
        let projected = committed_edit_delta(path, None, Some(content), (b"", b""), 0)?;
        for (key, winner) in &ledger.entries {
            if recovered_only && !is_recovered_entry(winner) {
                continue;
            }
            let actual = projected.get(key);
            if actual.is_none()
                && row_of_field(key).is_some_and(|row| ledger.tombstone(row, now).is_some())
            {
                continue;
            }
            let bind = if winner.del {
                actual.is_none()
            } else {
                actual.is_some_and(|stamp| stamp.h == winner.h)
            };
            // A composed live row may be a combination of independently
            // stamped fields, so its row-level hash need not match either
            // input. Structure may likewise have lost a deleted key.
            let composed = !winner.del
                && (key == STRUCTURE_KEY
                    || (key.starts_with("r:") && row_of_field(key).is_none() && actual.is_some()));
            if !bind && !composed {
                unbound.push(key.clone());
            }
        }
        Ok(unbound)
    }
}

/// The baseline stamp: published before any provable edit.
fn settled(h: String, t: i64) -> ClockEntry {
    ClockEntry {
        del: h.is_empty(),
        h,
        t,
        src: "initial".into(),
    }
}

/// The row a field, section or marker key belongs to. A row without a number is
/// keyed by its text, which can hold dots of its own.
fn row_of_field(key: &str) -> Option<&str> {
    let (row, suffix) = key.rsplit_once('.')?;
    let subordinate = matches!(suffix, "s" | "m")
        || suffix
            .strip_prefix('f')
            .is_some_and(|n| n.parse::<usize>().is_ok());
    (row.starts_with("r:") && subordinate).then_some(row)
}

/// The row key stands for the whole row: its fields move together.
fn key_group(key: &str) -> &str {
    row_of_field(key).unwrap_or(key)
}

/// Give one row, heading or paragraph the value of the first published copy
/// that has it, or delete it when none does.
fn settle_group(ledger: &mut ClockLedger, name: &str, copies: &[ClockLedger]) {
    let old: Vec<_> = ledger
        .entries
        .iter()
        .filter(|(key, _)| key_group(key) == name)
        .map(|(key, entry)| (key.clone(), entry.t))
        .collect();
    let t = old.iter().map(|(_, t)| *t).max().unwrap_or(i64::MIN) + 1;
    let copy = copies.iter().find(|copy| copy.get(name).is_some());
    for (key, _) in old {
        if copy.is_none_or(|copy| copy.get(&key).is_none()) {
            ledger.stamp(&key, settled(String::new(), t));
        }
    }
    for (key, entry) in copy.iter().flat_map(|copy| &copy.entries) {
        if key_group(key) == name {
            ledger.stamp(key, settled(entry.h.clone(), t));
        }
    }
}

/// A chronology epoch starts from what is already published. `copies` lists
/// every enrolled copy, the owner's first, so each installation agrees.
fn adopt_published(path: &str, ledger: &mut ClockLedger, copies: &[ClockLedger]) {
    // Entries that only transport ever carried precede every real edit. The
    // owner's copy decides the notes; rows and files survive from any copy,
    // rows along with the headings they stand under.
    let mut sections = BTreeSet::new();
    for (key, value) in copies.iter().flat_map(|copy| &copy.entries) {
        if key.starts_with("r:") && ledger.get(key).is_none() {
            ledger.stamp(key, settled(value.h.clone(), i64::MIN));
        }
        if key.ends_with(".s") && ledger.get(key_group(key)).is_some_and(|row| !row.del) {
            sections.insert(value.h.clone());
        }
    }
    for (index, copy) in copies.iter().enumerate() {
        for (key, value) in &copy.entries {
            if key == STRUCTURE_KEY || ledger.get(key).is_some() {
                continue;
            }
            let kept = index == 0
                || key == FILE_KEY
                || key
                    .strip_prefix("h:")
                    .is_some_and(|name| sections.contains(&value_hash(name.as_bytes())));
            let hash = if kept { value.h.clone() } else { String::new() };
            ledger.stamp(key, settled(hash, i64::MIN));
        }
    }
    // An unstamped edit or removal already reached every copy: old evidence
    // must not bring back a value nobody publishes. A composed row has no hash
    // of its own. SDH itself renders the bug list's skeleton.
    let rendered = path == super::BUGS_REL;
    let stale: BTreeSet<_> = ledger
        .entries
        .iter()
        .filter(|(key, _)| *key != STRUCTURE_KEY)
        .filter(|(key, entry)| {
            let row = key.starts_with("r:");
            if entry.del {
                return rendered && !row && copies.iter().any(|copy| copy.get(key).is_some());
            }
            let composed = row && key_group(key) == key.as_str();
            !copies.iter().any(|copy| {
                copy.get(key)
                    .is_some_and(|value| composed || value.h == entry.h)
            })
        })
        .map(|(key, _)| key_group(key).to_owned())
        .collect();
    for name in stale {
        // A deleted row can keep its last field stamps.
        if ledger.get(&name).is_none_or(|entry| !entry.del) || rendered {
            settle_group(ledger, &name, copies);
        }
    }
}

/// The old versions of a document worth looking into: those that hold a winning
/// value it does not show. Going through all of them took a minute on a file
/// with a thousand edits. `None`: any of them may be needed.
fn needed_blobs(
    path: &str,
    evidence: &RecoveredPath,
    content: Option<&[u8]>,
    ledger: &ClockLedger,
    baseline: Option<&ClockLedger>,
    now: i64,
) -> Result<Option<BTreeSet<String>>, String> {
    if kind_for_path(path).is_none() {
        return Ok(None);
    }
    let content = content.unwrap_or_default();
    let mut needed = BTreeSet::new();
    for key in RecoveredPath::unbound_keys(path, content, ledger, now, false)? {
        let entry = &ledger.entries[&key];
        let settled =
            entry.src == "initial" && baseline.and_then(|known| known.get(&key)) != Some(entry);
        if entry.del || settled {
            continue;
        }
        let event = evidence.winners.get(&key).filter(|e| e.entry == *entry);
        match event.and_then(|e| e.value_blob.clone()) {
            Some(blob) => _ = needed.insert(blob),
            None => return Ok(None),
        }
    }
    Ok(Some(needed))
}

/// Does this copy of a document show what the chronology decided about `key`?
fn carries(copy: &ClockLedger, key: &str, entry: &ClockEntry) -> bool {
    let shown = copy.get(key);
    if entry.del {
        return shown.is_none();
    }
    // The fields of a row are decided one by one, so its whole text is not.
    let composed = key.starts_with("r:") && row_of_field(key).is_none();
    key == STRUCTURE_KEY || shown.is_some_and(|value| composed || value.h == entry.h)
}

/// The rows, headings and notes of a document nobody ever stamped.
fn unstamped(
    path: &str,
    content: Option<&[u8]>,
    ledger: &ClockLedger,
) -> Result<BTreeSet<String>, String> {
    let observed = committed_edit_delta(path, None, content, (b"", b""), 0)?;
    let keys = observed.entries.keys();
    Ok(keys
        .filter(|key| key.as_str() != STRUCTURE_KEY && ledger.get(key).is_none())
        .map(|key| key_group(key).to_owned())
        .collect())
}

/// Where history cannot prove a value, keep the published one instead of
/// refusing the whole repository. Only the unproved entries are settled.
fn settle_published(
    path: &str,
    ledger: &mut ClockLedger,
    published: &[Option<Cow<'_, [u8]>>],
    copies: &[ClockLedger],
    now: i64,
    compose: impl Fn(&ClockLedger) -> Result<Option<Vec<u8>>, String>,
) -> Result<Option<Vec<u8>>, String> {
    if kind_for_path(path).is_none() {
        let bytes = published.iter().flatten().next();
        let t = ledger.get(FILE_KEY).map_or(i64::MIN, |e| e.t + 1);
        let hash = bytes.map(|b| value_hash(b)).unwrap_or_default();
        ledger.stamp(FILE_KEY, settled(hash, t));
        return Ok(bytes.map(|b| b.to_vec()));
    }
    let mut done = BTreeSet::new();
    loop {
        let projected = compose(ledger)?;
        let content = projected.as_deref().unwrap_or_default();
        let unbound = RecoveredPath::unbound_keys(path, content, ledger, now, false)?;
        let Some(first) = unbound.first() else {
            return Ok(projected);
        };
        // A row cannot return to a heading that is gone: both come back.
        let headings = unbound.iter().filter_map(|key| {
            let section = &ledger.get(key).filter(|_| key.ends_with(".s"))?.h;
            let mut known = copies.iter().flat_map(|copy| copy.entries.keys());
            known.find(|key| {
                let name = key.strip_prefix("h:");
                name.is_some_and(|name| value_hash(name.as_bytes()) == *section)
            })
        });
        let groups: BTreeSet<_> = unbound
            .iter()
            .map(|key| key_group(key).to_owned())
            .chain(headings.cloned())
            .filter(|name| !done.contains(name))
            .collect();
        if groups.is_empty() {
            return Err(format!(
                "{path}: published copies do not settle edit clock for {first}"
            ));
        }
        for name in groups {
            settle_group(ledger, &name, copies);
            done.insert(name);
        }
    }
}

/// The scan allocates no publication plan until all chunks have been read.
/// The caller can keep this state under a cache key of pinned tips and policy.
pub(super) struct Replay {
    history: Vec<HistoryCommit>,
    replaced_api_edits: BTreeSet<(String, String)>,
    scope: Vec<String>,
    cursor: usize,
    paths: BTreeMap<String, Result<RecoveredPath, String>>,
    todo_origins: BTreeMap<(String, String), Vec<(i64, String)>>,
    legacy_closures: BTreeMap<String, Vec<LegacyClosure>>,
    policy: Option<WriterPolicy>,
    tips: BTreeSet<String>,
    ancestry: std::cell::OnceCell<Ancestry>,
}

struct WriterPolicy {
    legacy: BTreeSet<String>,
    marker: Option<String>,
    compact: Option<CompactPolicy>,
    independent: bool,
}

struct CompactPolicy {
    marker: String,
    epoch: BTreeSet<String>,
}

struct LegacyClosure {
    key: String,
    open_hash: String,
    stamps: BTreeMap<String, ClockEntry>,
    value_blob: String,
}

fn legacy_task_closures(
    git: &GitBinary,
    root: &Path,
    commit: &HistoryCommit,
    blobs: &BTreeMap<String, Vec<u8>>,
    enrolled: &impl Fn(&str) -> bool,
) -> Result<Vec<LegacyClosure>, String> {
    use crate::sync::edit_clocks::{row_key, value_hash};
    use crate::sync::merge_by_id::{parse, SharedFileKind};
    let mut closures = Vec::new();
    let (
        [parent],
        Some(todo),
        Some(
            done @ Change {
                after: Some(done_blob),
                ..
            },
        ),
    ) = (
        commit.parents.as_slice(),
        commit.changes.get(super::TODO_REL),
        commit.changes.get(super::DONE_REL),
    )
    else {
        return Ok(closures);
    };
    if commit.author_name != super::SDH_COMMIT_NAME.as_bytes()
        || commit.author_email != super::SDH_COMMIT_EMAIL.as_bytes()
        || commit.subject != "chore(sdh-sync): sync shared files"
        || !enrolled(&commit.participant)
        || [super::TODO_REL, super::DONE_REL]
            .iter()
            .any(|path| commit.changes.contains_key(&ledger_path(path)))
        || !commit
            .changes
            .keys()
            .all(|path| path_in_specs(path, &super::sdh_commit_paths(super::Role::Main, "", true)))
    {
        return Ok(closures);
    }
    let read = |blob: &Option<GitBlob>, kind| {
        let bytes = blob
            .as_ref()
            .map(|b| blobs.get(&b.oid).ok_or("missing task closure blob"))
            .transpose()?;
        let text = bytes
            .map(|b| std::str::from_utf8(b))
            .transpose()
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(parse(kind, text.unwrap_or("")))
    };
    let before = read(&todo.before, SharedFileKind::Todo)?;
    let after = read(&todo.after, SharedFileKind::Todo)?;
    let old_done = read(&done.before, SharedFileKind::Done)?;
    let new_done = read(&done.after, SharedFileKind::Done)?;
    let delta = commit.edit_delta(super::DONE_REL, blobs)?;
    for row in &new_done.ents {
        let id = &row.key;
        let Some(&open) = before.by_key.get(id) else {
            continue;
        };
        if after.by_key.contains_key(id) || old_done.by_key.contains_key(id) {
            continue;
        }
        if chrono::NaiveDate::parse_from_str(&row.section, "%Y-%m-%d").is_err() {
            continue;
        }
        let key = row_key(id);
        if !is_row_key(&key) {
            continue;
        }
        let stamps = delta
            .entries
            .iter()
            .filter(|(field, _)| {
                *field == &key
                    || field
                        .strip_prefix(&key)
                        .is_some_and(|suffix| suffix.starts_with('.'))
            })
            .map(|(field, entry)| (field.clone(), entry.clone()))
            .collect();
        closures.push(LegacyClosure {
            key,
            open_hash: value_hash(before.ents[open].raw.as_bytes()),
            stamps,
            value_blob: done_blob.oid.clone(),
        });
    }
    if !closures.is_empty() && super::protocol_blob(git, root, parent)?.is_some() {
        closures.clear();
    }
    Ok(closures)
}

/// The commit graph behind a set of tips. The path-limited log has simplified
/// parents, and a merge-base process per comparison takes minutes on a long
/// history.
struct Ancestry {
    ids: HashMap<String, usize>,
    parents: Vec<Vec<usize>>,
}

impl Ancestry {
    fn load(git: &GitBinary, root: &Path, tips: &BTreeSet<String>) -> Result<Self, String> {
        let mut args = vec!["--no-replace-objects", "rev-list", "--parents"];
        args.extend(tips.iter().map(String::as_str));
        let graph = git_sync::run_ok(git, root, &args)?;
        let lines: Vec<Vec<&str>> = text(&graph.stdout)?
            .lines()
            .map(|line| line.split_ascii_whitespace().collect())
            .collect();
        let mut ids = HashMap::new();
        for line in &lines {
            let oid = line.first().ok_or("empty commit in ancestry graph")?;
            ids.insert(oid.to_string(), ids.len());
        }
        let parents = lines
            .iter()
            .map(|line| {
                line[1..]
                    .iter()
                    .map(|parent| ids.get(*parent).copied())
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| "incomplete shared ancestry graph".to_string())
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { ids, parents })
    }

    /// Whether `b` is `a` or descends from it; `None` for an unknown commit.
    fn contains(&self, a: &str, b: &str) -> Option<bool> {
        let (a, b) = (*self.ids.get(a)?, *self.ids.get(b)?);
        let mut seen = vec![false; self.parents.len()];
        let mut pending = vec![b];
        while let Some(id) = pending.pop() {
            if id == a {
                return Some(true);
            }
            if !std::mem::replace(&mut seen[id], true) {
                pending.extend(&self.parents[id]);
            }
        }
        Some(false)
    }
}

/// Before sharing, an ordinary API sync replaces a local copy with the source
/// repository's contract. Replaying a superseded local edit as today's winner
/// would roll that import back. The import itself supplies no author time.
fn replaced_api_edits(
    git: &GitBinary,
    root: &Path,
    tips: &BTreeSet<String>,
    history: &[HistoryCommit],
) -> Result<BTreeSet<(String, String)>, String> {
    let mut deliveries: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for commit in history
        .iter()
        .rev()
        .filter(|c| c.ordinary_transport() || c.legacy_api_import())
    {
        for (path, change) in &commit.changes {
            if (path.starts_with("docs/server-api/") || path.starts_with("docs/microservice-api/"))
                && change.before.as_ref().map(|b| &b.oid) != change.after.as_ref().map(|b| &b.oid)
            {
                deliveries.entry(path).or_default().push(&commit.oid);
            }
        }
    }
    if deliveries.is_empty() {
        return Ok(BTreeSet::new());
    }
    let ancestry = Ancestry::load(git, root, tips)?;
    let mut edges = HashMap::new();
    let mut ancestor = |a: &str, b: &str| -> Result<bool, String> {
        let pair = (a.to_owned(), b.to_owned());
        if let Some(result) = edges.get(&pair) {
            return Ok(*result);
        }
        let result = ancestry
            .contains(a, b)
            .ok_or("incomplete shared ancestry graph")?;
        edges.insert(pair, result);
        Ok(result)
    };
    let mut unshared = HashMap::new();
    let mut replaced = BTreeSet::new();
    for commit in history
        .iter()
        .filter(|c| !c.is_service_author() && c.parents.len() <= 1)
    {
        'path: for (path, change) in &commit.changes {
            let Some(imports) = deliveries.get(path.as_str()) else {
                continue;
            };
            if change.after.is_none() {
                continue;
            } // a real deletion retains its clock
            for tip in tips {
                if !ancestor(&commit.oid, tip)? {
                    continue;
                }
                let mut covered = false;
                for &import in imports {
                    if !ancestor(&commit.oid, import)? || !ancestor(import, tip)? {
                        continue;
                    }
                    let pre_share = match unshared.get(import) {
                        Some(value) => *value,
                        None => {
                            let absent = predates_sharing(git, root, import)?;
                            unshared.insert(import, absent);
                            absent
                        }
                    };
                    if pre_share {
                        covered = true;
                        break;
                    }
                }
                if !covered {
                    continue 'path;
                }
            }
            replaced.insert((commit.oid.clone(), path.clone()));
        }
    }
    Ok(replaced)
}

fn predates_sharing(git: &GitBinary, root: &Path, tip: &str) -> Result<bool, String> {
    Ok(super::git_bytes(
        git,
        root,
        &[
            "--no-replace-objects",
            "log",
            "-1",
            "--full-history",
            "--format=%H",
            tip,
        ],
        &[
            super::STRUCTURE_REL_PATH.into(),
            super::PROTOCOL_PATH.into(),
        ],
    )?
    .is_empty())
}

impl Replay {
    pub(super) fn new(
        git: &GitBinary,
        root: &Path,
        tips: &BTreeSet<String>,
        scope: Vec<String>,
    ) -> Result<Self, String> {
        let history = Self::scan_scope(git, root, tips, &scope)?;
        let replaced_api_edits = replaced_api_edits(git, root, tips, &history)?;
        Ok(Self {
            history,
            replaced_api_edits,
            scope,
            cursor: 0,
            paths: BTreeMap::new(),
            todo_origins: BTreeMap::new(),
            legacy_closures: BTreeMap::new(),
            policy: None,
            tips: tips.clone(),
            ancestry: Default::default(),
        })
    }

    /// Merges in which a person took `path` from one side or put it together.
    fn merges_of<'a>(&'a self, path: &'a str) -> impl Iterator<Item = &'a str> {
        let merges = self
            .history
            .iter()
            .filter(move |commit| commit.merged.contains_key(path) && !commit.is_service_author());
        merges.map(|commit| commit.oid.as_str())
    }

    fn is_ancestor(&self, git: &GitBinary, root: &Path, a: &str, b: &str) -> Result<bool, String> {
        if self.ancestry.get().is_none() {
            let _ = self.ancestry.set(Ancestry::load(git, root, &self.tips)?);
        }
        match self.ancestry.get().and_then(|known| known.contains(a, b)) {
            Some(answer) => Ok(answer),
            None => git_sync::is_ancestor(git, root, a, b),
        }
    }

    fn scan_scope(
        git: &GitBinary,
        root: &Path,
        tips: &BTreeSet<String>,
        scope: &[String],
    ) -> Result<Vec<HistoryCommit>, String> {
        let mut scan_paths = scope.to_vec();
        scan_paths.push(crate::sync::edit_clocks::CLOCKS_DIR.into());
        let mut history = scan_with_lineage(git, root, tips, &scan_paths, "separate")?;
        // Only files of rows are resolved by hand line by line. A whole document
        // that no history proves keeps its published copy.
        for commit in &mut history {
            let rows = |path: &str| kind_for_path(path).is_some() && clocked_path(path, scope);
            commit.merged.retain(|path, _| rows(path));
        }
        Ok(history)
    }

    fn repin(
        &mut self,
        git: &GitBinary,
        root: &Path,
        tips: &BTreeSet<String>,
    ) -> Result<(), String> {
        let next = Self::scan_scope(git, root, tips, &self.scope)?;
        let replaced = replaced_api_edits(git, root, tips, &next)?;
        let covered = &self.history[..self.cursor];
        let reachable: BTreeSet<_> = next.iter().map(|c| c.oid.as_str()).collect();
        let mut invalidated: BTreeSet<_> = covered
            .iter()
            .filter(|c| !reachable.contains(c.oid.as_str()))
            .flat_map(HistoryCommit::touched)
            .filter(|path| clocked_path(path, &self.scope))
            .cloned()
            .collect();
        invalidated.extend(
            replaced
                .symmetric_difference(&self.replaced_api_edits)
                .map(|(_, path)| path.clone()),
        );
        self.replaced_api_edits = replaced;
        self.tips = tips.clone();
        self.ancestry = Default::default();
        let already_covered: BTreeSet<_> = covered.iter().map(|c| c.oid.as_str()).collect();
        self.paths.retain(|path, _| !invalidated.contains(path));
        if invalidated.contains(super::TODO_REL) {
            self.todo_origins.clear();
        }
        self.legacy_closures
            .retain(|commit, _| reachable.contains(commit.as_str()));

        // A rewritten ref can remove evidence. Replay only its affected
        // paths in the surviving commits; preserve the other observations.
        let (mut complete, pending): (Vec<_>, Vec<_>) = next
            .into_iter()
            .partition(|c| already_covered.contains(c.oid.as_str()));
        self.cursor = complete.len();
        if !invalidated.is_empty() {
            let (mut stable, replay): (Vec<_>, Vec<_>) = complete
                .into_iter()
                .partition(|c| !c.touched().any(|p| invalidated.contains(p)));
            self.cursor = stable.len();
            stable.extend(replay);
            complete = stable;
        }
        complete.extend(pending);
        self.history = complete;
        Ok(())
    }

    pub(super) fn advance(
        &mut self,
        git: &GitBinary,
        root: &Path,
        enrolled: impl Fn(&str) -> bool,
    ) -> Result<bool, String> {
        if self.cursor == self.history.len() {
            return Ok(true);
        }
        let end = (self.cursor + batch_commits()).min(self.history.len());
        let batch = &self.history[self.cursor..end];
        let task_pair = [super::TODO_REL, super::DONE_REL]
            .iter()
            .all(|path| path_in_specs(path, &self.scope));
        let edits = replay_edits(batch, &self.scope, task_pair)?;
        let parents: Vec<_> = batch
            .iter()
            .filter(|commit| commit.is_service_author())
            .filter_map(|commit| commit.parents.first().map(String::as_str))
            .collect();
        super::prime_protocol_blobs(git, root, &parents)?;
        let all: BTreeSet<_> = edits
            .iter()
            .flat_map(|edit| edit.objects.iter().copied())
            .collect();
        let sizes = blob_sizes(git, root, &all.into_iter().collect::<Vec<_>>())?;
        for edit in &edits {
            for oid in &edit.journals {
                check_journal_size(oid, sizes[oid])?;
            }
        }
        let mut pending = edits.as_slice();
        while !pending.is_empty() {
            let (count, objects) = replay_window(
                pending.iter().map(|edit| &edit.objects),
                &sizes,
                MAX_BATCH_BYTES,
            );
            let blobs = load_blobs(git, root, objects.into_iter().collect())?;
            let (window, rest) = pending.split_at(count);
            pending = rest;
            for edit in window {
                let commit = edit.commit;
                let path = edit.path;
                if task_pair
                    && path == super::TODO_REL
                    && self
                        .policy
                        .as_ref()
                        .is_none_or(|p| p.legacy.contains(&commit.oid))
                {
                    let closures = legacy_task_closures(git, root, commit, &blobs, &enrolled)?;
                    if !closures.is_empty() {
                        self.legacy_closures.insert(commit.oid.clone(), closures);
                    }
                }
                let state = self
                    .paths
                    .entry(path.clone())
                    .or_insert_with(|| Ok(RecoveredPath::default()));
                if let Ok(recovered) = state {
                    if self
                        .replaced_api_edits
                        .contains(&(commit.oid.clone(), path.to_owned()))
                    {
                        continue;
                    }
                    match commit.events(
                        git,
                        root,
                        path,
                        &blobs,
                        &enrolled,
                        self.policy.as_ref(),
                        recovered,
                    ) {
                        Ok(delta) => {
                            if self.policy.as_ref().is_some_and(|p| p.independent) {
                                recovered.independent_values.extend(delta.keys.iter().map(
                                    |(key, event)| {
                                        (key.clone(), event.entry.h.clone(), event.entry.del)
                                    },
                                ));
                            }
                            if task_pair && path == super::TODO_REL {
                                for (key, event) in &delta.keys {
                                    if !event.entry.del && is_row_key(key) {
                                        let witness = (event.entry.t, commit.oid.clone());
                                        let witnesses = self
                                            .todo_origins
                                            .entry((key.clone(), event.entry.h.clone()))
                                            .or_default();
                                        if !witnesses.contains(&witness) {
                                            witnesses.push(witness);
                                        }
                                    }
                                }
                            }
                            recovered.add_delta(delta);
                        }
                        Err(e) => *state = Err(e),
                    }
                }
            }
        }
        self.cursor = end;
        Ok(self.cursor == self.history.len())
    }

    /// A rough size in memory: the changes and the recovered events dominate.
    fn weight(&self) -> usize {
        let changes: usize = self.history.iter().map(|c| c.touched().count() + 1).sum();
        let events: usize = self
            .paths
            .values()
            .flatten()
            .map(|p| {
                let manual: usize = p.newest_manual.values().map(Vec::len).sum();
                p.winners.len() + p.occurrences.len() + p.independent_values.len() + manual + 1
            })
            .sum();
        (changes + events) * 1024
    }

    pub(super) fn complete(
        &self,
    ) -> Result<&BTreeMap<String, Result<RecoveredPath, String>>, String> {
        if self.cursor != self.history.len() {
            let next_path = self.history[self.cursor..]
                .iter()
                .flat_map(HistoryCommit::touched)
                .find(|path| clocked_path(path, &self.scope))
                .map_or(crate::sync::edit_clocks::CLOCKS_DIR, String::as_str);
            return Err(format!(
                "{next_path}: {REPLAY_PENDING} {} of {} commits",
                self.cursor,
                self.history.len()
            ));
        }
        Ok(&self.paths)
    }

    fn apply_task_closures(
        &self,
        git: &GitBinary,
        root: &Path,
    ) -> Result<BTreeMap<String, RecoveredPath>, String> {
        let mut resolved = BTreeMap::<String, RecoveredPath>::new();
        for (commit, closures) in &self.legacy_closures {
            for closure in closures {
                let witness_key = (closure.key.clone(), closure.open_hash.clone());
                let Some(witnesses) = self.todo_origins.get(&witness_key) else {
                    continue;
                };
                let mut bound = None;
                for (t, witness) in witnesses {
                    if bound.is_none_or(|best| *t > best)
                        && self.is_ancestor(git, root, witness, commit)?
                    {
                        bound = Some(*t);
                    }
                }
                let Some(bound) = bound else { continue };
                // Use the replaced state's proven clock and a causal tie-breaker,
                // not a purported UTC second for this pre-clock closure.
                let source = format!("{LEGACY_CLOSURE_SOURCE}{commit}");
                let todo = self
                    .paths
                    .get(super::TODO_REL)
                    .and_then(|path| path.as_ref().ok());
                let done = self
                    .paths
                    .get(super::DONE_REL)
                    .and_then(|path| path.as_ref().ok());
                let (Some(todo), Some(done)) = (todo, done) else {
                    continue;
                };
                resolved
                    .entry(super::TODO_REL.into())
                    .or_insert_with(|| todo.clone())
                    .add(BTreeMap::from([(
                        closure.key.clone(),
                        EditEvent {
                            entry: ClockEntry {
                                h: String::new(),
                                t: bound,
                                src: source.clone(),
                                del: true,
                            },
                            commit: commit.clone(),
                            value_blob: None,
                        },
                    )]));
                resolved
                    .entry(super::DONE_REL.into())
                    .or_insert_with(|| done.clone())
                    .add(
                        closure
                            .stamps
                            .iter()
                            .map(|(key, entry)| {
                                let mut entry = entry.clone();
                                entry.t = bound;
                                entry.src = source.clone();
                                (
                                    key.clone(),
                                    EditEvent {
                                        entry,
                                        commit: commit.clone(),
                                        value_blob: Some(closure.value_blob.clone()),
                                    },
                                )
                            })
                            .collect(),
                    );
            }
        }
        Ok(resolved)
    }
}

fn is_row_key(key: &str) -> bool {
    let Some((prefix, digits)) = key.strip_prefix("r:").and_then(|id| id.split_once('-')) else {
        return false;
    };
    matches!(prefix, "T" | "F" | "O" | "M")
        && matches!(digits.len(), 3 | 6)
        && digits.bytes().all(|b| b.is_ascii_digit())
}

fn clocked_path(path: &str, scope: &[String]) -> bool {
    path_in_specs(path, scope) && (kind_for_path(path).is_some() || uses_whole_file_clock(path))
}

struct ReplayKey {
    tips: BTreeSet<String>,
    scope: Vec<String>,
    enrolled: BTreeSet<String>,
    transition: Option<String>,
    marker: Option<String>,
    compact: Option<CompactOrigin>,
    independent: bool,
}

impl ReplayKey {
    fn new(
        tips: BTreeSet<String>,
        mut scope: Vec<String>,
        enrolled: BTreeSet<String>,
        activation: Option<&ActivationOrigin>,
        compact_output: bool,
    ) -> Self {
        // The same paths named in another order are the same history.
        scope.sort();
        scope.dedup();
        Self {
            tips,
            scope,
            enrolled,
            transition: activation.and_then(|origin| origin.transition.clone()),
            marker: activation.map(|origin| origin.marker.clone()),
            compact: activation.and_then(|origin| origin.compact.clone()),
            independent: (compact_output && activation.is_none())
                || activation.is_some_and(ActivationOrigin::independent),
        }
    }

    /// Everything but the tips: a replay moves on to other tips by itself.
    fn same_reading(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.enrolled == other.enrolled
            && self.transition == other.transition
            && self.marker == other.marker
            && self.compact == other.compact
            && self.independent == other.independent
    }
}

type CachedReplay = Arc<Mutex<Option<(ReplayKey, Replay)>>>;
type CacheSlot = (PathBuf, Option<(String, Vec<String>, bool)>);

/// Estimated bytes of idle replays worth keeping. Dropping one means reading
/// that whole history again once its branch moves.
const MAX_IDLE_REPLAYS: usize = 256 * 1024 * 1024;
/// A long history is read over many passes, with other repositories between
/// them. Losing the part already read would restart it forever (T-000348).
const UNFINISHED_KEPT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

#[derive(Default)]
struct ReplayCache(HashMap<CacheSlot, (CachedReplay, Instant)>);

impl ReplayCache {
    fn slot(&mut self, key: CacheSlot, now: Instant, budget: usize) -> CachedReplay {
        if !self.0.contains_key(&key) {
            self.make_room(now, budget);
        }
        let (slot, used) = self
            .0
            .entry(key)
            .or_insert_with(|| (Default::default(), now));
        *used = now;
        slot.clone()
    }

    /// Drop the least recently used replays nobody holds until the rest fits.
    fn make_room(&mut self, now: Instant, budget: usize) {
        let mut total = 0;
        let mut idle = Vec::new();
        self.0.retain(|key, (slot, used)| {
            if Arc::strong_count(slot) > 1 {
                return true;
            }
            let Ok(state) = slot.try_lock() else {
                return true;
            };
            let Some((_, replay)) = state.as_ref() else {
                return false;
            };
            let weight = replay.weight();
            total += weight;
            let unfinished = replay.cursor < replay.history.len();
            if !unfinished || now.duration_since(*used) >= UNFINISHED_KEPT {
                idle.push((*used, weight, key.clone()));
            }
            true
        });
        idle.sort_by_key(|(used, ..)| *used);
        for (_, weight, key) in idle {
            if total <= budget {
                break;
            }
            total -= weight;
            self.0.remove(&key);
        }
    }
}

static REPLAYS: LazyLock<Mutex<ReplayCache>> = LazyLock::new(Default::default);

fn replay_cache(root: &Path, verification: Option<(&str, &[String], bool)>) -> CachedReplay {
    let key = (
        root.to_path_buf(),
        verification.map(|(tip, scope, local_only)| (tip.to_owned(), scope.to_vec(), local_only)),
    );
    let mut cache = REPLAYS.lock().unwrap();
    cache.slot(key, Instant::now(), MAX_IDLE_REPLAYS)
}

/// Has the repair of the same published heads read their history already?
fn published_history_read(root: &Path, key: &ReplayKey) -> bool {
    let cache = replay_cache(root, None);
    let state = cache.lock().unwrap();
    state.as_ref().is_some_and(|(known, replay)| {
        known.tips == key.tips && known.same_reading(key) && replay.cursor == replay.history.len()
    })
}

/// A read-only check continues from the published histories when they are the
/// ones it needs, and otherwise leaves the progress on them alone.
fn checked_replay(root: &Path, tip: &str, key: &ReplayKey) -> CachedReplay {
    let alone = key.tips.len() == 1;
    let own = Some((tip, key.scope.as_slice(), alone));
    replay_cache(root, own.filter(|_| !published_history_read(root, key)))
}

/// Drop the histories read for `root`; returns how many there were.
#[cfg(test)]
pub(in crate::sync) fn fixture_forget_replays(root: &Path) -> usize {
    let mut cache = REPLAYS.lock().unwrap();
    let before = cache.0.len();
    cache.0.retain(|(known, _), _| known != root);
    before - cache.0.len()
}

/// A proved snapshot is never read again. Its replays only pushed out the ones
/// the next repair continues from, and those histories were read all over
/// again (T-000352).
fn forget_verification(root: &Path, tip: &str, scope: &[String]) {
    let mut cache = REPLAYS.lock().unwrap();
    for alone in [true, false] {
        let verification = Some((tip.to_owned(), scope.to_vec(), alone));
        cache.0.remove(&(root.to_path_buf(), verification));
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct ActivationOrigin {
    oid: String,
    parent: String,
    activated_at: i64,
    transition: Option<String>,
    marker: String,
    compact: Option<CompactOrigin>,
    pub(super) held: BTreeSet<String>,
    held_heads: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CompactOrigin {
    oid: String,
    marker: String,
    owner: String,
    independent: bool,
}

impl ActivationOrigin {
    /// Delivery commits on participant branches are not authority for seeds.
    pub(super) fn find(
        git: &GitBinary,
        root: &Path,
        dev: &str,
        marker: &str,
        owner: &str,
    ) -> Result<Self, String> {
        let protocol =
            crate::sync::edit_clocks::parse_protocol(&super::cat_blob(git, root, marker)?)?;
        let activated_at = chrono::DateTime::parse_from_rfc3339(&protocol.activated_at)
            .map_err(|_| "canonical protocol has an invalid activation date")?
            .timestamp();
        let history = scan(
            git,
            root,
            &BTreeSet::from([dev.to_owned()]),
            &[super::PROTOCOL_PATH.into()],
        )?;
        let scoped = |commit: &HistoryCommit| {
            commit.author_name == super::SDH_COMMIT_NAME.as_bytes()
                && commit.author_email == super::SDH_COMMIT_EMAIL.as_bytes()
                && super::ss::logins_equal(&commit.participant, owner)
                && commit.changes.keys().all(|path| {
                    path_in_specs(path, &super::sdh_commit_paths(super::Role::Main, "", true))
                })
        };
        if protocol.compact() {
            let mut candidates = history.iter().filter(|commit| {
                commit.parents.len() == 1
                    && scoped(commit)
                    && matches!(
                        commit.subject.as_str(),
                        COMPACT_SUBJECT | COMPACT_RECOVERY_SUBJECT
                    )
                    && marker_change(commit, Some(marker)).is_some()
            });
            let first = candidates
                .next()
                .ok_or("canonical chronology 3 has no proven owner transition")?;
            // The copy delivered to a participant may be merged into the owner
            // ref, so the first-parent lineage goes first. An ordinary pull or
            // a no-ff release leaves the owner's own commit behind a second
            // parent: there each candidate stands on its proof (T-000349).
            let first_parent = git_sync::run_ok(
                git,
                root,
                &["--no-replace-objects", "rev-list", "--first-parent", dev],
            )?;
            let lineage: BTreeSet<_> = text(&first_parent.stdout)?.lines().collect();
            let (direct, merged): (Vec<_>, Vec<_>) = std::iter::once(first)
                .chain(candidates)
                .partition(|commit| lineage.contains(commit.oid.as_str()));
            if direct.len() > 1 {
                return Err("canonical chronology 3 has multiple owner transitions".into());
            }
            let mut refusal = None;
            for transition in direct.into_iter().chain(merged) {
                match Self::compact_origin(
                    git,
                    root,
                    marker,
                    owner,
                    activated_at,
                    &protocol,
                    &history,
                    transition,
                ) {
                    Ok(origin) => return Ok(origin),
                    Err(e) => refusal = refusal.or(Some(e)),
                }
            }
            return Err(refusal.expect("at least one candidate"));
        }
        if history
            .iter()
            .any(|commit| scoped(commit) && is_compact_transition(commit))
        {
            return Err("canonical ref has reverted a compact chronology marker".into());
        }
        let mut candidates = history.iter().filter(|commit| {
            commit.parents.as_slice() == [protocol.baseline_commit.as_str()]
                && scoped(commit)
                && commit.subject == super::ACTIVATION_SUBJECT
                && commit
                    .changes
                    .get(super::PROTOCOL_PATH)
                    .is_some_and(|change| {
                        change.before.is_none()
                            && change
                                .after
                                .as_ref()
                                .is_some_and(|blob| blob.mode == "100644")
                    })
        });
        let origin = candidates
            .next()
            .ok_or("canonical protocol has no proven owner activation")?;
        if candidates.next().is_some() {
            return Err("canonical protocol has multiple owner activation candidates".into());
        }
        let original = &origin.changes[super::PROTOCOL_PATH]
            .after
            .as_ref()
            .unwrap()
            .oid;
        let initial =
            crate::sync::edit_clocks::parse_protocol(&super::cat_blob(git, root, original)?)?;
        if initial.baseline_commit != protocol.baseline_commit
            || initial.disputed_reqs != protocol.disputed_reqs
            || initial.activated_at != protocol.activated_at
        {
            return Err("canonical protocol changed the original activation metadata".into());
        }
        let transition = if protocol.chronology == super::RECOVERED_CHRONOLOGY_VERSION {
            if original == marker {
                Some(origin.oid.clone())
            } else {
                let mut upgrades = history.iter().filter(|commit| {
                    commit.parents.len() == 1
                        && scoped(commit)
                        && commit.subject == super::HISTORY_REPAIR_SUBJECT
                        && commit
                            .changes
                            .get(super::PROTOCOL_PATH)
                            .is_some_and(|change| {
                                change
                                    .before
                                    .as_ref()
                                    .is_some_and(|blob| &blob.oid == original)
                                    && change.after.as_ref().is_some_and(|blob| {
                                        blob.oid == marker && blob.mode == "100644"
                                    })
                            })
                });
                let transition = upgrades
                    .next()
                    .ok_or("canonical v2 marker has no proven owner transition")?;
                if upgrades.next().is_some()
                    || !git_sync::is_ancestor(git, root, &origin.oid, &transition.parents[0])?
                {
                    return Err("canonical v2 marker has ambiguous transition ancestry".into());
                }
                Some(transition.oid.clone())
            }
        } else if original == marker {
            None
        } else {
            return Err("canonical protocol differs from the original owner marker".into());
        };
        let held = match &protocol.disputed_reqs {
            Some(disputes) if original == marker && transition.is_some() => {
                verify_initial_disputes(
                    git,
                    root,
                    &protocol.baseline_commit,
                    owner,
                    marker,
                    disputes,
                )?
            }
            Some(_) => return Err("REQ holds require an original v2 activation".into()),
            None => BTreeSet::new(),
        };
        Ok(Self {
            oid: origin.oid.clone(),
            parent: protocol.baseline_commit,
            activated_at,
            transition,
            marker: marker.to_owned(),
            compact: None,
            held,
            held_heads: protocol.disputed_reqs.map(|d| d.heads).unwrap_or_default(),
        })
    }

    /// Prove that `transition` is the owner's move to compact journals.
    fn compact_origin(
        git: &GitBinary,
        root: &Path,
        marker: &str,
        owner: &str,
        activated_at: i64,
        protocol: &crate::sync::edit_clocks::ProtocolFile,
        history: &[HistoryCommit],
        transition: &HistoryCommit,
    ) -> Result<Self, String> {
        let parent = &transition.parents[0];
        let structure = git_sync::show_file_capped(
            git,
            root,
            parent,
            super::STRUCTURE_REL_PATH,
            super::ss::MAX_STRUCTURE_BYTES,
        )?
        .ok_or("canonical chronology 3 transition has no owner structure")?;
        let structure = super::ss::parse_structure(&structure)?;
        if !super::ss::logins_equal(&structure.main.login, owner)
            || transition.changes.contains_key(super::STRUCTURE_REL_PATH)
        {
            return Err("canonical chronology 3 transition changed owner authority".into());
        }
        let compact = CompactOrigin {
            oid: transition.oid.clone(),
            marker: marker.to_owned(),
            owner: owner.to_owned(),
            independent: transition.subject == COMPACT_RECOVERY_SUBJECT,
        };
        if compact.independent {
            if protocol.disputed_reqs.is_some()
                || &protocol.baseline_commit != parent
                || prior_compact(git, root, history, transition)?
            {
                return Err("independent compact origin does not bind its canonical parent".into());
            }
            return Ok(Self {
                oid: transition.oid.clone(),
                parent: parent.clone(),
                activated_at,
                transition: None,
                marker: marker.to_owned(),
                compact: Some(compact),
                held: BTreeSet::new(),
                held_heads: BTreeMap::new(),
            });
        }
        let old = marker_change(transition, Some(marker))
            .and_then(|change| change.before.as_ref())
            .ok_or("canonical chronology 3 transition has no v2 parent marker")?;
        let old_protocol =
            crate::sync::edit_clocks::parse_protocol(&super::cat_blob(git, root, &old.oid)?)?;
        if old_protocol.chronology != super::RECOVERED_CHRONOLOGY_VERSION
            || old_protocol.disputed_reqs != protocol.disputed_reqs
            || old_protocol.baseline_commit != protocol.baseline_commit
            || old_protocol.activated_at != protocol.activated_at
        {
            return Err("canonical chronology 3 does not preserve the v2 origin".into());
        }
        let mut origin = Self::find(git, root, parent, &old.oid, owner)?;
        origin.compact = Some(compact);
        Ok(origin)
    }

    pub(super) fn compact(&self) -> bool {
        self.compact.is_some()
    }

    pub(super) fn check_held_tip(
        &self,
        git: &GitBinary,
        root: &Path,
        branch: Option<&str>,
        tip: &str,
    ) -> Result<(), String> {
        if self.held.is_empty() {
            return Ok(());
        }
        let pinned = if let Some(pin) = branch.and_then(|b| self.held_heads.get(b)) {
            pin
        } else {
            let lineage = git_sync::run_ok(
                git,
                root,
                &["--no-replace-objects", "rev-list", "--first-parent", tip],
            )?;
            text(&lineage.stdout)?
                .lines()
                .find_map(|oid| self.held_heads.values().find(|pin| pin.as_str() == oid))
                .ok_or("disputed REQ has no enrolled first-parent history")?
        };
        require_held_unchanged(git, root, pinned, tip, &self.held)
    }

    fn independent(&self) -> bool {
        self.compact
            .as_ref()
            .is_some_and(|origin| origin.independent)
    }
}

fn prior_compact(
    git: &GitBinary,
    root: &Path,
    history: &[HistoryCommit],
    transition: &HistoryCommit,
) -> Result<bool, String> {
    for commit in history
        .iter()
        .filter(|commit| commit.oid != transition.oid && is_compact_transition(commit))
    {
        if git_sync::is_ancestor(git, root, &commit.oid, &transition.parents[0])? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_compact_transition(commit: &HistoryCommit) -> bool {
    matches!(
        commit.subject.as_str(),
        COMPACT_SUBJECT | COMPACT_RECOVERY_SUBJECT
    ) && commit.author_name == super::SDH_COMMIT_NAME.as_bytes()
        && commit.author_email == super::SDH_COMMIT_EMAIL.as_bytes()
        && marker_change(commit, None).is_some()
}

fn marker_change<'a>(commit: &'a HistoryCommit, marker: Option<&str>) -> Option<&'a Change> {
    commit.changes.get(super::PROTOCOL_PATH).filter(|change| {
        change.after.as_ref().is_some_and(|blob| {
            blob.mode == "100644" && marker.is_none_or(|marker| blob.oid == marker)
        })
    })
}

fn writer_policy(
    git: &GitBinary,
    root: &Path,
    key: &ReplayKey,
) -> Result<Option<WriterPolicy>, String> {
    let legacy = match key.transition.as_ref() {
        Some(transition) => {
            let covered =
                git_sync::run_ok(git, root, &["--no-replace-objects", "rev-list", transition])?;
            text(&covered.stdout)?.lines().map(str::to_owned).collect()
        }
        None if key.independent => BTreeSet::new(),
        None => return Ok(None),
    };
    let compact = key
        .compact
        .as_ref()
        .map(|compact| {
            let history = scan(git, root, &key.tips, &[super::PROTOCOL_PATH.into()])?;
            let delivery = history.iter().filter(|commit| {
                commit.parents.len() == 1
                    && commit.subject
                        == if compact.independent {
                            COMPACT_RECOVERY_SUBJECT
                        } else {
                            COMPACT_SUBJECT
                        }
                    && commit.author_name == super::SDH_COMMIT_NAME.as_bytes()
                    && commit.author_email == super::SDH_COMMIT_EMAIL.as_bytes()
                    && super::ss::logins_equal(&commit.participant, &compact.owner)
                    && commit.changes.keys().all(|path| {
                        path_in_specs(path, &super::sdh_commit_paths(super::Role::Main, "", true))
                    })
                    && marker_change(commit, Some(&compact.marker)).is_some_and(|change| {
                        compact.independent
                            || change.before.as_ref().map(|b| &b.oid) == key.marker.as_ref()
                    })
            });
            let mut epoch = delivery
                .map(|commit| commit.oid.clone())
                .collect::<BTreeSet<_>>();
            epoch.insert(compact.oid.clone());
            // An old marker reintroduced anywhere after compact delivery never
            // reopens the v2 writer epoch, even through a merge.
            let mut args = vec![
                "--no-replace-objects",
                "rev-list",
                "--parents",
                "--topo-order",
                "--reverse",
            ];
            args.extend(key.tips.iter().map(String::as_str));
            let graph = git_sync::run_ok(git, root, &args)?;
            for line in text(&graph.stdout)?.lines() {
                let mut edge = line.split_ascii_whitespace();
                let oid = edge.next().ok_or("invalid compact epoch graph")?;
                if edge.any(|parent| epoch.contains(parent)) {
                    epoch.insert(oid.into());
                }
            }
            Ok::<_, String>(CompactPolicy {
                marker: compact.marker.clone(),
                epoch,
            })
        })
        .transpose()?;
    Ok(Some(WriterPolicy {
        legacy,
        marker: key.marker.clone(),
        compact,
        independent: key.independent,
    }))
}

/// Build both halves against one destination tree. The caller installs or
/// publishes them together, never from leftover worktree files.
pub(super) fn recovery_changes(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    tips: BTreeSet<String>,
    scope: Vec<String>,
    enrolled: BTreeSet<String>,
    migrate: bool,
    now: i64,
    activation: Option<&ActivationOrigin>,
    allow_seed_suppression: bool,
) -> Result<Vec<FileChange>, String> {
    published_recovery_plan(
        git,
        root,
        dev,
        tips,
        scope,
        enrolled,
        migrate,
        now,
        activation,
        allow_seed_suppression,
        None,
        None,
    )?
    .require_complete()
}

fn no_proof(path: &str) -> String {
    format!("{path}: no proven edit clocks after v2; run shared sync")
}

#[derive(Default)]
pub(super) struct HistoryPlan {
    pub(super) changes: Vec<FileChange>,
    pub(super) holds: Vec<String>,
    findings: Findings,
    initial_req_disputes: BTreeMap<String, InitialReqDispute>,
}

#[derive(Debug, PartialEq, Eq)]
struct InitialReqDispute {
    retained_blob: String,
    // Fetched tip and the exact transport commit that removed this body.
    removals: BTreeMap<String, String>,
}

fn initial_req_triplet(path: &str) -> Option<[String; 3]> {
    let path = path.strip_prefix("docs/InOutBox/")?;
    let (lane, tail) = path.split_once('/')?;
    let (peer, file) = tail.split_once('/')?;
    if !matches!(lane, "inbox" | "outbox")
        || peer.is_empty()
        || matches!(peer, "." | "..")
        || peer.contains(['\\', ':', '*', '?', '[', ']'])
        || peer.chars().any(char::is_control)
    {
        return None;
    }
    let req = crate::sync::requirements::ReqName::parse(file)?;
    Some(
        req.files()
            .map(|file| format!("docs/InOutBox/{lane}/{peer}/{file}")),
    )
}

pub(super) fn req_hold_paths<'a>(
    bodies: impl IntoIterator<Item = &'a String>,
) -> Result<BTreeSet<String>, String> {
    let mut held = BTreeSet::new();
    for body in bodies {
        for path in initial_req_triplet(body).ok_or("invalid disputed REQ address")? {
            held.extend(ledger_locations(&path));
            held.insert(path);
        }
    }
    Ok(held)
}

type Snapshot = BTreeMap<String, (String, String)>;

fn require_unclocked_triplets(held: &BTreeSet<String>, trees: &[Snapshot]) -> Result<(), String> {
    for tree in trees {
        for (path, (mode, _)) in tree {
            if held.contains(path)
                && (path.starts_with(".sdh/") || !matches!(mode.as_str(), "100644" | "100755"))
            {
                return Err(format!(
                    "{path}: disputed REQ has a journal or non-regular copy"
                ));
            }
            if !held.contains(path) && held.contains(&ledger_path(path)) {
                return Err(format!(
                    "{path}: disputed REQ has an ambiguous legacy address"
                ));
            }
        }
    }
    Ok(())
}

/// The marker names inputs, not authority to skip a file. Repeat the original
/// decision from immutable Git objects, without writing a candidate or using
/// the mutable checkout. Cache only successful proofs of that marker.
fn verify_initial_disputes(
    git: &GitBinary,
    root: &Path,
    baseline: &str,
    owner: &str,
    marker: &str,
    disputes: &DisputedReqs,
) -> Result<BTreeSet<String>, String> {
    type Proofs = HashMap<(PathBuf, String), BTreeSet<String>>;
    static PROOFS: OnceLock<Mutex<Proofs>> = OnceLock::new();
    let proofs = PROOFS.get_or_init(Default::default);
    let key = (root.to_owned(), marker.to_owned());
    if let Some(held) = proofs.lock().unwrap().get(&key) {
        return Ok(held.clone());
    }
    let bytes = git_sync::show_file_capped(
        git,
        root,
        baseline,
        super::STRUCTURE_REL_PATH,
        super::ss::MAX_STRUCTURE_BYTES,
    )?
    .ok_or("missing enrollment for disputed REQs")?;
    let structure = super::ss::parse_structure(&bytes)?;
    if !super::ss::logins_equal(owner, &structure.main.login)
        || disputes
            .heads
            .get(&structure.main.dev_branch)
            .map(String::as_str)
            != Some(baseline)
        || disputes.heads.len() != structure.participants.len() + 1
        || structure
            .participants
            .iter()
            .any(|p| !disputes.heads.contains_key(&p.branch))
        || disputes.heads.values().any(|tip| !is_oid(tip))
        || disputes.bodies.is_empty()
    {
        return Err("invalid enrollment for disputed REQs".into());
    }
    let held = req_hold_paths(&disputes.bodies)?;
    let plan = recovery_plan(
        git,
        root,
        baseline,
        disputes.heads.values().cloned().collect(),
        vec![
            "docs/InOutBox".into(),
            crate::sync::edit_clocks::CLOCKS_DIR.into(),
        ],
        super::enrolled_editors(&structure),
        true,
        super::unix_now(),
        None,
        false,
        false,
        false,
        None,
        None,
    )?;
    if !plan.holds.is_empty() || plan.initial_req_disputes.keys().ne(disputes.bodies.iter()) {
        return Err("disputed REQs disagree with the enrolled Git histories".into());
    }
    let mut cache = proofs.lock().unwrap();
    if cache.len() >= 64 {
        cache.clear();
    }
    cache.insert(key, held.clone());
    Ok(held)
}

pub(super) fn require_held_unchanged(
    git: &GitBinary,
    root: &Path,
    before: &str,
    after: &str,
    held: &BTreeSet<String>,
) -> Result<(), String> {
    if held.is_empty() || before == after {
        return Ok(());
    }
    let scope = [
        "docs/InOutBox".into(),
        crate::sync::edit_clocks::CLOCKS_DIR.into(),
    ];
    let left = super::ls_tree_with_modes(git, root, before, &scope)?;
    let right = super::ls_tree_with_modes(git, root, after, &scope)?;
    if let Some(path) = held.iter().find(|p| left.get(*p) != right.get(*p)) {
        return Err(format!(
            "{path}: disputed REQ changed on the destination branch"
        ));
    }
    Ok(())
}

/// Older writers stamped the checkout before Git cleaned its line endings.
/// Only translate a hash if its exact input reduces to these committed bytes.
fn legacy_text_stamp_matches(root: &Path, path: &str, bytes: &[u8], hash: &str) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    if bytes.contains(&0) || !bytes.contains(&b'\n') {
        return false;
    }
    if value_hash(text.replace('\n', "\r\n").as_bytes()) == hash {
        return true;
    }
    if !crate::sync::fs::is_safe_subpath(path)
        || (path.contains('/')
            && crate::sync::edit_clocks::check_clock_parents(root, path).is_err())
    {
        return false;
    }
    let Ok(Some(raw)) = crate::sync::edit_clocks::read_worktree_file(
        root,
        path,
        Some(bytes.len().saturating_mul(2)),
    ) else {
        return false;
    };
    value_hash(&raw) == hash && super::normalize(raw) == bytes
}

/// Prefer an exact committed binding anywhere in the pinned history. Only if it
/// is absent may the initial migration translate the old Windows representation.
fn initial_text_binding<'a>(
    root: &Path,
    path: &str,
    stamp: Option<&ClockEntry>,
    candidates: impl IntoIterator<Item = Result<Cow<'a, [u8]>, String>>,
) -> Result<Option<String>, String> {
    let Some(stamp) = stamp.filter(|stamp| !stamp.del && stamp.src.starts_with("w:")) else {
        return Ok(None);
    };
    let mut translated = None;
    for bytes in candidates {
        let bytes = bytes?;
        let hash = value_hash(&bytes);
        if hash == stamp.h {
            return Ok(None);
        }
        if legacy_text_stamp_matches(root, path, &bytes, &stamp.h) {
            translated = Some(hash);
        }
    }
    Ok(translated)
}

impl HistoryPlan {
    fn add(&mut self, path: &str, projected: Result<Vec<FileChange>, String>) {
        match projected {
            Ok(changes) => {
                if let Some(first) = changes.first() {
                    let found = format!(
                        "{}: snapshot needs edit-clock repair; run SDH sync",
                        first.rel_path.display()
                    );
                    self.findings.outdated.insert(path.to_owned(), found);
                }
                self.changes.extend(changes);
            }
            Err(error) => {
                self.findings
                    .unproved
                    .insert(path.to_owned(), error.clone());
                self.holds.push(error);
            }
        }
    }

    fn require_complete(self) -> Result<Vec<FileChange>, String> {
        if !self.initial_req_disputes.is_empty() {
            return Err("initial REQ disputes require pinned activation".into());
        }
        match self.holds.into_iter().next() {
            Some(error) => Err(error),
            None => Ok(self.changes),
        }
    }

    pub(super) fn into_initial(
        self,
        pins: &BTreeMap<String, String>,
    ) -> Result<(Vec<FileChange>, Option<DisputedReqs>), String> {
        if let Some(error) = self.holds.into_iter().next() {
            return Err(error);
        }
        let disputes = (!self.initial_req_disputes.is_empty()).then(|| DisputedReqs {
            heads: pins.clone(),
            bodies: self.initial_req_disputes.into_keys().collect(),
        });
        Ok((self.changes, disputes))
    }
}

type OwnerPrimaries<'a> = dyn Fn() -> Result<Option<&'a super::ParkedJoin>, String> + 'a;

pub(super) fn published_recovery_plan(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    tips: BTreeSet<String>,
    scope: Vec<String>,
    enrolled: BTreeSet<String>,
    migrate: bool,
    now: i64,
    activation: Option<&ActivationOrigin>,
    allow_seed_suppression: bool,
    settle: Option<&str>,
    local_writer: Option<&OwnerPrimaries<'_>>,
) -> Result<HistoryPlan, String> {
    recovery_plan(
        git,
        root,
        dev,
        tips,
        scope,
        enrolled,
        migrate,
        now,
        activation,
        allow_seed_suppression,
        true,
        false,
        settle,
        local_writer,
    )
}

/// What a check of one commit found, by document.
#[derive(Clone, Default)]
struct Findings {
    /// Left without a proof.
    unproved: BTreeMap<String, String>,
    /// Proved, but the commit carries something else.
    outdated: BTreeMap<String, String>,
}

impl Findings {
    fn clean(&self) -> bool {
        self.unproved.is_empty() && self.outdated.is_empty()
    }

    fn within(&self, scope: &[String]) -> Self {
        let keep = |found: &BTreeMap<String, String>| {
            let found = found.iter().filter(|(path, _)| path_in_specs(path, scope));
            found.map(|(p, e)| (p.clone(), e.clone())).collect()
        };
        Self {
            unproved: keep(&self.unproved),
            outdated: keep(&self.outdated),
        }
    }
}

/// Everything that decides the answer about a commit, except the paths.
#[derive(Clone, PartialEq, Eq, Hash)]
struct CheckKey {
    root: PathBuf,
    tip: String,
    /// The histories read for it: its own, or the published ones as well.
    tips: BTreeSet<String>,
    /// The one of them that decides where no history does.
    owner: Option<String>,
    enrolled: BTreeSet<String>,
    origin: ActivationOrigin,
}

/// Commits never change, so neither does the answer about them. Without this
/// every pass read the same histories again (T-000347), and a repository with
/// a refusal did so for good (T-000361).
type Checked = HashMap<CheckKey, Vec<(Vec<String>, Findings, Instant)>>;
static CHECKED: LazyLock<Mutex<Checked>> = LazyLock::new(Default::default);
const MAX_CHECKED: usize = 2048;
/// A refusal is looked at again now and then: Git itself can fail, and a stamp
/// from the future comes of age.
pub(super) const REFUSAL_KEPT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

fn has_task_pair(scope: &[String]) -> bool {
    [super::TODO_REL, super::DONE_REL]
        .iter()
        .all(|path| path_in_specs(path, scope))
}

/// A check of more paths answers for fewer, as long as both take the two task
/// files together or not at all: a closure is read from the pair.
fn known_findings(key: &CheckKey, scope: &[String]) -> Option<Findings> {
    let checked = CHECKED.lock().unwrap();
    checked.get(key)?.iter().find_map(|(known, found, at)| {
        let current = found.clean() || at.elapsed() < REFUSAL_KEPT;
        let covers = scope.iter().all(|path| path_in_specs(path, known));
        (current && covers && has_task_pair(known) == has_task_pair(scope))
            .then(|| found.within(scope))
    })
}

/// `portion`: read one portion of a long history and answer `REPLAY_PENDING`
/// while there is more, so the caller can let others work in between.
pub(super) fn verify_snapshot(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    mut scope: Vec<String>,
    enrolled: BTreeSet<String>,
    origin: &ActivationOrigin,
    proof_heads: &[String],
    owner_tip: Option<&str>,
    portion: bool,
) -> Result<(), String> {
    scope.push(crate::sync::edit_clocks::CLOCKS_DIR.into());
    scope.sort();
    scope.dedup();
    let check = |tips: &BTreeSet<String>| -> Result<Findings, String> {
        let key = CheckKey {
            root: root.to_path_buf(),
            tip: tip.to_owned(),
            tips: tips.clone(),
            owner: owner_tip
                .filter(|tip| tips.contains(*tip))
                .map(str::to_owned),
            enrolled: enrolled.clone(),
            origin: origin.clone(),
        };
        if let Some(found) = known_findings(&key, &scope) {
            return Ok(found);
        }
        if portion {
            let reading = ReplayKey::new(
                tips.clone(),
                scope.clone(),
                enrolled.clone(),
                Some(origin),
                false,
            );
            let cache = checked_replay(root, tip, &reading);
            let mut state = cache.lock().unwrap();
            advance_replay(git, root, &mut state, reading, true)?
                .1
                .complete()?;
        }
        #[cfg(test)]
        TEST_CHECKS.set(TEST_CHECKS.get() + 1);
        let found = recovery_plan(
            git,
            root,
            tip,
            tips.clone(),
            scope.clone(),
            enrolled.clone(),
            true,
            super::unix_now(),
            Some(origin),
            origin.transition.is_some() || origin.independent(),
            false,
            false,
            owner_tip.filter(|_| origin.compact()),
            None,
        )?
        .findings;
        forget_verification(root, tip, &scope);
        let mut checked = CHECKED.lock().unwrap();
        if checked.len() >= MAX_CHECKED {
            checked.clear();
        }
        let known = checked.entry(key).or_default();
        known.retain(|(old, ..)| *old != scope);
        known.push((scope.clone(), found.clone(), Instant::now()));
        Ok(found)
    };
    let own = BTreeSet::from([tip.to_owned()]);
    let mut joined = own.clone();
    joined.extend(proof_heads.iter().cloned());
    let with_heads = joined.len() > 1;
    // The repair of the same heads has usually read their histories already:
    // that answer costs next to nothing, the commit's own is a second reading.
    let read = with_heads && {
        let scope = scope.clone();
        let key = ReplayKey::new(joined.clone(), scope, enrolled.clone(), Some(origin), false);
        published_history_read(root, &key)
    };
    if read && check(&joined)?.clean() {
        return Ok(());
    }
    let alone = check(&own)?;
    if alone.clean() {
        return Ok(());
    }
    // Detached delivery does not import the writer's ancestry. In that
    // case verify the result against the same published heads as repair.
    if with_heads {
        let found = check(&joined)?;
        if found.clean() {
            return Ok(());
        }
        if let Some(error) = found.unproved.into_values().next() {
            return Err(error);
        }
    }
    let mut reasons = alone
        .unproved
        .into_values()
        .chain(alone.outdated.into_values());
    Err(reasons.next().expect("a refused check names a document"))
}

/// Plan a checkout-only repair using committed history reachable from its
/// exact tip. A detached published repair remains a separate operation.
pub(super) fn local_clock_repair(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    mut scope: Vec<String>,
    enrolled: BTreeSet<String>,
    origin: &ActivationOrigin,
) -> Result<Vec<FileChange>, String> {
    scope.push(crate::sync::edit_clocks::CLOCKS_DIR.into());
    let changes = recovery_plan(
        git,
        root,
        tip,
        BTreeSet::from([tip.to_owned()]),
        scope,
        enrolled,
        true,
        super::unix_now(),
        Some(origin),
        origin.transition.is_some() || origin.independent(),
        false,
        false,
        origin.compact().then_some(tip),
        None,
    )?
    .require_complete()?;
    if changes.iter().any(|change| {
        !change
            .rel_path
            .starts_with(crate::sync::edit_clocks::CLOCKS_DIR)
            || change.content.is_none()
    }) {
        return Err("checkout history repair would change more than journal entries".into());
    }
    Ok(changes)
}

pub(super) fn compact_changes(
    git: &GitBinary,
    root: &Path,
    dest: &str,
    tips: BTreeSet<String>,
    scope: Vec<String>,
    enrolled: BTreeSet<String>,
    origin: Option<&ActivationOrigin>,
    settle: Option<&str>,
) -> Result<Vec<FileChange>, String> {
    recovery_plan(
        git,
        root,
        dest,
        tips,
        scope,
        enrolled,
        true,
        super::unix_now(),
        origin,
        true,
        true,
        true,
        settle,
        None,
    )?
    .require_complete()
}

fn advance_replay<'a>(
    git: &GitBinary,
    root: &Path,
    state: &'a mut Option<(ReplayKey, Replay)>,
    key: ReplayKey,
    single_batch: bool,
) -> Result<&'a (ReplayKey, Replay), String> {
    match state.as_mut() {
        Some((cached, replay)) if cached.same_reading(&key) => {
            if cached.tips != key.tips {
                replay.policy = writer_policy(git, root, &key)?;
                replay.repin(git, root, &key.tips)?;
                cached.tips = key.tips;
            }
        }
        _ => {
            let mut replay = Replay::new(git, root, &key.tips, key.scope.clone())?;
            replay.policy = writer_policy(git, root, &key)?;
            *state = Some((key, replay));
        }
    }
    let (key, replay) = state.as_mut().expect("replay initialized");
    loop {
        match replay.advance(git, root, |login| {
            key.enrolled.contains(&login.to_ascii_lowercase())
        }) {
            Ok(done) if done || single_batch => break,
            Ok(_) => {}
            Err(error) => {
                // Earlier windows of this chunk may already have contributed evidence.
                *state = None;
                return Err(error);
            }
        }
    }
    Ok(state.as_ref().expect("replay initialized"))
}

/// Read author events only from the pinned enrolled histories. A journal
/// carried on a tip, including a guessed writer binding, supplies no event.
pub(super) fn published_writer_bindings(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    tips: BTreeSet<String>,
    enrolled: BTreeSet<String>,
    origin: &ActivationOrigin,
    path: &str,
) -> Result<ClockLedger, String> {
    let scope = vec![path.to_owned()];
    let cache = replay_cache(root, Some((tip, &scope, tips.len() == 1)));
    let mut state = cache.lock().unwrap();
    let key = ReplayKey::new(tips, scope, enrolled, Some(origin), false);
    let (_, replay) = advance_replay(git, root, &mut state, key, true)?;
    let mut bindings = ClockLedger::new(path);
    if let Some(evidence) = replay.complete()?.get(path) {
        for (field, event) in &evidence.as_ref().map_err(Clone::clone)?.winners {
            bindings.stamp(field, event.entry.clone());
        }
    }
    Ok(bindings)
}

/// A historical blob is a source of winning values, not another live tip.
/// Its unclocked neighbours must not reappear just because we need one row.
fn historical_values<'a>(
    kind: crate::sync::merge_by_id::SharedFileKind,
    bytes: Cow<'a, [u8]>,
    ledger: &ClockLedger,
) -> Result<Cow<'a, [u8]>, String> {
    let text = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    let doc = parse(kind, text);
    let mut keep = Vec::new();
    let mut filtered = false;
    for (line, raw) in doc.lines.iter().zip(text.split_inclusive('\n')) {
        let key = match line {
            Line::Header { key, .. } => header_key(key),
            Line::Ent(i) => row_key(&doc.ents[*i].key),
            Line::Other(s) if !s.trim().is_empty() => prose_key(&value_hash(s.trim().as_bytes())),
            _ => {
                keep.push(raw);
                continue;
            }
        };
        if ledger.get(&key).is_some() {
            keep.push(raw);
        } else {
            filtered = true;
        }
    }
    if filtered {
        Ok(Cow::Owned(keep.concat().into_bytes()))
    } else {
        Ok(bytes)
    }
}

/// A read-only projection needs both halves of the winning decision, even
/// when neither would change on the owner branch. `None` in the map is a
/// hold, not absence. Never materialize a historic-only blob as a live file.
pub(super) struct PublishedFile {
    pub(super) clock: ClockEntry,
    pub(super) content: Option<(String, Vec<u8>)>,
    pub(super) introduction: Option<String>,
}

type PublishedFiles = BTreeMap<String, Option<PublishedFile>>;

/// Same evidence as `verify_snapshot`, but replay the union of the pinned
/// histories up front. A published manual edit can precede its clock repair;
/// requiring an empty repair plan on each tip would discard that edit.
pub(super) fn published_files(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    tips: BTreeSet<String>,
    mut scope: Vec<String>,
    enrolled: BTreeSet<String>,
    origin: &ActivationOrigin,
) -> Result<PublishedFiles, String> {
    scope.push(crate::sync::edit_clocks::CLOCKS_DIR.into());
    let mut files = BTreeMap::new();
    recovery_plan_with_files(
        git,
        root,
        dev,
        tips,
        scope,
        enrolled,
        true,
        super::unix_now(),
        Some(origin),
        origin.transition.is_some() || origin.independent(),
        false,
        false,
        None,
        None,
        Some(&mut files),
    )?;
    Ok(files)
}

fn recovery_plan(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    tips: BTreeSet<String>,
    scope: Vec<String>,
    enrolled: BTreeSet<String>,
    migrate: bool,
    now: i64,
    activation: Option<&ActivationOrigin>,
    allow_seed_suppression: bool,
    write_objects: bool,
    compact_output: bool,
    settle: Option<&str>,
    local_writer: Option<&OwnerPrimaries<'_>>,
) -> Result<HistoryPlan, String> {
    recovery_plan_with_files(
        git,
        root,
        dev,
        tips,
        scope,
        enrolled,
        migrate,
        now,
        activation,
        allow_seed_suppression,
        write_objects,
        compact_output,
        settle,
        local_writer,
        None,
    )
}

fn recovery_plan_with_files(
    git: &GitBinary,
    root: &Path,
    dev: &str,
    tips: BTreeSet<String>,
    scope: Vec<String>,
    enrolled: BTreeSet<String>,
    migrate: bool,
    now: i64,
    activation: Option<&ActivationOrigin>,
    allow_seed_suppression: bool,
    write_objects: bool,
    compact_output: bool,
    settle: Option<&str>,
    local_writer: Option<&OwnerPrimaries<'_>>,
    mut files: Option<&mut PublishedFiles>,
) -> Result<HistoryPlan, String> {
    let key = ReplayKey::new(tips, scope, enrolled, activation, compact_output);
    let cache = if write_objects {
        replay_cache(root, None)
    } else {
        checked_replay(root, dev, &key)
    };
    let mut state = cache.lock().unwrap();
    let (key, replay) = advance_replay(git, root, &mut state, key, write_objects)?;
    let paths = replay.complete()?;
    if let Some(files) = &mut files {
        files.extend(paths.keys().map(|path| (path.clone(), None)));
    }
    let task_closures = replay.apply_task_closures(git, root)?;
    let resolved = |path: &str| -> Result<&RecoveredPath, String> {
        match task_closures.get(path) {
            Some(evidence) => Ok(evidence),
            None => paths[path].as_ref().map_err(Clone::clone),
        }
    };
    let tips: Vec<_> = std::iter::once(dev)
        .chain(
            key.tips
                .iter()
                .map(String::as_str)
                .filter(|tip| *tip != dev),
        )
        .collect();
    if let Some(origin) = activation {
        for tip in &tips {
            origin.check_held_tip(git, root, None, tip)?;
        }
    }
    let trees = tips
        .iter()
        .map(|tip| super::ls_tree_with_modes(git, root, tip, &key.scope))
        .collect::<Result<Vec<_>, _>>()?;
    let origin_trees = activation
        .filter(|origin| !origin.independent())
        .map(|activation| {
            let dirs = [crate::sync::edit_clocks::CLOCKS_DIR.to_owned()];
            Ok::<_, String>((
                super::ls_tree_with_modes(git, root, &activation.parent, &dirs)?,
                super::ls_tree_with_modes(git, root, &activation.oid, &dirs)?,
            ))
        })
        .transpose()?;
    // The owner's commit that started the epoch carries its baseline.
    let restart = key.compact.as_ref().filter(|origin| origin.independent);
    let epoch = key
        .transition
        .as_deref()
        .or(restart.map(|origin| origin.oid.as_str()));
    let checkpoint = epoch
        .map(|rev| super::ls_tree_with_modes(git, root, rev, &key.scope))
        .transpose()?;
    let cutover = allow_seed_suppression && checkpoint.is_none();
    let compact = activation.is_some_and(ActivationOrigin::compact);
    let compact_output = compact_output || compact;
    let inventories = if compact_output && write_objects {
        tips.iter()
            .map(|tip| super::clock_inventory(git, root, tip))
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    let known_ledgers: BTreeSet<_> = paths
        .keys()
        .flat_map(|path| ledger_locations(path))
        .collect();
    let all_trees = trees
        .iter()
        .chain(
            origin_trees
                .iter()
                .flat_map(|(parent, owner)| [parent, owner]),
        )
        .chain(checkpoint.iter())
        .chain(inventories.iter());
    let mut journal_ids = BTreeSet::new();
    for tree in all_trees {
        for (path, (mode, oid)) in tree {
            if known_ledgers.contains(path) {
                if !matches!(mode.as_str(), "100644" | "100755") {
                    return Err(format!("{path}: not a regular ledger"));
                }
                journal_ids.insert(oid.as_str());
            }
        }
    }
    let journal_ids: Vec<_> = journal_ids.into_iter().collect();
    let journal_sizes = checked_journal_sizes(git, root, &journal_ids)?;
    let journals = load_sized_blobs(git, root, &journal_ids, &journal_sizes)?;
    let mut plan = HistoryPlan::default();
    if compact_output && write_objects {
        // A conversion covers the live namespace, including absent documents
        // with tombstones. Don't silently erase an unknown journal owner.
        let all_shared = super::shared_pathspec(super::Role::Main, "", true);
        let mut local_ledgers: BTreeMap<String, ClockLedger> = BTreeMap::new();
        for (index, tree) in inventories.iter().enumerate() {
            let mut inspect = |location: &str, oid: &str, bytes: &[u8]| {
                let ledger = ClockLedger::parse_at(bytes, location)?;
                if !known_ledgers.contains(location) {
                    if compact && super::req_lanes::historical_delta(&ledger.file, [location]) {
                        return Ok(());
                    }
                    // Read receipts had clocks once. Nothing consults such a
                    // journal any more, and no history can vouch for it.
                    if !compact
                        && path_in_specs(&ledger.file, &all_shared)
                        && !clocked_path(&ledger.file, &all_shared)
                    {
                        if index == 0 {
                            plan.changes.push(FileChange {
                                rel_path: location.into(),
                                content: None,
                            });
                        }
                        return Ok(());
                    }
                    if key.independent && !compact && settle.is_some() {
                        // A restart carries no unproved clock over.
                        if index == 0 {
                            plan.changes.push(FileChange {
                                rel_path: location.into(),
                                content: None,
                            });
                        }
                        return Ok(());
                    }
                    // The owner also stamped managed root files and private-to-owner
                    // rule files. Convert their metadata on the branch that already
                    // carries it, without sourcing or publishing document contents.
                    if activation.is_some()
                        && clocked_path(&ledger.file, &all_shared)
                        && !clocked_path(&ledger.file, &key.scope)
                    {
                        if (ledger.format == COMPACT_FORMAT_VERSION) != compact {
                            return Err(format!("{location}: wrong journal format for chronology"));
                        }
                        if index == 0 && !compact {
                            ledger.require_unfrozen(now)?;
                            let combined = local_ledgers
                                .entry(ledger.file.clone())
                                .or_insert_with(|| ClockLedger::new(&ledger.file));
                            *combined = combined.merge(&ledger);
                            plan.changes.push(FileChange {
                                rel_path: location.into(),
                                content: None,
                            });
                        }
                        return Ok(());
                    }
                }
                if !journals.contains_key(oid) {
                    return Err(format!(
                        "{location}: no proven document history for this journal"
                    ));
                }
                if !paths.contains_key(&ledger.file) {
                    return Err(format!(
                        "{location}: no proven document history for {}",
                        ledger.file
                    ));
                }
                if !compact && ledger.format == COMPACT_FORMAT_VERSION {
                    return Err(format!("{location}: compact journal before chronology 3"));
                }
                Ok(())
            };
            let mut extra = BTreeMap::<_, Vec<_>>::new();
            for (location, (_, oid)) in tree {
                if let Some(bytes) = journals.get(oid) {
                    inspect(location, oid, bytes)?;
                } else {
                    extra
                        .entry(oid.as_str())
                        .or_default()
                        .push(location.as_str());
                }
            }
            visit_journal_blobs(git, root, &extra, |location, oid, bytes| {
                inspect(location, oid, bytes)
            })?;
        }
        for (path, mut ledger) in local_ledgers {
            ledger.format = COMPACT_FORMAT_VERSION;
            plan.changes.push(FileChange {
                rel_path: compact_ledger_path(&path)?.into(),
                content: Some(FileContent::Bytes(ledger.serialize()?.into_bytes())),
            });
        }
    }
    let mut path_objects = BTreeMap::new();
    let mut path_errors = BTreeMap::new();
    for path in paths.keys() {
        let evidence = match resolved(path) {
            Ok(evidence) => evidence,
            Err(error) => {
                path_errors.insert(path.clone(), error);
                continue;
            }
        };
        if activation.is_some_and(|origin| origin.held.contains(path)) {
            continue;
        }
        let mut content_ids: BTreeSet<_> = evidence.value_blobs().collect();
        for (tip, tree) in tips
            .iter()
            .copied()
            .zip(&trees)
            .chain(epoch.zip(checkpoint.as_ref()))
        {
            if let Some((mode, oid)) = tree.get(path) {
                if !matches!(mode.as_str(), "100644" | "100755") {
                    path_errors.insert(
                        path.clone(),
                        format!("{path}: not regular content at {tip}"),
                    );
                    continue;
                }
                content_ids.insert(oid.as_str());
            }
        }
        path_objects.insert(path, content_ids);
    }
    let unique: Vec<_> = path_objects
        .values()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut sizes = BTreeMap::new();
    for batch in unique.chunks(1024) {
        sizes.extend(blob_sizes(git, root, batch)?);
    }
    let read_pair = |tree: &BTreeMap<String, (String, String)>, path: &str, compact: bool| {
        let read = |location: &str| {
            tree.get(location)
                .map(|(_, oid)| ClockLedger::parse_at(&journals[oid], location))
                .transpose()
        };
        if compact {
            read_compact(path, read)
        } else {
            let encoded = encoded_ledger_path(path).filter(|p| tree.contains_key(p));
            crate::sync::edit_clocks::read_pair(path, encoded.as_deref(), read)
        }
    };
    if !migrate {
        if let Some((clock, owners)) = super::legacy_clock_owners(paths.keys())
            .into_iter()
            .find(|(_, owners)| owners.len() > 1)
        {
            return Err(format!(
                "{clock}: cannot recover colliding legacy paths: {}",
                owners.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    let mut initial_req_disputes = BTreeMap::new();
    let reader = std::cell::RefCell::new(BlobReader::default());
    let mut project = |path: &str, contents: Option<&BTreeMap<String, Vec<u8>>>| {
        let evidence = resolved(path)?;
        let mut changes = Vec::new();
        let first_activation = activation.is_none() && !compact_output;
        // An epoch starting now adopts what the enrolled copies publish.
        let settles = settle.is_some() && (first_activation || cutover);
        // Later on, whatever no history proves keeps its published copy, the
        // owner's first: one such row used to stop the repository for good.
        // The same goes for an edit that reached the owner's branch and was
        // overruled there by a person's merge. An edit that has not reached it
        // is still decided by time. Every installation computes the same from
        // the same commits.
        let fallback = settle.is_some() && compact && !settles;
        let adopted = || {
            let mut order = vec![settle.expect("settling")];
            order.extend(
                key.tips
                    .iter()
                    .map(String::as_str)
                    .filter(|t| Some(*t) != settle),
            );
            order
                .into_iter()
                .filter_map(|tip| tips.iter().position(|t| *t == tip))
                .collect::<Vec<_>>()
        };
        let clock = if compact_output {
            compact_ledger_path(path)?
        } else {
            encoded_ledger_path(path)
                .filter(|_| migrate)
                .unwrap_or_else(|| ledger_path(path))
        };
        let mut ledgers = Vec::new();
        if let Some(checkpoint) = &checkpoint {
            ledgers.extend(read_pair(checkpoint, path, restart.is_some())?);
        }
        let mut oids = Vec::new();
        for tree in &trees {
            if checkpoint.is_none() && !cutover {
                ledgers.extend(read_pair(tree, path, compact)?);
            } else if settles && key.independent {
                // The old journals are neither evidence nor an obstacle.
            } else if key.independent && !compact {
                // Old journal bytes are diagnostics only. A tombstone with
                // no independent deletion evidence cannot move to v3.
                for location in ledger_locations(path) {
                    if let Some((_, oid)) = tree.get(&location) {
                        let old = ClockLedger::parse_at(&journals[oid], &location)?;
                        if old.file != path {
                            continue;
                        }
                        if let Some((key, _)) = old.entries.iter().find(|(key, entry)| {
                            entry.del
                                && !evidence.independent_values.contains(&(
                                    (*key).clone(),
                                    entry.h.clone(),
                                    true,
                                ))
                        }) {
                            return Err(format!("{path}: no independent deletion proof for {key}"));
                        }
                    }
                }
            } else if let Some(ledger) = if compact && write_objects {
                // A bypass may replay an old address, but it cannot supply
                // evidence for repair. Still quarantine current journals.
                tree.get(&clock)
                    .map(|(_, oid)| ClockLedger::parse_at(&journals[oid], &clock))
                    .transpose()?
                    .filter(|l| l.file == path && l.format == COMPACT_FORMAT_VERSION)
            } else {
                read_pair(tree, path, compact)?
            } {
                // Preserve the existing future quarantine, but never let
                // entries carried on a tip substitute for introduction proof.
                ledger.require_unfrozen(now)?;
            }
            oids.push(tree.get(path).map(|(_, oid)| oid.as_str()));
        }
        let mut seeds = BTreeMap::new();
        if let Some((activation, (parent_tree, owner_tree))) = activation.zip(origin_trees.as_ref())
        {
            let parent = read_pair(parent_tree, path, false)?;
            if let Some(activated) = read_pair(owner_tree, path, false)? {
                let empty = ClockLedger::new(path);
                seeds = activation_seeds(
                    parent.as_ref().unwrap_or(&empty),
                    &activated,
                    &activation.parent,
                    activation.activated_at,
                );
                if cutover {
                    let mut observations = ClockLedger::new(path);
                    for (key, entry) in &seeds {
                        observations.stamp(key, entry.clone());
                    }
                    ledgers.push(observations);
                }
            }
            if checkpoint.is_none() && !cutover {
                ledgers.extend(parent);
            }
        }
        let load = |oid: &str| match contents {
            Some(contents) => Ok(Cow::Borrowed(contents[oid].as_slice())),
            None => reader.borrow_mut().read(git, root, oid).map(Cow::Owned),
        };
        // T-000348: a file published without its journal has no evidence either.
        // While every copy agrees there is nothing to lose, so it starts the
        // same way instead of stopping the whole repository.
        let unproven = (checkpoint.is_some() || cutover) && !settles;
        if (first_activation || (unproven && compact))
            && uses_whole_file_clock(path)
            && evidence.winners.is_empty()
            && ledgers.iter().all(|l| l.entries.is_empty())
        {
            let first = if fallback {
                adopted().into_iter().find_map(|i| oids[i])
            } else {
                oids.iter().flatten().copied().next()
            };
            if let Some(oid) = &first {
                let mut removals = BTreeMap::new();
                let disagreement = || {
                    if unproven {
                        no_proof(path)
                    } else {
                        format!("{path}: enrolled branches disagree on the initial file")
                    }
                };
                for (tip, observed) in tips.iter().zip(&oids) {
                    if observed.as_ref() == Some(oid) {
                        continue;
                    }
                    if observed.is_some() {
                        if settle.is_some() {
                            continue;
                        }
                        return Err(disagreement());
                    }
                    // A newly enrolled branch may never have received this file.
                    // A previously present file that disappeared is ambiguous.
                    let latest = super::git_bytes(
                        git,
                        root,
                        &[
                            "--no-replace-objects",
                            "--literal-pathspecs",
                            "log",
                            "-1",
                            "--full-history",
                            "--format=%H",
                            tip,
                        ],
                        &[path.to_owned()],
                    )?;
                    if latest.is_empty() {
                        continue;
                    }
                    let removal = text(&latest)?.trim();
                    let exact_unproven_removal = initial_req_triplet(path).is_some()
                        && replay.history.iter().any(|commit| {
                            commit.oid == removal
                                && commit.parents.len() == 1
                                && commit.subject == "chore(sdh-sync): sync shared files"
                                && commit.author_name == super::SDH_COMMIT_NAME.as_bytes()
                                && commit.author_email == super::SDH_COMMIT_EMAIL.as_bytes()
                                && key
                                    .enrolled
                                    .contains(&commit.participant.to_ascii_lowercase())
                                && commit.changes.get(path).is_some_and(|change| {
                                    change.after.is_none()
                                        && change.before.as_ref().is_some_and(|before| {
                                            matches!(before.mode.as_str(), "100644" | "100755")
                                                && before.oid == *oid
                                        })
                                })
                        });
                    if unproven || !exact_unproven_removal {
                        if settle.is_some() {
                            continue;
                        }
                        return Err(disagreement());
                    }
                    removals.insert((*tip).to_string(), removal.to_owned());
                }
                if !removals.is_empty() {
                    initial_req_disputes.insert(
                        path.to_owned(),
                        InitialReqDispute {
                            retained_blob: (*oid).to_owned(),
                            removals,
                        },
                    );
                    return Ok(changes);
                }
                // A previously replicated file can have no author event in this repo.
                // Its agreed initial bytes precede every real edit, including delayed edits.
                let mut baseline = ClockLedger::new(path);
                baseline.stamp(
                    FILE_KEY,
                    ClockEntry {
                        h: value_hash(&load(oid)?),
                        t: i64::MIN,
                        src: "initial".into(),
                        del: false,
                    },
                );
                ledgers.push(baseline);
            }
        }
        if ledgers.is_empty()
            && evidence.winners.is_empty()
            && !((settles || fallback) && oids.iter().any(Option::is_some))
        {
            if (checkpoint.is_some() || cutover) && oids.iter().any(Option::is_some) {
                return Err(no_proof(path));
            }
            return Ok(changes);
        }
        let mut union = evidence.select(
            path,
            &ledgers,
            &seeds,
            allow_seed_suppression,
            now,
            |a, b| replay.is_ancestor(git, root, a, b),
        )?;
        if compact_output {
            union.format = COMPACT_FORMAT_VERSION;
        }
        if key.independent && !compact && !settles {
            for (tip, oid) in tips.iter().zip(&oids) {
                let Some(oid) = oid else { continue };
                let value = load(oid)?;
                let observed = committed_edit_delta(path, None, Some(&value), (b"", b""), 0)?;
                if let Some((key, _)) = observed.entries.iter().find(|(key, entry)| {
                    key.as_str() != STRUCTURE_KEY
                        && !evidence.independent_values.contains(&(
                            (*key).clone(),
                            entry.h.clone(),
                            entry.del,
                        ))
                }) {
                    return Err(format!(
                        "{tip}:{path}: no independent value proof for {key}"
                    ));
                }
            }
        }
        let current = oids[0].map(load).transpose()?;
        let candidates = oids
            .iter()
            .flatten()
            .copied()
            .chain(
                checkpoint
                    .as_ref()
                    .and_then(|tree| tree.get(path))
                    .map(|(_, oid)| oid.as_str()),
            )
            .chain(evidence.value_blobs())
            .collect::<BTreeSet<_>>();
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|oid| settles || Some(*oid) != oids[0])
            .collect();
        let current = current.as_deref();
        if first_activation && uses_whole_file_clock(path) {
            let values = current
                .map(|bytes| Ok(Cow::Borrowed(bytes)))
                .into_iter()
                .chain(candidates.iter().map(|oid| load(oid)));
            if let Some(hash) = initial_text_binding(root, path, union.get(FILE_KEY), values)? {
                union
                    .entries
                    .get_mut(FILE_KEY)
                    .expect("translated existing stamp")
                    .h = hash;
            }
        }
        let published = if settles || fallback {
            adopted()
                .into_iter()
                .map(|i| oids[i].map(load).transpose())
                .collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        // Every branch starts the epoch from the same layout.
        let base = match published.iter().flatten().next() {
            Some(bytes) if settles && kind_for_path(path).is_some() => Some(bytes.as_ref()),
            _ => current,
        };
        let project_union = |union: &ClockLedger, checked: bool| {
            let baseline = ledgers.first().filter(|_| checkpoint.is_some());
            let needed = needed_blobs(path, evidence, base, union, baseline, now)?;
            let needed = candidates.iter().filter(|oid| {
                let listed = needed.as_ref().is_none_or(|needed| needed.contains(**oid));
                listed || oids.contains(&Some(**oid))
            });
            let alternatives = needed.map(|oid| {
                let bytes = load(oid)?;
                match kind_for_path(path) {
                    Some(kind) if !oids.contains(&Some(*oid)) => {
                        historical_values(kind, bytes, union)
                    }
                    _ => Ok(bytes),
                }
            });
            if checked {
                evidence.project_recovered(path, base, alternatives, union, now)
            } else {
                evidence.compose(path, base, alternatives, union, now)
            }
        };
        let copies = || {
            let copies = published.iter().flatten();
            copies
                .map(|bytes| committed_edit_delta(path, None, Some(bytes), (b"", b""), 0))
                .collect::<Result<Vec<_>, _>>()
        };
        if settles {
            adopt_published(path, &mut union, &copies()?);
        }
        if fallback && kind_for_path(path).is_some() {
            let merges: Vec<_> = replay.merges_of(path).collect();
            let (first, others) = published.split_first().ok_or("no published copy")?;
            if let Some(first) = first.as_deref().filter(|_| !merges.is_empty()) {
                let owner = tips[adopted()[0]];
                let show = |bytes| committed_edit_delta(path, None, Some(bytes), (b"", b""), 0);
                let copy = show(first)?;
                let others = others.iter().flatten().map(|bytes| show(bytes));
                let others = others.collect::<Result<Vec<_>, _>>()?;
                let overruled = |key: &str, entry: &ClockEntry| -> Result<bool, String> {
                    let event = evidence.winners.get(key).filter(|e| e.entry == *entry);
                    let Some(edit) = event.map(|e| e.commit.as_str()).or(epoch) else {
                        return Ok(false);
                    };
                    // What a merge wrote counts while somebody still shows it:
                    // old installations removed such rows without a trace.
                    let shown = carries(&copy, key, entry)
                        || others.iter().any(|copy| carries(copy, key, entry));
                    if merges.contains(&edit) && !shown {
                        return Ok(true);
                    }
                    for merge in &merges {
                        if *merge != edit
                            && replay.is_ancestor(git, root, edit, merge)?
                            && replay.is_ancestor(git, root, merge, owner)?
                        {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                };
                let mut names = BTreeSet::new();
                for (key, entry) in &union.entries {
                    // A deleted row can keep its last field stamps.
                    let name = key_group(key);
                    let deleted = union.get(name).is_some_and(|row| row.del) && !entry.del;
                    // Nobody removed it and somebody still has it: a record
                    // that a merge dropped comes back instead of being erased.
                    let lost = name.starts_with("r:")
                        && copy.get(name).is_none()
                        && others.iter().any(|copy| copy.get(name).is_some());
                    if !(deleted || lost)
                        && !carries(&copy, key, entry)
                        && !names.contains(key_group(key))
                        && overruled(key, entry)?
                    {
                        names.insert(key_group(key).to_owned());
                    }
                }
                for name in names {
                    settle_group(&mut union, &name, std::slice::from_ref(&copy));
                }
            }
        }
        let project_settled = |union: &mut ClockLedger| match project_union(union, true) {
            Err(_) if settles || fallback => {
                settle_published(path, union, &published, &copies()?, now, |ledger| {
                    project_union(ledger, false)
                })
            }
            result => result,
        };
        let mut paired = project_settled(&mut union)?;
        if fallback && kind_for_path(path).is_some() {
            let missing = unstamped(path, paired.as_deref(), &union)?;
            if !missing.is_empty() {
                let copies = copies()?;
                for name in &missing {
                    settle_group(&mut union, name, &copies);
                    if union.get(name).is_none() {
                        union.stamp(name, settled(String::new(), i64::MIN));
                    }
                }
                paired = project_settled(&mut union)?;
            }
        }
        // Old detached deliveries could retain a writer binding to a private
        // parent. A unanimous published value with a newer matching claim
        // must survive until its introduction can be proved. The claim itself
        // cannot supply that proof or authorize a new clock.
        if cutover
            && activation.is_some_and(|origin| !origin.independent())
            && oids.iter().all(|oid| *oid == oids[0])
            && paired.as_deref() != current
        {
            let conflicts = committed_edit_delta(path, paired.as_deref(), current, (b"", b""), 0)?;
            let published = trees
                .iter()
                .map(|tree| read_pair(tree, path, false))
                .collect::<Result<Vec<_>, _>>()?;
            let mut witnessed = BTreeMap::new();
            let mut restored = false;
            for (field, value) in &conflicts.entries {
                let Some(claim) = published[0].as_ref().and_then(|ledger| ledger.get(field)) else {
                    continue;
                };
                if claim.src.starts_with("w:")
                    && claim.h == value.h
                    && claim.del == value.del
                    && seeds.get(field) != Some(claim)
                    && union
                        .get(field)
                        .is_none_or(|old| pick_winner(old, claim) == claim)
                    && published.iter().all(|ledger| {
                        ledger.as_ref().and_then(|ledger| ledger.get(field)) == Some(claim)
                    })
                {
                    let mut proved = false;
                    for candidate in local_writer
                        .map(|witness| witness())
                        .transpose()?
                        .flatten()
                        .into_iter()
                        .flat_map(|parked| &parked.primaries)
                    {
                        if !candidate.paths.iter().any(|changed| changed == path)
                            || super::stamp_src_marker(&candidate.parent, path) != claim.src
                        {
                            continue;
                        }
                        let entries = match witnessed.entry(&candidate.tip) {
                            std::collections::btree_map::Entry::Occupied(slot) => slot.into_mut(),
                            std::collections::btree_map::Entry::Vacant(slot) => {
                                if super::protocol_blob(git, root, &candidate.parent)? != key.marker
                                {
                                    continue;
                                }
                                slot.insert(candidate.introductions(git, root, path, &claim.src)?)
                            }
                        };
                        if entries.get(field) == Some(claim) {
                            proved = true;
                            restored |= union.stamp(field, claim.clone());
                            break;
                        }
                    }
                    if !proved && settles {
                        let mut adopted = claim.clone();
                        adopted.src = "initial".into();
                        restored |= union.stamp(field, adopted);
                        continue;
                    }
                    if !proved {
                        return Err(format!(
                            "{path}: missing writer introduction for agreed field {field}"
                        ));
                    }
                }
            }
            if restored {
                paired = project_union(&union, true)?;
            }
        }
        if let Some(bytes) = paired
            .as_deref()
            .filter(|_| (checkpoint.is_some() || cutover) && kind_for_path(path).is_some())
        {
            if let Some(key) = unstamped(path, Some(bytes), &union)?.first() {
                return Err(format!(
                    "{path}: no proven clock for {key} at {}; run SDH sync",
                    tips[0]
                ));
            }
        }
        if let Some(files) = &mut files {
            let winner = union.get(FILE_KEY).ok_or("missing file clock")?;
            for tree in &trees {
                if let Some(ledger) = read_pair(tree, path, compact)? {
                    if ledger.get(FILE_KEY).is_some_and(|entry| {
                        !winner.same_decision(entry) && pick_winner(winner, entry) != winner
                    }) {
                        return Err(format!("{path}: unproven newer published clock"));
                    }
                }
            }
            let introduction = evidence
                .winners
                .get(FILE_KEY)
                .filter(|event| event.entry == *winner)
                .map(|event| event.commit.clone());
            let content = match paired {
                Some(bytes) => {
                    let mut live = None;
                    for oid in oids.iter().flatten() {
                        if load(oid)?.as_ref() == bytes {
                            live = Some((*oid).to_owned());
                            break;
                        }
                    }
                    Some((live.ok_or("winning blob is not published")?, bytes))
                }
                None if winner.del && winner.h.is_empty() && introduction.is_some() => None,
                None => return Err(format!("{path}: missing deletion evidence")),
            };
            files.insert(
                path.to_owned(),
                Some(PublishedFile {
                    clock: winner.clone(),
                    content,
                    introduction,
                }),
            );
            return Ok(changes);
        }
        if compact_output && write_objects {
            for old in ledger_locations(path).filter(|old| old != &clock) {
                if trees[0].get(&old).is_some_and(|(_, oid)| {
                    ClockLedger::parse_at(&journals[oid], &old)
                        .is_ok_and(|ledger| ledger.file == path)
                }) {
                    changes.push(FileChange {
                        rel_path: old.into(),
                        content: None,
                    });
                }
            }
        } else if allow_seed_suppression || first_activation {
            let legacy = ledger_path(path);
            if legacy != clock
                && trees[0].get(&legacy).is_some_and(|(_, oid)| {
                    ClockLedger::parse_at(&journals[oid], &legacy)
                        .is_ok_and(|ledger| ledger.file == path)
                })
            {
                changes.push(FileChange {
                    rel_path: legacy.into(),
                    content: None,
                });
            }
        }
        if paired.as_deref() != current {
            changes.push(FileChange {
                rel_path: path.into(),
                content: paired.map(FileContent::Bytes),
            });
        }
        let serialized = union.serialize()?.into_bytes();
        // First activation needs the full ledger set to preclude fallback
        // seeding. Later repairs only publish actual changes.
        let unchanged = if write_objects {
            trees[0]
                .get(&clock)
                .map(|(_, oid)| journals[oid].as_slice())
                == Some(serialized.as_slice())
        } else {
            read_pair(&trees[0], path, compact)?
                .is_some_and(|existing| existing.entries == union.entries)
        };
        if activation.is_none() || !unchanged {
            changes.push(FileChange {
                rel_path: clock.into(),
                content: Some(FileContent::Bytes(serialized)),
            });
        }
        Ok(changes)
    };
    // The plan's bytes are committed content already: no filters, and the mode
    // of the published file.
    let store = |changes: &mut [FileChange]| {
        if !write_objects {
            return Ok(());
        }
        store_committed(git, root, changes, |path| {
            if path.starts_with(crate::sync::edit_clocks::CLOCKS_DIR) {
                return "100644";
            }
            trees
                .iter()
                .find_map(|tree| tree.get(path))
                .map_or("100644", |(mode, _)| mode)
        })
    };
    // Bound resident content by the projection window, not repository size.
    // All windows contribute to the same plan before any refs can move.
    let mut window: Vec<&String> = Vec::new();
    let mut objects = BTreeSet::new();
    let mut bytes = 0;
    let mut oversized = Vec::new();
    let mut flush = |window: &mut Vec<&String>, objects: &mut BTreeSet<&str>| {
        let oids: Vec<_> = std::mem::take(objects).into_iter().collect();
        let contents = load_sized_blobs(git, root, &oids, &sizes)?;
        for path in window.drain(..) {
            plan.add(path, project(path, Some(&contents)));
        }
        store(&mut plan.changes)
    };
    for (path, ids) in &path_objects {
        if path_errors.contains_key(*path) {
            continue;
        }
        let missing_bytes = ids
            .difference(&objects)
            .map(|oid| sizes[oid])
            .sum::<usize>();
        if bytes + missing_bytes > MAX_BATCH_BYTES {
            flush(&mut window, &mut objects)?;
            bytes = 0;
        }
        let additional = ids
            .difference(&objects)
            .map(|oid| sizes[oid])
            .sum::<usize>();
        if additional > MAX_BATCH_BYTES {
            oversized.push(*path);
            continue;
        }
        bytes += additional;
        objects.extend(ids.iter().copied());
        window.push(path);
    }
    flush(&mut window, &mut objects)?;
    for path in oversized {
        plan.add(path, project(path, None));
        store(&mut plan.changes)?;
    }
    for (path, error) in path_errors {
        plan.add(&path, Err(error));
    }
    if !initial_req_disputes.is_empty() {
        let held = req_hold_paths(initial_req_disputes.keys())?;
        // A journal can carry a decision, or alias a different document
        // under the legacy addressing scheme. Neither is a transport-only gap.
        require_unclocked_triplets(&held, &trees)?;
        plan.changes
            .retain(|change| !held.contains(change.rel_path.to_string_lossy().as_ref()));
        plan.initial_req_disputes = initial_req_disputes;
    }
    Ok(plan)
}

/// The evidence is based on Git blob bytes, not checkout bytes. Do not run
/// the caller's worktree clean filters over a projected content/clock pair.
/// `committed_bytes` for every change that still holds bytes, in one process.
fn store_committed<'a>(
    git: &GitBinary,
    root: &Path,
    changes: &mut [FileChange],
    mode: impl Fn(&str) -> &'a str,
) -> Result<(), String> {
    let mut pending: Vec<_> = changes
        .iter_mut()
        .filter(|change| matches!(change.content, Some(FileContent::Bytes(_))))
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let dir = tempfile::tempdir().map_err(|e| format!("projected shared blobs: {e}"))?;
    let mut list = String::new();
    for (index, change) in pending.iter().enumerate() {
        let Some(FileContent::Bytes(bytes)) = &change.content else {
            unreachable!("filtered above")
        };
        let file = dir.path().join(index.to_string());
        std::fs::write(&file, bytes).map_err(|e| format!("projected shared blobs: {e}"))?;
        let file = file.to_str().ok_or("temporary folder is not UTF-8")?;
        list.push_str(file);
        list.push('\n');
    }
    let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
    let out = super::run_with_stdin(git, root, &args, list.into_bytes())?;
    let shas: Vec<_> = text(&out.stdout)?.lines().collect();
    if !out.status.success() || shas.len() != pending.len() || !shas.iter().all(|s| is_oid(s)) {
        return Err("could not store the projected shared blobs".into());
    }
    for (change, sha) in pending.iter_mut().zip(shas) {
        let path = change.rel_path.to_string_lossy().replace('\\', "/");
        change.content = Some(FileContent::Blob {
            sha: sha.into(),
            mode: mode(&path).into(),
        });
    }
    Ok(())
}

pub(super) fn committed_bytes(
    git: &GitBinary,
    root: &Path,
    bytes: Vec<u8>,
    mode: &str,
) -> Result<FileContent, String> {
    let out = super::run_with_stdin(git, root, &["hash-object", "-w", "--stdin"], bytes)?;
    let sha = text(&out.stdout)?.trim();
    if !out.status.success() || !is_oid(sha) {
        return Err("could not store the projected shared blob".into());
    }
    Ok(FileContent::Blob {
        sha: sha.into(),
        mode: mode.into(),
    })
}

impl HistoryCommit {
    fn touched(&self) -> impl Iterator<Item = &String> {
        let resolved = self
            .merged
            .keys()
            .filter(|path| self.resolved(path).is_some());
        self.changes.keys().chain(resolved)
    }

    /// A file a person left different from every parent of the merge.
    fn resolved(&self, path: &str) -> Option<&Merged> {
        self.merged.get(path).filter(|merged| {
            merged.before.len() == self.parents.len()
                && merged.regular()
                && !self.is_service_author()
        })
    }

    /// What the author of a merge wrote while resolving it (T-000364): a value
    /// no parent has, or the removal of one that every parent has. A value taken
    /// from a parent keeps the time it was written there.
    fn resolution_events(
        &self,
        path: &str,
        blobs: &BTreeMap<String, Vec<u8>>,
    ) -> Result<PathEdits, String> {
        let mut edits = PathEdits::default();
        let Some(merged) = self.resolved(path) else {
            return Ok(edits);
        };
        let get = |blob: &Option<GitBlob>| -> Result<Option<&[u8]>, String> {
            let Some(blob) = blob else { return Ok(None) };
            let bytes = blobs.get(&blob.oid).map(Vec::as_slice);
            bytes
                .map(Some)
                .ok_or_else(|| format!("{path}: historic blob {} is unavailable", blob.oid))
        };
        let after = get(&merged.after)?;
        let mut written: Option<BTreeMap<String, ClockEntry>> = None;
        let mut appeared = BTreeSet::new();
        for before in &merged.before {
            let author = (self.author_name.as_slice(), self.author_email.as_slice());
            let delta = committed_edit_delta(path, get(before)?, after, author, self.author_time)?;
            let fields = delta.entries.keys().filter_map(|key| row_of_field(key));
            let fields: BTreeSet<_> = fields.map(str::to_owned).collect();
            // The row as a whole is new text next to this parent.
            let rows = delta.entries.keys().filter(|key| key.starts_with("r:"));
            appeared.extend(rows.filter(|row| !fields.contains(*row)).cloned());
            written = Some(match written {
                None => delta.entries,
                Some(mut known) => {
                    known.retain(|key, entry| delta.get(key) == Some(entry));
                    known
                }
            });
        }
        let mut written = written.unwrap_or_default();
        // Two sides that both add rows always give an order of their own, and a
        // row put together from the fields of its parents is no new text.
        written.remove(STRUCTURE_KEY);
        let fields = written.keys().filter_map(|key| row_of_field(key));
        let edited: BTreeSet<_> = fields.map(str::to_owned).collect();
        written.retain(|key, entry| {
            entry.del
                || !key.starts_with("r:")
                || row_of_field(key).is_some()
                || edited.contains(key)
                || appeared.contains(key)
        });
        for (key, entry) in written {
            let event = EditEvent {
                entry,
                commit: self.oid.clone(),
                value_blob: merged.after.as_ref().map(|blob| blob.oid.clone()),
            };
            edits.keys.insert(key, event);
        }
        Ok(edits)
    }

    pub(super) fn edit_delta(
        &self,
        path: &str,
        blobs: &BTreeMap<String, Vec<u8>>,
    ) -> Result<ClockLedger, String> {
        if self.parents.len() > 1 {
            return Err(format!("{}: merge is not an edit event", self.oid));
        }
        let Some((before, after)) = self.changed_bytes(path, blobs)? else {
            return Ok(ClockLedger::new(path));
        };
        committed_edit_delta(
            path,
            before,
            after,
            (&self.author_name, &self.author_email),
            self.author_time,
        )
    }

    fn changed_bytes<'a>(
        &self,
        path: &str,
        blobs: &'a BTreeMap<String, Vec<u8>>,
    ) -> Result<Option<(Option<&'a [u8]>, Option<&'a [u8]>)>, String> {
        let Some(change) = self.changes.get(path) else {
            return Ok(None);
        };
        let get = |blob: &Option<GitBlob>| -> Result<Option<&'a [u8]>, String> {
            blob.as_ref()
                .map(|b| {
                    if !matches!(b.mode.as_str(), "100644" | "100755") {
                        return Err(format!("{path}: non-regular historic path at {}", self.oid));
                    }
                    blobs
                        .get(&b.oid)
                        .map(Vec::as_slice)
                        .ok_or_else(|| format!("{path}: historic blob {} is unavailable", b.oid))
                })
                .transpose()
        };
        Ok(Some((get(&change.before)?, get(&change.after)?)))
    }

    fn legacy_api_import(&self) -> bool {
        self.parents.len() == 1
            && self.author_name == super::SDH_COMMIT_NAME.as_bytes()
            && self.author_email == super::SDH_COMMIT_EMAIL.as_bytes()
            && self.subject == "chore(sdh-sync): sync cross-repo files"
            && self.participant.is_empty()
            && self.changes.keys().any(|p| p.starts_with("docs/my_api/"))
            && self.changes.iter().all(|(p, c)| {
                (p.starts_with("docs/my_api/")
                    || p.starts_with("docs/server-api/")
                    || p.starts_with("docs/microservice-api/"))
                    && p.ends_with(".md")
                    && c.after.as_ref().is_some_and(|b| b.mode == "100644")
            })
    }

    fn ordinary_transport(&self) -> bool {
        self.parents.len() == 1
            && self.author_name == super::SDH_COMMIT_NAME.as_bytes()
            && self.author_email == super::SDH_COMMIT_EMAIL.as_bytes()
            && self.subject == "chore(sdh-sync): sync cross-repo files"
            && self.participant.is_empty()
            && self.changes.iter().all(|(changed, change)| {
                super::CROSS_REPO_DIRS.iter().any(|dir| {
                    changed
                        .strip_prefix(dir)
                        .is_some_and(|rest| rest.starts_with('/'))
                }) || super::MANAGED_ROOT_FILES.contains(&changed.as_str())
                    || (super::is_excluded_file(changed) && change.after.is_none())
            })
    }

    /// The identity decides, not the message: a person can copy the sync
    /// subject and trailer into an ordinary commit (T-000348).
    pub(super) fn is_service_author(&self) -> bool {
        self.author_name == super::SDH_COMMIT_NAME.as_bytes()
            || self.author_email == super::SDH_COMMIT_EMAIL.as_bytes()
    }

    /// Only the introduction of a stamp in the same commit can cover the
    /// corresponding edit. A matching entry carried from the parent is not
    /// proof of a second A -> B -> A edit.
    fn introduced_stamps(
        &self,
        path: &str,
        blobs: &BTreeMap<String, Vec<u8>>,
        patched: bool,
        compact: bool,
    ) -> Result<BTreeMap<String, ClockEntry>, String> {
        let mut stamps = BTreeMap::new();
        let Some(parent) = self.parents.first() else {
            return Ok(stamps);
        };
        let mut provenance = super::stamp_src_marker(parent, path);
        if patched {
            provenance.insert(1, '2');
        }
        let locations: Vec<_> = if compact {
            vec![compact_ledger_path(path)?]
        } else {
            std::iter::once(ledger_path(path))
                .chain(encoded_ledger_path(path))
                .collect()
        };
        for location in locations {
            let Some(change) = self.changes.get(&location) else {
                continue;
            };
            let load = |b: &Option<GitBlob>| -> Result<Option<ClockLedger>, String> {
                b.as_ref()
                    .map(|b| {
                        let bytes = blobs
                            .get(&b.oid)
                            .ok_or_else(|| format!("{location}: missing historic ledger blob"))?;
                        ClockLedger::parse_at(bytes, &location)
                    })
                    .transpose()
            };
            let before = load(&change.before)?;
            let Some(after) = load(&change.after)? else {
                continue;
            };
            if after.file != path || (after.format == COMPACT_FORMAT_VERSION) != compact {
                continue;
            }
            for (key, entry) in after.entries {
                let carried = before
                    .as_ref()
                    .filter(|b| b.file == path)
                    .and_then(|b| b.get(&key))
                    == Some(&entry);
                let source_matches = entry.src == provenance;
                if !carried && source_matches {
                    if stamps.get(&key).is_some_and(|prior| *prior != entry) {
                        return Err(format!("{location}: inconsistent introduction of {key}"));
                    }
                    stamps.insert(key, entry);
                }
            }
        }
        Ok(stamps)
    }

    fn events(
        &self,
        git: &GitBinary,
        root: &Path,
        path: &str,
        blobs: &BTreeMap<String, Vec<u8>>,
        enrolled: impl Fn(&str) -> bool,
        policy: Option<&WriterPolicy>,
        recovered: &RecoveredPath,
    ) -> Result<PathEdits, String> {
        if self.parents.len() > 1 {
            return self.resolution_events(path, blobs);
        }
        if !self.changes.contains_key(path) {
            return Ok(PathEdits::default());
        }
        let service = self.is_service_author();
        if service {
            if self.author_name != super::SDH_COMMIT_NAME.as_bytes()
                || self.author_email != super::SDH_COMMIT_EMAIL.as_bytes()
                || self.parents.len() != 1
            {
                return Err(format!("{path}: ambiguous SDH commit {}", self.oid));
            }
            // Ordinary repositories can publish cross-repo folders before
            // sharing is enabled. This older transport has no login trailer.
            if self.ordinary_transport() {
                return Ok(PathEdits::default());
            }
            // Only a pre-sharing API *copy* is transport. Never grant the
            // mixed commit authorship, or extend the writer's file scope.
            if self.legacy_api_import()
                && (path.starts_with("docs/server-api/")
                    || path.starts_with("docs/microservice-api/"))
                && predates_sharing(git, root, &self.oid)?
            {
                return Ok(PathEdits::default());
            }
            // An additive delivery has no edit time or closure authority.
            // Initial projection still checks agreement across all copies.
            if self.subject.starts_with("chore(sdh-sync): deliver ")
                && enrolled(&self.participant)
                && self.changes.iter().all(|(p, c)| {
                    p.starts_with("docs/InOutBox/inbox/")
                        && initial_req_triplet(p).is_some()
                        && c.before.is_none()
                        && c.after.as_ref().is_some_and(|b| b.mode == "100644")
                })
                && super::protocol_blob(git, root, &self.parents[0])?.is_none()
            {
                return Ok(PathEdits::default());
            }
            if !enrolled(&self.participant)
                || !matches!(
                    self.subject.as_str(),
                    "chore(sdh-sync): sync shared files"
                        | super::ACTIVATION_SUBJECT
                        | super::HISTORY_REPAIR_SUBJECT
                        | super::req_lanes::SUBJECT
                        | COMPACT_SUBJECT
                        | COMPACT_RECOVERY_SUBJECT
                )
            {
                return Err(format!("{path}: ambiguous SDH commit {}", self.oid));
            }
            let allowed = super::sdh_commit_paths(super::Role::Main, "", true);
            if if self.subject == super::req_lanes::SUBJECT {
                !super::req_lanes::historical_delta(path, self.changes.keys())
            } else {
                self.changes
                    .keys()
                    .any(|changed| !path_in_specs(changed, &allowed))
            } {
                return Err(format!(
                    "{path}: SDH commit {} has a change outside shared scope",
                    self.oid
                ));
            }
            if !matches!(
                self.subject.as_str(),
                "chore(sdh-sync): sync shared files" | super::req_lanes::SUBJECT
            ) {
                return Ok(PathEdits::default());
            }
        }
        let delta = self.edit_delta(path, blobs)?;
        let introductions = if service {
            let patched = policy.is_some_and(|policy| !policy.legacy.contains(&self.oid));
            let compact = policy
                .and_then(|p| p.compact.as_ref())
                .filter(|p| p.epoch.contains(&self.parents[0]));
            if compact.is_none() && policy.is_some_and(|policy| policy.independent) {
                return Ok(PathEdits::default());
            }
            let stamps = self.introduced_stamps(path, blobs, patched, compact.is_some())?;
            if let Some(policy) = policy.filter(|_| patched && !stamps.is_empty()) {
                let expected = compact
                    .map(|p| p.marker.as_str())
                    .or(policy.marker.as_deref());
                if super::protocol_blob(git, root, &self.parents[0])?.as_deref() != expected {
                    return Err(format!(
                        "{path}: writer {} has no verified parent in its chronology epoch",
                        self.oid
                    ));
                }
            }
            stamps
        } else {
            BTreeMap::new()
        };
        let mut events = BTreeMap::new();
        for (key, entry) in delta.entries {
            let bound = introductions
                .get(&key)
                .filter(|s| s.h == entry.h && s.del == entry.del);
            let source = if service {
                // An unstamped SDH delta is transport; never mint time for it.
                let Some(bound) = bound else { continue };
                bound.clone()
            } else {
                entry
            };
            events.insert(
                key,
                EditEvent {
                    value_blob: self.changes[path].after.as_ref().map(|b| b.oid.clone()),
                    entry: source,
                    commit: self.oid.clone(),
                },
            );
        }
        // A move across prose anchors may leave the wire skeleton unchanged.
        // Only actual manual deltas can supply that extra evidence; transport
        // still requires an introduced structure stamp.
        let mut occurrences = Vec::new();
        let mut occurrence_event = None;
        if !service || events.contains_key(STRUCTURE_KEY) {
            if let Some(kind) = kind_for_path(path) {
                let (before, after) = self.changed_bytes(path, blobs)?.expect("changed path");
                let document = |value: Option<&[u8]>| {
                    std::str::from_utf8(value.unwrap_or_default())
                        .map(|s| parse(kind, s))
                        .map_err(|e| format!("{path}: {e}"))
                };
                occurrences = heading_occurrences::delta(
                    &document(before)?,
                    &document(after)?,
                    |section, text| {
                        recovered
                            .occurrences
                            .keys()
                            .any(|slot| slot.has_title(section, text))
                    },
                )
                .map_err(|e| format!("{path} at {}: {e}", self.oid))?;
                if !occurrences.is_empty() && !events.contains_key(STRUCTURE_KEY) {
                    let hash = value_hash(after.unwrap_or_default());
                    occurrence_event = Some(EditEvent {
                        entry: ClockEntry {
                            h: hash.clone(),
                            t: self.author_time,
                            src: format!("m:occurrence:{hash}"),
                            del: false,
                        },
                        value_blob: self.changes[path].after.as_ref().map(|b| b.oid.clone()),
                        commit: self.oid.clone(),
                    });
                }
            }
        }
        Ok(PathEdits {
            keys: events,
            occurrences,
            occurrence_event,
        })
    }
}

pub(super) fn scan(
    git: &GitBinary,
    root: &Path,
    tips: &BTreeSet<String>,
    paths: &[String],
) -> Result<Vec<HistoryCommit>, String> {
    scan_with_lineage(git, root, tips, paths, "off")
}

/// For attribution of a sender's marker, merge changes themselves can
/// invalidate the previous body even though merges never author markers.
pub(super) fn scan_first_parent(
    git: &GitBinary,
    root: &Path,
    tip: &str,
    paths: &[String],
) -> Result<Vec<HistoryCommit>, String> {
    scan_with_lineage(
        git,
        root,
        &BTreeSet::from([tip.to_owned()]),
        paths,
        "first-parent",
    )
}

/// Candidate edited values from this checkout's first-parent commits that
/// are absent from every enrolled published history.
pub(super) fn unpublished_manual_edits(
    git: &GitBinary,
    root: &Path,
    local: &str,
    published: &[String],
    paths: &[String],
) -> Result<BTreeMap<String, Vec<ClockLedger>>, String> {
    if paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    if !is_oid(local) || !published.iter().all(|head| is_oid(head)) {
        return Err("unpublished edit proof requires pinned commit IDs".into());
    }
    let mut args = vec![
        "--no-replace-objects",
        "rev-list",
        "--first-parent",
        local,
        "--not",
    ];
    args.extend(published.iter().map(String::as_str));
    let output = git_sync::run_ok(git, root, &args)?;
    let unpublished: BTreeSet<_> = text(&output.stdout)?.lines().collect();
    let mut edits = BTreeMap::<_, Vec<_>>::new();
    for commit in scan_first_parent(git, root, local, paths)? {
        if commit.parents.len() != 1
            || commit.is_service_author()
            || !unpublished.contains(commit.oid.as_str())
        {
            continue;
        }
        for path in paths {
            let Some(change) = commit.changes.get(path) else {
                continue;
            };
            let mut blobs = BTreeMap::new();
            for value in [&change.before, &change.after].into_iter().flatten() {
                blobs.insert(value.oid.clone(), super::cat_blob(git, root, &value.oid)?);
            }
            edits
                .entry(path.clone())
                .or_default()
                .push(commit.edit_delta(path, &blobs)?);
        }
    }
    Ok(edits)
}

fn scan_with_lineage(
    git: &GitBinary,
    root: &Path,
    tips: &BTreeSet<String>,
    paths: &[String],
    merges: &str,
) -> Result<Vec<HistoryCommit>, String> {
    if tips.is_empty() || paths.is_empty() {
        return Ok(Vec::new());
    }
    let shallow = git_sync::run_ok(git, root, &["rev-parse", "--is-shallow-repository"])?;
    if std::str::from_utf8(&shallow.stdout).map(str::trim) != Ok("false") {
        return Err("shared edit history is shallow or unreadable".into());
    }
    let diff_merges = format!("--diff-merges={merges}");
    let mut args = vec![
        "--no-replace-objects",
        "--literal-pathspecs",
        "log",
        "--full-history",
        "--full-diff",
        "--reverse",
        "--topo-order",
        "--root",
        "--no-renames",
        "--no-abbrev",
        "--raw",
        &diff_merges,
        "-z",
        "--encoding=none",
        "--format=format:%x00%H%x00%P%x00%at%x00%an%x00%ae%x00%s%x00%(trailers:key=SDH-Participant,valueonly,separator=%x2C)%x00",
    ];
    if merges == "first-parent" {
        args.push("--first-parent");
    }
    if !tips.iter().all(|oid| is_oid(oid)) {
        return Err("shared edit history requires pinned commit IDs".into());
    }
    args.extend(tips.iter().map(String::as_str));
    args.push("--");
    args.extend(paths.iter().map(String::as_str));
    let output = git_sync::run_ok(git, root, &args)?;
    parse_log(&output.stdout, merges == "separate")
}

fn is_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn text(bytes: &[u8]) -> Result<&str, String> {
    std::str::from_utf8(bytes).map_err(|_| "non-UTF-8 metadata in shared history".into())
}

fn parse_side(mode: &str, oid: &str) -> Result<Option<GitBlob>, String> {
    if !is_oid(oid) {
        return Err("invalid Git blob id in shared history".to_string());
    }
    if mode == "000000" && oid.bytes().all(|b| b == b'0') {
        return Ok(None);
    }
    Ok(Some(GitBlob {
        mode: mode.to_owned(),
        oid: oid.to_owned(),
    }))
}

/// `merges_apart`: a merge is listed once per parent it differs from.
fn parse_log(bytes: &[u8], merges_apart: bool) -> Result<Vec<HistoryCommit>, String> {
    let mut records = bytes.split(|b| *b == 0).peekable();
    let mut out: Vec<HistoryCommit> = Vec::new();
    while let Some(raw) = records.next() {
        if raw.is_empty() {
            continue;
        }
        let change = raw.strip_prefix(b"\n").unwrap_or(raw);
        if let Some(change) = change.strip_prefix(b":") {
            let fields: Vec<_> = text(change)?.split_ascii_whitespace().collect();
            let [old_mode, new_mode, old_oid, new_oid, "A" | "M" | "D" | "T"] = fields.as_slice()
            else {
                return Err("unexpected Git path delta in shared history".into());
            };
            let path = text(
                records
                    .next()
                    .ok_or("missing changed path in Git history")?,
            )?;
            let commit = out
                .last_mut()
                .ok_or("shared history delta lacks a commit")?;
            let before = parse_side(old_mode, old_oid)?;
            let after = parse_side(new_mode, new_oid)?;
            if merges_apart && commit.parents.len() > 1 {
                let merged = commit.merged.entry(path.to_owned()).or_default();
                merged.before.push(before);
                merged.after = after;
                continue;
            }
            if commit
                .changes
                .insert(path.to_owned(), Change { before, after })
                .is_some()
            {
                return Err(format!("{path}: duplicate Git delta for {}", commit.oid));
            }
            continue;
        }
        let oid = text(raw)?;
        if !is_oid(oid) {
            return Err("invalid Git commit id in shared history".into());
        }
        let mut take = || records.next().ok_or("unfinished Git shared-history record");
        let parents: Vec<_> = text(take()?)?
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect();
        if !parents.iter().all(|oid| is_oid(oid)) {
            return Err("invalid parent id in shared history".into());
        }
        let listed = merges_apart && out.last().is_some_and(|last| last.oid == oid);
        let commit = HistoryCommit {
            oid: oid.into(),
            parents,
            author_time: text(take()?)?
                .parse()
                .map_err(|_| "invalid Git author timestamp")?,
            author_name: take()?.to_vec(),
            author_email: take()?.to_vec(),
            subject: String::from_utf8_lossy(take()?).into_owned(),
            participant: String::from_utf8_lossy(take()?).trim().to_owned(),
            changes: BTreeMap::new(),
            merged: BTreeMap::new(),
        };
        if !listed {
            out.push(commit);
        }
    }
    Ok(out)
}

struct ReplayEdit<'a> {
    commit: &'a HistoryCommit,
    path: &'a String,
    objects: BTreeSet<&'a str>,
    journals: BTreeSet<&'a str>,
}

fn replay_edits<'a>(
    commits: &'a [HistoryCommit],
    scope: &[String],
    task_pair: bool,
) -> Result<Vec<ReplayEdit<'a>>, String> {
    let mut edits = Vec::new();
    for commit in commits {
        for path in commit.touched().filter(|p| clocked_path(p, scope)) {
            let mut objects = BTreeSet::new();
            let mut journals = BTreeSet::new();
            if let Some(merged) = commit.resolved(path) {
                let blobs = merged.before.iter().chain([&merged.after]).flatten();
                objects.extend(blobs.map(|blob| blob.oid.as_str()));
            }
            if commit.parents.len() <= 1 {
                let mut include = |location: &str, journal| -> Result<(), String> {
                    if let Some(change) = commit.changes.get(location) {
                        for blob in [&change.before, &change.after].into_iter().flatten() {
                            if !matches!(blob.mode.as_str(), "100644" | "100755") {
                                return Err(format!(
                                    "{location}: invalid historic mode {}",
                                    blob.mode
                                ));
                            }
                            objects.insert(blob.oid.as_str());
                            if journal {
                                journals.insert(blob.oid.as_str());
                            }
                        }
                    }
                    Ok(())
                };
                include(path, false)?;
                // Legacy closure evidence compares todo and done in the same commit.
                if task_pair && path == super::TODO_REL {
                    include(super::DONE_REL, false)?;
                }
                for ledger in ledger_locations(path) {
                    include(&ledger, true)?;
                }
            }
            edits.push(ReplayEdit {
                commit,
                path,
                objects,
                journals,
            });
        }
    }
    Ok(edits)
}

/// Keep an edit's before/after evidence together even if it fills a window alone.
fn replay_window<'a, 'b: 'a>(
    edits: impl Iterator<Item = &'a BTreeSet<&'b str>>,
    sizes: &BTreeMap<&str, usize>,
    budget: usize,
) -> (usize, BTreeSet<&'b str>) {
    let mut objects = BTreeSet::new();
    let mut bytes = 0usize;
    let mut count = 0;
    for edit in edits {
        let added = edit
            .difference(&objects)
            .map(|oid| sizes[oid])
            .fold(0usize, usize::saturating_add);
        if count > 0 && bytes.saturating_add(added) > budget {
            break;
        }
        bytes = bytes.saturating_add(added);
        objects.extend(edit);
        count += 1;
    }
    (count, objects)
}

fn load_blobs(
    git: &GitBinary,
    root: &Path,
    needed: Vec<&str>,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let specs = needed.iter().map(|oid| oid.to_string()).collect::<Vec<_>>();
    let blobs = super::cat_specs_with_args(
        git,
        root,
        &specs,
        &["--no-replace-objects", "cat-file", "--batch"],
    )?;
    if blobs.len() != specs.len() {
        return Err("incomplete Git object batch in shared history".into());
    }
    specs
        .into_iter()
        .zip(blobs)
        .map(|(oid, blob)| {
            blob.map(|data| (oid.clone(), data))
                .ok_or_else(|| format!("missing Git object {oid} in shared history"))
        })
        .collect()
}

// Git process startup is expensive on Windows. Use verified byte counts to
// batch tiny objects together without enlarging the resident replay window.
const MAX_BLOB_READ_BYTES: usize = 2 * MAX_BYTES;
const MAX_BLOB_READ_OBJECTS: usize = 1024;

fn blob_read_batch_len(oids: &[&str], sizes: &BTreeMap<&str, usize>) -> usize {
    let mut bytes = 0usize;
    let mut count = 0;
    for oid in oids.iter().take(MAX_BLOB_READ_OBJECTS) {
        let next = bytes.saturating_add(sizes[oid]);
        if count > 0 && next > MAX_BLOB_READ_BYTES {
            break;
        }
        bytes = next;
        count += 1;
    }
    count
}

fn load_sized_blobs(
    git: &GitBinary,
    root: &Path,
    mut oids: &[&str],
    sizes: &BTreeMap<&str, usize>,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut blobs = BTreeMap::new();
    while !oids.is_empty() {
        let (batch, remaining) = oids.split_at(blob_read_batch_len(oids, sizes));
        blobs.extend(load_blobs(git, root, batch.to_vec())?);
        oids = remaining;
    }
    Ok(blobs)
}

const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// Reads one object at a time through a single `cat-file` process, for a
/// document whose versions together do not fit into memory.
#[derive(Default)]
struct BlobReader(
    Option<(
        std::process::Child,
        std::io::BufReader<std::process::ChildStdout>,
    )>,
);

impl BlobReader {
    fn read(&mut self, git: &GitBinary, root: &Path, oid: &str) -> Result<Vec<u8>, String> {
        let result = self.request(git, root, oid);
        if result.is_err() {
            // The rest of a refused answer must not become the next one.
            self.stop();
        }
        result
    }

    fn request(&mut self, git: &GitBinary, root: &Path, oid: &str) -> Result<Vec<u8>, String> {
        use std::io::{BufRead, Read, Write};
        use std::process::Stdio;
        if !is_oid(oid) {
            return Err(format!("invalid shared-history object id {oid}"));
        }
        if self.0.is_none() {
            let mut child = crate::git_ops::spawn_cmd(&git.0)
                .args(["--no-replace-objects", "cat-file", "--batch"])
                .current_dir(root)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("git cat-file failed to start: {e}"))?;
            let stdout = child.stdout.take().expect("piped stdout");
            self.0 = Some((child, std::io::BufReader::new(stdout)));
        }
        let (child, stdout) = self.0.as_mut().expect("started above");
        let failed = |e: std::io::Error| format!("shared-history object {oid}: {e}");
        let stdin = child.stdin.as_mut().expect("piped stdin");
        writeln!(stdin, "{oid}")
            .and_then(|()| stdin.flush())
            .map_err(failed)?;
        let mut header = String::new();
        stdout.read_line(&mut header).map_err(failed)?;
        let size = header
            .trim_end()
            .strip_prefix(oid)
            .and_then(|rest| rest.strip_prefix(" blob "))
            .and_then(|size| size.parse::<usize>().ok())
            .ok_or_else(|| format!("missing or invalid shared-history object {oid}"))?;
        // The object is followed by one line feed.
        let mut bytes = vec![0; size + 1];
        stdout.read_exact(&mut bytes).map_err(failed)?;
        if bytes.pop() != Some(b'\n') {
            return Err(format!("truncated shared-history object {oid}"));
        }
        Ok(bytes)
    }
}

impl BlobReader {
    fn stop(&mut self) {
        if let Some((mut child, _)) = self.0.take() {
            // Without stdin the process ends by itself.
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for BlobReader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn blob_sizes<'a>(
    git: &GitBinary,
    root: &Path,
    oids: &[&'a str],
) -> Result<BTreeMap<&'a str, usize>, String> {
    if oids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let input = oids.join("\n") + "\n";
    let out = super::run_with_stdin(
        git,
        root,
        &["--no-replace-objects", "cat-file", "--batch-check"],
        input.into_bytes(),
    )?;
    let report = text(&out.stdout)?;
    if !out.status.success() || report.lines().count() != oids.len() {
        return Err("cannot verify shared-history objects".into());
    }
    let mut sizes = BTreeMap::new();
    for (expected, line) in oids.iter().zip(report.lines()) {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        let [oid, "blob", size] = fields.as_slice() else {
            return Err(format!(
                "missing or invalid shared-history object {expected}"
            ));
        };
        let size: usize = size
            .parse()
            .map_err(|_| "invalid shared-history blob size")?;
        if oid != expected {
            return Err(format!(
                "shared-history object mismatch: expected {expected}, got {oid}"
            ));
        }
        sizes.insert(*expected, size);
    }
    Ok(sizes)
}

fn check_journal_size(oid: &str, size: usize) -> Result<(), String> {
    if size > MAX_BYTES {
        return Err(format!(
            "shared-history journal {oid} is {size} bytes (limit {MAX_BYTES})"
        ));
    }
    Ok(())
}

fn checked_journal_sizes<'a>(
    git: &GitBinary,
    root: &Path,
    oids: &[&'a str],
) -> Result<BTreeMap<&'a str, usize>, String> {
    let mut sizes = BTreeMap::new();
    for group in oids.chunks(MAX_BLOB_READ_OBJECTS) {
        for (oid, size) in blob_sizes(git, root, group)? {
            check_journal_size(oid, size)?;
            sizes.insert(oid, size);
        }
    }
    Ok(sizes)
}

pub(super) fn visit_journal_blobs(
    git: &GitBinary,
    root: &Path,
    paths_by_oid: &BTreeMap<&str, Vec<&str>>,
    mut visit: impl FnMut(&str, &str, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let ids: Vec<_> = paths_by_oid.keys().copied().collect();
    let sizes = checked_journal_sizes(git, root, &ids)?;
    let mut remaining = ids.as_slice();
    while !remaining.is_empty() {
        let (batch, rest) = remaining.split_at(blob_read_batch_len(remaining, &sizes));
        let blobs = load_blobs(git, root, batch.to_vec())?;
        for oid in batch {
            // The merge plan reads the same journals again, one by one.
            crate::git_memo::keep_blob(&git.0, root, oid, &blobs[*oid]);
            for path in &paths_by_oid[oid] {
                visit(path, oid, &blobs[*oid])?;
            }
        }
        remaining = rest;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::shared::test_support::{configure, g, gb, write};

    #[test]
    fn a_long_history_keeps_its_progress_while_others_come_and_go() {
        let commit = |oid: String| HistoryCommit {
            oid,
            parents: Vec::new(),
            author_time: 0,
            author_name: Vec::new(),
            author_email: Vec::new(),
            subject: String::new(),
            participant: String::new(),
            changes: BTreeMap::new(),
            merged: BTreeMap::new(),
        };
        let fill = |slot: &CachedReplay, cursor| {
            let key = ReplayKey::new(BTreeSet::new(), Vec::new(), BTreeSet::new(), None, false);
            let replay = Replay {
                history: (0..10).map(|n| commit(n.to_string())).collect(),
                replaced_api_edits: BTreeSet::new(),
                scope: Vec::new(),
                cursor,
                paths: BTreeMap::new(),
                todo_origins: BTreeMap::new(),
                legacy_closures: BTreeMap::new(),
                policy: None,
                tips: BTreeSet::new(),
                ancestry: Default::default(),
            };
            let weight = replay.weight();
            *slot.lock().unwrap() = Some((key, replay));
            weight
        };
        let key = |name: &str| (PathBuf::from(name), None);
        let filled = |cache: &mut ReplayCache, name: &str, at| {
            let slot = cache.slot(key(name), at, usize::MAX);
            let full = slot.lock().unwrap().is_some();
            full
        };
        let start = Instant::now();
        let at = |minutes: u64| start + std::time::Duration::from_secs(60 * minutes);
        let mut cache = ReplayCache::default();
        let weight = fill(&cache.slot(key("long"), at(0), 0), 5);
        let budget = 3 * weight;
        for n in 1..20 {
            let slot = cache.slot(key(&format!("done-{n}")), at(n), budget);
            fill(&slot, 10);
        }
        assert!(filled(&mut cache, "long", at(20)), "unfinished work stays");
        assert!(filled(&mut cache, "done-19", at(20)), "recently used");
        assert!(!filled(&mut cache, "done-1", at(20)), "long unused");

        let held = cache.slot(key("done-19"), at(21), budget);
        cache.slot(key("new"), at(60), 0);
        assert!(filled(&mut cache, "done-19", at(60)), "in use");
        drop(held);
        assert!(!filled(&mut cache, "long", at(60)), "abandoned work goes");
    }

    #[test]
    fn blob_reads_batch_small_objects_and_isolate_large_objects() {
        let sizes = BTreeMap::from([
            ("small", 300),
            ("half", MAX_BYTES),
            ("big", MAX_BLOB_READ_BYTES + 1),
        ]);
        assert_eq!(blob_read_batch_len(&["small"; 50], &sizes), 50);
        assert_eq!(
            blob_read_batch_len(&["small"; MAX_BLOB_READ_OBJECTS + 1], &sizes),
            MAX_BLOB_READ_OBJECTS
        );
        assert_eq!(blob_read_batch_len(&["half", "half", "small"], &sizes), 2);
        assert_eq!(blob_read_batch_len(&["small", "big"], &sizes), 1);
        assert_eq!(blob_read_batch_len(&["big", "small"], &sizes), 1);
    }

    #[test]
    fn one_process_reads_objects_in_turn_and_recovers_after_a_missing_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-q"]);
        let git = gb();
        let store = |bytes: &[u8]| match committed_bytes(&git, root, bytes.to_vec(), "100644") {
            Ok(FileContent::Blob { sha, .. }) => sha,
            other => panic!("{other:?}"),
        };
        let (first, second) = (store(b"one\ntwo"), store(b""));
        let mut reader = BlobReader::default();
        assert_eq!(reader.read(&git, root, &first).unwrap(), b"one\ntwo");
        assert_eq!(reader.read(&git, root, &second).unwrap(), b"");
        assert!(reader.read(&git, root, &"0".repeat(40)).is_err());
        assert_eq!(reader.read(&git, root, &first).unwrap(), b"one\ntwo");
    }

    #[test]
    fn batched_journal_reads_validate_each_address_and_reject_oversized_objects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = gb();
        g(root, &["init", "-q"]);
        let file = "docs/server-api/contract.md";
        let address = compact_ledger_path(file).unwrap();
        let other = compact_ledger_path("docs/server-api/other.md").unwrap();
        let mut ledger = ClockLedger::new(file);
        ledger.format = COMPACT_FORMAT_VERSION;
        let put = |bytes: Vec<u8>| {
            let output =
                super::super::run_with_stdin(&git, root, &["hash-object", "-w", "--stdin"], bytes)
                    .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let oid = put(ledger.serialize().unwrap().into_bytes());
        let verify = |paths: &[&str]| {
            visit_journal_blobs(
                &git,
                root,
                &BTreeMap::from([(oid.as_str(), paths.to_vec())]),
                |path, _, bytes| {
                    assert_eq!(ClockLedger::parse_at(bytes, path)?.file, file);
                    Ok(())
                },
            )
        };
        verify(&[&address]).unwrap();
        assert!(verify(&[&address, &other]).is_err());

        let oversized = put(vec![b'x'; MAX_BYTES + 1]);
        let error = visit_journal_blobs(
            &git,
            root,
            &BTreeMap::from([(oversized.as_str(), vec![address.as_str()])]),
            |_, _, _| panic!("oversized journal reached the visitor"),
        )
        .unwrap_err();
        assert!(error.contains("bytes (limit"), "{error}");
    }

    #[test]
    fn initial_windows_binding_requires_exact_eol_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = "docs/server-api/contract.md";
        let raw = "one\r\ntwo\n";
        let clean = b"one\ntwo\n";
        let stamp = ClockEntry {
            h: value_hash(raw.as_bytes()),
            t: 37,
            src: "w:old".into(),
            del: false,
        };
        let binding = |values: &[&[u8]]| {
            initial_text_binding(
                root,
                path,
                Some(&stamp),
                values.iter().map(|b| Ok(Cow::Borrowed(*b))),
            )
            .unwrap()
        };
        write(root, path, raw);
        assert_eq!(binding(&[clean]), Some(value_hash(clean)));
        assert_eq!(binding(&[clean, raw.as_bytes()]), None);
        write(root, path, "another edit\r\n");
        assert_eq!(binding(&[clean]), None);
        assert!(legacy_text_stamp_matches(
            root,
            path,
            clean,
            &value_hash(b"one\r\ntwo\r\n")
        ));
    }

    #[test]
    fn first_activation_carries_a_transport_copy_until_its_first_authored_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = "docs/server-api/contract.md";
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        g(root, &["commit", "--allow-empty", "-qm", "root"]);
        let empty_peer = g(root, &["rev-parse", "HEAD"]);
        write(root, path, "old local copy\n");
        g(root, &["add", path]);
        g(
            root,
            &[
                "commit",
                "-qm",
                "edit local API copy before source delivery",
            ],
        );
        let unupdated = g(root, &["rev-parse", "HEAD"]);
        let import = |body| {
            write(root, path, body);
            g(root, &["add", path]);
            g(
                root,
                &[
                    "-c",
                    &format!("user.name={}", super::super::SDH_COMMIT_NAME),
                    "-c",
                    &format!("user.email={}", super::super::SDH_COMMIT_EMAIL),
                    "commit",
                    "-qm",
                    "chore(sdh-sync): sync cross-repo files",
                ],
            );
        };
        import("original\n");
        let before = g(root, &["rev-parse", "HEAD"]);
        let plan = |tip: &str, heads: BTreeSet<String>| {
            recovery_changes(
                &gb(),
                root,
                tip,
                heads,
                vec![
                    "docs/server-api".into(),
                    crate::sync::edit_clocks::CLOCKS_DIR.into(),
                ],
                BTreeSet::new(),
                true,
                super::super::unix_now(),
                None,
                false,
            )
        };
        let stamps = |changes: Vec<FileChange>| {
            let change = changes
                .into_iter()
                .find(|c| c.rel_path == Path::new(&ledger_path(path)))
                .unwrap();
            let Some(FileContent::Blob { sha: oid, .. }) = change.content else {
                panic!("expected committed ledger")
            };
            ClockLedger::parse_at(
                &super::super::cat_blob(&gb(), root, &oid).unwrap(),
                &ledger_path(path),
            )
            .unwrap()
        };
        let baseline = stamps(
            plan(
                &empty_peer,
                BTreeSet::from([before.clone(), empty_peer.clone()]),
            )
            .unwrap(),
        );
        let observation = baseline.get(FILE_KEY).unwrap();
        assert_eq!(observation.h, value_hash(b"original\n"));
        assert_eq!(observation.src, "initial");
        let pending_peer = stamps(
            plan(
                &unupdated,
                BTreeSet::from([before.clone(), unupdated.clone()]),
            )
            .unwrap(),
        );
        assert_eq!(
            pending_peer.get(FILE_KEY).unwrap().h,
            value_hash(b"old local copy\n")
        );
        write(root, super::super::STRUCTURE_REL_PATH, "{}");
        g(root, &["add", super::super::STRUCTURE_REL_PATH]);
        g(root, &["commit", "-qm", "start sharing"]);
        write(root, path, "author edit\n");
        g(root, &["commit", "-qam", "edit contract"]);
        let after = g(root, &["rev-parse", "HEAD"]);
        let merged = stamps(plan(&after, BTreeSet::from([before, after.clone()])).unwrap());
        let authored = merged.get(FILE_KEY).unwrap();
        assert_eq!(authored.h, value_hash(b"author edit\n"));
        assert_eq!(
            authored.t.to_string(),
            g(root, &["show", "-s", "--format=%at", "HEAD"])
        );
        import("late unstamped transport\n");
        let later = g(root, &["rev-parse", "HEAD"]);
        let retained = stamps(plan(&later, BTreeSet::from([later.clone()])).unwrap());
        assert_eq!(retained.get(FILE_KEY), Some(authored));
    }

    #[test]
    #[ignore = "spawns git: slow on Windows"]
    fn first_activation_distinguishes_a_disputed_req_from_a_new_delivery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old = "docs/InOutBox/inbox/client/REQ-018_original.md";
        let new = "docs/InOutBox/inbox/client/REQ-190_new.md";
        let [_, response, marker] = initial_req_triplet(old).unwrap();
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        g(root, &["commit", "--allow-empty", "-qm", "base"]);
        let transport = |login| {
            g(root, &["add", "--all", "--", "docs/InOutBox"]);
            g(
                root,
                &[
                    "-c",
                    &format!("user.name={}", super::super::SDH_COMMIT_NAME),
                    "-c",
                    &format!("user.email={}", super::super::SDH_COMMIT_EMAIL),
                    "commit",
                    "-qm",
                    "chore(sdh-sync): sync shared files",
                    "-m",
                    &format!("SDH-Participant: {login}"),
                ],
            );
            g(root, &["rev-parse", "HEAD"])
        };
        write(root, old, "old shared copy\n");
        let base = transport("owner");
        write(root, new, "independent REQ\n");
        write(root, &response, "response to disputed REQ\n");
        write(root, &marker, "");
        let owner = transport("owner");
        g(root, &["switch", "-qc", "participant", &base]);
        std::fs::remove_file(root.join(old)).unwrap();
        let participant = transport("participant");
        let pins = BTreeSet::from([owner.clone(), participant.clone()]);
        let plan_for = |tip| {
            published_recovery_plan(
                &gb(),
                root,
                tip,
                pins.clone(),
                vec!["docs/InOutBox".into()],
                BTreeSet::from(["owner".into(), "participant".into()]),
                true,
                super::super::unix_now(),
                None,
                false,
                None,
                None,
            )
            .unwrap()
        };
        let plan = plan_for(&participant);
        let owner_plan = plan_for(&owner);
        assert_eq!(plan.initial_req_disputes, owner_plan.initial_req_disputes);
        let candidate_for = |tip, plan: &HistoryPlan| {
            git_sync::commit_files_onto_rev(
                &gb(),
                root,
                tip,
                &plan.changes,
                "inspect planned independent delivery",
                "Test",
                "test@example.com",
            )
            .unwrap()
            .unwrap()
        };
        let candidate = candidate_for(&participant, &plan);
        let owner_candidate = candidate_for(&owner, &owner_plan);
        assert_eq!(
            git_sync::show_file(&gb(), root, &candidate, new).unwrap(),
            Some(b"independent REQ\n".to_vec())
        );
        assert_eq!(
            g(root, &["rev-parse", "refs/heads/participant"]),
            participant
        );
        assert!(plan.holds.is_empty(), "{:?}", plan.holds);
        let dispute = &plan.initial_req_disputes[old];
        assert_eq!(
            dispute.retained_blob,
            g(root, &["rev-parse", &format!("{base}:{old}")])
        );
        assert_eq!(
            dispute.removals,
            BTreeMap::from([(participant.clone(), participant)])
        );
        assert!(plan.changes.iter().any(|c| c.rel_path == Path::new(new)));
        for path in [old, &response, &marker] {
            let ledgers: BTreeSet<_> = ledger_locations(path).map(PathBuf::from).collect();
            assert!(plan
                .changes
                .iter()
                .all(|c| c.rel_path != Path::new(path) && !ledgers.contains(&c.rel_path)));
            assert!(git_sync::blob_sha_at(&gb(), root, &candidate, path)
                .unwrap()
                .is_none());
            assert_eq!(
                git_sync::blob_sha_at(&gb(), root, &owner_candidate, path).unwrap(),
                git_sync::blob_sha_at(&gb(), root, &owner, path).unwrap(),
            );
        }
        assert!(plan.require_complete().is_err());
        assert!(owner_plan.require_complete().is_err());
    }

    #[test]
    fn replay_windows_share_objects_and_keep_an_oversized_edit_together() {
        let sizes = BTreeMap::from([("a", 3), ("b", 2), ("c", 9)]);
        let edits = [
            BTreeSet::from(["a"]),
            BTreeSet::from(["a", "b"]),
            BTreeSet::from(["b", "c"]),
            BTreeSet::from(["a"]),
        ];
        assert_eq!(
            replay_window(edits.iter(), &sizes, 5),
            (2, BTreeSet::from(["a", "b"]))
        );
        assert_eq!(
            replay_window(edits[2..].iter(), &sizes, 5),
            (1, BTreeSet::from(["b", "c"]))
        );
    }

    #[test]
    fn replay_rejects_an_oversized_clock_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        let path = "docs/todo.md";
        write(root, path, "# Todo\n");
        write(root, &ledger_path(path), &" ".repeat(MAX_BYTES + 1));
        g(root, &["add", "."]);
        g(root, &["commit", "-qm", "oversized journal"]);
        let tips = BTreeSet::from([g(root, &["rev-parse", "HEAD"])]);
        let git = gb();
        let mut replay = Replay::new(&git, root, &tips, vec![path.into()]).unwrap();
        let error = replay.advance(&git, root, |_| true).unwrap_err();
        assert!(error.contains("shared-history journal"), "{error}");
        assert!(error.contains(&(MAX_BYTES + 1).to_string()), "{error}");
    }

    #[test]
    fn legacy_copy_retains_the_proved_writer_binding_when_its_decision_is_identical() {
        let path = "docs/todo.md";
        let field = "r:T-000013.f1";
        let proven = ClockEntry {
            h: value_hash(b"updated"),
            t: 200,
            src: "w:1111111111111111".into(),
            del: false,
        };
        let mut history = RecoveredPath::default();
        history.add(BTreeMap::from([(
            field.into(),
            EditEvent {
                entry: proven.clone(),
                commit: "published-primary".into(),
                value_blob: None,
            },
        )]));
        let mut copied = ClockLedger::new(path);
        copied.stamp(
            field,
            ClockEntry {
                src: "w:ffffffffffffffff".into(),
                ..proven.clone()
            },
        );
        let select = |ledger| {
            history
                .select(path, &[ledger], &BTreeMap::new(), false, 300, |_, _| {
                    Ok(false)
                })
                .unwrap()
        };
        assert_eq!(select(copied.clone()).get(field), Some(&proven));
        let later = ClockEntry {
            t: 201,
            h: value_hash(b"later"),
            ..proven
        };
        copied.stamp(field, later.clone());
        assert_eq!(select(copied).get(field), Some(&later));
    }

    #[test]
    fn only_exact_activation_seed_yields_to_a_proven_older_deletion() {
        let path = "docs/todo.md";
        let key = "h:v1.24.0";
        let parent = "parent";
        let seed = ClockEntry {
            h: "seed-hash".into(),
            t: 300,
            src: super::super::stamp_src_marker(parent, "activation"),
            del: false,
        };
        let inherited = ClockLedger::new(path);
        let mut activation = inherited.clone();
        activation.stamp(key, seed.clone());
        let seeds = activation_seeds(&inherited, &activation, parent, 300);
        assert_eq!(seeds.get(key), Some(&seed));

        let deletion = ClockEntry {
            h: String::new(),
            t: 100,
            src: "m:original".into(),
            del: true,
        };
        let mut recovery = RecoveredPath::default();
        recovery.add(BTreeMap::from([(
            key.into(),
            EditEvent {
                entry: deletion.clone(),
                commit: "source-commit".into(),
                value_blob: Some("clean-blob".into()),
            },
        )]));
        assert!(recovery
            .select(path, &[activation.clone()], &seeds, false, 400, |_, _| Ok(
                false
            ))
            .is_err());
        let mut independent = activation.clone();
        let real_edit = ClockEntry {
            src: "w:real".into(),
            t: 301,
            ..seed
        };
        independent.stamp(key, real_edit.clone());
        let corrected = recovery
            .select(
                path,
                &[activation.clone(), activation.clone()],
                &seeds,
                true,
                400,
                |_, _| Ok(false),
            )
            .unwrap();
        assert_eq!(corrected.get(key), Some(&deletion));
        let after_readd = recovery
            .select(
                path,
                &[activation, independent],
                &seeds,
                true,
                400,
                |_, _| Ok(false),
            )
            .unwrap();
        assert_eq!(after_readd.get(key), Some(&real_edit));
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run this regression by name"]
    fn replay_release_deletions_over_stale_transport() {
        use crate::sync::shared::{self, test_support::two_installs};

        let fx = two_installs();
        let root = &fx.main_dir;
        let path = "docs/todo.md";
        // Digital-mech-lab: ca11d46b removes a release without cards;
        // 0bcb9870 removes the first v1.7.0, not the later section with cards.
        // d100fd72 is a one-parent SDH transport restoring those bytes.
        let release = "## v1.5.2 — Выпущена\n> Примечание к выпуску\n\n";
        let title = "## v1.7.0 — Сравнение\n";
        let row = "- [ ] T-000415 | исходная задача | 2 | high | open | 2026-12-01";
        let new_row = row.replace("исходная", "новая");
        let neighbor = "Соседнее примечание к v1.6.0\n";
        let paragraph = "Лишний самостоятельный абзац\n\n";
        let before = format!(
            "# Todo\n\n{paragraph}{release}## v1.6.0\n{neighbor}\n{title}\n\
             Примечание перед v1.6.1\n\n## v1.6.1\nКонтекст соседнего блока\n\n{title}{row}\n"
        );
        let no_release = before.replace(release, "");
        let no_paragraph = no_release.replace(paragraph, "");
        let cleaned = no_paragraph.replacen(title, "", 1);
        let commit = |subject: &str, sec| {
            let date = format!("--date=@{sec} +0000");
            g(root, &["commit", "-qam", subject, &date]);
        };
        let structure = serde_json::from_value::<shared::ProjectStructure>(serde_json::json!({
            "format": 1,
            "project": {"name": "Acme", "type": "standard"},
            "main": {"login": "Owner", "dev_branch": "dev"},
            "repos": [{"github": "Owner/api", "role": "server"}],
            "microservices": [],
            "participants": [{"login": "helper", "branch": "helper-dev", "band_start": 500000}]
        }))
        .unwrap();
        write(
            root,
            shared::STRUCTURE_REL_PATH,
            &serde_json::to_string(&structure).unwrap(),
        );
        write(root, path, &before);
        g(root, &["add", path, shared::STRUCTURE_REL_PATH]);
        commit("initial release sections", 100);
        g(root, &["branch", "helper-dev"]);
        write(root, path, &no_release);
        commit("remove released block", 200);
        write(root, path, &no_paragraph);
        commit("remove free paragraph", 250);
        write(root, path, &cleaned);
        commit("remove duplicate title", 300);
        write(root, path, &before);
        g(
            root,
            &[
                "-c",
                "user.name=Solo Dev Hub",
                "-c",
                "user.email=noreply@solodevhub.app",
                "commit",
                "-qam",
                "chore(sdh-sync): sync shared files",
                "-m",
                "SDH-Participant: helper",
                "--date=@500 +0000",
            ],
        );
        let stale = g(root, &["rev-parse", "HEAD"]);
        g(root, &["switch", "-q", "helper-dev"]);
        // An independent, genuinely newer structure edit (not just a row
        // field edit) also must not renew the old title.
        let independently_edited = format!(
            "{}\n## v1.8.0\nСоседний новый блок\n",
            before.replace(row, &new_row)
        );
        write(root, path, &independently_edited);
        commit("new task wording and independent section", 400);
        let other = g(root, &["rev-parse", "HEAD"]);
        let git = gb();
        let plan = || {
            recovery_plan(
                &git,
                root,
                &stale,
                BTreeSet::from([stale.clone(), other.clone()]),
                vec![path.into(), crate::sync::edit_clocks::CLOCKS_DIR.into()],
                BTreeSet::from(["helper".into(), "owner".into()]),
                true,
                600,
                None,
                true,
                false,
                false,
                None,
                None,
            )
            .unwrap()
            .require_complete()
            .unwrap()
        };
        let changes = plan();
        let content = changes
            .iter()
            .find_map(|change| match &change.content {
                Some(FileContent::Bytes(bytes)) if change.rel_path == Path::new(path) => {
                    Some(std::str::from_utf8(bytes).unwrap())
                }
                _ => None,
            })
            .expect("repair must change stale text");
        assert!(!content.contains("v1.5.2"), "{content}");
        assert!(!content.contains(paragraph.trim()), "{content}");
        assert_eq!(content.matches(title).count(), 1, "{content}");
        assert!(content.contains(&format!("{title}{new_row}")), "{content}");
        assert!(content.contains(neighbor), "{content}");
        assert!(
            content.contains("## v1.8.0\nСоседний новый блок"),
            "{content}"
        );

        // First deliver a repaired v1 activation to the still-stale helper.
        let clock = ledger_path(path);
        let mut protocol = crate::sync::edit_clocks::parse_protocol(
            crate::sync::edit_clocks::render_protocol("2026-01-01T00:00:00Z", &stale).as_bytes(),
        )
        .unwrap();
        let marker_change = |protocol: &crate::sync::edit_clocks::ProtocolFile| FileChange {
            rel_path: shared::PROTOCOL_PATH.into(),
            content: Some(FileContent::Bytes(serde_json::to_vec(protocol).unwrap())),
        };
        let service_commit = |parent: &str, changes: &[FileChange], subject: &str| {
            git_sync::commit_files_onto_rev(
                &git,
                root,
                parent,
                changes,
                &format!("{subject}\n\nSDH-Participant: owner"),
                shared::SDH_COMMIT_NAME,
                shared::SDH_COMMIT_EMAIL,
            )
            .unwrap()
            .unwrap()
        };
        let mut activation = changes.clone();
        activation.push(marker_change(&protocol));
        let activated = service_commit(&stale, &activation, shared::ACTIVATION_SUBJECT);
        let publish = |tip: &str| {
            g(
                root,
                &[
                    "push",
                    "-q",
                    "origin",
                    &format!("{tip}:refs/heads/dev"),
                    "helper-dev",
                ],
            )
        };
        publish(&activated);
        git_sync::fetch_shared_heads(&git, root).unwrap();
        let marker = shared::protocol_blob(&git, root, &activated)
            .unwrap()
            .unwrap();
        let delivered = shared::activation_delivery(
            &git,
            root,
            &activated,
            &marker,
            &other,
            "owner",
            &[path.into()],
            (&activated, &structure),
        )
        .unwrap();
        assert_eq!(
            g(root, &["show", &format!("{delivered}:{path}")]),
            content.trim()
        );
        assert_eq!(
            shared::protocol_blob(&git, root, &delivered)
                .unwrap()
                .as_deref(),
            Some(marker.as_str())
        );

        // A pre-fix detached v1 publication could copy an unpublished parent
        // binding to both branches. A cutover must leave those refs intact.
        let edited = content.replace(
            &new_row,
            &new_row.replace("T-000415 | ", "T-000415 | updated "),
        );
        let parked_parent = crate::git_sync::transport::join_published_tree(
            &git,
            root,
            &stale,
            &activated,
            &format!(
                "{}\n\nSDH-Participant: owner",
                shared::TRANSPORT_MERGE_SUBJECT
            ),
            shared::SDH_COMMIT_NAME,
            shared::SDH_COMMIT_EMAIL,
        )
        .unwrap();
        let old_binding = shared::stamp_src_marker(&parked_parent, path);
        let mut detached_clock = shared::committed_ledger(&git, root, &activated, path, false)
            .unwrap()
            .unwrap();
        let delta = committed_edit_delta(
            path,
            Some(content.as_bytes()),
            Some(edited.as_bytes()),
            (b"", b""),
            0,
        )
        .unwrap();
        assert!(!delta.entries.is_empty());
        for (field, mut entry) in delta.entries {
            entry.t = 550;
            entry.src.clone_from(&old_binding);
            detached_clock.stamp(&field, entry);
        }
        let detached_changes = [
            FileChange {
                rel_path: path.into(),
                content: Some(FileContent::Bytes(edited.into_bytes())),
            },
            FileChange {
                rel_path: clock.as_str().into(),
                content: Some(FileContent::Bytes(
                    detached_clock.serialize().unwrap().into_bytes(),
                )),
            },
        ];
        let detached = [&activated, &delivered].map(|parent| {
            service_commit(
                parent,
                &detached_changes,
                "chore(sdh-sync): sync shared files",
            )
        });
        let origin = ActivationOrigin::find(&git, root, &activated, &marker, "Owner").unwrap();
        let cutover = |writer| {
            published_recovery_plan(
                &git,
                root,
                &detached[0],
                detached.iter().cloned().collect(),
                vec![path.into(), crate::sync::edit_clocks::CLOCKS_DIR.into()],
                BTreeSet::from(["owner".into(), "helper".into()]),
                true,
                600,
                Some(&origin),
                true,
                None,
                writer,
            )
            .unwrap()
        };
        let held = cutover(None);
        assert!(
            held.holds
                .iter()
                .any(|message| message.contains("missing writer introduction")),
            "{:?}",
            held.holds
        );
        assert!(held
            .changes
            .iter()
            .all(|change| change.rel_path != Path::new(path)));
        let primary = service_commit(
            &parked_parent,
            &detached_changes,
            "chore(sdh-sync): sync shared files",
        );
        let shared::LocalCommits::IncludesParkedJoin(parked) = shared::classify_local_commits(
            &git,
            root,
            &primary,
            Some(&detached[0]),
            true,
            true,
            true,
        )
        .unwrap() else {
            panic!("expected checked owner parked history")
        };
        let witness = || Ok(Some(&parked));
        let restored = cutover(Some(&witness));
        assert!(restored.holds.is_empty(), "{:?}", restored.holds);
        assert!(restored
            .changes
            .iter()
            .all(|change| change.rel_path != Path::new(path)));

        // A lexically larger local binding must not displace a published
        // introduction when Git joins two otherwise identical decisions.
        let alias = |parent: &str, binding: &str| {
            let mut changes = detached_changes.clone();
            let mut ledger = detached_clock.clone();
            for entry in ledger.entries.values_mut().filter(|e| e.src == old_binding) {
                entry.src = binding.into();
            }
            changes[1].content = Some(FileContent::Bytes(ledger.serialize().unwrap().into_bytes()));
            service_commit(parent, &changes, "chore(sdh-sync): sync shared files")
        };
        let local_copy = alias(&parked_parent, "w:ffffffffffffffff");
        let public_binding = shared::stamp_src_marker(&activated, path);
        let public_primary = alias(&activated, &public_binding);
        let unproved_copy = alias(&activated, "w:eeeeeeeeeeeeeeee");
        git_sync::config_set(&git, root, shared::DRIVER_AUTHORITY_KEY, "Owner dev").unwrap();
        let corrections = |tip: &str| {
            g(root, &["update-ref", "refs/remotes/origin/dev", tip]);
            shared::shortcuts::plan(
                &git,
                root,
                &local_copy,
                tip,
                Some(&activated),
                &[path.into(), clock.clone()],
            )
            .unwrap()
            .corrections
        };
        assert!(corrections(&unproved_copy)
            .iter()
            .all(|change| change.rel_path != Path::new(&clock)));
        let proven_blob = g(root, &["rev-parse", &format!("{public_primary}:{clock}")]);
        assert!(corrections(&public_primary).iter().any(|change| {
            change.rel_path == Path::new(&clock)
                && matches!(&change.content, Some(FileContent::Blob { sha, .. }) if *sha == proven_blob)
        }));
        g(root, &["update-ref", "refs/remotes/origin/dev", &activated]);

        // Begin active v2 with a stale canonical document. Exercise actual
        // checked repair publication (the same path ordinary owner sync calls).
        protocol.chronology = shared::RECOVERED_CHRONOLOGY_VERSION;
        let mut checkpoint_changes = restored.changes;
        checkpoint_changes.push(marker_change(&protocol));
        let checkpoint = service_commit(
            &detached[0],
            &checkpoint_changes,
            shared::HISTORY_REPAIR_SUBJECT,
        );
        assert!(!git_sync::is_ancestor(&git, root, &primary, &checkpoint).unwrap());
        let recovered = ActivationOrigin::find(
            &git,
            root,
            &checkpoint,
            &shared::protocol_blob(&git, root, &checkpoint)
                .unwrap()
                .unwrap(),
            "owner",
        )
        .unwrap();
        let compact = compact_changes(
            &git,
            root,
            &checkpoint,
            BTreeSet::from([checkpoint.clone()]),
            vec![path.into(), crate::sync::edit_clocks::CLOCKS_DIR.into()],
            BTreeSet::from(["owner".into(), "helper".into()]),
            Some(&recovered),
            None,
        )
        .unwrap();
        assert!(compact
            .iter()
            .all(|change| change.rel_path != Path::new(path)));
        let transitioned = service_commit(
            &activated,
            &[
                marker_change(&protocol),
                FileChange {
                    rel_path: path.into(),
                    content: Some(FileContent::Bytes(before.as_bytes().to_vec())),
                },
            ],
            shared::HISTORY_REPAIR_SUBJECT,
        );
        publish(&transitioned);
        g(root, &["switch", "-q", "dev"]);
        let repo = fx.main_db.get_repository(fx.main_repo).unwrap();
        let mut pass = shared::new_pass(&repo, root, "Owner");
        pass.role = Some(shared::Role::Main);
        pass.structure = Some(structure);
        pass.own_branch = Some("dev".into());
        pass.recipients = vec!["dev".into(), "helper-dev".into()];
        pass.fetched = true;
        let repair = |pass: &mut shared::RepoPass| {
            git_sync::fetch_shared_heads(&git, root).unwrap();
            shared::repair_published_history(&fx.main_db, &git, pass).unwrap()
        };
        let pull =
            |dir: &Path, branch: &str| g(dir, &["pull", "-q", "--ff-only", "origin", branch]);
        let refs = || {
            [
                fx.remote_rev("dev").unwrap(),
                fx.remote_rev("helper-dev").unwrap(),
            ]
        };
        assert!(repair(&mut pass));
        let fixed = refs();
        for _ in 0..2 {
            assert!(!repair(&mut pass));
            assert_eq!(refs(), fixed);
            for (dir, branch) in [(root, "dev"), (&fx.helper_dir, "helper-dev")] {
                pull(dir, branch);
                assert_eq!(g(dir, &["show", "HEAD:docs/todo.md"]), content.trim());
                let journal = ClockLedger::parse_at(
                    fx.remote_file(branch, &clock).unwrap().as_bytes(),
                    &clock,
                )
                .unwrap();
                assert!(journal.get("h:v1.5.2").unwrap().del);
                assert_eq!(journal.get("h:v1.5.2").unwrap().t, 200);
                assert_eq!(journal.get(STRUCTURE_KEY).unwrap().t, 400);
            }
        }
        let readd = content
            .replace("## v1.6.0", &format!("{release}## v1.6.0"))
            .replace(
                "Примечание перед v1.6.1",
                &format!("{title}Примечание перед v1.6.1"),
            );
        write(root, path, &readd);
        commit("explicitly re-add the release and the removed title", 700);
        g(root, &["push", "-q", "origin", "dev"]);
        assert!(repair(&mut pass));
        let fixed_after_readd = refs();
        for _ in 0..2 {
            assert!(!repair(&mut pass));
            assert_eq!(refs(), fixed_after_readd);
            for (dir, branch) in [(root, "dev"), (&fx.helper_dir, "helper-dev")] {
                pull(dir, branch);
                let delivered = g(dir, &["show", "HEAD:docs/todo.md"]);
                assert_eq!(delivered.matches(title).count(), 2);
                assert_eq!(delivered.matches("## v1.5.2").count(), 1);
                assert!(delivered.contains(&new_row), "{delivered}");
                assert!(!delivered.contains(paragraph.trim()), "{delivered}");
                let journal = ClockLedger::parse_at(
                    fx.remote_file(branch, &clock).unwrap().as_bytes(),
                    &clock,
                )
                .unwrap();
                assert_eq!(journal.get(STRUCTURE_KEY).unwrap().t, 700);
                assert!(!journal.get("h:v1.5.2").unwrap().del);
                assert_eq!(journal.get("h:v1.5.2").unwrap().t, 700);
            }
        }
    }

    #[test]
    #[ignore = "spawns git: run this regression by name"]
    fn replay_same_count_heading_swap_keeps_the_later_slot() {
        for separator in ["C\n", "## v1.8.0\nC\n"] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            g(root, &["init", "-qb", "dev"]);
            configure(root);
            let path = "docs/todo.md";
            let title = "## v1.7.0\n";
            let original = format!("# Todo\nA\n{title}B\n{separator}{title}D\n");
            let first_removed = original.replacen(title, "", 1);
            let swapped = format!("# Todo\nA\n{title}B\n{separator}D\n");
            let commit = |text: &str, subject: &str, time| {
                write(root, path, text);
                g(root, &["add", path]);
                g(
                    root,
                    &["commit", "-qm", subject, &format!("--date=@{time} +0000")],
                );
                g(root, &["rev-parse", "HEAD"])
            };
            let initial = commit(&original, "two headings", 100);
            let stale = commit(&first_removed, "remove A/B heading", 200);
            let current = commit(&swapped, "restore A/B and remove C/D", 300);

            let git = gb();
            let projected = |target: &str| {
                recovery_plan(
                    &git,
                    root,
                    target,
                    BTreeSet::from([initial.clone(), stale.clone(), current.clone()]),
                    vec![path.into(), crate::sync::edit_clocks::CLOCKS_DIR.into()],
                    BTreeSet::new(),
                    true,
                    400,
                    None,
                    false,
                    false,
                    false,
                    None,
                    None,
                )
                .unwrap()
                .require_complete()
                .unwrap()
                .into_iter()
                .find_map(|change| {
                    (change.rel_path == Path::new(path)).then(|| match change.content {
                        Some(FileContent::Bytes(bytes)) => String::from_utf8(bytes).unwrap(),
                        other => panic!("expected corrected Markdown, got {other:?}"),
                    })
                })
            };
            assert_eq!(
                projected(&current),
                None,
                "the correct tree is already stable"
            );
            assert_eq!(projected(&stale).as_deref(), Some(swapped.as_str()));
            assert_eq!(projected(&initial).as_deref(), Some(swapped.as_str()));
        }
    }

    #[test]
    fn historical_row_does_not_restore_an_unclocked_transport_heading() {
        let path = "docs/todo.md";
        let live = "# Todo\n## v2.0.0\n- [ ] T-000021 | old | 1 | high | open | 2026-12-01\n";
        let wanted = live.replace("| old |", "| correct |");
        let historic = format!("{wanted}## v4.0.0\nOnly present in an old service copy\n");
        let clocks =
            committed_edit_delta(path, None, Some(wanted.as_bytes()), (b"a", b""), 100).unwrap();
        let project = |input| {
            RecoveredPath::project(path, Some(live.as_bytes()), [Ok(input)], &clocks, 200)
                .unwrap()
                .unwrap()
        };
        let source = Cow::Borrowed(historic.as_bytes());
        assert_ne!(project(source.clone()), wanted.as_bytes());
        assert_eq!(
            project(historical_values(kind_for_path(path).unwrap(), source, &clocks).unwrap()),
            wanted.as_bytes()
        );
    }

    /// T-000348: what a new epoch adopts from the published copies.
    #[test]
    fn a_new_epoch_publishes_nothing_that_no_copy_has() {
        let path = "docs/todo.md";
        let row =
            |id: &str, text: &str| format!("- [ ] {id} | {text} | 1 | low | open | 2026-12-01\n");
        let of = |text: &str| {
            committed_edit_delta(path, None, Some(text.as_bytes()), (b"", b""), 0).unwrap()
        };
        let owner = format!(
            "Owner note.\n\n## v1.0.0\n\n{}- | Verification v1.33.1: all green\n",
            row("T-000001", "fixed text")
        );
        let helper = format!(
            "Helper note.\n\n## v1.0.0\n\n{}\n## v2.0.0\n\n{}",
            row("T-000001", "fixed text"),
            row("T-500001", "only here")
        );
        let mut ledger = ClockLedger::new(path);
        // The first writing had a stray separator, so its fields are shifted.
        for (text, t) in [
            (row("T-000001", "bad | text"), 100),
            (
                format!("## v0.9.0\n\n{}", row("T-000009", "closed without a stamp")),
                100,
            ),
            ("- | Verification v1.33.1: all green\n".to_owned(), 100),
        ] {
            for (key, entry) in of(&text).entries {
                ledger.stamp(&key, ClockEntry { t, ..entry });
            }
        }
        let copies = [of(&owner), of(&helper)];
        adopt_published(path, &mut ledger, &copies);
        let live = |text: &str| {
            of(text)
                .entries
                .keys()
                .filter(|key| *key != STRUCTURE_KEY)
                .all(|key| ledger.get(key).is_some_and(|entry| !entry.del))
        };
        assert!(live(&owner), "{ledger:?}");
        assert!(live(&format!(
            "## v2.0.0\n\n{}",
            row("T-500001", "only here")
        )));
        assert!(
            !live("Helper note.\n"),
            "the owner's copy decides the notes"
        );
        for gone in ["r:T-000009", "h:v0.9.0", "r:T-000001.f6"] {
            assert!(ledger.get(gone).is_none_or(|entry| entry.del), "{gone}");
        }
        for copy in &copies {
            for (key, entry) in &copy.entries {
                let known = ledger.get(key);
                if key.contains(".f") && known.is_some_and(|e| !e.del) {
                    assert_eq!(known.unwrap().h, entry.h, "{key}");
                }
            }
        }
        // Both installations, whatever the branch, settle alike.
        let settled = ledger.clone();
        adopt_published(path, &mut ledger, &copies);
        assert_eq!(ledger.entries, settled.entries);
    }

    #[test]
    fn projection_plain_paragraph_deletion_keeps_an_independent_row_edit() {
        let path = "docs/todo.md";
        let original = "# Todo\n\n## v1.7.0\nRemove this paragraph.\n\nKeep this paragraph.\n- [ ] T-000001 | original | 1 | high | open | 2026-12-01\n";
        let clean = original.replace("Remove this paragraph.\n\n", "");
        let edited = original.replace("| original |", "| newer |");
        let ledger = committed_edit_delta(
            path,
            Some(original.as_bytes()),
            Some(clean.as_bytes()),
            (b"owner", b""),
            200,
        )
        .unwrap()
        .merge(
            &committed_edit_delta(
                path,
                Some(original.as_bytes()),
                Some(edited.as_bytes()),
                (b"participant", b""),
                300,
            )
            .unwrap(),
        );
        let projected = RecoveredPath::project(
            path,
            Some(edited.as_bytes()),
            [Ok(Cow::Borrowed(clean.as_bytes()))],
            &ledger,
            400,
        )
        .unwrap()
        .unwrap();
        let projected = String::from_utf8(projected).unwrap();
        assert!(!projected.contains("Remove this paragraph."), "{projected}");
        assert!(projected.contains("Keep this paragraph."), "{projected}");
        assert!(projected.contains("| newer |"), "{projected}");
    }

    #[test]
    fn projection_removes_stale_headers_and_prose_but_keeps_an_independent_edit() {
        let path = "docs/todo.md";
        let old_row = "- [ ] T-000021 | original | 1 | high | open | 2026-12-01";
        let new_row = "- [ ] T-000021 | changed independently | 1 | high | open | 2026-12-01";
        let old = format!("# Todo\n\n## v1.24.0\n\nObsolete note\n\n## v1.25.0\n{old_row}\n");
        let clean = format!("# Todo\n\n## v1.25.0\n{old_row}\n");
        let stale = old.replace(old_row, new_row);
        let mut recovered = RecoveredPath::default();
        for (before, after, identity, t) in [
            (&old, &clean, "deletion", 100),
            (&old, &stale, "independent", 150),
        ] {
            let delta = committed_edit_delta(
                path,
                Some(before.as_bytes()),
                Some(after.as_bytes()),
                (identity.as_bytes(), b"author@example.org"),
                t,
            )
            .unwrap();
            recovered.add(
                delta
                    .entries
                    .into_iter()
                    .map(|(key, entry)| {
                        (
                            key,
                            EditEvent {
                                entry,
                                commit: identity.into(),
                                value_blob: None,
                            },
                        )
                    })
                    .collect(),
            );
        }
        let ledger = recovered
            .select(path, &[], &BTreeMap::new(), false, 200, |_, _| Ok(false))
            .unwrap();
        assert!(
            RecoveredPath::verify_document(path, stale.as_bytes(), &ledger, 200, true)
                .unwrap_err()
                .contains("h:v1.24.0")
        );
        let resolved = RecoveredPath::project(
            path,
            Some(stale.as_bytes()),
            [Ok(Cow::Borrowed(stale.as_bytes()))],
            &ledger,
            200,
        )
        .unwrap()
        .unwrap();
        let resolved = String::from_utf8(resolved).unwrap();
        assert!(resolved.contains(new_row), "{resolved}");
        assert!(
            !resolved.contains("v1.24.0") && !resolved.contains("Obsolete note"),
            "{resolved}"
        );
        assert_eq!(ledger.get("h:v1.24.0").unwrap().t, 100);
        RecoveredPath::verify_document(path, resolved.as_bytes(), &ledger, 200, true).unwrap();
    }

    #[test]
    fn equal_second_order_is_held_only_when_causal_order_is_ambiguous() {
        let path = "docs/todo-notes.md";
        let author = (b"Editor".as_slice(), b"edit@example.org".as_slice());
        let mut recovery = RecoveredPath::default();
        for (id, before, after, t) in [
            ("first", &b"base"[..], &b"one"[..], 100),
            ("second", &b"one"[..], &b"two"[..], 100),
        ] {
            let entry = committed_edit_delta(path, Some(before), Some(after), author, t)
                .unwrap()
                .entries
                .remove("file")
                .unwrap();
            recovery.add(BTreeMap::from([(
                "file".into(),
                EditEvent {
                    entry,
                    commit: id.into(),
                    value_blob: Some(id.into()),
                },
            )]));
        }
        let causal = |a: &str, b: &str| Ok(a == "first" && b == "second");
        let seeds = BTreeMap::new();
        assert!(recovery
            .select(path, &[], &seeds, false, 200, causal)
            .is_err());
        let independent = recovery
            .select(path, &[], &seeds, false, 200, |_, _| Ok(false))
            .unwrap();
        assert_eq!(independent.get("file").unwrap().t, 100);
        assert_eq!(recovery.value_blobs().count(), 1);
        let mut later = ClockLedger::new(path);
        later.stamp(
            "file",
            ClockEntry {
                t: 101,
                src: "m:later".into(),
                del: true,
                h: String::new(),
            },
        );
        assert!(
            recovery
                .select(path, &[later], &seeds, false, 200, causal)
                .unwrap()
                .get("file")
                .unwrap()
                .del
        );
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn pre_clock_task_closure_beats_stale_transport_but_not_a_later_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        g(root, &["init", "-qb", "dev"]);
        configure(root);
        let todo = super::super::TODO_REL;
        let done = super::super::DONE_REL;
        let id = "r:F-000066";
        let empty = "# Todo\n";
        let open = "# Todo\n\n## v1.0.0\n- [ ] F-000066 | task | 2 | high | open | 2026-01-01\n";
        let closed = "# Done\n\n## 2026-01-02\n- F-000066 | implemented | v1.0.0\n";
        let service = |subject: &str| {
            g(
                root,
                &[
                    "-c",
                    "user.name=Solo Dev Hub",
                    "-c",
                    "user.email=noreply@solodevhub.app",
                    "commit",
                    "-qam",
                    "chore(sdh-sync): sync shared files",
                    "-m",
                    "SDH-Participant: owner",
                    subject,
                ],
            )
        };
        write(root, todo, open);
        write(root, done, "# Done\n");
        g(root, &["add", todo, done]);
        g(
            root,
            &[
                "commit",
                "-qm",
                "add task",
                "--date=2026-01-02T00:30:00+07:00",
            ],
        );
        let opened_at = g(root, &["show", "-s", "--format=%at", "HEAD"])
            .parse::<i64>()
            .unwrap();
        g(root, &["branch", "stale"]);
        write(root, todo, empty);
        write(root, done, closed);
        service("--date=2026-01-02T02:48:00+07:00");
        write(root, todo, open);
        service("--date=2026-01-04T15:00:00Z");
        let tip = g(root, &["rev-parse", "HEAD"]);
        let stale = g(root, &["rev-parse", "stale"]);
        let git = gb();
        let scope = vec![todo.to_owned(), done.to_owned()];
        let mut replay =
            Replay::new(&git, root, &BTreeSet::from([tip, stale.clone()]), scope).unwrap();
        assert!(replay
            .advance(&git, root, |login| login == "owner")
            .unwrap());
        let resolve = |replay: &Replay, path| {
            replay.apply_task_closures(&git, root).unwrap()[path]
                .select(path, &[], &BTreeMap::new(), false, 2_000_000_000, |_, _| {
                    Ok(false)
                })
                .unwrap()
        };
        let tombstone = resolve(&replay, todo);
        assert!(tombstone.get(id).unwrap().del);
        assert_eq!(tombstone.get(id).unwrap().t, opened_at);
        assert!(!resolve(&replay, done).get(id).unwrap().del);

        write(root, todo, empty);
        service("--date=2026-01-04T16:00:00Z");
        write(root, todo, open);
        g(
            root,
            &[
                "commit",
                "-qam",
                "reopen manually",
                "--date=2026-01-05T02:00:00Z",
            ],
        );
        let tip = g(root, &["rev-parse", "HEAD"]);
        replay
            .repin(&git, root, &BTreeSet::from([tip, stale]))
            .unwrap();
        assert!(replay
            .advance(&git, root, |login| login == "owner")
            .unwrap());
        assert!(!resolve(&replay, todo).get(id).unwrap().del);
        assert_eq!(resolve(&replay, done).get(id).unwrap().t, opened_at);
    }

    #[test]
    #[ignore = "spawns git: slow on Windows; run with --include-ignored"]
    fn history_sees_a_manual_deletion_even_after_service_transport_readds_the_bytes() {
        // A person can paste the sync message into a commit of their own.
        for message in [
            "manual removal",
            "chore(sdh-sync): sync shared files\n\nSDH-Participant: owner",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            g(root, &["init", "-qb", "dev"]);
            configure(root);
            let path = "docs/todo.md";
            let original = "# Todo\n\n## v1.24.0\n\nOld note\n";
            write(root, path, original);
            g(root, &["add", path]);
            g(
                root,
                &["commit", "-qm", "initial", "--date=2026-01-01T10:00:00Z"],
            );
            write(root, path, "# Todo\n");
            g(
                root,
                &[
                    "commit",
                    "-qam",
                    message,
                    "--date=2026-01-02T16:00:00+03:00",
                ],
            );
            let deletion = g(root, &["rev-parse", "HEAD"]);
            let date = chrono::DateTime::parse_from_rfc3339("2026-01-02T13:00:00Z")
                .unwrap()
                .timestamp();
            write(root, path, original);
            g(
                root,
                &[
                    "-c",
                    "user.name=Solo Dev Hub",
                    "-c",
                    "user.email=noreply@solodevhub.app",
                    "commit",
                    "-qam",
                    "chore(sdh-sync): sync shared files",
                    "-m",
                    "SDH-Participant: owner",
                ],
            );
            let tip = g(root, &["rev-parse", "HEAD"]);
            let scope = vec![path.to_owned()];
            let git = gb();
            let tips = BTreeSet::from([tip]);
            let mut replay = Replay::new(&git, root, &tips, scope.clone()).unwrap();
            assert!(replay.complete().is_err());
            assert!(replay
                .advance(&git, root, |login| login == "owner")
                .unwrap());
            let recovery = replay.complete().unwrap()[path].as_ref().unwrap();
            let ledger = recovery
                .select(
                    path,
                    &[],
                    &BTreeMap::new(),
                    false,
                    super::super::unix_now(),
                    |a, b| git_sync::is_ancestor(&git, root, a, b),
                )
                .unwrap();
            let winner = ledger.get("h:v1.24.0").unwrap();
            assert!(winner.del, "{winner:?}");
            assert_eq!(winner.t, date);
            assert_eq!(recovery.winners["h:v1.24.0"].commit, deletion);
        }
    }
}
