//! A LIMIT that stops the search early must return the same rows as cutting
//! the full result, and deleting hubs must be undone exactly.

use mygraph::{params, Database, Value};

fn rows(db: &Database, q: &str) -> Vec<Vec<Value>> {
    db.execute(q, params! {}).unwrap_or_else(|e| panic!("{q}: {e}")).rows
}

fn graph() -> Database {
    let db = Database::in_memory().unwrap();
    rows(&db, "UNWIND range(0, 11) AS i CREATE (:N {i: i})");
    rows(&db, "MATCH (a:N), (b:N) WHERE b.i = a.i + 1 OR b.i = a.i + 3 CREATE (a)-[:R {w: a.i}]->(b)");
    rows(&db, "MATCH (a:N {i: 5}) CREATE (a)-[:R {w: 0}]->(a)");
    db
}

#[test]
fn limit_returns_the_prefix_of_the_full_result() {
    let db = graph();
    for q in [
        "MATCH (n) RETURN n.i",
        "MATCH (n:N) WHERE n.i % 2 = 1 RETURN n.i",
        "MATCH (a)-[r]->(b) RETURN a.i, id(r), b.i",
        "MATCH (a)-[:R]-(b)-[:R]-(c) RETURN a.i, b.i, c.i",
        "MATCH (a:N), (b:N) WHERE a.i < b.i RETURN a.i, b.i",
        "MATCH (a:N {i: 0})-[r:R*0..4]->(b) RETURN b.i, size(r)",
        "MATCH (a)-[:R*1..2]->(b)-[:R]->(c) RETURN a.i, b.i, c.i",
        "MATCH p = (a)-[:R*2]->(b) RETURN length(p), a.i, b.i",
        "MATCH (a:N), (b:N), p = shortestPath((a)-[:R*]->(b)) RETURN a.i, b.i, length(p)",
        "MATCH (a:N {i: 0}), (b:N), p = allShortestPaths((a)-[:R*]->(b)) RETURN b.i, length(p)",
        "UNWIND [3, 99, 4] AS x OPTIONAL MATCH (a:N {i: x})-[:R]->(b) RETURN x, b.i",
        "UNWIND [1, 2, 3] AS x MATCH (a:N {i: x})-[:R]->(b) RETURN x, b.i",
    ] {
        let full = rows(&db, q);
        assert!(full.len() > 3, "{q}");
        for skip in [0, 1, 4] {
            for limit in [0, 1, 2, 5, 1000] {
                let expected: Vec<_> = full.iter().skip(skip).take(limit).cloned().collect();
                assert_eq!(rows(&db, &format!("{q} SKIP {skip} LIMIT {limit}")), expected, "{q} {skip} {limit}");
            }
        }
    }
}

#[test]
fn limit_waits_for_every_row_when_it_must() {
    let db = graph();
    assert_eq!(rows(&db, "MATCH (n:N) RETURN n.i ORDER BY n.i DESC LIMIT 1"), [[Value::from(11)]]);
    assert_eq!(rows(&db, "MATCH (n:N) RETURN count(n) LIMIT 1"), [[Value::from(12)]]);
    assert_eq!(rows(&db, "MATCH (n:N) RETURN 1 + count(*) AS c LIMIT 1"), [[Value::from(13)]]);
    assert_eq!(rows(&db, "MATCH (n:N) RETURN DISTINCT n.i % 3 AS m LIMIT 3").len(), 3);
    assert_eq!(rows(&db, "MATCH (n:N) WITH n LIMIT 5 RETURN count(n)"), [[Value::from(5)]]);
    assert_eq!(rows(&db, "MATCH (n:N) WITH n LIMIT 5 WHERE n.i > 2 RETURN count(n)"), [[Value::from(2)]]);
    assert_eq!(db.execute("MATCH (n:N) RETURN * LIMIT 0", params! {}).unwrap().columns, ["n"]);
    assert!(db.execute("MATCH (n:N) RETURN n LIMIT -1", params! {}).is_err());
}

#[test]
fn limited_writes_touch_only_the_limited_rows() {
    let db = graph();
    rows(&db, "MATCH (n:N) WITH n LIMIT 2 SET n.seen = true");
    assert_eq!(rows(&db, "MATCH (n:N) WHERE n.seen RETURN n.i"), [[Value::from(0)], [Value::from(1)]]);
}

#[test]
fn deleting_a_hub_can_be_rolled_back() {
    let db = graph();
    let adjacency = "MATCH (a)-[r]-(b) RETURN id(a), id(r), id(b), r.w";
    let before = rows(&db, adjacency);
    let mut tx = db.begin_transaction().unwrap();
    let r = tx.execute("MATCH (n:N {i: 5}) DETACH DELETE n", params! {}).unwrap();
    assert_eq!((r.stats.nodes_deleted, r.stats.relationships_deleted), (1, 5));
    tx.rollback().unwrap();
    let mut after = rows(&db, adjacency);
    let hub = |rows: &[Vec<Value>]| rows.iter().filter(|r| r[0] == Value::from(5)).cloned().collect::<Vec<_>>();
    assert_eq!(hub(&after), hub(&before), "the hub keeps the order of its relationships");
    let mut before = before;
    before.sort_by_key(|r| format!("{r:?}"));
    after.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(after, before);
}
