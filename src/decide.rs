//! Decision logic for a key: given the transition at each location and the job's policy, work out what each location should hold.
//!
//! Decision steps here match the rules described in docs/design.md.
//! Each location's outcome depends only on the key's records and observations. `decide` can visit the locations in any order and get the same result.
//! `decide` returns an assignment. It says for each location whether to keep the current state, write new content, or delete the file. Skipped locations go in a separate list, each with its reason.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::flow::{Flow, Kind, Policy, Property, Rule};
use crate::observe::{Recorded, Hash, Observation, Snapshot, Transition, classify};

/// Input to `decide` for a location of a key: its record and what this cycle observed there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub id: String,
    pub side: String,
    pub path: PathBuf,
    pub recorded: Recorded,
    pub observation: Observation,
}

impl Slot {
    /// Classify how the file changed since the last sync.
    pub fn transition(&self) -> Transition {
        classify(&self.recorded, &self.observation)
    }

    /// Return the observed snapshot if the file is present.
    fn snapshot(&self) -> Option<&Snapshot> {
        self.observation.snapshot()
    }

    /// True if the file is present and still matches its recorded snapshot. Such a file holds the last synced version.
    fn settled(&self) -> bool {
        self.recorded.snapshot().is_some() && self.transition() == Transition::Unchanged && self.snapshot().is_some()
    }

    /// True if the cycle failed to read the file.
    fn unreadable(&self) -> bool {
        matches!(self.observation, Observation::Unreadable(_))
    }

    /// Return the file name for the `name` resolve rule to compare.
    fn file_name(&self) -> String {
        self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// Inputs for the locations of a key.
#[derive(Clone, Debug)]
pub struct Situation {
    pub slots: Vec<Slot>,
}

/// Request from a changed location to the others: take its content, or delete the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proposal {
    /// Content with this hash, found at location `from`.
    Content { from: String, hash: Hash },
    Absent,
}

impl Proposal {
    /// Return the content hash, or None for a deletion. `resolve` counts candidates with the same value as agreeing with each other.
    fn value(&self) -> Option<Hash> {
        match self {
            Proposal::Content { hash, .. } => Some(*hash),
            Proposal::Absent => None,
        }
    }
}

/// Target state of a location after the plan runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Desired {
    Keep,
    /// Content with this hash, taken from location `from`. With `copy_times` on, the write also copies the modification time of `from`.
    Content { from: String, hash: Hash },
    Absent,
}

/// File operation for bringing a location to its desired state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// Write the content with this hash to location `to`. When modification times are copied, the time comes from location `from`.
    Write { to: String, hash: Hash, from: String },
    Delete { at: String },
}

/// Decision for a key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Assignment {
    /// Desired state of each location, keyed by id. Skipped locations are left out.
    pub desired: BTreeMap<String, Desired>,
    /// Skipped locations with the reason for each, in slot order.
    pub skipped: Vec<(String, String)>,
}

impl Assignment {
    /// List the writes and deletes that take each location from its observed state to its desired state.
    pub fn ops(&self, situation: &Situation) -> Vec<Op> {
        situation.slots.iter().filter_map(|slot| operation(slot, self.desired.get(&slot.id)?)).collect()
    }

    /// True if the location with this id is skipped.
    pub fn is_skipped(&self, id: &str) -> bool {
        self.skipped.iter().any(|(h, _)| h == id)
    }
}

/// Decide what each location of a key should hold under the job's policy.
pub fn decide(policy: &Policy, situation: &Situation) -> Assignment {
    let slots = &situation.slots;
    let established = slots.iter().any(|s| s.recorded.is_recorded());
    let proposals: Vec<Option<Proposal>> = slots.iter().map(|s| proposal_of(s, established)).collect();
    let unreadable: Vec<&Slot> = slots.iter().filter(|s| s.unreadable()).collect();
    let mut out = Assignment::default();
    for (ti, target) in slots.iter().enumerate() {
        if let Observation::Unreadable(e) = &target.observation {
            out.skipped.push((target.id.clone(), format!("unreadable: {e}")));
            continue;
        }
        let own = proposals[ti].as_ref();
        // When the flow carries the target's proposal to an unreadable location, skip the target as well. Its record stays unchanged. A later cycle finds the same change again once the other location is readable.
        if let Some(p) = own {
            if let Some(u) = unreadable.iter().find(|u| travels(&policy.flow, target, p, u)) {
                out.skipped.push((target.id.clone(), format!("waiting on {}: unreadable", u.id)));
                continue;
            }
        }
        let peers = || slots.iter().zip(&proposals).filter(|(s, _)| s.id != target.id);
        // Gather candidates: proposals from readable locations, if the flow carries them to the target.
        let mut candidates: Vec<(&Slot, Proposal)> = peers()
            .filter(|(s, _)| !s.unreadable())
            .filter_map(|(s, p)| p.as_ref().filter(|p| travels(&policy.flow, s, p, target)).map(|p| (s, p.clone())))
            .collect();
        if !candidates.is_empty() {
            // Add the target's own proposal if the flow carries it back to one of those locations.
            if let Some(p) = own {
                if candidates.iter().any(|(c, _)| travels(&policy.flow, target, p, c)) {
                    candidates.push((target, p.clone()));
                }
            }
        } else {
            // With no candidates, the target keeps its state if the flow carries its own proposal to another location.
            // Otherwise, take candidates from settled locations, if the flow carries their content to the target.
            let heard = own.is_some_and(|p| peers().any(|(s, _)| travels(&policy.flow, target, p, s)));
            if !heard {
                candidates = peers()
                    .filter(|(s, _)| s.settled())
                    .filter_map(|(s, _)| {
                        let p = Proposal::Content { from: s.id.clone(), hash: s.snapshot().expect("settled slots are present").hash };
                        travels(&policy.flow, s, &p, target).then_some((s, p))
                    })
                    .collect();
            }
        }
        if candidates.is_empty() {
            out.desired.insert(target.id.clone(), Desired::Keep);
            continue;
        }
        match resolve(&policy.resolve, &candidates) {
            Ok(Proposal::Content { from, hash }) => { out.desired.insert(target.id.clone(), Desired::Content { from, hash }); }
            Ok(Proposal::Absent) => { out.desired.insert(target.id.clone(), Desired::Absent); }
            Err(reason) => out.skipped.push((target.id.clone(), reason)),
        }
    }
    out
}

/// Turn a location's transition into a proposal. An edit, a recreation, or a deletion always produces one. A newly appeared file proposes its content only while the key has no records anywhere. Once records exist, the new file gets no proposal and takes content from the other locations instead.
fn proposal_of(slot: &Slot, established: bool) -> Option<Proposal> {
    let content = || slot.snapshot().map(|s| Proposal::Content { from: slot.id.clone(), hash: s.hash });
    match slot.transition() {
        Transition::Edited | Transition::Recreated => content(),
        Transition::Appeared if !established => content(),
        Transition::Disappeared => Some(Proposal::Absent),
        _ => None,
    }
}

/// List the edge kinds that can carry a proposal to a target, based on what the cycle observed at the target. Content needs an edit edge to reach a present file and a create edge to reach a missing one. For an unreadable target, either kind works, since the file may exist there or be missing. A deletion travels along delete edges and has no effect on a missing file.
fn admitted_kinds(proposal: &Proposal, target: &Observation) -> &'static [Kind] {
    match (proposal, target) {
        (Proposal::Content { .. }, Observation::Present(_)) => &[Kind::Edit],
        (Proposal::Content { .. }, Observation::Missing) => &[Kind::Create],
        (Proposal::Content { .. }, Observation::Unreadable(_)) => &[Kind::Edit, Kind::Create],
        (Proposal::Absent, Observation::Present(_)) | (Proposal::Absent, Observation::Unreadable(_)) => &[Kind::Delete],
        (Proposal::Absent, Observation::Missing) => &[],
    }
}

/// True if the flow carries the proposal from the side of `from` to the side of `to` along an edge kind from `admitted_kinds`.
fn travels(flow: &Flow, from: &Slot, proposal: &Proposal, to: &Slot) -> bool {
    admitted_kinds(proposal, &to.observation).iter().any(|k| flow.carries(*k, &from.side, &to.side))
}

/// Pick the winning proposal among the candidates. When they all agree, the target takes the shared value. Otherwise a candidate wins by beating each disagreeing candidate under the resolve rules. If no candidate wins, return a conflict reason for the caller to skip the target.
fn resolve(rules: &[Rule], candidates: &[(&Slot, Proposal)]) -> Result<Proposal, String> {
    let distinct: BTreeSet<Option<Hash>> = candidates.iter().map(|(_, p)| p.value()).collect();
    if distinct.len() == 1 {
        return Ok(candidates[0].1.clone());
    }
    for (w, wp) in candidates {
        let wins = candidates.iter().filter(|(_, op)| op.value() != wp.value()).all(|(o, _)| beats(rules, w, o));
        if wins {
            return Ok(wp.clone());
        }
    }
    let names: Vec<&str> = candidates.iter().map(|(s, _)| s.id.as_str()).collect();
    Err(format!("conflict: {} (no rule decides)", names.join(" vs ")))
}

/// True if `w` beats `o` under the first rule that picks between them. When the files tie on a property, the loop moves on to the next rule. When no rule picks a winner, return false.
fn beats(rules: &[Rule], w: &Slot, o: &Slot) -> bool {
    for rule in rules {
        match rule {
            Rule::Beats { winner, loser } => {
                if *winner == w.side && *loser == o.side {
                    return true;
                }
                if *winner == o.side && *loser == w.side {
                    return false;
                }
            }
            Rule::Compare { pair, by } => {
                let covers = match pair {
                    None => true,
                    Some((x, y)) => (*x == w.side && *y == o.side) || (*x == o.side && *y == w.side),
                };
                if covers {
                    if let Some(decided) = property_beats(*by, w, o) {
                        return decided;
                    }
                }
            }
        }
    }
    false
}

/// Compare `w` and `o` on a property. Return Some(true) if `w` wins and Some(false) if `o` wins. On a tie, return None for the caller to try the next rule. A present file beats a missing one.
fn property_beats(by: Property, w: &Slot, o: &Slot) -> Option<bool> {
    let order = match (w.snapshot(), o.snapshot()) {
        (Some(ws), Some(os)) => match by {
            Property::Newer => ws.mtime.cmp(&os.mtime),
            Property::Larger => ws.size.cmp(&os.size),
            Property::Name => o.file_name().cmp(&w.file_name()),
        },
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    };
    match order {
        Ordering::Greater => Some(true),
        Ordering::Less => Some(false),
        Ordering::Equal => None,
    }
}

/// Work out the write or delete that brings a location to its desired state. Return None if the location is already there.
fn operation(slot: &Slot, desired: &Desired) -> Option<Op> {
    match (desired, &slot.observation) {
        (Desired::Content { from, hash }, Observation::Present(snap)) => (snap.hash != *hash).then(|| Op::Write { to: slot.id.clone(), hash: *hash, from: from.clone() }),
        (Desired::Content { from, hash }, Observation::Missing) => Some(Op::Write { to: slot.id.clone(), hash: *hash, from: from.clone() }),
        (Desired::Absent, Observation::Present(_)) => Some(Op::Delete { at: slot.id.clone() }),
        _ => None,
    }
}

/// Format the operations with location ids, as the journal row stores them.
pub fn describe_ops(ops: &[Op]) -> String {
    ops.iter().map(|op| match op {
        Op::Write { to, hash, from } => format!("write {to} <- {from} ({})", crate::observe::short_hash(hash)),
        Op::Delete { at } => format!("delete {at}"),
    }).collect::<Vec<_>>().join("; ")
}

/// Format the plan with display names and group the writes by source, for example `copy source -> dest (a), dest (b); delete at dest (c)`.
pub fn describe_plan(names: &BTreeMap<&str, &str>, ops: &[Op]) -> String {
    let name = |id: &str| names.get(id).map(|n| (*n).to_owned()).unwrap_or_else(|| id.to_owned());
    let mut copies: Vec<(String, Vec<String>)> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    for op in ops {
        match op {
            Op::Write { to, from, .. } => {
                let donor = name(from);
                let dest = name(to);
                match copies.iter_mut().find(|(d, _)| *d == donor) {
                    Some((_, dests)) => dests.push(dest),
                    None => copies.push((donor, vec![dest])),
                }
            }
            Op::Delete { at } => deletes.push(name(at)),
        }
    }
    let mut parts: Vec<String> = copies.into_iter().map(|(donor, dests)| format!("copy {donor} -> {}", dests.join(", "))).collect();
    if !deletes.is_empty() {
        parts.push(format!("delete at {}", deletes.join(", ")));
    }
    parts.join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn snap(hash: u8, mtime_s: u64) -> Snapshot {
        Snapshot { mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(mtime_s), size: 1, hash: [hash; 32] }
    }

    fn slot(id: &str, side: &str, recorded: Recorded, observation: Observation) -> Slot {
        Slot { id: id.into(), side: side.into(), path: PathBuf::from(format!("/{id}/f.txt")), recorded, observation }
    }

    fn rec(hash: u8, mtime_s: u64) -> Recorded {
        Recorded::Snapshot(snap(hash, mtime_s))
    }

    fn present(hash: u8, mtime_s: u64) -> Observation {
        Observation::Present(snap(hash, mtime_s))
    }

    fn sit(slots: Vec<Slot>) -> Situation {
        Situation { slots }
    }

    fn policy(flow: &str, resolve: &str) -> Policy {
        Policy::parse(flow, resolve).unwrap()
    }

    fn copy(from: &str, to: &str, hash: u8) -> Op {
        Op::Write { to: to.into(), hash: [hash; 32], from: from.into() }
    }

    fn delete(at: &str) -> Op {
        Op::Delete { at: at.into() }
    }

    /// Decide a key and return its operations and the ids of the skipped locations.
    fn run(p: &Policy, s: &Situation) -> (Vec<Op>, Vec<String>) {
        let a = decide(p, s);
        (a.ops(s), a.skipped.iter().map(|(id, _)| id.clone()).collect())
    }

    #[test]
    fn property_tie_falls_through_to_the_next_rule() {
        let s = sit(vec![
            slot("a", "a", rec(1, 100), present(2, 200)),
            slot("b", "b", rec(1, 100), present(3, 300)),
        ]);
        // Both files have size 1. After the tie on `larger`, the `newer` rule picks b.
        assert_eq!(run(&policy("a <-> b [edit]", "larger; newer"), &s).0, vec![copy("b", "a", 3)]);
        assert_eq!(run(&policy("a <-> b [edit]", "larger; a > b"), &s).0, vec![copy("a", "b", 2)]);
        assert_eq!(run(&policy("a <-> b [edit]", "larger"), &s).1, vec!["a", "b"]);
    }

    #[test]
    fn unreadable_slot_is_skipped_alone_and_undelivered_proposals_wait() {
        let s = sit(vec![
            slot("a", "a", rec(1, 100), present(2, 200)),
            slot("b", "b", rec(1, 100), Observation::Unreadable("is a directory".into())),
            slot("c", "c", rec(1, 100), present(1, 100)),
        ]);
        let a = decide(&policy("a -> {b, c} [edit]", ""), &s);
        assert_eq!(a.ops(&s), vec![copy("a", "c", 2)]);
        assert_eq!(a.skipped, vec![("a".to_string(), "waiting on b: unreadable".to_string()), ("b".to_string(), "unreadable: is a directory".to_string())]);
        // With a single edge from c to a, a's edit has no route to b. Replica keeps a in the plan and lets c overwrite the edit.
        let a = decide(&policy("c -> a [edit]", ""), &s);
        assert_eq!(a.ops(&s), vec![copy("c", "a", 1)]);
        assert_eq!(a.skipped, vec![("b".to_string(), "unreadable: is a directory".to_string())]);
        // b is unreadable and offers no content. a is settled, makes no proposal, and stays off the skipped list.
        let a = decide(&policy("a <-> b [edit]", ""), &sit(vec![
            slot("a", "a", rec(1, 100), present(1, 100)),
            slot("b", "b", rec(1, 100), Observation::Unreadable("denied".into())),
        ]));
        assert!(a.ops(&sit(vec![])).is_empty());
        assert_eq!(a.skipped, vec![("b".to_string(), "unreadable: denied".to_string())]);
        // When a delete edge leads to unreadable b, a deletion at a is skipped the same way.
        let a = decide(&policy("a <-> b [edit]; a -> b [delete]", ""), &sit(vec![
            slot("a", "a", rec(1, 100), Observation::Missing),
            slot("b", "b", rec(1, 100), Observation::Unreadable("denied".into())),
        ]));
        assert_eq!(a.skipped, vec![("a".to_string(), "waiting on b: unreadable".to_string()), ("b".to_string(), "unreadable: denied".to_string())]);
    }

    #[test]
    fn unilateral_edit_wins_regardless_of_modification_time() {
        let s = sit(vec![
            slot("source", "source", rec(1, 100), present(2, 50)),
            slot("dest", "dest", rec(1, 100), present(1, 100)),
        ]);
        assert_eq!(run(&policy("source <-> dest [edit]", ""), &s).0, vec![copy("source", "dest", 2)]);
    }

    #[test]
    fn concurrent_differing_edits_are_skipped_without_a_rule_and_newer_breaks_the_tie() {
        let s = sit(vec![
            slot("source", "source", rec(1, 100), present(2, 200)),
            slot("dest", "dest", rec(1, 100), present(3, 300)),
        ]);
        assert_eq!(run(&policy("source <-> dest [edit]", ""), &s).1, vec!["source", "dest"]);
        assert_eq!(run(&policy("source <-> dest [edit]", "source newer dest"), &s).0, vec![copy("dest", "source", 3)]);
        assert_eq!(run(&policy("source <-> dest [edit]", "source > dest"), &s).0, vec![copy("source", "dest", 2)]);
    }

    #[test]
    fn one_way_edge_overwrites_silently() {
        let both = sit(vec![
            slot("source", "source", rec(1, 100), present(2, 200)),
            slot("dest", "dest", rec(1, 100), present(3, 300)),
        ]);
        assert_eq!(run(&policy("source -> dest [edit]", ""), &both).0, vec![copy("source", "dest", 2)]);
        let lone = sit(vec![
            slot("source", "source", rec(1, 100), present(1, 100)),
            slot("dest", "dest", rec(1, 100), present(3, 300)),
        ]);
        assert_eq!(run(&policy("source -> dest [edit]", ""), &lone).0, vec![copy("source", "dest", 1)]);
    }

    #[test]
    fn three_sides_conflict_only_where_paths_meet() {
        let s = sit(vec![
            slot("a", "a", rec(1, 100), present(2, 200)),
            slot("b", "b", rec(1, 100), present(3, 300)),
            slot("c", "c", rec(1, 100), present(1, 100)),
        ]);
        let a = decide(&policy("a -> b [edit]; {a, b} -> c [edit]", ""), &s);
        assert_eq!(a.ops(&s), vec![copy("a", "b", 2)]);
        assert_eq!(a.skipped, vec![("c".to_string(), "conflict: a vs b (no rule decides)".to_string())]);
        assert_eq!(run(&policy("a -> b [edit]; {a, b} -> c [edit]", "a > b"), &s).0, vec![copy("a", "b", 2), copy("a", "c", 2)]);
        assert_eq!(run(&policy("a -> b [edit]; {a, b} -> c [edit]", "b > a"), &s).0, vec![copy("a", "b", 2), copy("b", "c", 3)]);
    }

    #[test]
    fn chain_propagates_transitively() {
        let s = sit(vec![
            slot("a", "a", rec(1, 100), present(2, 200)),
            slot("b", "b", rec(1, 100), present(1, 100)),
            slot("c", "c", rec(1, 100), present(1, 100)),
        ]);
        assert_eq!(run(&policy("a -> b [edit]; b -> c [edit]", ""), &s).0, vec![copy("a", "b", 2), copy("a", "c", 2)]);
    }

    #[test]
    fn convergent_concurrent_edits_commit_with_no_ops() {
        let s = sit(vec![
            slot("source", "source", rec(1, 100), present(2, 200)),
            slot("dest", "dest", rec(1, 100), present(2, 300)),
        ]);
        let a = decide(&policy("source <-> dest [edit]", ""), &s);
        assert!(a.ops(&s).is_empty() && a.skipped.is_empty());
    }

    #[test]
    fn late_file_takes_existing_content_instead_of_proposing() {
        let s = sit(vec![
            slot("source", "source", rec(1, 100), present(1, 100)),
            slot("dest", "dest", Recorded::None, present(9, 999)),
        ]);
        assert_eq!(run(&policy("source <-> dest [edit]", ""), &s).0, vec![copy("source", "dest", 1)]);
        assert!(run(&policy("dest -> source [edit]", ""), &s).0.is_empty());
    }

    #[test]
    fn a_file_recreated_over_a_deletion_record_proposes_like_an_edit() {
        let s = sit(vec![
            slot("source", "source", Recorded::Deleted, present(5, 500)),
            slot("dest", "dest", rec(1, 100), present(1, 100)),
        ]);
        assert_eq!(run(&policy("source <-> dest [edit]", ""), &s).0, vec![copy("source", "dest", 5)]);
    }

    #[test]
    fn first_run_records_identical_content_and_conflicts_on_differing() {
        let same = sit(vec![
            slot("source", "source", Recorded::None, present(1, 100)),
            slot("dest", "dest", Recorded::None, present(1, 200)),
        ]);
        assert!(run(&policy("source <-> dest [edit]", ""), &same).0.is_empty());
        let differ = sit(vec![
            slot("source", "source", Recorded::None, present(1, 100)),
            slot("dest", "dest", Recorded::None, present(2, 200)),
        ]);
        assert_eq!(run(&policy("source <-> dest [edit]", ""), &differ).1, vec!["source", "dest"]);
        assert_eq!(run(&policy("source <-> dest [edit]", "newer"), &differ).0, vec![copy("dest", "source", 2)]);
    }

    #[test]
    fn creation_needs_a_create_edge() {
        let s = sit(vec![
            slot("source", "source", rec(1, 100), present(2, 200)),
            slot("dest", "dest", Recorded::None, Observation::Missing),
        ]);
        assert!(run(&policy("source <-> dest [edit]", ""), &s).0.is_empty());
        assert_eq!(run(&policy("source <-> dest [edit]; source -> dest [create]", ""), &s).0, vec![copy("source", "dest", 2)]);
        let settled = sit(vec![
            slot("source", "source", rec(1, 100), present(1, 100)),
            slot("dest", "dest", Recorded::None, Observation::Missing),
        ]);
        assert_eq!(run(&policy("source -> dest [create]", ""), &settled).0, vec![copy("source", "dest", 1)]);
    }

    #[test]
    fn deletion_propagates_along_delete_edges_or_is_restored_through_create_edges() {
        let deleted = || sit(vec![
            slot("source", "source", rec(1, 100), Observation::Missing),
            slot("dest", "dest", rec(1, 100), present(1, 100)),
        ]);
        assert_eq!(run(&policy("source <-> dest [edit]; dest -> source [create]", ""), &deleted()).0, vec![copy("dest", "source", 1)]);
        assert_eq!(run(&policy("source <-> dest [edit]; source -> dest [delete]", ""), &deleted()).0, vec![delete("dest")]);
        assert!(run(&policy("source <-> dest [edit]", ""), &deleted()).0.is_empty());
    }

    #[test]
    fn edit_against_deletion_is_a_conflict_where_the_file_beats_the_absence_under_newer() {
        let s = sit(vec![
            slot("source", "source", rec(1, 100), Observation::Missing),
            slot("dest", "dest", rec(1, 100), present(2, 200)),
        ]);
        let contested = policy("source <-> dest [edit delete]; dest -> source [create]", "");
        assert_eq!(run(&contested, &s).1, vec!["source", "dest"]);
        let newer = policy("source <-> dest [edit delete]; dest -> source [create]", "newer");
        assert_eq!(run(&newer, &s).0, vec![copy("dest", "source", 2)]);
        let one_way = policy("source <-> dest [edit]; source -> dest [delete]", "");
        assert_eq!(run(&one_way, &s).0, vec![delete("dest")]);
    }

    #[test]
    fn mirror_overwrites_dest_changes_and_fills_each_split_location() {
        let s = sit(vec![
            slot("source", "source", rec(1, 100), present(1, 100)),
            slot("dest[project=a]", "dest", rec(1, 100), present(2, 999)),
            slot("dest[project=b]", "dest", Recorded::None, Observation::Missing),
        ]);
        assert_eq!(run(&policy("source -> dest [edit create]", ""), &s).0, vec![copy("source", "dest[project=a]", 1), copy("source", "dest[project=b]", 1)]);
    }

    #[test]
    fn locations_of_one_side_sync_through_a_cycle() {
        let s = sit(vec![
            slot("source", "source", rec(1, 100), present(1, 100)),
            slot("dest[x]", "dest", rec(1, 100), present(2, 200)),
            slot("dest[y]", "dest", rec(1, 100), present(1, 100)),
        ]);
        assert_eq!(run(&policy("source <-> dest [edit]", ""), &s).0, vec![copy("dest[x]", "source", 2), copy("dest[x]", "dest[y]", 2)]);
        let both = sit(vec![
            slot("source", "source", rec(1, 100), present(1, 100)),
            slot("dest[x]", "dest", rec(1, 100), present(2, 200)),
            slot("dest[y]", "dest", rec(1, 100), present(3, 300)),
        ]);
        assert_eq!(run(&policy("source <-> dest [edit]", ""), &both).1, vec!["source", "dest[x]", "dest[y]"]);
        assert_eq!(run(&policy("source <-> dest [edit]", "dest newer dest"), &both).0, vec![copy("dest[y]", "source", 3), copy("dest[y]", "dest[x]", 3)]);
    }

    #[test]
    fn larger_and_name_properties() {
        let big = Snapshot { size: 10, ..snap(2, 100) };
        let s = sit(vec![
            slot("a", "a", rec(1, 100), Observation::Present(big)),
            slot("b", "b", rec(1, 100), present(3, 100)),
        ]);
        assert_eq!(run(&policy("a <-> b [edit]", "larger"), &s).0, vec![copy("a", "b", 2)]);
        let mut named = s.clone();
        named.slots[0].path = "/a/zeta.txt".into();
        named.slots[1].path = "/b/alpha.txt".into();
        assert_eq!(run(&policy("a <-> b [edit]", "a name b"), &named).0, vec![copy("b", "a", 3)]);
        assert_eq!(run(&policy("a <-> b [edit]", "newer"), &s).1, vec!["a", "b"]);
    }

    #[test]
    fn plans_are_described_with_display_names() {
        let names: BTreeMap<&str, &str> = [("source", "source"), ("dest[a]", "dest (a)"), ("dest[b]", "dest (b)"), ("dest[c]", "dest (c)")].into_iter().collect();
        let ops = vec![copy("source", "dest[a]", 1), copy("source", "dest[b]", 1), delete("dest[c]")];
        assert_eq!(describe_plan(&names, &ops), "copy source -> dest (a), dest (b); delete at dest (c)");
        assert_eq!(describe_plan(&names, &[]), "");
        assert_eq!(describe_ops(&ops[..1]), "write dest[a] <- source (01010101)");
    }
}
