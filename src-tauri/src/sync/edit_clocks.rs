// T-000265 / UTC-chronology sync: the committed edit-clock ledger.
//
// `.sdh/edit-clocks/<file>.json` is a CRDT LWW-register keyed by the elements
// of one shared file (rows, fields, section headers, prose, structure) or by
// `file` for a file-level artifact. Every entry binds a stamp to ONE value:
// `h` is the sha256 of the value the stamp belongs to — a stamp is valid only
// together with its value. Tombstones (`del: true`) are never removed
// automatically: an offline clone returning months later must still lose to
// the deletion it never saw.
//
// The ledger merges per key by the total order over `(t, src, h, del)` —
// commutative, associative and idempotent by construction, so no positional
// "who merges" rule can ever leak into it. Far-future stamps are quarantined
// (reported as sync issues, key frozen) rather than silently corrected.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::Path;

pub const CLOCKS_DIR: &str = ".sdh/edit-clocks";
pub const FORMAT_VERSION: u32 = 1;
// Same entries and ordering. The wire discriminator makes an invoked old
// standalone driver refuse compact journals at the three unchanged paths.
pub const COMPACT_FORMAT_VERSION: u32 = 3;
/// Hard caps — exceeding them is a sync-blocking error, never a silent trim.
/// A todo.md of 2_000 rows x ~8 fields lands near 20k keys; the caps leave
/// an order of magnitude of headroom.
pub const MAX_ENTRIES: usize = 200_000;
pub const MAX_BYTES: usize = 4 * 1024 * 1024;
/// Stamps further than this into the future are quarantined, not trusted.
pub const MAX_FUTURE_SKEW_SECS: i64 = 24 * 3600;

/// sha256 hex of a value — the `h` field of every entry.
pub fn value_hash(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// The legacy filename. A literal `--` can alias one or more separators.
pub fn ledger_file_name(repo_path: &str) -> String {
    format!("{}.json", repo_path.replace(['/', '\\'], "--"))
}

pub fn ledger_path(repo_path: &str) -> String {
    format!("{CLOCKS_DIR}/{}", ledger_file_name(repo_path))
}

/// Shared folders under docs have distinct, fixed names. Within each folder,
/// nested components and literal double dashes are ambiguous in the old
/// namespace. Top-level standalone files and plain leaf names stay legacy.
pub fn encoded_ledger_path(rel: &str) -> Option<String> {
    let tail = rel.strip_prefix("docs/")?.split_once('/')?.1;
    if !tail.contains(['/', '\\']) && !tail.contains("--") {
        return None;
    }
    if rel
        .split('/')
        .any(|p| p.is_empty() || matches!(p, "." | ".."))
    {
        return None;
    }
    // Hex is case-invariant on Windows. Bound each component independently
    // of the maximum length of the original basename.
    let hex = hex_lower(rel.as_bytes());
    let chunks: Vec<_> = (0..hex.len())
        .step_by(120)
        .map(|i| &hex[i..(i + 120).min(hex.len())])
        .collect();
    Some(format!("{CLOCKS_DIR}/v2/{}.json", chunks.join("/")))
}

pub fn compact_ledger_path(rel: &str) -> Result<String, String> {
    if rel.contains(['\\', '\0'])
        || rel
            .split('/')
            .any(|p| p.is_empty() || matches!(p, "." | ".."))
    {
        return Err(format!("{rel}: invalid clocked Git path"));
    }
    Ok(
        if matches!(rel, "docs/todo.md" | "docs/done.md" | "docs/bug-reports.md") {
            ledger_path(rel)
        } else {
            format!("{CLOCKS_DIR}/v3/{}.json", value_hash(rel.as_bytes()))
        },
    )
}

pub(super) fn is_compact_address(path: &str) -> bool {
    if matches!(
        path,
        ".sdh/edit-clocks/docs--todo.md.json"
            | ".sdh/edit-clocks/docs--done.md.json"
            | ".sdh/edit-clocks/docs--bug-reports.md.json"
    ) {
        return true;
    }
    path.strip_prefix(".sdh/edit-clocks/v3/")
        .and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|hash| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

pub(super) fn ledger_locations(rel: &str) -> impl Iterator<Item = String> {
    let legacy = ledger_path(rel);
    let compact = compact_ledger_path(rel).ok().filter(|p| p != &legacy);
    std::iter::once(legacy)
        .chain(encoded_ledger_path(rel))
        .chain(compact)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockEntry {
    /// sha256 of the value this stamp belongs to. Empty when unknown
    /// (legacy bootstrap edges); a mismatched hash invalidates the stamp.
    pub h: String,
    /// UTC seconds of the edit decision. An agreed initial snapshot without
    /// an authored edit uses i64::MIN and source "initial" so any edit wins.
    pub t: i64,
    /// Commit (or authoring marker) the decision is provenanced by — the
    /// deterministic tie-breaker when two stamps share `t`.
    pub src: String,
    /// Tombstone: the element was deleted at `t`.
    #[serde(default)]
    pub del: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClockLedger {
    pub format: u32,
    pub file: String,
    pub entries: BTreeMap<String, ClockEntry>,
}

impl ClockLedger {
    pub fn new(file: &str) -> Self {
        ClockLedger {
            format: FORMAT_VERSION,
            file: file.to_string(),
            entries: BTreeMap::new(),
        }
    }

    /// Canonical serialization: sorted keys (BTreeMap), compact separators —
    /// byte-stable across machines so identical content never dirties git.
    pub fn serialize(&self) -> Result<String, String> {
        self.check_entry_count()?;
        let out = serde_json::to_string(self).map_err(|e| format!("serialize clocks: {}", e))?;
        if out.len() > MAX_BYTES {
            return Err(format!(
                "edit-clock ledger for {} exceeds {} bytes — refusing to silently drop entries",
                self.file, MAX_BYTES
            ));
        }
        Ok(out)
    }

    pub fn parse(bytes: &[u8], file_hint: &str) -> Result<Self, String> {
        if bytes.len() > MAX_BYTES {
            return Err(format!(
                "edit-clock ledger for {} exceeds {} bytes",
                file_hint, MAX_BYTES
            ));
        }
        let ledger: ClockLedger = serde_json::from_slice(bytes)
            .map_err(|e| format!("parse clocks for {}: {}", file_hint, e))?;
        if !matches!(ledger.format, FORMAT_VERSION | COMPACT_FORMAT_VERSION) {
            return Err(format!(
                "{file_hint}: unsupported ledger format {}",
                ledger.format
            ));
        }
        ledger.check_entry_count()?;
        Ok(ledger)
    }

    fn check_entry_count(&self) -> Result<(), String> {
        if self.entries.len() > MAX_ENTRIES {
            return Err(format!(
                "edit-clock ledger for {} exceeds {} entries",
                self.file, MAX_ENTRIES
            ));
        }
        Ok(())
    }

    pub fn parse_at(bytes: &[u8], path: &str) -> Result<Self, String> {
        let ledger = Self::parse(bytes, path)?;
        let matches = if ledger.format == COMPACT_FORMAT_VERSION {
            compact_ledger_path(&ledger.file)? == path
        } else {
            ledger_path(&ledger.file) == path
                || encoded_ledger_path(&ledger.file).as_deref() == Some(path)
        };
        if !matches {
            return Err(format!("{path}: ledger belongs to {}", ledger.file));
        }
        Ok(ledger)
    }

    /// CRDT merge: per key, the winner is the maximum entry in the total
    /// order over `(t, src, h, del)` — deterministic on both machines.
    /// Tombstones participate exactly like live entries — a deletion at 12:00
    /// beats a write at 11:00 and loses to a re-add at 13:00.
    pub fn merge(&self, other: &ClockLedger) -> ClockLedger {
        let mut entries = self.entries.clone();
        for (key, theirs) in &other.entries {
            let winner = match entries.get(key) {
                None => theirs.clone(),
                Some(ours) => pick_winner(ours, theirs).clone(),
            };
            entries.insert(key.clone(), winner);
        }
        ClockLedger {
            format: self.format,
            file: self.file.clone(),
            entries,
        }
    }

    /// Record (or refresh) one key. Same LWW rule as `merge`: a stale stamp
    /// never overwrites a newer one. Returns whether the entry changed.
    pub fn stamp(&mut self, key: &str, entry: ClockEntry) -> bool {
        let winner = match self.entries.get(key) {
            None => entry,
            Some(existing) => pick_winner(existing, &entry).clone(),
        };
        let changed = self.entries.get(key) != Some(&winner);
        self.entries.insert(key.to_string(), winner);
        changed
    }

    /// Keys whose stamps lie beyond the trustable future — wrong-clock
    /// machines. The caller surfaces them as sync issues and freezes the key;
    /// nothing here silently rewrites the time.
    pub fn quarantined_keys(&self, now_utc: i64) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, e)| e.is_quarantined(now_utc))
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn require_unfrozen(&self, now: i64) -> Result<(), String> {
        match self.entries.iter().find(|(_, e)| e.is_quarantined(now)) {
            Some((key, _)) => Err(format!("{}: far-future stamp freezes {key}", self.file)),
            None => Ok(()),
        }
    }

    /// The entry that decides `key`, if any — tombstones included.
    pub fn get(&self, key: &str) -> Option<&ClockEntry> {
        self.entries.get(key)
    }

    pub fn live_stamp(&self, key: &str, value: &[u8], now: i64) -> Option<&ClockEntry> {
        self.get(key)
            .filter(|e| !e.del && !e.is_quarantined(now) && e.h == value_hash(value))
    }

    pub fn tombstone(&self, key: &str, now: i64) -> Option<&ClockEntry> {
        // The existing wire representation of an absent value is an empty
        // hash, distinct from the SHA-256 of present but empty content.
        self.get(key)
            .filter(|e| e.del && e.h.is_empty() && !e.is_quarantined(now))
    }
}

/// After migration a ref may retain the previous legacy register. Merge
/// that evidence only for its actual owner, never for the colliding path.
pub(super) fn read_pair(
    rel: &str,
    encoded: Option<&str>,
    mut read: impl FnMut(&str) -> Result<Option<ClockLedger>, String>,
) -> Result<Option<ClockLedger>, String> {
    let mut read = |path: &str| {
        let ledger = read(path)?;
        if ledger.as_ref().is_some_and(|l| l.format != FORMAT_VERSION) {
            return Err(format!("{path}: wrong chronology for journal"));
        }
        Ok(ledger)
    };
    let legacy = ledger_path(rel);
    let old = match read(&legacy)? {
        Some(l) if l.file != rel && encoded.is_none() => {
            return Err(format!("{legacy}: ledger belongs to {}, not {rel}", l.file));
        }
        old => old.filter(|l| l.file == rel),
    };
    let new = match encoded {
        Some(path) => read(path)?,
        None => None,
    };
    if let Some(l) = &new {
        if l.file != rel {
            return Err(format!("encoded ledger belongs to {}, not {rel}", l.file));
        }
    }
    Ok(match (old, new) {
        (Some(l), Some(r)) => Some(l.merge(&r)),
        (l, r) => l.or(r),
    })
}

/// A compact snapshot has exactly one address, never a fallback or union
/// with an old address. Historical readers use `read_pair` instead.
pub(super) fn read_compact(
    rel: &str,
    mut read: impl FnMut(&str) -> Result<Option<ClockLedger>, String>,
) -> Result<Option<ClockLedger>, String> {
    let compact = compact_ledger_path(rel)?;
    for old in ledger_locations(rel).filter(|p| p != &compact) {
        if read(&old)?.is_some() {
            return Err(format!("{old}: obsolete journal for {rel} in chronology 3"));
        }
    }
    match read(&compact)? {
        Some(l) if l.file != rel || l.format != COMPACT_FORMAT_VERSION => {
            Err(format!("{compact}: wrong file or chronology for {rel}"))
        }
        ledger => Ok(ledger),
    }
}

pub(super) fn read_for_layout(
    rel: &str,
    compact: bool,
    read: impl FnMut(&str) -> Result<Option<ClockLedger>, String>,
) -> Result<Option<ClockLedger>, String> {
    if compact {
        read_compact(rel, read)
    } else {
        read_pair(rel, encoded_ledger_path(rel).as_deref(), read)
    }
}

impl ClockEntry {
    pub(super) fn same_decision(&self, other: &Self) -> bool {
        self.t == other.t && self.h == other.h && self.del == other.del
    }

    /// True when the stamp lies beyond the trustable future — a wrong-clock
    /// machine wrote it. A quarantined entry never decides resolution: the
    /// key may not be changed and the stamp itself is never rewritten.
    pub fn is_quarantined(&self, now_utc: i64) -> bool {
        self.t > now_utc.saturating_add(MAX_FUTURE_SKEW_SECS)
    }
}

/// Pick the maximum entry in the total order over `(t, src, h, del)`:
/// larger `t` wins, then larger `src`, then larger `h`; if all three tie,
/// a tombstone (`del: true`) wins over a live entry. The final direction is
/// arbitrary but fixed — it makes same-second/same-source union results
/// commutative even when the two stamps bind different values. Identical
/// entries compare equal, so returning the left side is correct there.
pub(super) fn pick_winner<'a>(a: &'a ClockEntry, b: &'a ClockEntry) -> &'a ClockEntry {
    let a_key = (a.t, a.src.as_str(), a.h.as_str(), a.del);
    let b_key = (b.t, b.src.as_str(), b.h.as_str(), b.del);
    if b_key > a_key {
        b
    } else {
        a
    }
}

// ---------------------------------------------------------------------------
// T-000266: the activation protocol file.
// ---------------------------------------------------------------------------

/// `.sdh/protocol.json` activates clocked merges and may be upgraded by
/// the owner together with repaired content and clocks. The original
/// activation date and baseline are unchanged by the upgrade.
pub const PROTOCOL_PATH: &str = ".sdh/protocol.json";
pub const CHRONOLOGY_VERSION: u32 = 1;
pub const RECOVERED_CHRONOLOGY_VERSION: u32 = 2;
pub const COMPACT_CHRONOLOGY_VERSION: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolFile {
    pub chronology: u32,
    pub activated_at: String,
    pub baseline_commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) disputed_reqs: Option<DisputedReqs>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DisputedReqs {
    pub heads: BTreeMap<String, String>,
    pub bodies: BTreeSet<String>,
}

impl ProtocolFile {
    pub(super) fn compact(&self) -> bool {
        self.chronology == COMPACT_CHRONOLOGY_VERSION
    }
}

/// Absence is a tree lookup result, never a property of a present file.
pub fn parse_protocol(bytes: &[u8]) -> Result<ProtocolFile, String> {
    let pf: ProtocolFile =
        serde_json::from_slice(bytes).map_err(|e| format!("parse protocol.json: {}", e))?;
    if !matches!(
        pf.chronology,
        CHRONOLOGY_VERSION | RECOVERED_CHRONOLOGY_VERSION | COMPACT_CHRONOLOGY_VERSION
    ) {
        return Err(format!("unsupported chronology version {}", pf.chronology));
    }
    Ok(pf)
}

pub fn render_protocol(activated_at: &str, baseline_commit: &str) -> String {
    serde_json::to_string_pretty(&ProtocolFile {
        chronology: CHRONOLOGY_VERSION,
        activated_at: activated_at.to_string(),
        baseline_commit: baseline_commit.to_string(),
        disputed_reqs: None,
    })
    .unwrap_or_else(|_| "{}".to_string())
}

// Key constructors — the single place that knows the key grammar.

pub fn row_key(id: &str) -> String {
    format!("r:{}", id)
}

pub fn row_section_key(id: &str) -> String {
    format!("r:{id}.s")
}

pub fn row_marker_key(id: &str) -> String {
    format!("r:{id}.m")
}

pub(crate) fn read_worktree_file(
    repo: &Path,
    rel: &str,
    max_bytes: Option<usize>,
) -> Result<Option<Vec<u8>>, String> {
    if rel.starts_with(".sdh/edit-clocks/") {
        check_clock_parents(repo, rel)?;
    }
    let path = repo.join(rel);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{rel}: {e}")),
    };
    if !meta.file_type().is_file() {
        return Err(format!("{rel}: not a regular file"));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("{rel}: {e}"))?;
    let mut bytes = Vec::new();
    match max_bytes {
        Some(max) => file.take(max as u64 + 1).read_to_end(&mut bytes),
        None => (&file).read_to_end(&mut bytes),
    }
    .map_err(|e| format!("{rel}: {e}"))?;
    if max_bytes.is_some_and(|max| bytes.len() > max) {
        return Err(format!(
            "{rel}: edit-clock ledger exceeds {} bytes",
            bytes.len() - 1
        ));
    }
    Ok(Some(bytes))
}

pub(super) fn check_clock_parents(repo: &Path, rel: &str) -> Result<(), String> {
    let mut path = repo.to_path_buf();
    let (parents, _) = rel.rsplit_once('/').ok_or("clock path has no directory")?;
    for segment in parents.split('/') {
        path.push(segment);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => return Err(format!("{}: not a regular clock directory", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Ok(())
}

pub(crate) fn load_worktree_ledger(
    repo: &Path,
    rel: &str,
    required: bool,
) -> Result<Option<ClockLedger>, String> {
    let compact = read_worktree_file(repo, PROTOCOL_PATH, Some(16 * 1024))?
        .map(|bytes| parse_protocol(&bytes))
        .transpose()?
        .is_some_and(|protocol| protocol.compact());
    match read_for_layout(rel, compact, |location| {
        read_worktree_file(repo, location, Some(MAX_BYTES))?
            .map(|b| ClockLedger::parse_at(&b, location))
            .transpose()
    })? {
        Some(ledger) => Ok(Some(ledger)),
        None if required => Err(format!("missing edit clocks for {rel}")),
        None => Ok(None),
    }
}

pub fn field_key(id: &str, field_index: usize) -> String {
    format!("r:{}.f{}", id, field_index)
}

pub fn header_key(section_key: &str) -> String {
    format!("h:{}", section_key)
}

pub fn prose_key(content_hash: &str) -> String {
    format!("p:{}", content_hash)
}

pub const STRUCTURE_KEY: &str = "__structure__";

/// The single key of a whole-file artifact's ledger (T-000273): the file is
/// the atom — one entry binds the content hash to its stamp, `del` marks the
/// tombstone. File-level existence/content resolution reads nothing else.
pub const FILE_KEY: &str = "file";

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(h: &str, t: i64, src: &str, del: bool) -> ClockEntry {
        ClockEntry {
            h: h.to_string(),
            t,
            src: src.to_string(),
            del,
        }
    }

    fn ledger_with(pairs: &[(&str, ClockEntry)]) -> ClockLedger {
        let mut l = ClockLedger::new("docs/todo.md");
        for (k, e) in pairs {
            l.entries.insert(k.to_string(), e.clone());
        }
        l
    }

    #[test]
    fn file_name_encoding() {
        assert_eq!(ledger_file_name("docs/todo.md"), "docs--todo.md.json");
        assert_eq!(
            ledger_file_name("docs/backend-requirements/REQ-001_x.md"),
            "docs--backend-requirements--REQ-001_x.md.json"
        );
    }

    #[test]
    fn compact_addresses_are_exact_and_only_the_three_fixed_journals_stay_flat() {
        let path = "docs/InOutBox/outbox/neighbor/Foo--bar.md";
        assert_eq!(
            compact_ledger_path(path).unwrap(),
            format!("{CLOCKS_DIR}/v3/{}.json", value_hash(path.as_bytes()))
        );
        for other in [
            "docs/InOutBox/outbox/neighbor/foo--bar.md",
            "docs/InOutBox/outbox/neighbor/Foo/bar.md",
        ] {
            assert_ne!(compact_ledger_path(path), compact_ledger_path(other));
        }
        for fixed in ["docs/todo.md", "docs/done.md", "docs/bug-reports.md"] {
            assert_eq!(compact_ledger_path(fixed).unwrap(), ledger_path(fixed));
        }
        for alias in [
            "docs//todo.md",
            "docs/./todo.md",
            "docs/../todo.md",
            "docs\\todo.md",
        ] {
            assert!(compact_ledger_path(alias).is_err());
        }
    }

    #[test]
    fn compact_reader_requires_the_correct_address_wire_format_and_cardinality() {
        let path = "docs/requirements/REQ--01.md";
        let old = ledger_path(path);
        let encoded = encoded_ledger_path(path).unwrap();
        let compact = compact_ledger_path(path).unwrap();
        let legacy = ClockLedger::new(path);
        let mut journal = legacy.clone();
        journal.format = COMPACT_FORMAT_VERSION;
        let parse = |ledger: &ClockLedger, location: &str| {
            ClockLedger::parse_at(ledger.serialize().unwrap().as_bytes(), location)
        };
        assert!(parse(&legacy, &old).is_ok());
        assert!(parse(&legacy, &encoded).is_ok());
        assert!(parse(&legacy, &compact).is_err());
        assert!(parse(&journal, &old).is_err());
        assert!(parse(&journal, &compact.to_uppercase()).is_err());
        assert!(parse(&journal, &compact).is_ok());
        assert!(read_compact(path, |p| Ok((p == compact).then(|| journal.clone()))).is_ok());
        assert!(read_compact(path, |p| Ok((p == old).then(|| legacy.clone()))).is_err());
        assert!(read_compact(path, |p| Ok(if p == compact {
            Some(journal.clone())
        } else {
            (p == encoded).then(|| legacy.clone())
        }))
        .is_err());

        let fixed = "docs/todo.md";
        let legacy = ClockLedger::new(fixed);
        let mut journal = legacy.clone();
        journal.format = COMPACT_FORMAT_VERSION;
        assert!(read_compact(fixed, |_| Ok(Some(legacy.clone()))).is_err());
        assert!(read_pair(fixed, None, |_| Ok(Some(journal.clone()))).is_err());
    }

    #[test]
    fn serialize_is_canonical_and_roundtrips() {
        let l = ledger_with(&[
            ("r:T-000002", entry("h2", 200, "srcb", false)),
            ("r:T-000001", entry("h1", 100, "srca", false)),
        ]);
        let s1 = l.serialize().unwrap();
        // BTreeMap ordering: T-000001 before T-000002 regardless of insertion.
        assert!(s1.find("T-000001").unwrap() < s1.find("T-000002").unwrap());
        let back = ClockLedger::parse(s1.as_bytes(), "docs/todo.md").unwrap();
        assert_eq!(back.entries, l.entries);
        assert_eq!(back.serialize().unwrap(), s1);
    }

    #[test]
    fn merge_picks_higher_t() {
        let a = ledger_with(&[("r:X", entry("ha", 100, "sa", false))]);
        let b = ledger_with(&[("r:X", entry("hb", 200, "sb", false))]);
        let m = a.merge(&b);
        assert_eq!(m.entries["r:X"].h, "hb");
        assert_eq!(m.entries["r:X"].t, 200);
    }

    #[test]
    fn merge_is_commutative_associative_idempotent() {
        let a = ledger_with(&[
            ("r:X", entry("ha", 100, "sa", false)),
            ("r:Y", entry("hy1", 150, "sa", true)),
        ]);
        let b = ledger_with(&[
            ("r:X", entry("hb", 200, "sb", false)),
            ("r:Z", entry("hz", 50, "sb", false)),
        ]);
        let c = ledger_with(&[("r:X", entry("hc", 200, "sc", false))]);
        // commutative
        assert_eq!(a.merge(&b).entries, b.merge(&a).entries);
        // associative
        assert_eq!(a.merge(&b).merge(&c).entries, a.merge(&b.merge(&c)).entries);
        // idempotent
        assert_eq!(a.merge(&a).entries, a.entries);
        // tie broken deterministically by src
        let m = b.merge(&c);
        assert_eq!(m.entries["r:X"].src, "sc");
    }

    #[test]
    fn merge_full_tie_is_commutative_and_uses_hash_then_tombstone() {
        // Same `(t, src)`, different value hashes: the larger hash wins in
        // either merge order, byte-for-byte.
        let low_hash = ledger_with(&[("r:X", entry("aaa", 200, "same-src", false))]);
        let high_hash = ledger_with(&[("r:X", entry("bbb", 200, "same-src", false))]);
        let ab = low_hash.merge(&high_hash).serialize().unwrap();
        let ba = high_hash.merge(&low_hash).serialize().unwrap();
        assert_eq!(ab, ba);
        assert_eq!(low_hash.merge(&high_hash).entries["r:X"].h, "bbb");

        // Same `(t, src, h)`, different tombstone flags: `del: true` is the
        // fixed final tie-breaker in either merge order.
        let live = ledger_with(&[("r:X", entry("same-hash", 200, "same-src", false))]);
        let deleted = ledger_with(&[("r:X", entry("same-hash", 200, "same-src", true))]);
        let live_deleted = live.merge(&deleted).serialize().unwrap();
        let deleted_live = deleted.merge(&live).serialize().unwrap();
        assert_eq!(live_deleted, deleted_live);
        assert!(live.merge(&deleted).entries["r:X"].del);
    }

    #[test]
    fn tombstone_beats_older_write_loses_to_newer_readd() {
        let deletion = ledger_with(&[("r:X", entry("ha", 300, "sd", true))]);
        let stale_write = ledger_with(&[("r:X", entry("ha", 100, "sw", false))]);
        let readd = ledger_with(&[("r:X", entry("ha", 400, "sr", false))]);
        // deletion at 300 beats write at 100
        let m = deletion.merge(&stale_write);
        assert!(m.entries["r:X"].del);
        // re-add at 400 beats deletion at 300
        let m2 = deletion.merge(&readd);
        assert!(!m2.entries["r:X"].del);
        assert_eq!(m2.entries["r:X"].src, "sr");
    }

    #[test]
    fn stamp_never_overwrites_newer() {
        let mut l = ClockLedger::new("docs/todo.md");
        assert!(l.stamp("r:X", entry("h1", 200, "s1", false)));
        assert!(!l.stamp("r:X", entry("h0", 100, "s0", false)));
        assert_eq!(l.entries["r:X"].h, "h1");
        assert!(l.stamp("r:X", entry("h2", 300, "s2", false)));
        assert_eq!(l.entries["r:X"].h, "h2");
    }

    #[test]
    fn quarantine_catches_far_future_only() {
        let now = 1_000_000;
        let l = ledger_with(&[
            ("r:ok", entry("h", now + 3600, "s", false)),
            (
                "r:bad",
                entry("h", now + MAX_FUTURE_SKEW_SECS + 1, "s", false),
            ),
        ]);
        assert_eq!(l.quarantined_keys(now), vec!["r:bad".to_string()]);
    }

    #[test]
    fn value_hash_is_stable() {
        assert_eq!(value_hash(b"abc"), value_hash(b"abc"));
        assert_ne!(value_hash(b"abc"), value_hash(b"abd"));
        assert_eq!(value_hash(b"abc").len(), 64);
    }

    #[test]
    fn key_grammar() {
        assert_eq!(row_key("T-000123"), "r:T-000123");
        assert_eq!(field_key("T-000123", 3), "r:T-000123.f3");
        assert_eq!(header_key("v1.25.0"), "h:v1.25.0");
        assert_eq!(prose_key("abc"), "p:abc");
    }

    #[test]
    fn protocol_roundtrip_and_gate() {
        let text = render_protocol("2026-11-27T10:00:00Z", "deadbeef");
        let pf = parse_protocol(text.as_bytes()).unwrap();
        assert_eq!(pf.chronology, CHRONOLOGY_VERSION);
        assert_eq!(pf.baseline_commit, "deadbeef");
        for bytes in [b"".as_slice(), b" \n", b"{not json", b"\xff"] {
            assert!(
                parse_protocol(bytes).is_err(),
                "present invalid protocol is not absence"
            );
        }
        let mut v2 = pf.clone();
        v2.chronology = RECOVERED_CHRONOLOGY_VERSION;
        assert_eq!(
            parse_protocol(&serde_json::to_vec(&v2).unwrap()).unwrap(),
            v2
        );
        let compact = text.replace("\"chronology\": 1", "\"chronology\": 3");
        assert_eq!(parse_protocol(compact.as_bytes()).unwrap().chronology, 3);
        for version in [0, 4] {
            let other = text.replace("\"chronology\": 1", &format!("\"chronology\": {version}"));
            assert!(parse_protocol(other.as_bytes()).is_err());
        }
    }
}
