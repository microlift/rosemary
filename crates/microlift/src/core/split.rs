//! Direct entries: a region compiled as one function per entry instead of one for all.
//!
//! A function that can be entered at several addresses loads, at its one host entry,
//! everything *any* of them needs, then finds the right block from the PC. Here each entry
//! gets a **part**: the code it reaches without crossing a call that leaves the region. A part
//! loads only its own state, and with one resume point it has no dispatch at all.
//!
//! - A part copies the code it shares with other entries, nearest blocks first, up to
//!   [`SplitConfig::max_shared`] instructions. That is enough for a short loop around a call.
//! - A part stops short only where control leaves the innermost loop around its entry,
//!   counting a call that leaves the region as coming back to where it returns. A cut costs a
//!   link each time control reaches it, one more than not splitting: leaving a loop is rare
//!   next to going around it, but control can pass any other cut every time. An entry whose
//!   loop does not fit, or whose code does not if it is on no loop, has no part.
//! - Those entries and the cuts go in one **base** part, closed under control flow, so a loop
//!   too big to copy runs in it without leaving. It keeps a PC dispatch.
//! - A call that stays in the region and returns there is in the base, with its return.
//! - A region that is all one part needs no router: the entry thunk checks the PC.
//! - Control that leaves a part takes a link cell or the probe, as if it left the region.
//! - Otherwise [`LiftedCode::func`](crate::core::LiftedCode::func) becomes a router that tail-calls the
//!   part for the PC, so the host enters, and is refused, exactly as before. Only link rows
//!   name parts, each under its own address
//!   ([`Translation::row`](crate::runtime::Translation::row)), so a part never checks for an
//!   address it does not serve.
//!
//! Needs [`LinkDispatch::Pinned`](crate::core::link::LinkDispatch::Pinned) and
//! `VmResumptionPoints::ExitOnly`; inert otherwise and under
//! [`host_call_frames`](crate::core::LifterConfig::host_call_frames), whose calls resume
//! inside the caller.

use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;

/// How far a region may be split; see the module doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SplitConfig {
    /// The most shared instructions one entry's part may copy.
    pub max_shared: u32,
}

/// Every copy together may add at most this fraction of the region: one over this.
const GROWTH_DIVISOR: usize = 2;

/// One instruction as [`partition`] sees it.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub range: Range<u64>,
    /// Indices of the instructions control reaches next without leaving the region.
    pub successors: Vec<usize>,
    /// Where it returns to, if it is a call to inside the region that returns there too.
    pub returns_to: Option<u64>,
    /// Index of the instruction a call that leaves the region comes back to, if in it.
    pub comes_back: Option<usize>,
}

/// One function of a split region.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Part {
    /// Lift-time VAs; more than one only in the base.
    pub entries: Vec<u64>,
    /// Ascending and disjoint.
    pub covered: Vec<Range<u64>>,
}

/// A run of instructions entered only at the first, by index.
struct Run {
    nodes: Range<usize>,
    successors: Vec<usize>,
    /// Ends in a call that [`Node::returns_to`] the region.
    calls_inside: bool,
    /// The run a call it ends in comes back to ([`Node::comes_back`]).
    comes_back: Option<usize>,
}

/// A set of indices.
struct Set(Vec<u64>);

impl Set {
    fn new(len: usize) -> Self {
        Self(vec![0; len.div_ceil(64)])
    }

    /// Whether `i` was absent.
    fn insert(&mut self, i: usize) -> bool {
        let bit = 1 << (i % 64);
        let absent = self.0[i / 64] & bit == 0;
        self.0[i / 64] |= bit;
        absent
    }

    fn contains(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }

    fn intersection(&self, other: &Set) -> Set {
        Set(self.0.iter().zip(&other.0).map(|(a, b)| a & b).collect())
    }

    fn len(&self) -> usize {
        self.0.iter().map(|word| word.count_ones() as usize).sum()
    }
}

/// Splits `nodes` into runs at `entries` and wherever control joins or branches.
fn runs(nodes: &[Node], entries: &[usize]) -> Vec<Run> {
    let mut leads = vec![false; nodes.len()];
    let mut lead = |i: usize| {
        if let Some(leads) = leads.get_mut(i) {
            *leads = true;
        }
    };
    lead(0);
    entries.iter().for_each(|&i| lead(i));
    for (i, node) in nodes.iter().enumerate() {
        if node.successors != [i + 1] {
            lead(i + 1);
            node.successors.iter().for_each(|&next| lead(next));
        }
    }
    let starts: Vec<usize> = (0..nodes.len()).filter(|&i| leads[i]).collect();
    let run_at = |node: usize| starts.partition_point(|&start| start <= node) - 1;
    starts
        .iter()
        .enumerate()
        .map(|(run, &start)| {
            let end = starts.get(run + 1).copied().unwrap_or(nodes.len());
            let last = &nodes[end - 1];
            Run {
                nodes: start..end,
                successors: last.successors.iter().map(|&next| run_at(next)).collect(),
                calls_inside: last.returns_to.is_some(),
                comes_back: last.comes_back.map(run_at),
            }
        })
        .collect()
}

/// Every run control reaches from `from`.
fn reach(runs: &[Run], from: impl IntoIterator<Item = usize>) -> Set {
    let mut reached = Set::new(runs.len());
    let mut work: Vec<usize> = from.into_iter().collect();
    while let Some(run) = work.pop() {
        if reached.insert(run) {
            work.extend(&runs[run].successors);
        }
    }
    reached
}

/// The natural loops of `runs`, entered from outside at `entries`, each as the runs in it. A call that
/// leaves the region counts as coming back where it returns to, so a loop around a call is
/// a loop.
fn natural_loops(runs: &[Run], entries: &[usize]) -> Vec<Set> {
    // Cooper, Harvey and Kennedy's dominators, under a root that branches to every entry.
    const NONE: usize = usize::MAX;
    let root = runs.len();
    let mut successors: Vec<Vec<usize>> = runs
        .iter()
        .map(|run| {
            run.successors
                .iter()
                .chain(&run.comes_back)
                .copied()
                .collect()
        })
        .collect();
    successors.push(entries.to_vec());
    let mut predecessors = vec![Vec::new(); root + 1];
    for (run, next) in successors.iter().enumerate() {
        next.iter().for_each(|&next| predecessors[next].push(run));
    }

    let mut postorder = Vec::with_capacity(root + 1);
    let mut number = vec![NONE; root + 1];
    let mut seen = Set::new(root + 1);
    seen.insert(root);
    let mut stack = vec![(root, 0)];
    while let Some((run, next)) = stack.last_mut() {
        match successors[*run].get(*next) {
            Some(&to) => {
                *next += 1;
                if seen.insert(to) {
                    stack.push((to, 0));
                }
            }
            None => {
                number[*run] = postorder.len();
                postorder.push(*run);
                stack.pop();
            }
        }
    }

    let mut idom = vec![NONE; root + 1];
    idom[root] = root;
    let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
        while a != b {
            while number[a] < number[b] {
                a = idom[a];
            }
            while number[b] < number[a] {
                b = idom[b];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &run in postorder.iter().rev().skip(1) {
            let known = predecessors[run]
                .iter()
                .copied()
                .filter(|&p| idom[p] != NONE);
            let new = known.reduce(|a, b| intersect(&idom, a, b)).unwrap_or(NONE);
            changed |= idom[run] != new;
            idom[run] = new;
        }
    }
    let dominates = |header: usize, mut run: usize| loop {
        match run {
            _ if run == header => return true,
            _ if run == root || run == NONE => return false,
            _ => run = idom[run],
        }
    };

    let mut loops: Vec<(usize, Set)> = Vec::new();
    for latch in postorder.iter().copied().filter(|&run| run != root) {
        for &header in successors[latch].iter().filter(|&&h| dominates(h, latch)) {
            let at = match loops.iter().position(|(h, _)| *h == header) {
                Some(at) => at,
                None => {
                    let mut body = Set::new(root);
                    body.insert(header);
                    loops.push((header, body));
                    loops.len() - 1
                }
            };
            let body = &mut loops[at].1;
            let mut work = vec![latch];
            while let Some(run) = work.pop() {
                if body.insert(run) {
                    work.extend(predecessors[run].iter().filter(|&&p| p != root));
                }
            }
        }
    }
    loops.into_iter().map(|(_, body)| body).collect()
}

/// Groups `nodes`, which ascend by start, into a part for each entry that fits and perhaps a base.
///
/// An entry that is no node's start is dropped. Empty if no entry got a part of its own.
pub(crate) fn partition(nodes: &[Node], entries: &[u64], config: SplitConfig) -> Vec<Part> {
    let node_at = |va: &u64| nodes.binary_search_by_key(va, |n| n.range.start).ok();
    let entries: Vec<usize> = entries.iter().filter_map(node_at).collect();
    let returns: Vec<usize> = nodes
        .iter()
        .filter_map(|node| node_at(&node.returns_to?))
        .collect();
    if nodes.is_empty() || (entries.len() <= 1 && !returns.is_empty()) {
        return Vec::new();
    }
    let starts: Vec<usize> = entries.iter().chain(&returns).copied().collect();
    let runs = runs(nodes, &starts);
    let run_at = |node: usize| runs.partition_point(|run| run.nodes.start <= node) - 1;
    // Where a call comes back is reached through the call, not from outside, unless the
    // region was made for it.
    let returned_to: BTreeSet<usize> = runs.iter().filter_map(|run| run.comes_back).collect();
    let roots: Vec<usize> = entries
        .iter()
        .map(|&node| run_at(node))
        .enumerate()
        .filter(|&(i, run)| i == 0 || !returned_to.contains(&run))
        .map(|(_, run)| run)
        .collect();
    let loops = natural_loops(&runs, &roots);

    let mut users = vec![0usize; runs.len()];
    for &entry in &entries {
        let reached = reach(&runs, [run_at(entry)]);
        for (run, users) in users.iter_mut().enumerate() {
            *users += reached.contains(run) as usize;
        }
    }

    let mut allowance = nodes.len() / GROWTH_DIVISOR;
    let mut parts = Vec::new();
    let mut direct = BTreeSet::new();
    // Where a part stopped short, and entries with no part: where the base is entered.
    let mut cuts = BTreeSet::new();
    for &entry in &entries {
        let start = run_at(entry);
        let reached = reach(&runs, [start]);
        // A cut costs a link each time control reaches it. Leaving the innermost loop is rare
        // next to going around it; anywhere else, control may pass the cut every time.
        let innermost = loops
            .iter()
            .filter(|body| body.contains(start))
            .min_by_key(|body| body.len());
        let needed = match innermost {
            Some(body) => reached.intersection(body),
            None => reached,
        };
        let cost = |run: usize| match users[run] {
            1 => 0,
            _ => runs[run].nodes.len(),
        };
        let needed_runs = || (0..runs.len()).filter(|&run| needed.contains(run));
        let limit = allowance.min(config.max_shared as usize);
        let mut copied: usize = needed_runs().map(cost).sum();
        if copied > limit || needed_runs().any(|run| runs[run].calls_inside) {
            cuts.insert(start);
            continue;
        }
        let mut part = Set::new(runs.len());
        // Nearest first, so what follows a loop is copied before what follows that.
        let mut work = VecDeque::from([start]);
        while let Some(at) = work.pop_front() {
            if part.contains(at) {
                continue;
            }
            if !needed.contains(at) {
                if runs[at].calls_inside || copied + cost(at) > limit {
                    cuts.insert(at);
                    continue;
                }
                copied += cost(at);
            }
            part.insert(at);
            work.extend(&runs[at].successors);
        }
        allowance -= copied;
        direct.insert(start);
        parts.push(Part {
            entries: vec![nodes[entry].range.start],
            covered: covered(nodes, &runs, &part),
        });
    }
    if parts.is_empty() {
        return parts;
    }
    // A cut at another entry's part is served by that part.
    let mut base: BTreeSet<usize> = cuts.difference(&direct).copied().collect();
    base.extend(returns.into_iter().map(run_at));
    if !base.is_empty() {
        let closed = reach(&runs, base.iter().copied());
        let start = |&run: &usize| nodes[runs[run].nodes.start].range.start;
        parts.push(Part {
            entries: base.iter().map(start).collect(),
            covered: covered(nodes, &runs, &closed),
        });
    }
    parts
}

/// The bytes of `set`, adjacent instructions joined.
fn covered(nodes: &[Node], runs: &[Run], set: &Set) -> Vec<Range<u64>> {
    let mut out: Vec<Range<u64>> = Vec::new();
    let chosen = runs.iter().enumerate().filter(|&(i, _)| set.contains(i));
    for node in chosen.flat_map(|(_, run)| &nodes[run.nodes.clone()]) {
        match out.last_mut() {
            Some(last) if node.range.start <= last.end => last.end = last.end.max(node.range.end),
            _ => out.push(node.range.clone()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One-byte instructions at `0..`, each with the given successors.
    fn nodes(successors: &[&[usize]]) -> Vec<Node> {
        let node = |(i, next): (usize, &&[usize])| Node {
            range: i as u64..i as u64 + 1,
            successors: next.to_vec(),
            returns_to: None,
            comes_back: None,
        };
        successors.iter().enumerate().map(node).collect()
    }

    /// `code` with the call at each `(at, back)` coming back to `back`.
    fn coming_back(mut code: Vec<Node>, calls: &[(usize, usize)]) -> Vec<Node> {
        for &(at, back) in calls {
            code[at].comes_back = Some(back);
        }
        code
    }

    fn split(nodes: &[Node], entries: &[u64], max_shared: u32) -> Vec<(Vec<u64>, Vec<Range<u64>>)> {
        partition(nodes, entries, SplitConfig { max_shared })
            .into_iter()
            .map(|part| (part.entries, part.covered))
            .collect()
    }

    #[test]
    fn straight_line_code_splits_at_each_call_without_copies() {
        // Calls at 1 and 3 leave the region.
        let code = nodes(&[&[1], &[], &[3], &[], &[5], &[]]);
        assert_eq!(
            split(&code, &[0, 2, 4], 0),
            [
                (vec![0], vec![0..2]),
                (vec![2], vec![2..4]),
                (vec![4], vec![4..6]),
            ]
        );
    }

    /// 0 enters a loop at 1..=2, whose call at 2 returns to 3, which repeats or leaves by 4..=7.
    fn loop_around_a_call() -> Vec<Node> {
        let code = nodes(&[&[1], &[2], &[], &[1, 4], &[5], &[6], &[7], &[]]);
        coming_back(code, &[(2, 3)])
    }

    #[test]
    fn a_loop_around_a_call_is_copied_into_the_return() {
        assert_eq!(
            split(&loop_around_a_call(), &[0, 3], 2),
            [(vec![0], vec![0..3]), (vec![3], vec![1..8])]
        );
    }

    #[test]
    fn an_entry_past_the_limit_has_no_part() {
        assert!(
            split(&loop_around_a_call(), &[0, 3], 1).is_empty(),
            "both entries share the loop, so neither fits"
        );
    }

    #[test]
    fn a_part_is_cut_where_control_leaves_its_loop() {
        // The call at 1 comes back to 2, which repeats it or leaves for 3..=5, which 6 shares.
        let code = nodes(&[&[1], &[], &[1, 3], &[4], &[5], &[], &[3]]);
        let code = coming_back(code, &[(1, 2)]);
        assert_eq!(
            split(&code, &[0, 2, 6], 1),
            [
                (vec![0], vec![0..2]),
                (vec![2], vec![1..3]),
                (vec![3, 6], vec![3..7]),
            ]
        );
    }

    #[test]
    fn a_path_off_any_loop_is_never_cut() {
        // 0 and 4 share 1..=3, which ends in a call that comes back elsewhere.
        let code = nodes(&[&[1], &[2], &[3], &[], &[1]]);
        assert!(split(&code, &[0, 4], 2).is_empty());
    }

    #[test]
    fn a_loop_too_big_to_copy_is_whole_in_the_base() {
        // 0..=1 belongs to its entry; 2 and 3 enter a call-free loop at 2..=4 that 5 leaves.
        let code = nodes(&[&[1], &[], &[3], &[4], &[2, 5], &[]]);
        assert_eq!(
            split(&code, &[0, 2, 3], 1),
            [(vec![0], vec![0..2]), (vec![2, 3], vec![2..6])]
        );
    }

    #[test]
    fn copies_stop_when_the_region_has_grown_enough() {
        // Every entry reaches the same four-instruction tail.
        let code = nodes(&[&[4], &[4], &[4], &[4], &[5], &[6], &[7], &[]]);
        assert_eq!(
            split(&code, &[0, 1, 2], 4),
            [(vec![0], vec![0..1, 4..8]), (vec![1, 2], vec![1..3, 4..8])]
        );
    }

    #[test]
    fn a_call_to_inside_the_region_and_its_return_stay_in_the_base() {
        // 1 calls 4 and returns to 2; the call at 2 leaves and returns to 3.
        let mut code = nodes(&[&[1], &[4, 2], &[], &[], &[]]);
        code[1].returns_to = Some(2);
        assert_eq!(
            split(&code, &[0, 3], 8),
            [(vec![3], vec![3..4]), (vec![0, 2], vec![0..3, 4..5])]
        );
    }

    #[test]
    fn recursion_entered_only_at_the_top_is_not_split() {
        let mut code = nodes(&[&[0, 1], &[]]);
        code[0].returns_to = Some(1);
        assert!(split(&code, &[0], 8).is_empty());
    }

    #[test]
    fn an_entry_that_is_no_instruction_is_dropped() {
        let code = nodes(&[&[1], &[]]);
        assert_eq!(split(&code, &[0, 9], 8), [(vec![0], vec![0..2])]);
    }
}
