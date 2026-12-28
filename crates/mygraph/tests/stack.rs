//! Queries and values that used to overflow the call stack, which aborts the
//! whole process. Everything runs in a thread with the 2 MiB stack that Rust
//! gives to threads (and so to server connections) by default.

use mygraph::{params, Database, MyGraphError, Params, Value};

fn small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(f).unwrap().join().unwrap();
}

fn value(db: &Database, q: &str) -> Value {
    let r = db.execute(q, Params::new()).unwrap_or_else(|e| panic!("{}: {e}", &q[..q.len().min(80)]));
    r.rows[0][0].clone()
}

fn fails(db: &Database, q: &str) -> MyGraphError {
    db.execute(q, Params::new()).expect_err("must be rejected")
}

/// `(:C {i: 0})-[:N]->(:C {i: 1})-[:N]-> …` with `n` relationships.
fn chain(n: i64) -> Database {
    let db = Database::in_memory().unwrap();
    db.execute("CREATE INDEX ON :C(i)", params! {}).unwrap();
    db.execute("UNWIND range(0, $n) AS i CREATE (:C {i: i})", params! { "n" => n }).unwrap();
    db.execute(
        "UNWIND range(1, $n) AS i MATCH (a:C {i: i - 1}), (b:C {i: i}) CREATE (a)-[:N]->(b)",
        params! { "n" => n },
    )
    .unwrap();
    db
}

#[test]
fn unbounded_paths_do_not_use_the_stack() {
    small_stack(|| {
        let n = 20_000;
        let db = chain(n);
        assert_eq!(value(&db, "MATCH (:C {i: 0})-[:N*]->(x) RETURN count(x)"), Value::from(n));
        // against the written direction, with a step after the long one
        assert_eq!(
            value(&db, &format!("MATCH (:C {{i: 0}})-[:N*{}..]->()-[:N]->(x:C {{i: {n}}}) RETURN x.i", n - 1)),
            Value::from(n)
        );
    });
}

#[test]
fn expressions_at_the_limits_run() {
    small_stack(|| {
        let db = Database::in_memory().unwrap();
        db.execute("CREATE (:A {v: 1})", params! {}).unwrap();
        let sum = format!("1{}", " + 1".repeat(998));
        assert_eq!(value(&db, &format!("RETURN {sum} AS x")), Value::from(999));
        let nested = format!("{}1{}", "abs(".repeat(98), ")".repeat(98));
        assert_eq!(value(&db, &format!("RETURN {nested} AS x")), Value::from(1));
        // chains of every length inside each call
        for n in 1..=9 {
            let q = format!("RETURN {}1{} AS x", "abs(".repeat(98), format!("{})", " + 1".repeat(n)).repeat(98));
            assert_eq!(value(&db, &q), Value::from(98 * n as i64 + 1));
        }
        // every operator that can form a chain
        assert_eq!(value(&db, &format!("RETURN null{} AS x", " IS NULL".repeat(999))), Value::from(false));
        assert_eq!(value(&db, &format!("WITH null AS x RETURN x{}", ".a".repeat(999))), Value::Null);
        assert_eq!(value(&db, &format!("WITH null AS x RETURN x{}", "[0]".repeat(999))), Value::Null);
        // both at once
        let both = format!("{}1{}{}", "(".repeat(98), " + 1".repeat(990), ")".repeat(98));
        assert_eq!(value(&db, &format!("RETURN {both} AS x")), Value::from(991));
        assert_eq!(value(&db, &format!("MATCH (a:A) WHERE a.v + {both} = 992 RETURN a.v")), Value::from(1));
        // long conditions stay usable, inside and outside WHERE
        let any = "a.v = 0 OR ".repeat(20_000);
        assert_eq!(value(&db, &format!("MATCH (a:A) WHERE {any} a.v = 1 RETURN a.v")), Value::from(1));
        let all = "a.v = 1 AND ".repeat(20_000);
        assert_eq!(value(&db, &format!("MATCH (a:A) WHERE {all} a.v = 1 RETURN a.v")), Value::from(1));
    });
}

#[test]
fn expressions_beyond_the_limits_are_errors() {
    small_stack(|| {
        let db = Database::in_memory().unwrap();
        for q in [
            format!("RETURN {}1{} AS x", "(".repeat(50_000), ")".repeat(50_000)),
            format!("RETURN {}true AS x", "NOT ".repeat(50_000)),
            format!("RETURN 1{} AS x", " + 1".repeat(50_000)),
        ] {
            assert!(matches!(fails(&db, &q), MyGraphError::Syntax { .. }));
        }
        assert_eq!(value(&db, "RETURN 1"), Value::from(1));
    });
}

#[test]
fn large_patterns() {
    small_stack(|| {
        let db = chain(400);
        // the deepest accepted query: every step recurses, then the longest filter runs
        let steps = "-[:N]->()".repeat(298);
        let sum = " + 1".repeat(990);
        let q = |extra: &str| format!("MATCH (:C {{i: 0}}){steps}{extra}-[:N]->(x) WHERE x.i{sum} > 0 RETURN x.i");
        assert_eq!(value(&db, &q("")), Value::from(299));
        assert!(matches!(fails(&db, &q("-[:N]->()")), MyGraphError::Semantic(_)));
        let paths = |n: usize| format!("MATCH (:C {{i: 0}}){} RETURN 1", ", (:C {i: 0})".repeat(n - 1));
        assert_eq!(value(&db, &paths(300)), Value::from(1));
        assert!(matches!(fails(&db, &paths(5_000)), MyGraphError::Semantic(_)));
        // variable-length steps and shortest paths
        let var = format!("MATCH (:C {{i: 0}}){}(x) RETURN x.i", "-[:N*1..1]->()".repeat(298) + "-[:N*1..1]->");
        assert_eq!(value(&db, &var), Value::from(299));
        let shortest: String =
            (0..149).map(|i| format!(", shortestPath((:C {{i: {i}}})-[*..1]->(:C {{i: {}}}))", i + 1)).collect();
        assert_eq!(value(&db, &format!("MATCH (:C {{i: 5}}){shortest} RETURN 1")), Value::from(1));
        // a pattern in the condition, nested, at the end of a long search
        let cond = |n: usize| {
            let (open, close) = ("(".repeat(95), ")".repeat(95));
            let path = "-[:N]->()".repeat(n - 1);
            format!("MATCH (:C {{i: 0}}){}-[:N]->(x) WHERE {open}(x){path}{close} RETURN x.i", "-[:N]->()".repeat(149))
        };
        assert_eq!(value(&db, &cond(149)), Value::from(150));
        assert!(matches!(fails(&db, &cond(150)), MyGraphError::Semantic(_)));
        // CREATE does not recurse, so it has no limit
        db.execute(&format!("CREATE (:Z){}", ", (:Z)".repeat(5_000)), params! {}).unwrap();
        assert_eq!(value(&db, "MATCH (z:Z) RETURN count(z)"), Value::from(5_001));
    });
}

#[test]
fn values_cannot_nest_without_limit() {
    small_stack(|| {
        let db = Database::in_memory().unwrap();
        let wrap = |n: usize| format!("WITH 1 AS x {} RETURN x", "WITH [x] AS x ".repeat(n));
        assert!(db.execute(&wrap(64), Params::new()).is_ok());
        assert!(matches!(fails(&db, &wrap(65)), MyGraphError::Type(_)));
        assert!(matches!(fails(&db, &wrap(20_000)), MyGraphError::Type(_)));
        let collect = format!("WITH 1 AS x {} RETURN x", "WITH collect(x) AS x ".repeat(65));
        assert!(matches!(fails(&db, &collect), MyGraphError::Type(_)));
    });
}
