//! Patterns as conditions: `WHERE (a)-[:R]->(b)` and `WHERE NOT …`.

use mygraph::{params, Config, Database, MyGraphError, Params, Tuning, Value};

/// a→b→c by `:K`, a→c by `:L`, a loop `:K` on d, and e alone.
fn graph() -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        "CREATE (a:P {n: 'a'}), (b:P:Q {n: 'b'}), (c:P {n: 'c'}), (d:P {n: 'd'}), (e:P {n: 'e'}),
                (a)-[:K {w: 1}]->(b), (b)-[:K {w: 2}]->(c), (a)-[:L]->(c), (d)-[:K]->(d)",
        params! {},
    )
    .unwrap();
    db
}

/// The strings of a one-column result, sorted and joined.
fn names(db: &Database, q: &str) -> String {
    let rows = db.execute(q, params! { "one" => 1 }).unwrap_or_else(|e| panic!("{q}: {e}")).rows;
    let mut out: Vec<&str> = rows.iter().map(|r| r[0].as_str().unwrap()).collect();
    out.sort_unstable();
    out.join(" ")
}

fn error(db: &Database, q: &str) -> MyGraphError {
    db.execute(q, Params::new()).expect_err(q)
}

/// Pairs of `:P` nodes for which `condition` holds.
fn pairs(db: &Database, condition: &str) -> String {
    names(db, &format!("MATCH (x:P), (y:P) WHERE {condition} RETURN x.n + y.n"))
}

#[test]
fn directions_types_labels_and_loops() {
    let db = graph();
    for (condition, expected) in [
        ("(x)-[:K]->(y)", "ab bc dd"),
        ("(x)<-[:K]-(y)", "ba cb dd"),
        ("(x)-[:K]-(y)", "ab ba bc cb dd"),
        ("(x)-->(y)", "ab ac bc dd"),
        ("(x)<--(y)", "ba ca cb dd"),
        ("(x)--(y)", "ab ac ba bc ca cb dd"),
        ("(x)-[:K|L]->(y)", "ab ac bc dd"),
        ("(x)-[:Unknown|L]->(y)", "ac"),
        ("(x)-[:Unknown]->(y)", ""),
        ("(x)-[:K]->(y:Q)", "ab"),
        ("(x:Q)-[:K]->(y)", "bc"),
        ("(x)-[:K]->(y:Unknown)", ""),
        ("(x)-[:K {w: 2}]->(y)", "bc"),
        ("(x)-[:K {w: $one}]->(y {n: 'b'})", "ab"),
        // several steps and any length
        ("(x)-[:K]->()-[:K]->(y)", "ac"),
        ("(x)-[:K]->(:Q)-[:K]->(y)", "ac"),
        ("(x)-[:K*]->(y)", "ab ac bc dd"),
        ("(x)-[:K*2..3]->(y)", "ac"),
        ("(x)-[:K*0..1]->(y)", "aa ab bb bc cc dd ee"),
        // together with other conditions
        ("(x)-[:K]->(y) AND NOT (y)-[:K]->(x)", "ab bc"),
        ("(x)-[:L]->(y) OR (x)-[:K {w: 1}]->(y)", "ab ac"),
        ("((x)-[:L]->(y))", "ac"),
        ("(x)-[:L]->(y) = true", "ac"),
        ("CASE WHEN (x)-[:L]->(y) THEN true ELSE x.n = 'e' AND y.n = 'e' END", "ac ee"),
    ] {
        assert_eq!(pairs(&db, condition), expected, "{condition}");
    }
    let all = pairs(&db, "true").split(' ').count();
    for condition in ["(x)-[:K]->(y)", "(x)-[:K]->()-[:K]->(y)", "(x)-[:K*]->(y)"] {
        let (yes, no) = (pairs(&db, condition), pairs(&db, &format!("NOT {condition}")));
        assert_eq!(yes.split(' ').count() + no.split(' ').count(), all, "{condition}");
    }
}

#[test]
fn one_end_can_be_any_node() {
    let db = graph();
    let nodes = |condition: &str| names(&db, &format!("MATCH (x:P) WHERE {condition} RETURN x.n"));
    assert_eq!(nodes("(x)-[:K]->()"), "a b d");
    assert_eq!(nodes("()-[:K]->(x)"), "b c d");
    assert_eq!(nodes("(x)--()"), "a b c d");
    assert_eq!(nodes("NOT (x)--()"), "e");
    assert_eq!(nodes("(x)-->(:Q)"), "a");
    assert_eq!(nodes("(:Q)-->(x)"), "c");
    assert_eq!(nodes("(x)-->(x)"), "d");
    assert_eq!(nodes("()-[:L]->()"), "a b c d e");
    assert_eq!(nodes("()-[:Unknown]->()"), "");
}

#[test]
fn relationships_of_the_match_can_be_used_again() {
    let db = graph();
    assert_eq!(names(&db, "MATCH (x)-[r:L]->(y) WHERE (x)-[:L]->(y) RETURN x.n + y.n"), "ac");
    assert_eq!(names(&db, "MATCH (x)-[r]->(y) WHERE (x)-[r]->(y) AND type(r) = 'L' RETURN x.n + y.n"), "ac");
    assert_eq!(names(&db, "MATCH (x)-[r:K]->(y), (z)-[:L]->() WHERE (z)-[r]->() RETURN x.n + y.n"), "ab");
    // inside one pattern each relationship is still used once
    assert_eq!(pairs(&db, "(x)-[:K]-()-[:K]-(y)"), "ac ca");
    // next to named paths and paths that start in the middle
    assert_eq!(names(&db, "MATCH p = (x)-[:K]->()-[:K]->(y) WHERE (x)-->()-->(y) RETURN x.n + y.n"), "ac");
    assert_eq!(names(&db, "MATCH (x)-->(:Q)-->(y) WHERE (x)-->(:Q)-->(y) RETURN x.n + y.n"), "ac");
}

#[test]
fn null_matches_nothing() {
    let db = graph();
    let q = |c: &str| format!("MATCH (x:P) OPTIONAL MATCH (x)-[:L]->(y) WITH x, y WHERE {c} RETURN x.n");
    assert_eq!(names(&db, &q("(x)-->(y)")), "a");
    assert_eq!(names(&db, &q("(y)<--(x)")), "a");
    assert_eq!(names(&db, &q("NOT (x)-->(y)")), "b c d e");
    assert_eq!(names(&db, &q("NOT (x)-[*]->(y)")), "b c d e");
    assert_eq!(
        names(&db, "MATCH (x:P) OPTIONAL MATCH (x)-[:K]->(y) WHERE NOT (y)-->() RETURN coalesce(y.n, '-')"),
        "- - - - c"
    );
}

#[test]
fn conditions_after_with_and_call() {
    let db = graph();
    assert_eq!(names(&db, "MATCH (x:P) WITH x WHERE (x)-[:L]->() RETURN x.n"), "a");
    assert_eq!(names(&db, "MATCH (x:P) WITH x, count(*) AS c WHERE NOT (x)--() RETURN x.n"), "e");
    // changes made earlier in the same query count
    db.execute(
        "MATCH (e:P {n: 'e'}), (a:P {n: 'a'}) CREATE (e)-[:M]->(a) WITH e WHERE (e)-[:M]->() SET e.linked = true",
        params! {},
    )
    .unwrap();
    assert_eq!(names(&db, "MATCH (x) WHERE x.linked RETURN x.n"), "e");
}

#[test]
fn an_unbounded_condition_visits_each_node_once() {
    // the paths between 16 nodes all related to each other are astronomical
    let db = Database::in_memory().unwrap();
    db.execute("UNWIND range(1, 16) AS i CREATE (:K {i: i})", params! {}).unwrap();
    db.execute("MATCH (a:K), (b:K) WHERE a.i <> b.i CREATE (a)-[:R]->(b)", params! {}).unwrap();
    db.execute("CREATE (:Alone)", params! {}).unwrap();
    let r = db.execute("MATCH (a:K), (b:Alone) WHERE NOT (a)-[*]->(b) RETURN count(*)", params! {}).unwrap();
    assert_eq!(r.rows[0][0], Value::from(16));
}

#[test]
fn threads_and_row_limits_do_not_change_the_result() {
    for tuning in [Tuning::off(), Tuning::forced()] {
        let db = Database::open(Config::default().tuning(tuning).query_max_rows(400)).unwrap();
        db.execute("UNWIND range(0, 299) AS i CREATE (:N {i: i})", params! {}).unwrap();
        db.execute("MATCH (a:N), (b:N) WHERE b.i = a.i + 1 CREATE (a)-[:R]->(b)", params! {}).unwrap();
        for (q, n) in [
            ("MATCH (a:N), (b:N) WHERE (a)-[:R]->(b) RETURN count(*)", 299),
            ("MATCH (a:N), (b:N) WHERE NOT (a)-[:R]-(b) RETURN count(*)", 90_000 - 598),
            // each search finds a row, which the query does not keep
            ("MATCH (a:N), (b:N {i: 9}) WHERE (a)-[:R]->()-[:R]->(b) OR (a)-[:R*]->() RETURN count(*)", 299),
        ] {
            assert_eq!(db.execute(q, params! {}).unwrap().rows[0][0], Value::from(n), "{q}");
        }
    }
}

#[test]
fn misuse_is_an_error() {
    let db = graph();
    for (q, message) in [
        ("MATCH (x) WHERE (x)-->(y) RETURN x", "cannot introduce variables"),
        ("MATCH (x) WHERE (x)-[r]->() RETURN x", "cannot introduce variables"),
        ("MATCH (x) RETURN (x)-->() AS linked", "only be a condition in WHERE"),
        ("MATCH (x) WITH x, NOT (x)-->() AS alone RETURN x", "only be a condition in WHERE"),
        ("MATCH (x) SET x.linked = (x)-->()", "only be a condition in WHERE"),
        ("MATCH (x {n: (x)-->()}) RETURN x", "only be a condition in WHERE"),
        ("MATCH (x) WHERE (x)-->({n: (x)-->()}) RETURN x", "only be a condition in WHERE"),
        ("MATCH (x) WHERE (x)-->({n: z.n}) RETURN x", "`z` is not defined"),
    ] {
        let e = error(&db, q);
        assert!(matches!(e, MyGraphError::Semantic(_)) && e.to_string().contains(message), "{q}: {e}");
    }
    assert!(matches!(error(&db, "WITH 1 AS x MATCH (y) WHERE (x)-->(y) RETURN y"), MyGraphError::Type(_)));
    assert!(matches!(error(&db, "MATCH (x) WHERE (x)-->(x) + 1 RETURN x"), MyGraphError::Type(_)));
}

#[test]
fn arithmetic_with_parentheses_is_unchanged() {
    let db = Database::in_memory().unwrap();
    let r = db
        .execute(
            "WITH 5 AS a, 2 AS b RETURN (a) - (b), (a) - 1, (a) - -1, (a) < -1, (a) < (b), (a)-b, (a) - [1, 2][0],
                    (a) - -b, ({a: 1}).a - 1, (a) <- 1",
            params! {},
        )
        .unwrap();
    let int = |i: i64| Value::from(i);
    let no = Value::from(false);
    assert_eq!(r.rows[0], [int(3), int(4), int(6), no.clone(), no.clone(), int(3), int(4), int(7), int(0), no]);
}

#[test]
fn nested_parentheses_do_not_take_exponential_time() {
    let db = graph();
    let nested = |n: usize| pairs(&db, &format!("{}(x)-[:L]->(y){}", "(".repeat(n), ")".repeat(n)));
    assert_eq!(nested(95), "ac");
    let maps = format!("MATCH (x) WHERE {}1{} RETURN x", "({a: ".repeat(45), "})".repeat(45));
    assert!(matches!(error(&db, &maps), MyGraphError::Type(_)));
}

/// With long adjacency lists the neighbours of a node are remembered while
/// other rows ask about it. A length of one is answered in another way.
#[test]
fn many_rows_about_the_same_node_give_the_same() {
    let db = Database::in_memory().unwrap();
    db.execute("UNWIND range(0, 39) AS i CREATE (:P {i: i})", params! {}).unwrap();
    db.execute("MATCH (n:P) WHERE n.i % 3 = 0 SET n:Q", params! {}).unwrap();
    // about 75 relationships per node, some repeated and some loops
    for (rel, when) in [("K", "k % 5 = 0"), ("L", "k % 5 = 1"), ("M", "k % 5 > 1")] {
        let q = format!(
            "UNWIND range(1, 1500) AS k WITH k, (k * k + 7 * k) % 40 AS a, (k * 31 + k / 40) % 40 AS b WHERE {when}
             MATCH (x:P {{i: a}}), (y:P {{i: b}}) CREATE (x)-[:{rel}]->(y)"
        );
        db.execute(&q, params! {}).unwrap();
    }
    let rows = |q: String| db.execute(&q, params! {}).unwrap_or_else(|e| panic!("{q}: {e}")).rows;
    for types in ["", ":K", ":L", ":K|L", ":K|Unknown", ":Unknown"] {
        for (left, right) in [("-", "->"), ("<-", "-"), ("-", "-")] {
            for (x, y) in [("x", "y"), ("y", "x"), ("x", "y:Q"), ("x:Q", "y"), ("x", "x")] {
                let condition = |len: &str| format!("({x}){left}[{types}{len}]{right}({y})");
                for query in [
                    "MATCH (x:P), (y:P) WHERE $c RETURN x.i, y.i ORDER BY x.i, y.i",
                    "MATCH (x:P)-[:K]-(z)-[:L]-(y) WHERE NOT $c RETURN x.i, y.i, count(*) AS n ORDER BY x.i, y.i",
                ] {
                    let [fast, slow] = ["", "*1..1"].map(|len| rows(query.replace("$c", &condition(len))));
                    assert_eq!(fast, slow, "{query} {}", condition(""));
                }
            }
        }
    }
    // two conditions about the same nodes, and one that changes on the way
    let both = "MATCH (x:P), (y:P) WHERE (x)-[:K]->(y) AND NOT (x)-[:L]->(y) RETURN count(*)";
    let slow = both.replace(":K]", ":K*1..1]").replace(":L]", ":L*1..1]");
    assert_eq!(rows(both.into()), rows(slow));
    let created = rows(
        "MATCH (x:P {i: 1}), (y:P) WHERE NOT (x)-[:L]->(y) CREATE (x)-[:L]->(y)
         WITH DISTINCT 1 AS one MATCH (x:P {i: 1}), (y:P) WHERE (x)-[:L]->(y) RETURN count(*)"
            .into(),
    );
    assert_eq!(created, vec![vec![Value::Integer(40)]]);
}
