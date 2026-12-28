//! Limits per query: what goes beyond them fails, changes nothing, and leaves
//! the database working. The outcome is the same with one thread or several.

use std::time::{Duration, Instant};

use mygraph::{params, Config, Database, MyGraphError, Tuning, Value};

const NODES: i64 = 600;

/// `NODES` nodes in 6 groups, and 14 `:K` nodes all related to each other,
/// whose number of paths is astronomical.
fn fill(db: &Database) {
    db.execute("UNWIND range(1, $n) AS i CREATE (:N {i: i, g: i % 6})", params! { "n" => NODES }).unwrap();
    db.execute("UNWIND range(1, 14) AS i CREATE (:K {i: i})", params! {}).unwrap();
    db.execute("MATCH (a:K), (b:K) WHERE a.i <> b.i CREATE (a)-[:R {w: 1}]->(b)", params! {}).unwrap();
}

/// The same database with one thread per query and with split queries.
fn open(limit: impl Fn(Config) -> Config) -> [Database; 2] {
    [Tuning::off(), Tuning::forced()].map(|tuning| {
        let db = Database::open(limit(Config::default().tuning(tuning))).unwrap();
        fill(&db);
        db
    })
}

fn is_limit<T: std::fmt::Debug>(r: mygraph::Result<T>) -> bool {
    match r {
        Ok(_) => false,
        Err(MyGraphError::LimitExceeded(_)) => true,
        Err(e) => panic!("another error: {e}"),
    }
}

fn count(db: &Database, query: &str) -> Value {
    db.execute(query, params! {}).unwrap().rows[0][0].clone()
}

#[test]
fn endless_queries_stop_at_the_timeout() {
    // long enough for `fill`, even on a busy machine
    for db in open(|c| c.query_timeout(Duration::from_millis(500))) {
        for query in [
            // paths, with and without a named path, and from a single node
            "MATCH (a:K)-[*]->(b:K) RETURN count(*)",
            "MATCH p = (a:K {i: 1})-[:R*]->(b) RETURN max(length(p))",
            // products of nodes: nothing found, and everything grouped
            "MATCH (a:N), (b:N), (c:N), (d:N) WHERE a.i + b.i + c.i + d.i = -1 RETURN count(*)",
            "MATCH (a:N), (b:N), (c:N), (d:N) RETURN a.g, count(*)",
            // many searches
            "MATCH (a:N), (b:N), (c:N), (k:K), p = shortestPath((k)-[*]->(a)) RETURN count(p)",
            "MATCH (a:N), (b:N), (c:N), (k:K), p = allShortestPaths((k)-[*]->(a)) RETURN count(p)",
        ] {
            let began = Instant::now();
            assert!(is_limit(db.execute(query, params! {})), "{query}");
            assert!(began.elapsed() < Duration::from_secs(10), "{query}: {:?}", began.elapsed());
        }
        assert_eq!(count(&db, "MATCH (n:N) RETURN count(n)"), Value::Integer(NODES));
    }
}

#[test]
fn a_write_beyond_the_timeout_is_undone() {
    let endless = "MATCH (a:N) SET a.seen = true WITH a MATCH (b:N), (c:N), (d:N) CREATE (:Copy)";
    // the rows of the second MATCH would not fit in memory: stop it early
    let db = Database::open(Config::default().query_timeout(Duration::from_millis(500))).unwrap();
    fill(&db);
    assert!(is_limit(db.execute(endless, params! {})));
    assert_eq!(count(&db, "MATCH (n:N) WHERE n.seen RETURN count(n)"), Value::Integer(0));

    // in a transaction only the statement is undone
    let mut tx = db.begin_transaction().unwrap();
    tx.execute("CREATE (:Kept)", params! {}).unwrap();
    assert!(is_limit(tx.execute(endless, params! {})));
    tx.commit().unwrap();
    assert_eq!(count(&db, "MATCH (n:Kept) RETURN count(n)"), Value::Integer(1));
    assert_eq!(count(&db, "MATCH (n:N) WHERE n.seen RETURN count(n)"), Value::Integer(0));
}

#[test]
fn row_limits_do_not_depend_on_the_threads() {
    // each query and the rows its largest clause keeps
    let queries = [
        ("MATCH (n:N) RETURN n.i", 600),
        ("MATCH (n:N) RETURN n.i ORDER BY n.i LIMIT 5", 600),
        ("MATCH (n:N) RETURN n.i LIMIT 250", 250),
        ("MATCH (n:N) OPTIONAL MATCH (n)-[:R]->(m) RETURN n, m", 600),
        ("UNWIND range(1, 300) AS i RETURN i", 300),
        ("MATCH (n:N) RETURN n.i % 200 AS k, count(*)", 200),
        ("MATCH (n:N) RETURN collect(n.i)", 601),
        ("MATCH (n:N) RETURN n.g, collect(DISTINCT n.i % 60)", 66),
        ("MATCH (n:N) RETURN count(DISTINCT n.i % 100)", 101),
        // these keep one result however many rows they read
        ("MATCH (n:N) RETURN count(n), max(n.i), sum(n.i), avg(n.i)", 1),
        ("MATCH (a:K {i: 1}), (b:K {i: 2}), p = allShortestPaths((a)-[*]->(b)) RETURN p", 1),
    ];
    let tunings = [Tuning::off(), Tuning::forced()];
    for (query, rows) in queries {
        for tuning in &tunings {
            for (limit, fails) in [(rows, false), (rows - 1, true)] {
                let dir = tempfile::tempdir().unwrap();
                fill(&Database::open(dir.path()).unwrap());
                let config = Config::from(dir.path()).tuning(tuning.clone()).query_max_rows(limit);
                let db = Database::open(config).unwrap();
                assert_eq!(is_limit(db.execute(query, params! {})), fails, "{query} with {limit} rows, {tuning:?}");
            }
        }
    }
}

#[test]
fn a_write_beyond_the_row_limit_is_undone() {
    let db = Database::open(Config::default().query_max_rows(1_000)).unwrap();
    fill(&db);
    assert!(is_limit(db.execute("MATCH (a:N) SET a.seen = true WITH a MATCH (b:N) CREATE (:Copy)", params! {})));
    assert!(is_limit(db.execute("UNWIND range(1, 1000000) AS i CREATE (:Copy)", params! {})));
    assert!(is_limit(db.execute("MATCH (a:N), (b:K) MERGE (:Copy {i: a.i, k: b.i})", params! {})));
    assert_eq!(count(&db, "MATCH (n) WHERE n.seen OR n:Copy RETURN count(n)"), Value::Integer(0));
}
