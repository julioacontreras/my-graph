//! Copies of a graph share what has not changed: random changes to one must
//! never be seen in the others.

use mygraph_core::{Adjacent, Change, ConstraintKind, Graph, PropertyMap, Value, ValueRange};

/// Everything a graph answers, as text.
fn dump(g: &Graph) -> String {
    let mut out = format!("{} {} {:?}\n", g.node_count(), g.relationship_count(), g.indexes());
    let ends = |a: &Adjacent| (a.rel(), a.other(), a.rel_type);
    for (id, node) in g.nodes() {
        let outgoing: Vec<_> = node.outgoing().iter().map(ends).collect();
        let incoming: Vec<_> = node.incoming().iter().map(ends).collect();
        out += &format!("{:?} {} {outgoing:?} {incoming:?}\n", g.node_value(id), node.updated_at);
    }
    for (id, _) in g.relationships() {
        out += &format!("{:?}\n", g.relationship_value(id));
    }
    for label in ["A", "B"] {
        let all = ValueRange::Between { low: Some(Value::from(0)), high: None };
        out += &format!("{:?} {:?}\n", g.node_ids_with_label(label), g.nodes_by_range(label, "v", &all));
        for v in 0..20 {
            out += &format!("{:?}", g.nodes_by_property(label, "v", &Value::from(v)));
        }
    }
    for t in ["R", "S"] {
        out += &format!("{:?}\n", g.relationship_ids_with_type(t).collect::<Vec<_>>());
    }
    out + &format!("{:?} {:?} {:?}", g.label_names(), g.constraints(), g.property_keys())
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

fn change(rng: &mut Rng, next: &mut u64, ts: u64) -> Change {
    let label = |rng: &mut Rng| ["A", "B"][rng.below(2) as usize].to_string();
    let value = |rng: &mut Rng| Value::from(rng.below(20) as i64);
    // the few first nodes get most of the relationships
    let node = |rng: &mut Rng, next: u64| if rng.below(3) == 0 { rng.below(next) } else { rng.below(4) };
    *next += 1;
    match rng.below(20) {
        0..=4 => Change::CreateNode {
            id: *next,
            labels: vec![label(rng)],
            properties: PropertyMap::from([("v".into(), value(rng)), ("name".into(), Value::from("x"))]),
            created_at: ts,
            updated_at: ts,
        },
        5..=12 => Change::CreateRelationship {
            id: *next,
            start: node(rng, *next),
            end: node(rng, *next),
            rel_type: ["R", "S"][rng.below(2) as usize].into(),
            properties: PropertyMap::from([("w".into(), value(rng))]),
        },
        13 | 14 => Change::DeleteRelationship { id: rng.below(*next) },
        15 => Change::DeleteNode { id: rng.below(*next) },
        16 | 17 => {
            let key = ["v", "other"][rng.below(2) as usize].into();
            let value = (rng.below(4) > 0).then(|| value(rng));
            Change::SetNodeProperty { id: node(rng, *next), key, value, ts }
        }
        18 => Change::SetRelationshipProperty { id: rng.below(*next), key: "w".into(), value: Some(value(rng)) },
        _ if rng.below(2) == 0 => Change::AddLabel { id: node(rng, *next), label: label(rng), ts },
        _ => Change::RemoveLabel { id: node(rng, *next), label: label(rng), ts },
    }
}

#[test]
fn random_changes_never_reach_the_copies() {
    for seed in 1..=4 {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
        let mut g = Graph::new(0);
        let index = Change::CreateIndex { name: "i".into(), label: "A".into(), key: "v".into() };
        g.apply(&index).unwrap();
        for id in 0..4 {
            let labels = vec!["A".into()];
            let create =
                Change::CreateNode { id, labels, properties: PropertyMap::new(), created_at: 0, updated_at: 0 };
            g.apply(&create).unwrap();
        }
        let mut next = 4;
        let mut copies: Vec<(Graph, String)> = Vec::new();
        for round in 0..12 {
            // a copy that changes and is thrown away, as when a transaction is undone
            let before = dump(&g);
            let mut lost = g.clone();
            let mut lost_next = next;
            for ts in 0..300 {
                let _ = lost.apply(&change(&mut rng, &mut lost_next, ts));
            }
            assert_ne!(dump(&lost), before);
            assert_eq!(dump(&g), before);

            // and one that replaces the original; undoing it all gives the same,
            // but for the order of the labels and relationships of each node
            copies.push((g.clone(), before));
            let mut undo = Vec::new();
            for ts in 0..300 {
                undo.extend(g.apply(&change(&mut rng, &mut next, ts)).ok().flatten());
            }
            if round == 5 {
                let kind = ConstraintKind::NotNull;
                let (name, label, key) = ("c".to_string(), "B".to_string(), "name".to_string());
                let _ = g.apply(&Change::CreateConstraint { name, label, key, kind, owns_index: false });
            }
            let mut undone = g.clone();
            undo.iter().rev().for_each(|c| drop(undone.apply(c).unwrap()));
            let old = &copies.last().unwrap().0;
            assert!(undone.nodes().map(|(id, n)| (id, n.degree())).eq(old.nodes().map(|(id, n)| (id, n.degree()))));
            let sorted = |g: &Graph, id| {
                g.node_value(id).map(|mut n| {
                    n.labels.sort();
                    n
                })
            };
            assert!((0..next).all(|id| sorted(&undone, id) == sorted(old, id)));
        }
        assert!(g.nodes().any(|(_, n)| n.degree() > 100), "long lists too");
        for (copy, expected) in &copies {
            assert_eq!(&dump(copy), expected);
        }
    }
}
