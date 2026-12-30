//! Shared iterative, cycle-safe tree traversal helpers used by both folder and tag hierarchies.
//!
//! Every traversal uses an explicit heap stack and a `visited` set so deeply nested chains
//! (50,000+ levels) never overflow the call stack and corrupt parent cycles terminate cleanly
//! without repeating breadcrumbs or silently hiding cyclic entries.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

/// Hard cap on descendant collection to protect against pathological graphs.
pub(crate) const MAX_DESCENDANTS: usize = 1_000_000;

/// Maximum number of ancestor segments emitted by [`ancestor_path`].
pub(crate) const MAX_ANCESTOR_HOPS: usize = 64;

/// One visible row produced by [`flatten_expanded_tree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlattenedTreeNode<Id> {
    pub id: Id,
    pub parent_id: Option<Id>,
    pub depth: u32,
    pub has_children: bool,
    pub expanded: bool,
}

/// Iteratively collects every descendant strictly below `root`, deduplicating with a `HashSet`
/// and capping output at [`MAX_DESCENDANTS`].
pub(crate) fn collect_descendants<Id, I, F>(root: Id, mut children_of: F) -> HashSet<Id>
where
    Id: Copy + Eq + Hash,
    I: IntoIterator<Item = Id>,
    F: FnMut(Id) -> I,
{
    let mut out = HashSet::new();
    let mut stack = vec![root];
    while let Some(current) = stack.pop() {
        for child in children_of(current) {
            if child != root && out.insert(child) {
                stack.push(child);
                if out.len() >= MAX_DESCENDANTS {
                    return out;
                }
            }
        }
    }
    out
}

/// Builds a `" / "`-joined breadcrumb path of ancestors strictly above `id`.
///
/// Stops immediately on the first repeated node (breaking self-parent and multi-node cycles)
/// or once [`MAX_ANCESTOR_HOPS`] ancestors have been collected.
pub(crate) fn ancestor_path<'a, Id, F>(id: Id, first_parent: Option<Id>, mut lookup: F) -> String
where
    Id: Copy + Eq + Hash,
    F: FnMut(Id) -> Option<(&'a str, Option<Id>)>,
{
    let mut parts: Vec<&'a str> = Vec::new();
    let mut cursor = first_parent;
    let mut seen = HashSet::from([id]);
    while let Some(current) = cursor {
        if !seen.insert(current) || parts.len() >= MAX_ANCESTOR_HOPS {
            break;
        }
        let Some((name, next_parent)) = lookup(current) else {
            break;
        };
        parts.push(name);
        cursor = next_parent;
    }
    parts.reverse();
    parts.join(" / ")
}

/// Classifies every unvisited node in `raw_parent` as acyclic or cyclic in strict `O(V)` time
/// using a single 3-state memo (`0` = on active walk, `1` = acyclic, `2` = cyclic).
///
/// Pre-seeds every node in `visited` as acyclic so collapsed descendants of valid roots stop as
/// soon as they reach an already-visited ancestor instead of re-walking to root. Returns every
/// unvisited node whose parent chain enters a cycle.
pub(crate) fn collect_cyclic_orphans<Id>(
    raw_parent: &HashMap<Id, Option<Id>>,
    visited: &HashSet<Id>,
) -> Vec<Id>
where
    Id: Copy + Eq + Hash,
{
    const VISITING: u8 = 0;
    const ACYCLIC: u8 = 1;
    const CYCLIC: u8 = 2;

    let mut state: HashMap<Id, u8> = HashMap::with_capacity(raw_parent.len());
    for &id in visited {
        state.insert(id, ACYCLIC);
    }
    let mut path: Vec<Id> = Vec::new();
    let mut orphans: Vec<Id> = Vec::new();

    for &start in raw_parent.keys() {
        if state.contains_key(&start) {
            continue;
        }
        path.clear();
        let mut cur = Some(start);
        let outcome = loop {
            let Some(node) = cur else {
                break ACYCLIC;
            };
            if let Some(&known) = state.get(&node) {
                break if known == VISITING { CYCLIC } else { known };
            }
            state.insert(node, VISITING);
            path.push(node);
            cur = raw_parent
                .get(&node)
                .copied()
                .flatten()
                .filter(|p| *p != node && raw_parent.contains_key(p));
        };
        for &node in &path {
            state.insert(node, outcome);
            if outcome == CYCLIC {
                orphans.push(node);
            }
        }
    }
    orphans
}

/// Flattens an expanded parent-pointer forest into visible rows iteratively and cycle-safely.
///
/// - Self-parent links (`parent == id`) and links to missing parents are treated as roots.
/// - Roots and each parent's direct children are ordered with `sort_siblings`.
/// - Collapsed branches of valid roots remain hidden.
/// - Nodes trapped in a disconnected corrupt parent cycle are appended at depth `0` (sorted with
///   `sort_siblings`) so they remain visible and repairable instead of disappearing silently.
pub(crate) fn flatten_expanded_tree<Id, I, S>(
    nodes: I,
    expanded: &HashSet<Id>,
    mut sort_siblings: S,
) -> Vec<FlattenedTreeNode<Id>>
where
    Id: Copy + Eq + Hash,
    I: IntoIterator<Item = (Id, Option<Id>)>,
    S: FnMut(&mut Vec<Id>),
{
    let mut raw_parent: HashMap<Id, Option<Id>> = HashMap::new();
    for (id, parent) in nodes {
        raw_parent.insert(id, parent);
    }
    if raw_parent.is_empty() {
        return Vec::new();
    }

    let mut roots: Vec<Id> = Vec::new();
    let mut children: HashMap<Id, Vec<Id>> = HashMap::new();
    for (&id, &parent) in &raw_parent {
        match parent {
            Some(p) if p != id && raw_parent.contains_key(&p) => {
                children.entry(p).or_default().push(id);
            }
            _ => roots.push(id),
        }
    }

    sort_siblings(&mut roots);
    for kids in children.values_mut() {
        sort_siblings(kids);
    }

    let mut visited: HashSet<Id> = HashSet::with_capacity(roots.len());
    let mut out: Vec<FlattenedTreeNode<Id>> = Vec::with_capacity(roots.len());
    // Explicit stack: (id, depth, parent_id). Push in reverse so first-sorted pops first.
    let mut stack: Vec<(Id, u32, Option<Id>)> = Vec::with_capacity(roots.len());
    for &root in roots.iter().rev() {
        stack.push((root, 0, None));
    }

    while let Some((id, depth, parent_id)) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        let kids = children.get(&id).map(Vec::as_slice).unwrap_or(&[]);
        let has_children = !kids.is_empty();
        let is_expanded = has_children && expanded.contains(&id);
        out.push(FlattenedTreeNode {
            id,
            parent_id,
            depth,
            has_children,
            expanded: is_expanded,
        });
        if is_expanded {
            for &kid in kids.iter().rev() {
                if !visited.contains(&kid) {
                    stack.push((kid, depth + 1, Some(id)));
                }
            }
        }
    }

    // Defensive fallback: any node stuck in a corrupt parent cycle (walking `parent` loops
    // without reaching a root) surfaces at depth 0 while collapsed valid descendants stay hidden.
    if visited.len() < raw_parent.len() {
        let mut orphans = collect_cyclic_orphans(&raw_parent, &visited);
        sort_siblings(&mut orphans);
        for id in orphans {
            if !visited.insert(id) {
                continue;
            }
            let has_children = children.get(&id).is_some_and(|k| !k.is_empty());
            let is_expanded = has_children && expanded.contains(&id);
            out.push(FlattenedTreeNode {
                id,
                parent_id: raw_parent.get(&id).copied().flatten(),
                depth: 0,
                has_children,
                expanded: is_expanded,
            });
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_descendants_handles_deep_chains_cycles_and_diamonds() {
        // 50,000-node deep chain without stack overflow.
        const DEPTH: u32 = 50_000;
        let deep = collect_descendants(1u32, |id| (id < DEPTH).then_some(id + 1));
        assert_eq!(deep.len(), (DEPTH - 1) as usize);
        assert!(!deep.contains(&1));
        assert!(deep.contains(&DEPTH));

        // 2-cycle and diamond graph: root 1 -> [2, 3], 2 -> [4, 1], 3 -> [4], 4 -> [2].
        let mut adj: HashMap<u32, Vec<u32>> = HashMap::new();
        adj.insert(1, vec![2, 3]);
        adj.insert(2, vec![4, 1]);
        adj.insert(3, vec![4]);
        adj.insert(4, vec![2]);
        let found = collect_descendants(1u32, |id| adj.get(&id).into_iter().flatten().copied());
        assert_eq!(found, HashSet::from([2, 3, 4]));
    }

    #[test]
    fn ancestor_path_breaks_cycles_and_caps_at_64_hops() {
        // Normal chain: 1 ("Root") -> 2 ("Mid") -> 3 ("Leaf")
        let names = HashMap::from([(1u32, "Root"), (2, "Mid"), (3, "Leaf")]);
        let parents = HashMap::from([(2u32, 1u32), (3, 2)]);
        assert_eq!(
            ancestor_path(3, parents.get(&3).copied(), |id| {
                names.get(&id).map(|&n| (n, parents.get(&id).copied()))
            }),
            "Root / Mid"
        );
        assert_eq!(
            ancestor_path(1, parents.get(&1).copied(), |id| {
                names.get(&id).map(|&n| (n, parents.get(&id).copied()))
            }),
            ""
        );

        // 2-node cycle: 10 ("Alpha") <-> 20 ("Beta")
        let cyc_names = HashMap::from([(10u32, "Alpha"), (20, "Beta")]);
        let cyc_parents = HashMap::from([(10u32, 20u32), (20, 10)]);
        assert_eq!(
            ancestor_path(10, cyc_parents.get(&10).copied(), |id| {
                cyc_names
                    .get(&id)
                    .map(|&n| (n, cyc_parents.get(&id).copied()))
            }),
            "Beta"
        );

        // Self-parent cycle: 30 ("Loop") -> 30
        let self_names = HashMap::from([(30u32, "Loop")]);
        assert_eq!(
            ancestor_path(30, Some(30), |id| self_names
                .get(&id)
                .map(|&n| (n, Some(id)))),
            ""
        );

        // Deep chain caps at 64 ancestors.
        let deep_names: Vec<String> = (0..100u32).map(|i| format!("n{i}")).collect();
        let path = ancestor_path(99u32, Some(98), |id| {
            Some((deep_names[id as usize].as_str(), id.checked_sub(1)))
        });
        assert_eq!(path.split(" / ").count(), MAX_ANCESTOR_HOPS);
        assert!(path.ends_with("n98"));
    }

    #[test]
    fn flatten_expanded_tree_preserves_order_surfaces_cycles_and_handles_deep_chains() {
        // Valid tree with collapsed branch + missing-parent orphan + self-parent + 2-cycle.
        // 1 (root, expanded) -> [2 (collapsed) -> [3], 4 (leaf)]
        // 5 (missing parent 999 -> treated as root)
        // 6 (self-parent -> treated as root)
        // 7 <-> 8 (2-cycle -> surfaced at depth 0)
        let nodes = vec![
            (1u32, None),
            (2, Some(1)),
            (3, Some(2)),
            (4, Some(1)),
            (5, Some(999)),
            (6, Some(6)),
            (7, Some(8)),
            (8, Some(7)),
        ];
        let expanded = HashSet::from([1u32]);
        let flat = flatten_expanded_tree(nodes, &expanded, |ids| ids.sort_unstable());
        let summary: Vec<(u32, u32, bool, bool)> = flat
            .iter()
            .map(|n| (n.id, n.depth, n.has_children, n.expanded))
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, 0, true, true),
                (2, 1, true, false),
                // 3 stays hidden because 2 is collapsed
                (4, 1, false, false),
                (5, 0, false, false),
                (6, 0, false, false),
                (7, 0, true, false),
                (8, 0, true, false),
            ]
        );

        // 50,000-node fully expanded deep chain succeeds without stack overflow.
        const DEPTH: u32 = 50_000;
        let chain: Vec<(u32, Option<u32>)> = (1..=DEPTH)
            .map(|id| (id, (id > 1).then_some(id - 1)))
            .collect();
        let all_expanded: HashSet<u32> = (1..=DEPTH).collect();
        let flat_chain = flatten_expanded_tree(chain, &all_expanded, |ids| ids.sort_unstable());
        assert_eq!(flat_chain.len(), DEPTH as usize);
        assert_eq!(flat_chain[0].id, 1);
        assert_eq!(flat_chain[0].depth, 0);
        assert_eq!(flat_chain[DEPTH as usize - 1].id, DEPTH);
        assert_eq!(flat_chain[DEPTH as usize - 1].depth, DEPTH - 1);
    }

    #[test]
    fn flatten_expanded_tree_collapsed_50k_chain_runs_in_linear_time() {
        const DEPTH: u32 = 50_000;
        let mut nodes: Vec<(u32, Option<u32>)> = (1..=DEPTH)
            .map(|id| (id, (id > 1).then_some(id - 1)))
            .collect();
        // Add a 2-node corrupt cycle alongside the collapsed 50k chain.
        nodes.push((DEPTH + 1, Some(DEPTH + 2)));
        nodes.push((DEPTH + 2, Some(DEPTH + 1)));

        let started = std::time::Instant::now();
        let flat = flatten_expanded_tree(nodes, &HashSet::new(), |ids| ids.sort_unstable());
        let elapsed = started.elapsed();

        let ids_and_depths: Vec<(u32, u32, bool, bool)> = flat
            .iter()
            .map(|n| (n.id, n.depth, n.has_children, n.expanded))
            .collect();
        assert_eq!(
            ids_and_depths,
            vec![
                (1, 0, true, false),
                (DEPTH + 1, 0, true, false),
                (DEPTH + 2, 0, true, false),
            ]
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "50k collapsed chain must finish in O(V), took {elapsed:?}"
        );
    }
}
