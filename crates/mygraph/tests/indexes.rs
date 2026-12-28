//! Property indexes and MATCH planning: indexed and planned queries must return
//! exactly what a plain scan in written order returns.

use mygraph::{params, Database, Params, Value};

fn rows(db: &Database, q: &str, p: Params) -> Vec<Vec<Value>> {
    db.execute(q, p).unwrap_or_else(|e| panic!("{q}: {e}")).rows
}

/// Mixed-type data that exercises index key normalization (1 vs 1.0 vs "1").
const SEED: &str = "
    CREATE (:P {k: 1, name: 'int'}), (:P {k: 1.0, name: 'float'}), (:P {k: '1', name: 'str'}),
           (:P {k: true, name: 'bool'}), (:P {k: [1], name: 'list'}), (:P {name: 'none'}),
           (:P:Q {k: 2, name: 'pq'}), (:Q {k: 1, name: 'q only'}), (:P {k: 2.5, name: 'frac'})";

fn seeded(indexed: bool) -> Database {
    let db = Database::in_memory().unwrap();
    if indexed {
        db.execute("CREATE INDEX FOR (n:P) ON (n.k)", params! {}).unwrap();
    }
    db.execute(SEED, params! {}).unwrap();
    db
}

const LOOKUPS: &[&str] = &[
    "MATCH (n:P {k: 1}) RETURN n.name ORDER BY n.name",
    "MATCH (n:P {k: 1.0}) RETURN n.name ORDER BY n.name",
    "MATCH (n:P {k: '1'}) RETURN n.name ORDER BY n.name",
    "MATCH (n:P {k: true}) RETURN n.name ORDER BY n.name",
    "MATCH (n:P {k: [1]}) RETURN n.name ORDER BY n.name",
    "MATCH (n:P {k: 2.5}) RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE n.k = 2 RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE 1 = n.k AND n.name <> 'float' RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE n.k IN [1, '1', 2] RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE n.k = null RETURN n.name",
    "MATCH (n:P) WHERE n.k IN null RETURN n.name",
    "MATCH (n:P:Q {k: 2}) RETURN n.name",
    "MATCH (n:Q {k: 1}) RETURN n.name",
    "MATCH (n:P) WHERE n.k > 1 RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE n.k >= 1 AND n.k < 2.5 RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE 2 <= n.k RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE n.k > '' RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE n.k <= true RETURN n.name ORDER BY n.name",
    "MATCH (n:P) WHERE n.k > null RETURN n.name",
    "MATCH (n:P) WHERE n.k > 0 AND n.k < 'z' RETURN n.name",
    "MATCH (n:P) WHERE n.k > 5 AND n.k < 1 RETURN n.name",
    "MATCH (n:P) WHERE n.k > [0] RETURN n.name",
    "MATCH (n:P) WHERE n.k STARTS WITH '1' RETURN n.name",
    "MATCH (n:P) WHERE n.k STARTS WITH 1 RETURN n.name",
];

#[test]
fn index_returns_the_same_rows_as_a_scan() {
    let (plain, indexed) = (seeded(false), seeded(true));
    for q in LOOKUPS {
        assert_eq!(rows(&indexed, q, params! {}), rows(&plain, q, params! {}), "{q}");
    }
}

#[test]
fn index_follows_property_and_label_changes() {
    let (plain, indexed) = (seeded(false), seeded(true));
    let changes = [
        "MATCH (n:P {name: 'int'}) SET n.k = 7",
        "MATCH (n:P {name: 'str'}) REMOVE n.k",
        "MATCH (n:Q {name: 'q only'}) SET n:P",
        "MATCH (n:P {name: 'pq'}) REMOVE n:P",
        "MATCH (n:P {name: 'bool'}) DELETE n",
        "MATCH (n:P {name: 'none'}) SET n += {k: 1}",
        "MATCH (n:P {name: 'frac'}) SET n = {name: 'frac'}",
    ];
    for c in changes {
        plain.execute(c, params! {}).unwrap();
        indexed.execute(c, params! {}).unwrap();
        for q in LOOKUPS.iter().chain(&["MATCH (n:P {k: 7}) RETURN n.name"]) {
            assert_eq!(rows(&indexed, q, params! {}), rows(&plain, q, params! {}), "after `{c}`: {q}");
        }
    }
}

#[test]
fn rollback_restores_the_index() {
    let db = seeded(true);
    {
        let mut tx = db.begin_transaction().unwrap();
        tx.execute("MATCH (n:P {k: 1}) SET n.k = 99", params! {}).unwrap();
        tx.execute("CREATE (:P {k: 99, name: 'new'})", params! {}).unwrap();
        tx.rollback().unwrap();
    }
    assert!(rows(&db, "MATCH (n:P {k: 99}) RETURN n", params! {}).is_empty());
    assert_eq!(rows(&db, "MATCH (n:P {k: 1}) RETURN count(*)", params! {}), vec![vec![Value::Integer(2)]]);
}

#[test]
fn index_ddl() {
    let db = Database::in_memory().unwrap();
    db.execute("CREATE (:A {x: 1}), (:A {x: 2}), (:A {y: 3})", params! {}).unwrap();
    db.execute("CREATE INDEX a_x FOR (n:A) ON (n.x)", params! {}).unwrap();
    db.execute("CREATE INDEX ON :A(y)", params! {}).unwrap();
    db.execute("CREATE INDEX ON :A(y)", params! {}).unwrap(); // Memgraph form is idempotent
    db.execute("CREATE INDEX IF NOT EXISTS FOR (n:A) ON (n.x)", params! {}).unwrap();
    assert!(db.execute("CREATE INDEX FOR (n:A) ON (n.x)", params! {}).is_err());
    assert!(db.execute("CREATE INDEX a_x FOR (n:B) ON (n.z)", params! {}).is_err(), "duplicate name");
    assert!(db.execute("CREATE INDEX FOR (n:A) ON (m.x)", params! {}).is_err(), "wrong variable");

    let shown = rows(&db, "SHOW INDEXES", params! {});
    assert_eq!(
        shown,
        vec![
            vec![Value::from("a_x"), Value::from("A"), Value::from("x"), Value::Integer(2)],
            vec![Value::from("index_A_y"), Value::from("A"), Value::from("y"), Value::Integer(1)],
        ]
    );

    db.execute("DROP INDEX a_x", params! {}).unwrap();
    db.execute("DROP INDEX ON :A(y)", params! {}).unwrap();
    db.execute("DROP INDEX a_x IF EXISTS", params! {}).unwrap();
    assert!(db.execute("DROP INDEX a_x", params! {}).is_err());
    assert!(rows(&db, "SHOW INDEXES", params! {}).is_empty());
    assert_eq!(rows(&db, "MATCH (n:A {x: 2}) RETURN n.x", params! {}), vec![vec![Value::Integer(2)]]);
}

#[test]
fn indexes_are_per_schema() {
    let db = Database::in_memory().unwrap();
    db.execute("CREATE INDEX ON :A(x); CREATE SCHEMA other; USE SCHEMA other", params! {}).unwrap();
    assert!(rows(&db, "SHOW INDEXES", params! {}).is_empty());
}

#[test]
fn index_survives_wal_replay_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Database::open(dir.path()).unwrap();
        db.execute("CREATE INDEX ON :A(x); CREATE (:A {x: 1}), (:A {x: 2})", params! {}).unwrap();
        // dropping the database would checkpoint; leak it to force a WAL replay
        std::mem::forget(db);
    }
    let check = |db: &Database| {
        assert_eq!(rows(db, "SHOW INDEXES", params! {}).len(), 1);
        assert_eq!(rows(db, "MATCH (n:A {x: 2}) RETURN n.x", params! {}), vec![vec![Value::Integer(2)]]);
    };
    // the leaked instance still holds the lock file
    std::fs::remove_file(dir.path().join("LOCK")).ok();
    let db = Database::open(dir.path()).unwrap();
    assert!(db.recovery_info().unwrap().replayed_records > 0);
    check(&db);
    db.checkpoint().unwrap();
    drop(db);
    let db = Database::open(dir.path()).unwrap();
    assert_eq!(db.recovery_info().unwrap().replayed_records, 0);
    check(&db);
}

/// A chain a0 -> a1 -> ... -> a9 plus a few branches, with an index on `:N(i)`.
fn chain(indexed: bool) -> Database {
    let db = Database::in_memory().unwrap();
    if indexed {
        db.execute("CREATE INDEX ON :N(i)", params! {}).unwrap();
    }
    db.execute("UNWIND range(0, 9) AS i CREATE (:N {i: i, even: i % 2 = 0})", params! {}).unwrap();
    db.execute("MATCH (a:N), (b:N) WHERE b.i = a.i + 1 CREATE (a)-[:NEXT]->(b)", params! {}).unwrap();
    db.execute("MATCH (a:N {i: 3}), (b:N {i: 7}) CREATE (a)-[:JUMP]->(b), (b)-[:JUMP]->(a)", params! {}).unwrap();
    db
}

const PLANNED: &[&str] = &[
    // anchored on the last node (reversed path)
    "MATCH (a:N)-[:NEXT]->(b:N)-[:NEXT]->(c:N {i: 5}) RETURN a.i, b.i, c.i",
    // anchored in the middle (split path)
    "MATCH (a:N)-[:NEXT]->(b:N {i: 4})-[r]->(c) RETURN a.i, b.i, type(r), c.i ORDER BY c.i",
    "MATCH (a)<-[:NEXT]-(b:N {i: 4})<-[:NEXT]-(c) RETURN a.i, c.i",
    "MATCH (a)-[]-(b:N {i: 3})-[]-(c) RETURN a.i, c.i ORDER BY a.i, c.i",
    // cross products with WHERE pushed into the match
    "MATCH (a:N), (b:N) WHERE a.i = 2 AND b.i = 8 RETURN a.i, b.i",
    "MATCH (a:N), (b:N) WHERE a.i + b.i = 9 AND a.even RETURN a.i, b.i ORDER BY a.i",
    "MATCH (a:N), (b:N)-[:JUMP]->(c) WHERE a.i = c.i RETURN a.i, b.i ORDER BY a.i",
    // id() and IN lookups
    "MATCH (n) WHERE id(n) = 4 RETURN n.i",
    "MATCH (n) WHERE id(n) IN [1, 3, 3, 99] RETURN n.i ORDER BY n.i",
    "MATCH (n) WHERE id(n) = 4.0 RETURN n.i",
    "MATCH (n) WHERE id(n) = -1 RETURN n.i",
    "MATCH (n:N) WHERE n.i IN [2, 5] RETURN n.i ORDER BY n.i",
    // bound variables from an earlier clause
    "MATCH (a:N {i: 1}) MATCH (b:N)-[:NEXT]->(a) RETURN b.i",
    "UNWIND [3, 6] AS x MATCH (a:N)-[:NEXT]->(b:N {i: x}) RETURN a.i, b.i ORDER BY b.i",
    // inline properties that depend on another variable keep the written order
    "MATCH (a:N {i: 2})-[:NEXT]->(b:N {even: a.even}) RETURN b.i",
    "MATCH (a:N)-[:NEXT]->(b:N {i: a.i + 1}) WHERE a.i = 6 RETURN b.i",
    // OPTIONAL MATCH with a filter
    "MATCH (a:N {i: 9}) OPTIONAL MATCH (a)-[:NEXT]->(b) WHERE b.i > 0 RETURN a.i, b",
    "MATCH (a:N {i: 0}) OPTIONAL MATCH (a)-[:NEXT]->(b) WHERE b.even RETURN a.i, b.i",
    // relationship uniqueness still holds across split paths
    "MATCH (a:N {i: 3})-[r1:JUMP]->(b)-[r2:JUMP]->(c) RETURN a.i, b.i, c.i",
    "MATCH (x)-[r1]->(y {i: 7})-[r2]->(z) WHERE r1 <> r2 RETURN x.i, z.i ORDER BY x.i, z.i",
    // a filter that is false for every row
    "MATCH (a:N), (b:N) WHERE false RETURN a, b",
];

#[test]
fn planned_matches_equal_written_order() {
    // without an index the planner only reorders by label size and WHERE
    // pushdown; with one it also reverses and splits paths
    let (plain, indexed) = (chain(false), chain(true));
    for q in PLANNED {
        let expected = rows(&plain, q, params! {});
        assert_eq!(rows(&indexed, q, params! {}), expected, "{q}");
    }
    // and the plain results are what Cypher says they should be
    assert_eq!(rows(&plain, PLANNED[0], params! {}), vec![vec![3.into(), 4.into(), 5.into()]]);
    assert_eq!(rows(&plain, PLANNED[4], params! {}), vec![vec![2.into(), 8.into()]]);
    assert_eq!(rows(&plain, PLANNED[18], params! {}), vec![vec![3.into(), 7.into(), 3.into()]]);
    assert_eq!(rows(&plain, PLANNED[16], params! {}), vec![vec![9.into(), Value::Null]]);
}

/// The rows of `q` in a canonical order: without ORDER BY, a reversed or split
/// path may legitimately return the same rows in another order.
fn unordered(db: &Database, q: &str, p: Params) -> Vec<String> {
    let mut out: Vec<String> = rows(db, q, p).iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

/// `chain(true)` plus a self-loop on node 5. Relationship ids: 0..=8 NEXT,
/// 9 and 10 JUMP, 11 LOOP.
fn chain_with_loop() -> Database {
    let db = chain(true);
    db.execute("MATCH (n:N {i: 5}) CREATE (n)-[:LOOP]->(n)", params! {}).unwrap();
    db
}

#[test]
fn relationship_id_lookups_equal_a_scan() {
    // `id(r) + 0 = $id` means the same but is not recognised as a lookup, so
    // it gives the scan result to compare against
    let db = chain_with_loop();
    let queries = [
        "MATCH (a)-[r]->(b) WHERE {id} RETURN a.i, b.i, type(r)",
        "MATCH (a)<-[r]-(b) WHERE {id} RETURN a.i, b.i, type(r)",
        "MATCH (a)-[r]-(b) WHERE {id} RETURN a.i, b.i, type(r)",
        "MATCH (a)-[r:JUMP]->(b) WHERE {id} RETURN a.i, b.i",
        // the relationship is the second step: the path is reversed
        "MATCH (a)-[q]->(b)-[r]->(c) WHERE {id} RETURN a.i, b.i, c.i, type(q)",
        // ... or split, when it is in the middle
        "MATCH (a)-[q]->(b)-[r]->(c)-[s]->(d) WHERE {id} RETURN a.i, d.i",
        // named paths are only reversed
        "MATCH p = (a)-[q]->(b)-[r]->(c) WHERE {id} RETURN length(p), a.i, c.i",
        "MATCH ()-[r]->() WHERE {id} RETURN count(*)",
    ];
    for id in -1..14 {
        for q in queries {
            let fast = q.replace("{id}", "id(r) = $id");
            let scan = q.replace("{id}", "id(r) + 0 = $id");
            let p = || params! { "id" => id };
            assert_eq!(unordered(&db, &fast, p()), unordered(&db, &scan, p()), "id {id}: {fast}");
        }
    }
    let p = || params! { "ids" => vec![Value::from(10), Value::from(1), Value::from(99), Value::Null] };
    assert_eq!(
        unordered(&db, "MATCH (a)-[r]->(b) WHERE id(r) IN $ids RETURN a.i, b.i", p()),
        unordered(&db, "MATCH (a)-[r]->(b) WHERE id(r) + 0 IN $ids RETURN a.i, b.i", p()),
    );
    assert_eq!(
        rows(&db, "MATCH (a)-[r]->(b) WHERE id(r) = 4.0 RETURN a.i, b.i", params! {}),
        vec![vec![4.into(), 5.into()]]
    );
    assert!(rows(&db, "MATCH (a)-[r]->(b) WHERE id(r) = null RETURN a", params! {}).is_empty());
}

#[test]
fn bound_relationships_anchor_the_next_match() {
    let db = chain_with_loop();
    let q = "MATCH ()-[r:JUMP]->() WITH r MATCH (a)-[r]->(b) RETURN a.i, b.i ORDER BY a.i";
    assert_eq!(rows(&db, q, params! {}), vec![vec![3.into(), 7.into()], vec![7.into(), 3.into()]]);
    let q = "MATCH ()-[r:LOOP]->() WITH r MATCH (a)-[r]-(b) RETURN a.i, b.i";
    assert_eq!(rows(&db, q, params! {}), vec![vec![5.into(), 5.into()]]);
    // a bound relationship that does not fit the pattern matches nothing
    let q = "MATCH ()-[r:JUMP]->() WITH r MATCH (a)<-[r]-(b:N {i: 0}) RETURN a";
    assert!(rows(&db, q, params! {}).is_empty());
}

#[test]
fn relationship_type_anchors_equal_a_scan() {
    // `type(r) = 'T'` is checked per row instead of starting from the type
    let db = chain_with_loop();
    let pairs = [
        ("MATCH (a)-[:JUMP]->(b) RETURN a.i, b.i", "MATCH (a)-[r]->(b) WHERE type(r) = 'JUMP' RETURN a.i, b.i"),
        ("MATCH (a)<-[:JUMP]-(b) RETURN a.i, b.i", "MATCH (a)<-[r]-(b) WHERE type(r) = 'JUMP' RETURN a.i, b.i"),
        ("MATCH (a)-[:LOOP]-(b) RETURN a.i, b.i", "MATCH (a)-[r]-(b) WHERE type(r) = 'LOOP' RETURN a.i, b.i"),
        (
            "MATCH (a)-[:JUMP|LOOP]-(b) RETURN a.i, b.i",
            "MATCH (a)-[r]-(b) WHERE type(r) IN ['JUMP', 'LOOP'] RETURN a.i, b.i",
        ),
        (
            "MATCH (a:N)-[:NEXT]->(b)-[:JUMP]->(c) RETURN a.i, b.i, c.i",
            "MATCH (a:N)-[r]->(b)-[s]->(c) WHERE type(r) = 'NEXT' AND type(s) = 'JUMP' RETURN a.i, b.i, c.i",
        ),
        ("MATCH (a)-[:MISSING]->(b) RETURN a", "MATCH (a)-[r]->(b) WHERE type(r) = 'MISSING' RETURN a"),
    ];
    for (fast, scan) in pairs {
        assert_eq!(unordered(&db, fast, params! {}), unordered(&db, scan, params! {}), "{fast}");
    }
    // the relationship type index follows deletes and rollbacks
    db.execute("MATCH ()-[r:JUMP]->(b {i: 3}) DELETE r", params! {}).unwrap();
    {
        let mut tx = db.begin_transaction().unwrap();
        tx.execute("MATCH (a {i: 0}), (b {i: 9}) CREATE (a)-[:JUMP]->(b)", params! {}).unwrap();
        tx.rollback().unwrap();
    }
    assert_eq!(rows(&db, "MATCH (a)-[:JUMP]->(b) RETURN a.i, b.i", params! {}), vec![vec![3.into(), 7.into()]]);
}

#[test]
fn where_type_errors_are_still_reported() {
    let db = chain(true);
    assert!(db.execute("MATCH (a:N) WHERE a.i RETURN a", params! {}).is_err());
    assert!(db.execute("MATCH (a:N), (b:N) WHERE a.i = 1 AND b.i RETURN a", params! {}).is_err());
}

/// Every comparison against every value, on a graph with enough other nodes
/// for the ranges to be short and the index to be used.
#[test]
fn ranges_equal_a_scan() {
    let big = 1i64 << 53;
    let mut values: Vec<Value> =
        [i64::MIN, -3, 0, 1, 2, big - 1, big, big + 1, big + 2, i64::MAX].map(Value::from).into();
    values.extend([f64::NEG_INFINITY, -2.5, 0.5, 2.0, big as f64, 1e300, f64::INFINITY, f64::NAN].map(Value::from));
    values.extend(["", "a", "ab", "abc", "b", "ñ", "\u{10ffff}"].map(Value::from));
    values.extend([Value::from(false), Value::from(true), Value::from(vec![1]), Value::Null]);
    let build = |indexed: bool| {
        let db = Database::in_memory().unwrap();
        if indexed {
            db.execute("CREATE INDEX FOR (n:P) ON (n.k)", params! {}).unwrap();
        }
        for (i, v) in values.iter().enumerate() {
            db.execute("CREATE (:P {i: $i, k: $k})", params! { "i" => i as i64, "k" => v.clone() }).unwrap();
        }
        db.execute("UNWIND range(100, 299) AS i CREATE (:P {i: i})", params! {}).unwrap();
        db
    };
    let (plain, indexed) = (build(false), build(true));
    for a in &values {
        for op in ["<", "<=", ">", ">=", "STARTS WITH"] {
            for q in [
                format!("MATCH (n:P) WHERE n.k {op} $a RETURN n.i"),
                format!("MATCH (n:P) WHERE $a {op} n.k RETURN n.i"),
            ] {
                let p = || params! { "a" => a.clone() };
                assert_eq!(rows(&indexed, &q, p()), rows(&plain, &q, p()), "{q} {a:?}");
            }
        }
        for b in &values {
            let q = "MATCH (n:P) WHERE n.k > $a AND n.k <= $b RETURN n.i";
            let p = || params! { "a" => a.clone(), "b" => b.clone() };
            assert_eq!(rows(&indexed, q, p()), rows(&plain, q, p()), "{a:?} {b:?}");
        }
    }
    // bounds that depend on another node or row, and equality next to a range
    for q in [
        "UNWIND [1, 'a', 0.5, null] AS x MATCH (n:P) WHERE n.k >= x RETURN x, n.i",
        "MATCH (a:P {i: 3}), (n:P) WHERE n.k > a.k AND n.k < 1000 RETURN n.i",
        "MATCH (n:P {k: 2}) WHERE n.k > 1 RETURN n.i",
        "MATCH (n:P) WHERE n.k > 0 AND n.k > 1 AND n.k < 5 AND n.k < 3 RETURN n.i",
    ] {
        assert_eq!(rows(&indexed, q, params! {}), rows(&plain, q, params! {}), "{q}");
    }
}
