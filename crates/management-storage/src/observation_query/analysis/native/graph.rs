//! Physical membership follows the same gap and quarantine rules as SQLite.
use super::Member;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub(super) struct Edge {
    pub(super) revision: u64,
    pub(super) parent: String,
    pub(super) child: String,
    pub(super) usable: bool,
}

/// `edges` contains only the latest active version of each pair at R. The
/// storage boundary has already checked source retention and deletion cuts.
pub(super) fn resolve(
    physical: &BTreeSet<String>,
    edges: Vec<Edge>,
    roots: &BTreeMap<String, Option<String>>,
) -> (Vec<Member>, Vec<(String, String)>) {
    let mut parents = BTreeMap::<String, (String, u64)>::new();
    let mut gaps = BTreeMap::<String, String>::new();
    let mut successors = BTreeMap::<String, Vec<String>>::new();
    for edge in edges {
        if edge.parent == edge.child {
            gaps.insert(edge.child, "lineage_cycle".into());
            continue;
        }
        if !edge.usable {
            gaps.insert(edge.child, "predecessor_unavailable".into());
            continue;
        }
        if parents.contains_key(&edge.child) {
            gaps.insert(edge.child.clone(), "competing_predecessors".into());
        }
        parents.insert(edge.child.clone(), (edge.parent.clone(), edge.revision));
        successors.entry(edge.parent).or_default().push(edge.child);
    }
    for children in successors.values().filter(|children| children.len() > 1) {
        for child in children {
            gaps.insert(child.clone(), "competing_successors".into());
        }
    }

    let mut connected = physical.clone();
    let mut queue: VecDeque<_> = physical.iter().cloned().collect();
    while let Some(id) = queue.pop_front() {
        if !gaps.contains_key(&id)
            && let Some((parent, _)) = parents.get(&id)
            && connected.insert(parent.clone())
        {
            queue.push_back(parent.clone());
        }
        for child in successors.get(&id).into_iter().flatten() {
            if !gaps.contains_key(child) && connected.insert(child.clone()) {
                queue.push_back(child.clone());
            }
        }
    }

    let mut members = Vec::with_capacity(connected.len());
    let mut resolved = BTreeMap::<String, (String, Option<String>)>::new();
    let mut group_edges = BTreeMap::<String, BTreeSet<u64>>::new();
    for id in &connected {
        let mut node = id.clone();
        let mut seen = BTreeSet::new();
        let mut path = Vec::<(String, u64)>::new();
        let mut gap = None;
        let mut cycle = false;
        loop {
            if let Some((root, reason)) = resolved.get(&node) {
                node = root.clone();
                gap = reason.clone();
                break;
            }
            if let Some(reason) = gaps.get(&node) {
                gap = Some(reason.clone());
                break;
            }
            if !seen.insert(node.clone()) {
                cycle = true;
                gap = Some("lineage_cycle".into());
                break;
            }
            let Some((parent, revision)) = parents.get(&node) else {
                break;
            };
            path.push((node.clone(), *revision));
            node = parent.clone();
        }
        if cycle {
            for (child, _) in &path {
                resolved.insert(child.clone(), (child.clone(), gap.clone()));
                gaps.insert(child.clone(), "lineage_cycle".into());
            }
            node = id.clone();
        } else {
            resolved.insert(node.clone(), (node.clone(), gap.clone()));
            for (child, revision) in path {
                resolved.insert(child, (node.clone(), gap.clone()));
                group_edges
                    .entry(node.clone())
                    .or_default()
                    .insert(revision);
            }
        }
        let predecessor = if gaps.contains_key(id) {
            None
        } else {
            parents.get(id).map(|parent| parent.0.clone())
        };
        if gap.is_none() && roots.get(&node) == Some(&None) {
            gap = Some(
                if predecessor.is_some() {
                    "ancestor_predecessor_unknown"
                } else {
                    "predecessor_unknown"
                }
                .into(),
            );
        }
        members.push(Member {
            id: id.clone(),
            anchor: node,
            predecessor,
            gap,
            edge_versions: Vec::new(),
        });
    }

    let mut captured_roots = BTreeMap::new();
    for member in &mut members {
        if let Some(edges) = group_edges.remove(&member.anchor) {
            member.edge_versions = edges.into_iter().collect();
        }
        if let Some(Some(proof)) = roots.get(&member.anchor) {
            captured_roots.insert(member.anchor.clone(), proof.clone());
        }
    }
    (members, captured_roots.into_iter().collect())
}

#[cfg(test)]
#[path = "graph/tests.rs"]
mod tests;
