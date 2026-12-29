//! `[x IN list WHERE condition | expression]`.

use std::time::Duration;

use mygraph::{params, Config, Database, MyGraphError, Params, Value};

/// a→b→c by `:K {w}`, with a list in `a.l`.
fn graph() -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        "CREATE (a:P {n: 'a', v: 1, l: [3, 1, 2]}), (b:P {n: 'b', v: 2}), (c:P {n: 'c', v: 3}),
                (a)-[:K {w: 1}]->(b), (b)-[:K {w: 2}]->(c)",
        params! {},
    )
    .unwrap();
    db
}

fn rows(db: &Database, q: &str) -> Vec<Vec<Value>> {
    db.execute(q, params! { "l" => vec![1, 2, 3] }).unwrap_or_else(|e| panic!("{q}: {e}")).rows
}

fn error(db: &Database, q: &str) -> MyGraphError {
    db.execute(q, Params::new()).expect_err(q)
}

/// Checks that both expressions have the same value.
fn same(db: &Database, expression: &str, expected: &str) {
    let q = |e: &str| rows(db, &format!("WITH 10 AS x, 5 AS y RETURN {e} AS v"));
    assert_eq!(q(expression), q(expected), "{expression}");
}

#[test]
fn filters_and_transforms() {
    let db = graph();
    for (expression, expected) in [
        ("[i IN [1, 2, 3] | i * 2]", "[2, 4, 6]"),
        ("[i IN [1, 2, 3] WHERE i > 1]", "[2, 3]"),
        ("[i IN [1, 2, 3] WHERE i > 1 | i + y]", "[7, 8]"),
        ("[i IN [1, 2, 3]]", "[1, 2, 3]"),
        ("[i IN $l | i]", "[1, 2, 3]"),
        ("[i IN [] | i.nothing]", "[]"),
        ("[i IN null | i]", "null"),
        ("[i IN [1, null] | i]", "[1, null]"),
        // only true keeps an item
        ("[i IN [1, null, 3] WHERE i > 1]", "[3]"),
        ("[`my var` IN [1] | `my var`]", "[1]"),
        ("[i in [1] where true | i]", "[1]"),
        ("[i IN [{where: 1}, {where: 2}] WHERE i.where = 2 | i.where]", "[2]"),
        ("[i IN {where: [1]}.where | i]", "[1]"),
        ("size([i IN range(1, 100) WHERE i % 7 = 0])", "14"),
        ("[i IN [4, 5] | i][1]", "5"),
        ("3 IN [i IN [1, 2] | i + 1]", "true"),
    ] {
        same(&db, expression, expected);
    }
}

#[test]
fn the_variable_is_local() {
    let db = graph();
    for (expression, expected) in [
        // it hides the outer one, but not in its own list
        ("[x IN [1, 2] | x] + [x]", "[1, 2, 10]"),
        ("[x IN [x, 1] | x + 1]", "[11, 2]"),
        ("[i IN [1, 2] | [j IN [10, 20] | i + j]]", "[[11, 21], [12, 22]]"),
        ("[i IN [[1, 2], [3]] | [i IN i | i * 2]]", "[[2, 4], [6]]"),
        ("[i IN [j IN [1, 2, 3] WHERE j > 1] | i]", "[2, 3]"),
    ] {
        same(&db, expression, expected);
    }
    for q in [
        "RETURN [i IN [1] | i] + i AS v",
        "RETURN [i IN i | 1] AS v",
        "RETURN [i IN [1] | j] AS v",
        "RETURN [i IN [1] WHERE j] AS v",
        "RETURN [i IN [[1]] | [j IN i | j] + j] AS v",
    ] {
        assert!(error(&db, q).to_string().contains("is not defined"), "{q}");
    }
    let r = db.execute("WITH 1 AS a, [i IN [1] | i] AS l RETURN *", params! {}).unwrap();
    assert_eq!(r.columns, ["a", "l"]);
}

#[test]
fn list_literals_that_look_alike() {
    let db = graph();
    for (expression, expected) in [
        ("[y IN [5], 3]", "[true, 3]"),
        ("[y IN [i IN [5] | i], 3]", "[true, 3]"),
        ("[y IN {where: [5]}.where, 3]", "[true, 3]"),
        ("[(y IN [5])]", "[true]"),
        ("[null IN [1]]", "[null]"),
        ("[true IN [true]]", "[true]"),
        ("[3 IN [3]]", "[true]"),
    ] {
        same(&db, expression, expected);
    }
}

#[test]
fn paths_and_properties() {
    let db = graph();
    let q = "MATCH (a {n: 'a'}), (c {n: 'c'}) MATCH p = shortestPath((a)-[*..15]->(c))
             RETURN length(p) AS hops, [n IN nodes(p) | n.n] AS names, [r IN relationships(p) | r.w] AS weights";
    assert_eq!(rows(&db, q), rows(&db, "RETURN 2 AS hops, ['a', 'b', 'c'] AS names, [1, 2] AS weights"));
    // the relationships of a path that only a comprehension uses
    let q = "MATCH (:P {n: 'a'})-[r:K*1..2]->(x) RETURN DISTINCT [e IN r | e.w] AS w ORDER BY size(w)";
    assert_eq!(rows(&db, q), rows(&db, "UNWIND [[1], [1, 2]] AS w RETURN w"));
    let q = "MATCH (a:P {n: 'a'}) SET a.l = [i IN a.l WHERE i > 1 | i * 10] RETURN a.l";
    assert_eq!(rows(&db, q), rows(&db, "RETURN [30, 20] AS l"));
}

#[test]
fn in_conditions_and_other_clauses() {
    let db = graph();
    db.execute("CREATE INDEX ON :P(v)", params! {}).unwrap();
    for (q, expected) in [
        ("MATCH (p:P) WHERE p.v IN [i IN [0, 1] | i + 1] RETURN p.n ORDER BY p.n", "['a', 'b']"),
        ("MATCH (p:P) WHERE p.v IN [p IN [2] | p] RETURN p.n", "['b']"),
        ("MATCH (p:P) WHERE size([i IN p.l WHERE i > p.v]) = 2 RETURN p.n", "['a']"),
        ("MATCH (p:P)-->(q) WHERE [i IN [p, q] | i.v] = [2, 3] RETURN q.n", "['c']"),
        ("MATCH (p:P {v: head([i IN [2] | i])}) RETURN p.n", "['b']"),
        ("MATCH (p:P) MATCH (q:P) WHERE q.v = head([i IN [p.v] | i + 1]) RETURN q.n ORDER BY q.n", "['b', 'c']"),
        ("UNWIND [i IN [1, 2] | i * 2] AS v RETURN v", "[2, 4]"),
        ("MATCH (p:P) RETURN p.n ORDER BY head([i IN [p.v] | -i])", "['c', 'b', 'a']"),
    ] {
        assert_eq!(rows(&db, q), rows(&db, &format!("UNWIND {expected} AS v RETURN v")), "{q}");
    }
}

#[test]
fn with_aggregates() {
    let db = graph();
    let expected = rows(&db, "RETURN [2, 3] AS v");
    for q in [
        "MATCH (p:P) WITH p ORDER BY p.v RETURN [i IN collect(p) WHERE i.v > 1 | i.v] AS v",
        "MATCH (p:P) WITH p ORDER BY p.v RETURN [p IN collect(p) WHERE p.v > 1 | p.v] AS v ORDER BY v",
        "MATCH (p:P) WITH p ORDER BY p.v WITH collect(p.v) AS vs RETURN [i IN vs WHERE i > 1] AS v",
    ] {
        assert_eq!(rows(&db, q), expected, "{q}");
    }
    // it groups like any other expression
    let q = "UNWIND [1, 1, 2] AS a RETURN [i IN [a] | i] AS k, count(*) AS n ORDER BY n";
    assert_eq!(rows(&db, q), rows(&db, "UNWIND [[[2], 1], [[1], 2]] AS r RETURN r[0], r[1]"));
    for q in ["MATCH (p:P) RETURN [i IN [1] | count(p)] AS v", "MATCH (p:P) RETURN [i IN [1] WHERE count(*) > 0] AS v"]
    {
        assert!(matches!(error(&db, q), MyGraphError::Semantic(m) if m.contains("each item")), "{q}");
    }
    assert!(matches!(error(&db, "MATCH (p:P) WHERE [i IN collect(p) | i] = [] RETURN p"), MyGraphError::Semantic(_)));
}

#[test]
fn errors() {
    let db = graph();
    assert!(matches!(error(&db, "RETURN [i IN 3 | i] AS v"), MyGraphError::Type(m) if m.contains("LIST")));
    assert!(matches!(error(&db, "RETURN [i IN [1] WHERE i] AS v"), MyGraphError::Type(m) if m.contains("BOOLEAN")));
    for q in ["RETURN [i IN [1] |] AS v", "RETURN [i IN [1] WHERE] AS v", "RETURN [i IN [1] | i", "RETURN [i IN"] {
        assert!(matches!(error(&db, q), MyGraphError::Syntax { .. }), "{q}");
    }
    let q = "MATCH p = (:P)-->() WHERE size([i IN nodes(p) WHERE (i)-->()]) = 1 RETURN p";
    assert!(matches!(error(&db, q), MyGraphError::Semantic(m) if m.contains("pattern")));
}

#[test]
fn nesting_does_not_overflow_the_stack() {
    let run = || {
        let db = Database::in_memory().unwrap();
        let nested = |n: usize| format!("RETURN {}[1]{} AS v", "[i IN ".repeat(n), " WHERE i > 0 | i]".repeat(n));
        assert_eq!(rows(&db, &nested(98)), rows(&db, "RETURN [1] AS v"));
        let q = format!("RETURN {}1{} AS v", "head([i IN [1] | ".repeat(49), "])".repeat(49));
        assert_eq!(rows(&db, &q), rows(&db, "RETURN 1 AS v"));
        assert!(matches!(error(&db, &nested(50_000)), MyGraphError::Syntax { .. }));
    };
    std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(run).unwrap().join().unwrap();
}

#[test]
fn the_timeout_stops_a_long_one() {
    let db = Database::open(Config::default().query_timeout(Duration::from_millis(50))).unwrap();
    let q = "RETURN size([i IN range(1, 100000) | size([j IN range(1, 100000) WHERE j = i])]) AS v";
    assert!(matches!(error(&db, q), MyGraphError::LimitExceeded(_)));
}
