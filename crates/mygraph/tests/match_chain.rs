//! `MATCH … MATCH …` is searched at once when possible. The rows must be the
//! same as with `WITH *` in between, which keeps the clauses apart.

use mygraph::{params, Config, Database, MyGraphError, Tuning, Value};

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

/// One thread and split searches.
fn databases() -> [Database; 2] {
    [Tuning::off(), Tuning::forced()].map(|t| Database::open(Config::default().tuning(t)).unwrap())
}

/// The rows as sorted text, or the kind of error.
fn rows(db: &Database, q: &str) -> Result<Vec<String>, String> {
    match db.execute(q, params! { "two" => 2 }) {
        Ok(r) => {
            let mut rows: Vec<String> = r.rows.iter().map(|row| format!("{row:?}")).collect();
            rows.sort_unstable();
            Ok(rows)
        }
        Err(e) => Err(e.to_string()),
    }
}

fn number(db: &Database, q: &str) -> i64 {
    match db.execute(q, params! {}).unwrap_or_else(|e| panic!("{q}: {e}")).rows[0][0] {
        Value::Integer(i) => i,
        ref other => panic!("{q}: {other:?}"),
    }
}

/// Checks `MATCH`es joined and apart, and returns how many rows there are.
fn check(db: &Database, matches: &[String], end: &str) -> usize {
    let joined = format!("{} {end}", matches.join(" "));
    let apart = format!("{} {end}", matches.join(" WITH * "));
    let (a, b) = (rows(db, &joined), rows(db, &apart));
    assert_eq!(a, b, "{joined}");
    a.map_or(0, |r| r.len())
}

fn random_graph(db: &Database, rng: &mut Rng, nodes: u64, rels: u64) {
    db.execute("CREATE INDEX ON :A(i)", params! {}).unwrap();
    for i in 0..nodes {
        let q = format!("CREATE (:{} {{i: {i}, g: {}}})", rng.pick(&["A", "B", "A:B"]), rng.next(3));
        db.execute(&q, params! {}).unwrap();
    }
    for _ in 0..rels {
        let (a, b, t) = (rng.next(nodes), rng.next(nodes), rng.pick(&["R", "S"]));
        let w = rng.next(3);
        db.execute(&format!("MATCH (a {{i: {a}}}), (b {{i: {b}}}) CREATE (a)-[:{t} {{w: {w}}}]->(b)"), params! {})
            .unwrap();
    }
}

#[test]
fn random_chains_give_the_same_rows() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut found = 0;
    for db in databases() {
        random_graph(&db, &mut rng, 10, 20);
        for _ in 0..120 {
            let mut known = vec!["a"];
            let mut matches = Vec::new();
            for m in 0..2 + rng.next(3) {
                let mut paths = Vec::new();
                for p in 0..1 + rng.next(2) {
                    let mut path = String::new();
                    if rng.next(6) == 0 {
                        path += &format!("p{m}{p} = ");
                    }
                    for s in 0..1 + rng.next(3) {
                        if s > 0 {
                            path += rng.pick(&[
                                "-[:R]->",
                                "<-[:R]-",
                                "-[:S]-",
                                "-->",
                                "--",
                                "-[:R|S {w: 1}]->",
                                "-[:R*1..2]->",
                            ]);
                        }
                        let v = rng.pick(&["a", "b", "c", "d", ""]);
                        if !v.is_empty() {
                            known.push(v);
                        }
                        path +=
                            &format!("({v}{}{})", rng.pick(&["", "", ":A", ":B"]), rng.pick(&["", "", "", " {g: 1}"]));
                    }
                    paths.push(path);
                }
                let v = |rng: &mut Rng, known: &[&'static str]| known[rng.next(known.len() as u64) as usize];
                // `a` is only certain once the first MATCH has it
                if m == 0 {
                    paths.push("(a)".into());
                }
                let (x, y) = (v(&mut rng, &known), v(&mut rng, &known));
                let filter = match rng.next(9) {
                    0 => format!(" WHERE {x}.g = {y}.g"),
                    1 => format!(" WHERE {x}.i < {y}.i AND {x}.g <> 2"),
                    2 => format!(" WHERE NOT ({x})-[:R]->({y})"),
                    3 => format!(" WHERE {x}.i IN [1, 2, 3, 4, 5, 6, 7] OR {y}:B"),
                    4 => format!(" WHERE {x}.i + 1 > {y}.i"),
                    5 => format!(" WHERE id({x}) <> id({y})"),
                    _ => String::new(),
                };
                matches.push(format!("MATCH {}{filter}", paths.join(", ")));
            }
            // count first: some products are large
            let n = number(&db, &format!("{} RETURN count(*)", matches.join(" WITH * ")));
            check(&db, &matches, "RETURN count(*)");
            check(&db, &matches, "RETURN a.g, count(*), min(a.i)");
            if n < 3_000 {
                found += check(&db, &matches, "RETURN *");
            }
        }
    }
    assert!(found > 5_000, "the chains must find something: {found}");
}

#[test]
fn a_relationship_can_repeat_between_clauses_but_not_inside_one() {
    for db in databases() {
        db.execute("CREATE (:X {i: 1})-[:R]->(:Y)-[:R]->(:Z), (:X {i: 2})-[:R]->(:Y)", params! {}).unwrap();
        for (q, n) in [
            ("MATCH (a)-[r:R]->(b), (c)-[s:R]->(d) RETURN count(*)", 6),
            ("MATCH (a)-[r:R]->(b) MATCH (c)-[s:R]->(d) RETURN count(*)", 9),
            ("MATCH (a)-[r:R]->(b) MATCH (c)-[r]->(d) RETURN count(*)", 3),
            ("MATCH (a:X)-[:R]->(b) MATCH (a)-[:R]->(c) RETURN count(*)", 2),
            // the paths of two clauses take turns in the plan
            ("MATCH (a:X)-[:R]->(b)-[:R]->(c) MATCH (a)-[:R]->(d)-[:R]->(e) RETURN count(*)", 1),
            ("MATCH (a:X), (b)-[:R]-(c) MATCH (a)-[:R]-(d)-[:R]-(e) RETURN count(*)", 6),
            ("MATCH (a)-[:R]-(b)-[:R]-(c) MATCH (c)-[:R]-(d)-[:R]-(a) RETURN count(*)", 2),
        ] {
            assert_eq!(number(&db, q), n, "{q}");
            assert_eq!(number(&db, &q.replace(") MATCH", ") WITH * MATCH")), n, "{q}, apart");
        }
    }
}

#[test]
fn clauses_that_cannot_be_joined() {
    let mut rng = Rng(77);
    for db in databases() {
        random_graph(&db, &mut rng, 12, 24);
        let m = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for matches in [
            m(&["MATCH (a:A)", "OPTIONAL MATCH (a)-[:R]->(b:B)", "MATCH (c {g: 1})"]),
            m(&["MATCH (a:A)", "MATCH (a)-[:R*1..3]->(b)", "MATCH (b)--(c)", "MATCH (c)--(d)"]),
            m(&["MATCH (a:A)", "MATCH (b:B)", "MATCH p = shortestPath((a)-[*..4]->(b))", "MATCH (b)-->(c)"]),
            m(&["MATCH (a:A {i: 1})", "MATCH (b {g: a.g})", "MATCH (c {i: $two})"]),
            m(&["MATCH p = (a)-[:R]->(b)", "MATCH p = (c)-[:S]->(d)"]),
            m(&["MATCH p = (a)-[:R]->(b)", "MATCH (p)-[:S]->(d)"]),
            m(&["UNWIND [1, 2, 2, 50] AS i MATCH (a:A {i: i})", "MATCH (b) WHERE b.g = a.g", "MATCH (a)--(c)"]),
        ] {
            check(&db, &matches, "RETURN *");
        }
        // joined, the division would run for nodes that `(b:B)` discards
        db.execute("CREATE (:Zero {d: 0}), (:Zero {d: 1})-[:R]->(:End)", params! {}).unwrap();
        let guarded = "MATCH (a:Zero)-[:R]->(:End) MATCH (b:Zero) WHERE 1 / a.d = b.d RETURN count(*)";
        assert_eq!(number(&db, guarded), 1);
    }
}

#[test]
fn a_limit_stops_the_whole_chain() {
    for db in databases() {
        db.execute("UNWIND range(1, 2000) AS i CREATE (:N {i: i})", params! {}).unwrap();
        // 8,000,000,000 rows without the limit
        let q = "MATCH (a:N) MATCH (b:N) MATCH (c:N) RETURN a.i, b.i, c.i LIMIT 5";
        assert_eq!(db.execute(q, params! {}).unwrap().rows.len(), 5);
        let q = "MATCH (a:N) MATCH (b:N) MATCH (c:N) WITH a, c SKIP 3 LIMIT 5 RETURN count(*)";
        assert_eq!(number(&db, q), 5);
    }
}

/// The third query of LSQB, small: triangles of people of one country.
#[test]
fn triangles_do_not_store_every_trio() {
    let query = "MATCH (country:Country)
        MATCH (a:Person)-[:IN]->(ca:City)-[:PART_OF]->(country)
        MATCH (b:Person)-[:IN]->(cb:City)-[:PART_OF]->(country)
        MATCH (c:Person)-[:IN]->(cc:City)-[:PART_OF]->(country)
        MATCH (a)-[:KNOWS]-(b)-[:KNOWS]-(c)-[:KNOWS]-(a)
        RETURN count(*)";
    for tuning in [Tuning::off(), Tuning::forced()] {
        let db = Database::open(Config::default().tuning(tuning).query_max_rows(500)).unwrap();
        for q in [
            "UNWIND range(0, 1) AS i CREATE (:Country {i: i})",
            "MATCH (k:Country) UNWIND range(0, 4) AS i CREATE (:City {i: i})-[:PART_OF]->(k)",
            "MATCH (c:City) UNWIND range(0, 19) AS i CREATE (:Person {i: i, c: c.i})-[:IN]->(c)",
            "MATCH (a:Person {i: 0})-[:IN]->()-[:PART_OF]->(k)<-[:PART_OF]-()<-[:IN]-(b:Person {i: 0})
             WHERE a.c < b.c CREATE (a)-[:KNOWS]->(b)",
        ] {
            db.execute(q, params! {}).unwrap();
        }
        // 5 people of each country all know each other: 10 triangles, each found 6 times
        assert_eq!(number(&db, query), 2 * 10 * 6);
        let apart = query.replace("\n        MATCH", " WITH * MATCH");
        assert!(matches!(db.execute(&apart, params! {}), Err(MyGraphError::LimitExceeded(_))));
    }
}

#[test]
fn chains_longer_than_the_stack_allows_are_split() {
    let run = || {
        let db = Database::in_memory().unwrap();
        db.execute("CREATE (:C)-[:N]->(:C)", params! {}).unwrap();
        let q = format!("MATCH (a:C)-[:N]->(b) {} RETURN count(*)", "MATCH (a)-[:N]->(b) ".repeat(2_000));
        assert_eq!(number(&db, &q), 1);
    };
    std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(run).unwrap().join().unwrap();
}

/// With many rows between the clauses, each row goes through all of them
/// instead of being stored. `n` sets how many copies of every row there are.
fn copies(n: usize, matches: &[&str]) -> Vec<String> {
    let mut all = vec![format!("UNWIND range(1, {n}) AS k MATCH (a)")];
    all.extend(matches.iter().map(|m| m.to_string()));
    all
}

/// The rows in the order they are returned.
fn ordered(db: &Database, q: &str) -> Vec<Vec<Value>> {
    db.execute(q, params! {}).unwrap_or_else(|e| panic!("{q}: {e}")).rows
}

#[test]
fn stages_give_the_same_rows_with_few_and_with_many() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let [serial, split] = databases();
    random_graph(&serial, &mut Rng(5), 10, 18);
    random_graph(&split, &mut Rng(5), 10, 18);
    let mut nulls = 0;
    for _ in 0..25 {
        let mut matches = Vec::new();
        for _ in 0..1 + rng.next(3) {
            let optional = rng.pick(&["OPTIONAL ", "OPTIONAL ", ""]);
            let from = rng.pick(&["a", "a", "b"]);
            let step = rng.pick(&["-[:R]->", "<-[:S]-", "--", "-[:R*1..2]->", "-[:R|S {w: 1}]->", "-[*0..1]-"]);
            let to = rng.pick(&["(b)", "(b:B)", "(c {g: 1})", "()", "(c)-[:S]-(d)", "(b), (c:A {i: 3})"]);
            let filter = rng.pick(&["", "", " WHERE a.g < 2", " WHERE NOT (a)-[:S]->()", " WHERE a.i + 1 > 4"]);
            matches.push(format!("{optional}MATCH ({from}){step}{to}{filter}"));
        }
        let matches: Vec<&str> = matches.iter().map(String::as_str).collect();
        // 10 rows are stored; 270 are not
        for n in [1, 27] {
            let all = copies(n, &matches);
            for db in [&serial, &split] {
                check(db, &all, "RETURN count(*)");
                check(db, &all, "RETURN a.g, k % 2, count(*), min(a.i)");
                if number(db, &format!("{} RETURN count(*)", all.join(" WITH * "))) < 5_000 {
                    check(db, &all, "RETURN *");
                }
            }
            // the order does not depend on the threads
            let q = format!("{} RETURN * LIMIT 3000", all.join(" "));
            assert_eq!(ordered(&serial, &q), ordered(&split, &q), "{q}");
            let q = format!("{} RETURN a.i, count(*)", all.join(" "));
            let rows = ordered(&serial, &q);
            assert_eq!(rows, ordered(&split, &q), "{q}");
            nulls += rows.len();
        }
    }
    assert!(nulls > 150, "the chains must find something: {nulls}");
}

#[test]
fn optional_stages_do_not_store_their_rows() {
    for tuning in [Tuning::off(), Tuning::forced()] {
        let db = Database::open(Config::default().tuning(tuning).query_max_rows(1_000)).unwrap();
        db.execute("UNWIND range(0, 599) AS i CREATE (:M {i: i})", params! {}).unwrap();
        db.execute("UNWIND range(0, 9) AS i CREATE (:P {i: i})", params! {}).unwrap();
        for (kind, every) in [("LIKES", 2), ("REPLY", 3)] {
            let q = format!("MATCH (m:M), (p:P) WHERE m.i % {every} = 0 AND p.i < 5 CREATE (m)<-[:{kind}]-(p)");
            for lo in [0, 300] {
                let part = q.replace("WHERE", &format!("WHERE m.i >= {lo} AND m.i < {lo} + 300 AND"));
                db.execute(&part, params! {}).unwrap();
            }
        }
        // the seventh query of LSQB: 100 messages with both, 200 and 100 with one, 200 with none
        let q = "MATCH (m:M) OPTIONAL MATCH (m)<-[:LIKES]-(l) OPTIONAL MATCH (m)<-[:REPLY]-(r) RETURN count(*)";
        assert_eq!(number(&db, q), 100 * 25 + 200 * 5 + 100 * 5 + 200);
        let q = q.replace("count(*)", "count(l), count(r)");
        assert_eq!(ordered(&db, &q), [[Value::Integer(100 * 25 + 200 * 5), Value::Integer(100 * 25 + 100 * 5)]]);
        let apart = q.replace(") OPTIONAL", ") WITH * OPTIONAL");
        assert!(matches!(db.execute(&apart, params! {}), Err(MyGraphError::LimitExceeded(_))));
        // rows that are returned still count
        let all = q.replace("count(l), count(r)", "m, l, r");
        assert!(matches!(db.execute(&all, params! {}), Err(MyGraphError::LimitExceeded(_))));
        assert_eq!(ordered(&db, &format!("{all} LIMIT 900")).len(), 900);
    }
}

#[test]
fn a_limit_stops_every_stage() {
    for db in databases() {
        db.execute("UNWIND range(1, 2000) AS i CREATE (:N {i: i})", params! {}).unwrap();
        let q =
            "MATCH (a:N) OPTIONAL MATCH (b:N) OPTIONAL MATCH (c:N) OPTIONAL MATCH (d:X) RETURN a.i, d SKIP 2 LIMIT 5";
        assert_eq!(ordered(&db, q), vec![vec![Value::Integer(1), Value::Null]; 5]);
    }
}

#[test]
fn many_optional_stages_do_not_overflow_the_stack() {
    let run = || {
        for db in databases() {
            db.execute("UNWIND range(1, 300) AS i CREATE (:C)-[:N]->(:D)", params! {}).unwrap();
            let q = format!("MATCH (a:C) {} RETURN count(*)", "OPTIONAL MATCH (a)-[:N]->(b) ".repeat(1_000));
            assert_eq!(number(&db, &q), 300);
        }
    };
    std::thread::Builder::new().stack_size(2 * 1024 * 1024).spawn(run).unwrap().join().unwrap();
}
