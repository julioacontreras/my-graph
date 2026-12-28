//! The adaptive strategies must not change any result: random queries on
//! random graphs give the same rows, in the same order, with every strategy.

use std::time::Duration;

use mygraph::{params, Config, Database, Params, Tuning, Value};

/// Deterministic pseudo-random generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick<'a>(&mut self, options: &[&'a str]) -> &'a str {
        options[self.next(options.len() as u64) as usize]
    }
}

fn open(tuning: Tuning) -> Database {
    Database::open(Config::default().tuning(tuning)).unwrap()
}

/// The same database once per strategy; the first one is the reference.
fn databases() -> Vec<(&'static str, Database)> {
    vec![
        ("off", open(Tuning::off())),
        ("forced", open(Tuning::forced())),
        ("forced, one thread", open(Tuning { threads: 1, ..Tuning::forced() })),
        ("split late", open(Tuning { parallel_after: Duration::from_micros(20), ..Tuning::forced() })),
        ("default", open(Tuning::default())),
    ]
}

/// Runs `query` everywhere and compares the outcome, errors included.
fn check(dbs: &[(&str, Database)], query: &str, p: &Params) {
    let run = |db: &Database| match db.execute(query, p.clone()) {
        Ok(r) => Ok((r.columns, r.rows.iter().map(|row| row.iter().map(shown).collect()).collect::<Vec<Vec<_>>>())),
        Err(e) => Err(e.to_string()),
    };
    let expected = run(&dbs[0].1);
    for (name, db) in &dbs[1..] {
        assert_eq!(run(db), expected, "{name}: {query}");
    }
}

/// A value as text, without the times at which its nodes were created.
fn shown(v: &Value) -> String {
    match v {
        Value::Node(n) => format!("({} {:?} {:?})", n.id, n.labels, n.properties),
        Value::Path(p) => format!(
            "{:?} {:?}",
            p.nodes.iter().map(|n| n.id).collect::<Vec<_>>(),
            p.relationships.iter().map(|r| r.id).collect::<Vec<_>>()
        ),
        other => format!("{other:?}"),
    }
}

fn node(r: &mut Rng, var: &str) -> String {
    let labels = r.pick(&["", "", ":A", ":A", ":B", ":A:B", ":Missing"]);
    let props = r.pick(&["", "", "", " {k: 1}", " {k: $p}"]);
    format!("({var}{labels}{props})")
}

fn rel(r: &mut Rng, var: &str) -> String {
    let types = r.pick(&["", ":R", ":R", ":S", ":R|S", ":Missing"]);
    let length = r.pick(&["", "", "", "*1..2", "*0..3", "*..3", "*2"]);
    let props = r.pick(&["", "", "", " {w: 1}"]);
    let body = format!("[{var}{types}{length}{props}]");
    match r.next(3) {
        0 => format!("-{body}->"),
        1 => format!("<-{body}-"),
        _ => format!("-{body}-"),
    }
}

/// A random MATCH and the variables it binds.
fn pattern(r: &mut Rng) -> (String, Vec<&'static str>) {
    let (a, b, c) = (node(r, "a"), node(r, "b"), node(r, "c"));
    let (x, y, unnamed) = (rel(r, "x"), rel(r, "y"), rel(r, ""));
    match r.next(9) {
        0 => (a, vec!["a"]),
        1 => (format!("{a}{x}{b}"), vec!["a", "b", "x"]),
        2 => (format!("{a}{x}{b}{y}{c}"), vec!["a", "b", "c", "x", "y"]),
        3 => (format!("p = {a}{x}{b}"), vec!["a", "b", "p"]),
        4 => (format!("{a}, {b}{x}{c}"), vec!["a", "b", "c"]),
        5 => ("(a:A), (b:B), p = shortestPath((a)-[x:R*..4]->(b))".into(), vec!["a", "b", "p", "x"]),
        6 => ("(a:A), p = allShortestPaths((a)-[*..4]-(b:B))".into(), vec!["a", "b", "p"]),
        7 => (format!("{a}{unnamed}{b}"), vec!["a", "b"]),
        _ => (format!("{a}{x}(a)"), vec!["a", "x"]),
    }
}

fn query(r: &mut Rng) -> String {
    let (pattern, vars) = pattern(r);
    let filter = r.pick(&[
        "",
        "",
        " WHERE a.k = 1",
        " WHERE a.k > 0 AND a.i < 7",
        " WHERE a.k IN [1, 's1', null]",
        " WHERE id(a) IN [1, 3, 99]",
        " WHERE id(a) = 0",
        " WHERE a.i = b.i + 1",
        " WHERE a.k STARTS WITH 's' OR a.k =~ 's[01]'",
    ]);
    let filter = if filter.contains("b.") && !vars.contains(&"b") { "" } else { filter };
    let (v, w) = (r.pick(&vars), r.pick(&vars));
    let rest = match r.next(16) {
        0 => "RETURN *".to_string(),
        1 => format!("RETURN {v}, a.k AS k"),
        2 => "RETURN a.k AS k, count(*) AS c, collect(a.i) AS s".into(),
        3 => format!("RETURN count(DISTINCT {v}) AS c"),
        4 => format!("RETURN DISTINCT {v} ORDER BY {v}"),
        5 => format!("RETURN a.i AS i, {w} AS z ORDER BY a.f DESC, i LIMIT 5"),
        6 => "RETURN sum(a.i) AS s, avg(a.f) AS f, sum(a.f) AS g, min(a.k) AS lo, max(a.k) AS hi".into(),
        7 => format!("RETURN {v} LIMIT 3"),
        8 => format!("WITH a, count({v}) AS c WHERE c > 1 RETURN a.i AS i, c ORDER BY c DESC, i"),
        9 => "WITH DISTINCT a.k AS k MATCH (q {k: k}) RETURN k, q.i".into(),
        10 => "RETURN a.f AS f, count(*) + 1 AS c, sum(a.f) AS s ORDER BY sum(a.f), f SKIP 1".into(),
        11 => format!("WITH {v} AS q, a OPTIONAL MATCH (a)-[:R]->(t:B) RETURN q, count(t) AS c"),
        12 => "WITH collect(a) AS l UNWIND l AS e RETURN e.i, l[0].i, size(l)".into(),
        13 => format!("RETURN DISTINCT {v}"),
        14 => format!("RETURN a.k AS k, count(DISTINCT {v}) AS c, collect(DISTINCT a.f) AS f"),
        // an error for some rows only
        _ => "RETURN sum(a.k) AS s, 1 / a.i AS q".into(),
    };
    let optional = r.pick(&["", "", "", "OPTIONAL "]);
    format!("{optional}MATCH {pattern}{filter} {rest}")
}

fn write(r: &mut Rng, nodes: u64) -> String {
    let (a, b, t) = (r.next(nodes), r.next(nodes), r.pick(&["R", "S"]));
    match r.next(5) {
        0 => format!("MATCH (a {{i: {a}}})-[r:{t}]->() DELETE r"),
        1 => format!("CREATE (:A {{i: {nodes}, k: 1, f: 0.1}})"),
        2 => format!("MATCH (a {{i: {a}}}) DETACH DELETE a"),
        _ => format!("MATCH (a {{i: {a}}}), (b {{i: {b}}}) CREATE (a)-[:{t} {{w: 1}}]->(b)"),
    }
}

#[test]
fn every_strategy_gives_the_same_results() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..25 {
        let dbs = databases();
        let everywhere = |q: &str| check(&dbs, q, &Params::new());
        if round % 2 == 0 {
            everywhere("CREATE INDEX FOR (n:A) ON (n.k)");
        }
        let nodes = 2 + r.next(20);
        for i in 0..nodes {
            let labels = r.pick(&["A", "B", "A:B"]);
            let k = r.pick(&["1.0", "null", "'s0'", "'s1'", "0", "1", "2", "3"]);
            everywhere(&format!("CREATE (:{labels} {{i: {i}, k: {k}, f: {}.1}})", r.next(3)));
        }
        for _ in 0..r.next(2 * nodes) {
            let (a, b, t, w) = (r.next(nodes), r.next(nodes), r.pick(&["R", "R", "S"]), r.next(3));
            everywhere(&format!("MATCH (a {{i: {a}}}), (b {{i: {b}}}) CREATE (a)-[:{t} {{w: {w}}}]->(b)"));
        }
        for i in 0..100 {
            let q = query(&mut r);
            check(&dbs, &q, &params! { "p" => r.next(3) as i64 });
            if i % 10 == 9 {
                let change = write(&mut r, nodes);
                if r.next(3) == 0 {
                    // the queries that follow must not see a change undone
                    for (_, db) in &dbs {
                        let mut tx = db.begin_transaction().unwrap();
                        tx.execute(&change, Params::new()).unwrap();
                        tx.execute("MATCH (a)-[:R*1..2]->(b) RETURN count(*)", Params::new()).unwrap();
                        tx.rollback().unwrap();
                    }
                } else {
                    everywhere(&change);
                }
            }
        }
    }
}

/// A graph large enough to be split by the default thresholds.
#[test]
fn a_long_read_is_split_and_agrees() {
    let load = |db: &Database| {
        for q in [
            "UNWIND range(0, 59999) AS i CREATE (:N {i: i, g: i % 7, f: 0.1 * (i % 13)})",
            "MATCH (a:N) MATCH (b:N) WHERE id(b) = (id(a) * 7 + 1) % 60000 CREATE (a)-[:R]->(b)",
        ] {
            db.execute(q, Params::new()).unwrap();
        }
    };
    let dbs = [("off", open(Tuning::off())), ("on", open(Tuning { threads: 4, ..Tuning::default() }))];
    dbs.iter().for_each(|(_, db)| load(db));
    for q in [
        "MATCH (n:N) RETURN n.g AS g, count(*) AS c, sum(n.f) AS s, avg(n.i) AS a, min(n.i) AS lo, max(n.f) AS hi",
        "MATCH (a:N)-[:R]->(b) RETURN b.g AS g, count(DISTINCT a.f) AS c ORDER BY g",
        "MATCH (a:N)-[:R]->(b) WHERE b.i % 1000 = 3 RETURN a.i, b.i",
    ] {
        check(&dbs, q, &Params::new());
    }
}

/// Finding each reachable node once must find those of all the paths.
/// `count(*)` needs every path, so it gives the reference.
#[test]
fn reachable_nodes_are_those_of_every_path() {
    let mut r = Rng(0x2545_F491_4F6C_DD1D);
    let none = Params::new;
    let sorted = |db: &Database, q: &str| {
        let mut rows: Vec<String> = db.execute(q, none()).unwrap().rows.iter().map(|r| format!("{r:?}")).collect();
        rows.sort();
        rows
    };
    for _ in 0..40 {
        let db = Database::in_memory().unwrap();
        let nodes = 1 + r.next(6);
        db.execute(&format!("UNWIND range(0, {}) AS i CREATE (:A {{i: i, k: i % 2}})", nodes - 1), none()).unwrap();
        // few nodes, so there are loops, parallel relationships and cycles
        for _ in 0..r.next(9) {
            let (a, b, t, w) = (r.next(nodes), r.next(nodes), r.pick(&["R", "R", "S"]), r.next(2));
            db.execute(&format!("MATCH (a {{i: {a}}}), (b {{i: {b}}}) CREATE (a)-[:{t} {{w: {w}}}]->(b)"), none())
                .unwrap();
        }
        for (left, right) in [("-", "->"), ("<-", "-"), ("-", "-")] {
            for length in ["*", "*0..", "*0..0", "*0..1", "*0..2", "*1..1", "*..2", "*..3", "*..4", "*..5", "*..6"] {
                let rel = format!("{}{length}{}", r.pick(&["", ":R"]), r.pick(&["", "", " {w: 1}"]));
                let start = r.pick(&["(a)", "(a {i: 0})", "(a {k: 1})"]);
                let end = r.pick(&["(b)", "(b)", "(b {k: 0})", "(b {i: 0})", "(a)"]);
                let m = format!("MATCH {start}{left}[x{rel}]{right}{end}");
                let b = if end == "(a)" { "a" } else { "b" };
                let every_path = sorted(&db, &format!("{m} WITH a.i AS s, {b}.i AS e, count(*) AS n RETURN s, e"));
                assert_eq!(sorted(&db, &format!("{m} RETURN DISTINCT a.i AS s, {b}.i AS e")), every_path, "{m}");
                assert_eq!(
                    sorted(&db, &format!("{m} RETURN a.i AS s, count(DISTINCT {b}) AS n, max({b}.i) AS hi")),
                    sorted(
                        &db,
                        &format!("{m} WITH a.i AS s, {b}.i AS e, count(*) AS n RETURN s, count(e) AS n, max(e) AS hi")
                    ),
                    "{m}"
                );
            }
        }
    }
}

/// The number of paths grows exponentially here: only a search that visits
/// each node once ends.
#[test]
fn reachable_nodes_in_a_dense_graph() {
    let db = Database::in_memory().unwrap();
    db.execute("UNWIND range(0, 59) AS i CREATE (:N {i: i})", Params::new()).unwrap();
    db.execute("MATCH (a:N), (b:N) WHERE a.i <> b.i CREATE (a)-[:R]->(b)", Params::new()).unwrap();
    for (q, n) in [
        ("MATCH (:N {i: 0})-[:R*]->(b) RETURN count(DISTINCT b)", 60),
        ("MATCH (:N {i: 0})-[:R*..10]-(b) RETURN count(DISTINCT b)", 60),
        ("MATCH (:N {i: 0})-[r:R*0..10]->(b) WHERE b.i < 10 WITH DISTINCT b RETURN count(b)", 10),
        ("MATCH (a:N {i: 0}) OPTIONAL MATCH (a)<-[:R*]-(b) RETURN count(DISTINCT b)", 60),
    ] {
        assert_eq!(db.execute(q, Params::new()).unwrap().rows, [[Value::Integer(n)]], "{q}");
    }
}

#[test]
fn db_strategy_shows_what_is_in_use() {
    let show = |db: &Database| {
        let r = db.execute("CALL db.strategy()", Params::new()).unwrap();
        assert_eq!(r.columns, ["tier", "nodes", "relationships", "threads", "parallelQueries", "reason"]);
        r.rows[0].clone()
    };
    let tuning = Tuning { medium: 100, large: 200, threads: 4, parallel_after: Duration::ZERO };
    let db = open(tuning);
    let expect = |count: i64, tier: &str, threads: i64, parallel: i64| {
        db.execute("UNWIND range(1, $n) AS i CREATE (:N {i: i})", params! { "n" => count }).unwrap();
        db.execute("MATCH (n:N) RETURN count(n)", Params::new()).unwrap();
        let row = show(&db);
        assert_eq!([&row[0], &row[3], &row[4]], [&Value::from(tier), &Value::from(threads), &Value::from(parallel)]);
    };
    expect(50, "small", 1, 0);
    expect(50, "medium", 4, 1);
    expect(100, "large", 4, 2);
    db.execute("MATCH (n:N) WHERE n.i > 25 DELETE n", Params::new()).unwrap();
    assert_eq!(show(&db)[0], Value::from("medium")); // 100 nodes are left
    let off = Database::open(Config::default().adaptive(false)).unwrap();
    assert_eq!(show(&off)[5], Value::from("adaptive strategies are off"));
}
