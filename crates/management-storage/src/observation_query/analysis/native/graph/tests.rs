use super::*;

fn ids(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).into()).collect()
}

fn edge(revision: u64, parent: &str, child: &str, usable: bool) -> Edge {
    Edge {
        revision,
        parent: parent.into(),
        child: child.into(),
        usable,
    }
}

fn member<'a>(members: &'a [Member], id: &str) -> &'a Member {
    members.iter().find(|member| member.id == id).unwrap()
}

#[test]
fn disconnected_edges_never_expand_the_seed_population() {
    let (members, _) = resolve(
        &ids(&["selected"]),
        vec![edge(1, "unrelated-parent", "unrelated-child", true)],
        &BTreeMap::new(),
    );
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].id, "selected");
    assert_eq!(members[0].anchor, "selected");
    assert_eq!(members[0].predecessor, None);
    assert_eq!(members[0].gap, None);
    assert!(members[0].edge_versions.is_empty());
}

#[test]
fn multiple_seeds_expand_one_chain_and_capture_each_proof_once() {
    // The anchor sorts after its descendants, so proof ownership follows the
    // first physical member rather than assuming the anchor is first.
    let roots = BTreeMap::from([
        ("z-root".into(), Some("root-proof".into())),
        ("unrelated".into(), Some("unrelated-proof".into())),
    ]);
    let (members, proofs) = resolve(
        &ids(&["a-middle", "b-leaf"]),
        vec![
            edge(7, "z-root", "a-middle", true),
            edge(9, "a-middle", "b-leaf", true),
        ],
        &roots,
    );
    assert_eq!(members.len(), 3);
    assert!(members.iter().all(|member| member.anchor == "z-root"));
    assert_eq!(
        member(&members, "b-leaf").predecessor.as_deref(),
        Some("a-middle")
    );
    assert_eq!(
        members
            .iter()
            .flat_map(|member| &member.edge_versions)
            .copied()
            .collect::<Vec<_>>(),
        vec![7, 9]
    );
    assert_eq!(proofs, vec![("z-root".into(), "root-proof".into())]);
    assert!(members.iter().all(|member| member.gap.is_none()));
}

#[test]
fn competing_successors_split_groups_and_block_implicit_expansion() {
    let edges = || vec![edge(1, "a", "b", true), edge(2, "a", "c", true)];
    let (selected, _) = resolve(&ids(&["a"]), edges(), &BTreeMap::new());
    assert_eq!(selected.len(), 1);
    let (members, _) = resolve(&ids(&["a", "b", "c"]), edges(), &BTreeMap::new());
    for id in ["b", "c"] {
        let child = member(&members, id);
        assert_eq!(child.anchor, id);
        assert_eq!(child.predecessor, None);
        assert_eq!(child.gap.as_deref(), Some("competing_successors"));
        assert!(child.edge_versions.is_empty());
    }
}

#[test]
fn competing_predecessors_keep_the_child_independent() {
    let (members, _) = resolve(
        &ids(&["child"]),
        vec![edge(1, "a", "child", true), edge(2, "b", "child", true)],
        &BTreeMap::new(),
    );
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].anchor, "child");
    assert_eq!(members[0].predecessor, None);
    assert_eq!(members[0].gap.as_deref(), Some("competing_predecessors"));
}

#[test]
fn cycles_and_self_edges_keep_members_separate_without_used_proofs() {
    let (members, _) = resolve(
        &ids(&["a", "self"]),
        vec![
            edge(1, "a", "b", true),
            edge(2, "b", "a", true),
            edge(3, "self", "self", true),
        ],
        &BTreeMap::new(),
    );
    assert_eq!(members.len(), 3);
    for member in members {
        assert_eq!(member.anchor, member.id);
        assert_eq!(member.predecessor, None);
        assert_eq!(member.gap.as_deref(), Some("lineage_cycle"));
        assert!(member.edge_versions.is_empty());
    }
}

#[test]
fn native_presence_without_a_root_proof_reports_member_specific_gaps() {
    let roots = BTreeMap::from([("root".into(), None)]);
    let (members, _) = resolve(&ids(&["leaf"]), vec![edge(1, "root", "leaf", true)], &roots);
    assert_eq!(
        member(&members, "root").gap.as_deref(),
        Some("predecessor_unknown")
    );
    assert_eq!(
        member(&members, "leaf").gap.as_deref(),
        Some("ancestor_predecessor_unknown")
    );
    let (standalone, _) = resolve(&ids(&["root"]), vec![], &roots);
    assert_eq!(standalone[0].gap.as_deref(), Some("predecessor_unknown"));
}

#[test]
fn unavailable_predecessor_preserves_the_proven_suffix() {
    let (members, _) = resolve(
        &ids(&["a", "d"]),
        vec![
            edge(1, "a", "deleted", false),
            edge(2, "deleted", "c", false),
            edge(3, "c", "d", true),
        ],
        &BTreeMap::from([("c".into(), None)]),
    );
    assert_eq!(
        members
            .iter()
            .map(|member| member.id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "c", "d"]
    );
    assert_eq!(member(&members, "a").anchor, "a");
    assert_eq!(member(&members, "c").anchor, "c");
    assert_eq!(member(&members, "c").predecessor, None);
    assert_eq!(member(&members, "d").anchor, "c");
    assert_eq!(member(&members, "d").predecessor.as_deref(), Some("c"));
    assert_eq!(
        member(&members, "c").gap.as_deref(),
        Some("predecessor_unavailable")
    );
    assert_eq!(
        member(&members, "d").gap.as_deref(),
        Some("predecessor_unavailable")
    );
    assert_eq!(
        members
            .iter()
            .flat_map(|member| &member.edge_versions)
            .copied()
            .collect::<Vec<_>>(),
        vec![3]
    );
}
