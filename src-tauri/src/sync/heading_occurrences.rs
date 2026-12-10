//! Contextual evidence for removing one of several identical Markdown headings.
//! These occurrences are derived from edit history, not new wire clock keys.

use super::merge_by_id::{parse, Doc, Line, SharedFileKind};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Anchor {
    Header(String),
    Row(String),
    Prose(String),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Occurrence {
    pub(super) section: String,
    text: String,
    left: Option<Anchor>,
    right: Option<Anchor>,
}

#[derive(Clone)]
pub(super) struct OccurrenceEdit {
    pub(super) slot: Occurrence,
    pub(super) deleted: bool,
    blanks_before: usize,
}

impl Occurrence {
    pub(super) fn has_title(&self, section: &str, text: &str) -> bool {
        self.section == section && self.text == text
    }
}

fn token(doc: &Doc, line: &Line) -> Option<Anchor> {
    match line {
        Line::Header { key, .. } => Some(Anchor::Header(key.clone())),
        Line::Ent(i) => Some(Anchor::Row(doc.ents[*i].key.clone())),
        Line::Other(s) if !s.trim().is_empty() => Some(Anchor::Prose(s.trim().to_owned())),
        _ => None,
    }
}

fn anchors(doc: &Doc) -> BTreeMap<Anchor, Option<usize>> {
    let mut anchors = BTreeMap::new();
    for (i, line) in doc.lines.iter().enumerate() {
        if let Some(token) = token(doc, line) {
            anchors
                .entry(token)
                .and_modify(|unique| *unique = None)
                .or_insert(Some(i));
        }
    }
    anchors
}

fn titles(doc: &Doc) -> BTreeMap<(&str, &str), Vec<usize>> {
    let mut titles = BTreeMap::<_, Vec<_>>::new();
    for (i, line) in doc.lines.iter().enumerate() {
        if let Line::Header { key, text } = line {
            titles
                .entry((key.as_str(), text.as_str()))
                .or_default()
                .push(i);
        }
    }
    titles
}

fn ambiguous(section: &str) -> String {
    format!("ambiguous occurrence of heading {section}; run shared sync with provable history")
}

/// Match surviving occurrences through unique anchors common to the complete
/// parent and child. Row fields and a release title's description can change
/// without changing their anchor. An identical sibling cannot be an anchor.
pub(super) fn delta(
    before: &Doc,
    after: &Doc,
    tracked: impl Fn(&str, &str) -> bool,
) -> Result<Vec<OccurrenceEdit>, String> {
    let old_titles = titles(before);
    let new_titles = titles(after);
    let common = old_titles.iter().filter_map(|(&(section, text), old)| {
        let new = new_titles.get(&(section, text))?;
        // Only revisit unchanged counts for a title with prior occurrence
        // evidence. A new unique section's ordinary reorder is not a
        // second clock for its existence.
        (old.len() != new.len() || tracked(section, text)).then_some((section, text, old, new))
    });
    let mut edits = Vec::new();
    let mut shared = None;
    for (section, text, old, new) in common {
        let shared = shared.get_or_insert_with(|| {
            let left = anchors(before);
            let right = anchors(after);
            let mut parents = Vec::new();
            let mut children = Vec::new();
            for (key, a) in left {
                if let (Some(a), Some(b)) = (a, right.get(&key).copied().flatten()) {
                    parents.push((a, key.clone()));
                    children.push((b, key));
                }
            }
            parents.sort_unstable_by_key(|(i, _)| *i);
            children.sort_unstable_by_key(|(i, _)| *i);
            (parents, children)
        });
        let brackets = |positions: &[usize], anchors: &[(usize, Anchor)]| {
            let mut gaps = BTreeMap::<_, Vec<usize>>::new();
            for &pos in positions {
                let next = anchors.partition_point(|(i, _)| *i < pos);
                let left = next.checked_sub(1).map(|i| anchors[i].1.clone());
                // A 1→1 heading can itself be a shared anchor, but never
                // serves as evidence for its own slot.
                let right = anchors
                    .get(next + usize::from(anchors.get(next).is_some_and(|(i, _)| *i == pos)))
                    .map(|(_, anchor)| anchor.clone());
                gaps.entry((left, right)).or_default().push(pos);
            }
            gaps
        };
        let a = brackets(old, &shared.0);
        let b = brackets(new, &shared.1);
        let gaps = a.keys().chain(b.keys()).collect::<BTreeSet<_>>();
        let same_count = old.len() == new.len();
        let heading = Anchor::Header(section.to_owned());
        let is_gap = |anchors: &[(usize, Anchor)], left: &Anchor, right: &Anchor| {
            let mut tokens = anchors.iter().map(|(_, a)| a).filter(|a| *a != &heading);
            tokens.find(|a| *a == left).is_some() && tokens.next() == Some(right)
        };
        let mut moved = Vec::new();
        for gap in gaps {
            let previous = a.get(gap).map_or(&[][..], Vec::as_slice);
            let next = b.get(gap).map_or(&[][..], Vec::as_slice);
            if previous.len() == next.len() {
                continue;
            }
            if same_count {
                // For an unchanged total, prove a relocation only between
                // two independently identifiable gaps that exist on both
                // sides. Changes to prose or anchor ordering alone are not
                // a move of the heading.
                let (Some(left), Some(right)) = gap else {
                    moved.clear();
                    break;
                };
                if !is_gap(&shared.0, left, right) || !is_gap(&shared.1, left, right) {
                    moved.clear();
                    break;
                }
            }
            let deleted = previous.len() > next.len();
            if !same_count && deleted != (old.len() > new.len()) {
                return Err(ambiguous(section));
            }
            let blanks_before = match (previous, next, deleted) {
                ([_], [], true) => 0,
                ([], [pos], false) => after.lines[..*pos]
                    .iter()
                    .rev()
                    .take_while(|l| matches!(l, Line::Other(s) if s.trim().is_empty()))
                    .count(),
                _ => return Err(ambiguous(section)),
            };
            moved.push(OccurrenceEdit {
                slot: Occurrence {
                    section: section.to_owned(),
                    text: text.to_owned(),
                    left: gap.0.clone(),
                    right: gap.1.clone(),
                },
                deleted,
                blanks_before,
            });
        }
        if !same_count && moved.len() != old.len().abs_diff(new.len()) {
            return Err(ambiguous(section));
        }
        edits.extend(moved);
    }
    Ok(edits)
}

/// Clocked callers can detect a structural disagreement without consulting
/// the single legacy `h:` key, which binds only the first heading.
pub(super) fn differs(left: &Doc, right: &Doc, deleted: impl Fn(&str) -> bool) -> bool {
    let a = titles(left);
    let b = titles(right);
    a.iter().chain(&b).any(|(title, rows)| {
        rows.len() > 1
            && a.get(title).map_or(0, Vec::len) != b.get(title).map_or(0, Vec::len)
            && !deleted(title.0)
    })
}

/// Apply just the proved occurrence; do not replace a whole section or
/// delete a sibling's cards/prose. Missing/duplicated brackets are not proof.
pub(super) fn project(
    kind: SharedFileKind,
    document: &str,
    edit: &OccurrenceEdit,
) -> Result<Option<String>, String> {
    let doc = parse(kind, document);
    let slot = &edit.slot;
    let matches = |l: &Line| matches!(l, Line::Header { key, text } if *key == slot.section && *text == slot.text);
    if edit.deleted && !doc.lines.iter().any(matches) {
        return Ok(None);
    }
    let map = anchors(&doc);
    let locate = |anchor: &Option<Anchor>, boundary: usize, after: bool| match anchor {
        None => Ok(boundary),
        Some(a) => map
            .get(a)
            .copied()
            .flatten()
            .map(|i| i + usize::from(after))
            .ok_or_else(|| ambiguous(&slot.section)),
    };
    let start = locate(&slot.left, 0, true)?;
    let end = locate(&slot.right, doc.lines.len(), false)?;
    let gap = doc
        .lines
        .get(start..end)
        .ok_or_else(|| ambiguous(&slot.section))?;
    let positions = gap
        .iter()
        .enumerate()
        .filter_map(|(i, l)| matches(l).then_some(start + i));
    let positions = positions.collect::<Vec<_>>();
    let pos = match (positions.as_slice(), edit.deleted) {
        ([idx], true) => *idx,
        ([], false) => {
            start
                + gap
                    .iter()
                    .take(edit.blanks_before)
                    .take_while(|l| matches!(l, Line::Other(s) if s.trim().is_empty()))
                    .count()
        }
        ([], true) | ([_], false) => return Ok(None),
        _ => return Err(ambiguous(&slot.section)),
    };
    let (bom, document) = document
        .strip_prefix('\u{feff}')
        .map_or(("", document), |rest| ("\u{feff}", rest));
    let mut lines: Vec<_> = document.split_inclusive('\n').map(str::to_owned).collect();
    if edit.deleted {
        lines.remove(pos);
    } else {
        let eol = if document.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        if pos > 0 && !lines[pos - 1].ends_with('\n') {
            lines[pos - 1].push_str(eol);
        }
        lines.insert(pos, format!("{}{eol}", slot.text));
    }
    Ok(Some(format!("{bom}{}", lines.concat())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_identical_occurrences_without_an_anchor_are_ambiguous() {
        let kind = SharedFileKind::Todo;
        let before = parse(kind, "# Todo\n## v1.7.0\n\n## v1.7.0\nNote\n");
        let after = parse(kind, "# Todo\n## v1.7.0\nNote\n");
        assert!(delta(&before, &after, |_, _| false)
            .err()
            .unwrap()
            .contains("ambiguous occurrence"));
    }

    #[test]
    fn projection_holds_when_the_witness_anchor_is_missing() {
        let kind = SharedFileKind::Todo;
        let stale = "# Todo\nFirst\n## v1.7.0\nSecond\n## v1.7.0\nNote\n";
        let clean = stale.replacen("## v1.7.0\n", "", 1);
        let edits = delta(&parse(kind, stale), &parse(kind, &clean), |_, _| false).unwrap();
        assert_eq!(edits.len(), 1);
        assert!(project(kind, &stale.replace("Second\n", ""), &edits[0]).is_err());
        assert_eq!(project(kind, stale, &edits[0]).unwrap().unwrap(), clean);
        assert!(project(kind, &clean, &edits[0]).unwrap().is_none());
    }

    #[test]
    fn same_count_does_not_move_heading_when_prose_or_whole_block_changes() {
        let kind = SharedFileKind::Todo;
        let before = parse(kind, "# Todo\nA\n## v1.7.0\nOld note\nC\nD\n");
        for after in [
            "# Todo\nA\n## v1.7.0\nEdited note\nC\nD\n",
            "# Todo\nC\nD\nA\n## v1.7.0\nOld note\n",
        ] {
            assert!(delta(&before, &parse(kind, after), |_, _| true)
                .unwrap()
                .is_empty());
        }
    }
}
