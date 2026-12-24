//! A published inbox proves which *recipient* body an answer accompanied.
//! Only delivery can link that decision to the sender's selected revision.

use super::edit_clocks::{pick_winner, value_hash, ClockEntry};
use super::{local_req_closure::is_shared, requirements::ReqName, shared_structure};
use crate::{db::AppDb, models::Repository};
use serde::{Deserialize, Serialize};

// One slot per ordered route and basename, never per body hash. Keep the
// last answer across publication gaps: absence is not proof of a new edit.
#[derive(Serialize, Deserialize)]
struct Pair {
    source: String,
    recipient: Option<ClockEntry>,
    reply: Option<ClockEntry>,
    proven: bool,
}

fn endpoint(db: &AppDb, repo: &Repository) -> Option<serde_json::Value> {
    let identity = |r: &Repository| {
        serde_json::json!([
            r.id,
            r.github_id,
            r.github_name,
            r.added_at,
            r.local_path,
            r.project_id,
            r.role,
            r.canonical_folder_name()
        ])
    };
    let expected = identity(repo);
    if identity(&db.get_repository(repo.id).ok()?) != expected {
        return None;
    }
    let import = shared_structure::read_shared_import_strict(db, repo.id).ok()?;
    Some(serde_json::json!([expected, import.pinned_dev_branch]))
}

/// Supply only clocks selected by the checked snapshots (in particular,
/// `receipt_matches` has proved the reply's introduction against the inbox
/// body). On delivery the published inbox may still describe the prior copy.
/// Readers must not establish a baseline, even for a missing answer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verified(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    name: &str,
    body: &[u8],
    sender_clock: Option<&ClockEntry>,
    recipient_clock: Option<&ClockEntry>,
    reply_clock: Option<&ClockEntry>,
    record: bool,
) -> bool {
    check(
        db,
        sender,
        recipient,
        name,
        body,
        sender_clock,
        recipient_clock,
        reply_clock,
        record,
        record,
    )
}

/// The sender explicitly introduced its reply and marker together. An
/// initial matching published pair may be checked, never recorded here.
pub(super) fn marker_duplicate(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    name: &str,
    body: &[u8],
    inbox: &ClockEntry,
    reply: &ClockEntry,
) -> bool {
    check(
        db,
        sender,
        recipient,
        name,
        body,
        None,
        Some(inbox),
        Some(reply),
        false,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn check(
    db: &AppDb,
    sender: &Repository,
    recipient: &Repository,
    name: &str,
    body: &[u8],
    sender_clock: Option<&ClockEntry>,
    recipient_clock: Option<&ClockEntry>,
    reply_clock: Option<&ClockEntry>,
    record: bool,
    initial: bool,
) -> bool {
    let hash = value_hash(body);
    if sender.id == recipient.id
        || ReqName::parse(name).is_none()
        || !is_shared(Some(db), recipient)
        || is_shared(Some(db), sender) != sender_clock.is_some()
        || sender_clock.is_some_and(|s| s.del || s.h != hash || s.src.is_empty())
    {
        return false;
    }
    let (Some(from), Some(to)) = (endpoint(db, sender), endpoint(db, recipient)) else {
        return false;
    };
    let source = value_hash(
        serde_json::json!([from, to, hash, sender_clock])
            .to_string()
            .as_bytes(),
    );
    let key = format!(
        "inoutbox_pair/v1/{}/{}/{}",
        sender.id,
        recipient.id,
        value_hash(name.as_bytes())
    );
    let Ok(raw) = db.get_setting(&key) else {
        return false;
    };
    let Ok(prior) = raw.as_deref().map(serde_json::from_str::<Pair>).transpose() else {
        return false;
    };

    let inbox = recipient_clock.filter(|c| !c.del && c.h == hash && !c.src.is_empty());
    let reply = reply_clock.filter(|c| !c.del && !c.h.is_empty() && !c.src.is_empty());
    let proven = inbox.zip(reply).is_some_and(|(body, answer)| {
        if answer.t < body.t || sender_clock.is_some_and(|s| answer.t < s.t) {
            return false;
        }
        let Some(old) = &prior else {
            // First integration of identical published copies. An inbox
            // predating a shared sender's revision cannot establish this link.
            return initial && sender_clock.is_none_or(|s| s.t <= body.t);
        };
        if old.source != source {
            // Includes A -> B -> A while the recipient was offline, even
            // when all three commits have the same wall-clock second.
            return false;
        }
        match &old.reply {
            Some(previous) if previous == answer => {
                old.proven && old.recipient.as_ref() == Some(body)
            }
            Some(previous) => pick_winner(previous, answer) == answer,
            None => true,
        }
    });
    // A temporarily held answer grants nothing on this pass, but it does
    // not revoke a previously verified link between unchanged body clocks.
    if !record
        || (reply.is_none()
            && prior.as_ref().is_some_and(|old| {
                old.source == source && old.recipient.as_ref() == recipient_clock
            }))
    {
        return proven;
    }

    let previous = prior.as_ref().and_then(|p| p.reply.as_ref());
    let last = match (previous, reply) {
        (Some(old), Some(new)) => Some(pick_winner(old, new)),
        _ => previous.or(reply),
    };
    let pair = Pair {
        source,
        recipient: recipient_clock.cloned(),
        reply: last.cloned(),
        proven,
    };
    let Ok(next) = serde_json::to_string(&pair) else {
        return false;
    };
    if raw.as_ref() != Some(&next) && db.set_setting(&key, &next).is_err() {
        return false;
    }
    proven
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "REQ-001_example.md";

    fn route(db: &AppDb, shared_sender: bool) -> (Repository, Repository) {
        let add = |slug, shared| {
            let r = db
                .upsert_repository(slug, None, None, None, None, None)
                .unwrap();
            let id = db.bump_repo_id(r.id);
            db.set_shared_mode(id, shared).unwrap();
            db.get_repository(id).unwrap()
        };
        (
            add("Owner/source", shared_sender),
            add("Owner/target", true),
        )
    }

    fn stamp(bytes: &[u8], t: i64, src: &str) -> ClockEntry {
        ClockEntry {
            h: value_hash(bytes),
            t,
            src: src.into(),
            del: false,
        }
    }

    #[test]
    fn offline_inbox_cannot_answer_a_republished_a_after_b() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("pair.db");
        let db = AppDb::new(path.clone()).unwrap();
        let (from, to) = route(&db, true);
        let a = stamp(b"A", 100, "original");
        let inbox = stamp(b"A", 100, "delivery");
        let old = stamp(b"answer", 100, "first");
        let check = |db: &AppDb, source: &ClockEntry, reply: Option<&ClockEntry>, record| {
            verified(
                db,
                &from,
                &to,
                NAME,
                b"A",
                Some(source),
                Some(&inbox),
                reply,
                record,
            )
        };
        assert!(check(&db, &a, Some(&old), true));
        drop(db);
        let db = AppDb::new(path).unwrap();
        // Only the sender saw B. Both A decisions and the old answer even
        // share a timestamp, so neither ordering by seconds nor hashes helps.
        let again = stamp(b"A", 100, "reopened");
        assert!(!check(&db, &again, Some(&old), false));
        assert!(check(&db, &a, Some(&old), false));
        assert!(!check(&db, &a, None, true));
        assert!(check(&db, &a, Some(&old), false));
        assert!(!check(&db, &again, Some(&old), true));
        assert!(!check(&db, &again, None, true));
        assert!(!check(&db, &again, Some(&old), true));
        assert!(!check(&db, &again, Some(&old), false));
        let fresh = stamp(b"answer", 101, "second");
        assert!(check(&db, &again, Some(&fresh), true));
        assert!(check(&db, &again, Some(&fresh), false));
        let changed = stamp(b"A", 101, "other inbox revision");
        assert!(!verified(
            &db,
            &from,
            &to,
            NAME,
            b"A",
            Some(&again),
            Some(&changed),
            Some(&fresh),
            false
        ));
    }

    #[test]
    fn ordinary_source_records_pending_delivery_and_fences_an_existing_answer() {
        let db = AppDb::new(":memory:".into()).unwrap();
        let (from, to) = route(&db, false);
        let check =
            |body: &[u8], inbox: Option<&ClockEntry>, reply: Option<&ClockEntry>, record| {
                verified(&db, &from, &to, NAME, body, None, inbox, reply, record)
            };
        let a = stamp(b"A", 10, "delivery A");
        let old = stamp(b"old", 11, "reply A");
        assert!(!check(b"A", None, None, true));
        assert!(check(b"A", Some(&a), Some(&old), true));
        // The first answer seen during replacement is not a response to B.
        let unknown = stamp(b"edited", 15, "already there");
        let b = stamp(b"B", 15, "delivery B");
        assert!(!check(b"B", Some(&a), Some(&unknown), true));
        assert!(!check(b"B", Some(&b), Some(&unknown), false));
        assert!(!check(b"B", Some(&b), Some(&unknown), true));
        let fresh = stamp(b"new", 16, "reply B");
        assert!(check(b"B", Some(&b), Some(&fresh), false));
        assert!(check(b"B", Some(&b), Some(&fresh), true));
        assert!(!check(b"A", Some(&a), Some(&old), true));
    }

    #[test]
    fn first_integration_needs_a_verified_link_not_just_equal_bytes() {
        let db = AppDb::new(":memory:".into()).unwrap();
        let (from, to) = route(&db, true);
        let source = stamp(b"A", 20, "sender");
        let inbox = stamp(b"A", 21, "inbox");
        let answer = stamp(b"answer", 22, "reply");
        let check = |s: Option<&ClockEntry>, i: Option<&ClockEntry>, record| {
            verified(&db, &from, &to, NAME, b"A", s, i, Some(&answer), record)
        };
        assert!(!check(None, Some(&inbox), true));
        assert!(!check(Some(&stamp(b"B", 20, "wrong")), Some(&inbox), true));
        assert!(!check(Some(&source), None, false));
        assert!(!check(Some(&source), Some(&inbox), false));
        let earlier = stamp(b"A", 19, "previous A");
        assert!(!check(Some(&source), Some(&earlier), true));
        assert!(!check(Some(&source), Some(&earlier), true));
        assert!(!check(Some(&source), Some(&inbox), true));
        assert!(verified(
            &db,
            &from,
            &to,
            "REQ-002.md",
            b"A",
            Some(&source),
            Some(&inbox),
            Some(&answer),
            true
        ));
    }
}
