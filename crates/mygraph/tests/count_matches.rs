//! `count(*)` counts the last steps of a search without visiting each match.
//! The result must be the same as with `WITH *` before it, which finds and
//! keeps every row.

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

fn databases() -> [Database; 2] {
    [Tuning::off(), Tuning::forced()].map(|t| Database::open(Config::default().tuning(t)).unwrap())
}

fn rows(db: &Database, q: &str) -> Vec<String> {
    let result = db.execute(q, params! {}).unwrap_or_else(|e| panic!("{q}: {e}"));
    let mut rows: Vec<String> = result.rows.iter().map(|r| format!("{r:?}")).collect();
    rows.sort_unstable();
    rows
}

fn number(db: &Database, q: &str) -> i64 {
    match db.execute(q, params! {}).unwrap_or_else(|e| panic!("{q}: {e}")).rows[0][0] {
        Value::Integer(i) => i,
        ref other => panic!("{q}: {other:?}"),
    }
}

#[test]
fn random_patterns_have_the_same_count() {
    let mut rng = Rng(0xA076_1D64_78BD_642F);
    let mut found = 0;
    for db in databases() {
        db.execute("CREATE INDEX ON :A(i)", params! {}).unwrap();
        for i in 0..12 {
            let q = format!("CREATE (:{} {{i: {i}, g: {}}})", rng.pick(&["A", "B", "A:B"]), rng.next(3));
            db.execute(&q, params! {}).unwrap();
        }
        // some relationships are loops or repeated
        for _ in 0..70 {
            let (a, b, t, w) = (rng.next(12), rng.next(12), rng.pick(&["R", "S", "T", "U"]), rng.next(2));
            let q = format!("MATCH (a {{i: {a}}}), (b {{i: {b}}}) CREATE (a)-[:{t} {{w: {w}}}]->(b)");
            db.execute(&q, params! {}).unwrap();
        }
        for _ in 0..100 {
            let mut query = String::new();
            for m in 0..1 + rng.next(2) {
                query += if m > 0 { rng.pick(&[" MATCH ", " OPTIONAL MATCH "]) } else { "MATCH " };
                for p in 0..1 + rng.next(2) {
                    if p > 0 {
                        query += ", ";
                    }
                    if rng.next(12) == 0 {
                        query += &format!("p{m}{p} = ");
                    }
                    for s in 0..1 + rng.next(4) {
                        if s > 0 {
                            let types = rng.pick(&[":R", ":S", ":T", ":U", ":R", ":S", ":T", ":U", ":R|S", ""]);
                            let var = if rng.next(8) == 0 { format!("r{m}{p}{s}") } else { String::new() };
                            let props = rng.pick(&["", "", "", " {w: 1}"]);
                            let (l, r) = [("-", "->"), ("<-", "-"), ("-", "-")][rng.next(3) as usize];
                            query += &format!("{l}[{var}{types}{props}]{r}");
                        }
                        let var = if m + p + s == 0 { "a" } else { rng.pick(&["a", "b", "c", "", "", ""]) };
                        let props = rng.pick(&["", "", "", "", " {g: 1}"]);
                        query += &format!("({var}{}{props})", rng.pick(&["", "", ":A", ":B"]));
                    }
                }
                query += rng.pick(&["", "", " WHERE a.g < 2", " WHERE a.i <> 3 AND a:A", " WHERE (a)-[:R]->()"]);
            }
            for end in [
                "RETURN count(*)",
                "RETURN a.g, count(*)",
                "RETURN a.i AS i, count(*) + a.g ORDER BY a.g",
                "RETURN count(*), count(a)",
                "WITH a, count(*) AS n WHERE n > 2 RETURN a.i, n",
            ] {
                let (fast, all) = (rows(&db, &format!("{query} {end}")), rows(&db, &format!("{query} WITH * {end}")));
                assert_eq!(fast, all, "{query} {end}");
            }
            found += number(&db, &format!("{query} RETURN count(*)"));
        }
    }
    assert!(found > 2_000, "the patterns must find something: {found}");
}

#[test]
fn a_chain_with_astronomically_many_matches_is_counted() {
    for db in databases() {
        // 12 layers of 10 nodes, each connected to all of the next: 10^12 paths
        db.execute("UNWIND range(0, 11) AS l UNWIND range(0, 9) AS i CREATE (:L {l: l, i: i})", params! {}).unwrap();
        let mut chain = String::from("(a:L {l: 0})");
        for l in 0..11 {
            let q = format!("MATCH (a:L {{l: {l}}}), (b:L {{l: {l} + 1}}) CREATE (a)-[:T{l}]->(b)");
            db.execute(&q, params! {}).unwrap();
            chain += &format!("-[:T{l}]->(:L)");
        }
        assert_eq!(number(&db, &format!("MATCH {chain} RETURN count(*)")), 1_000_000_000_000);
        let q = format!("MATCH {chain} RETURN a.i, count(*) AS n ORDER BY a.i LIMIT 1");
        assert_eq!(rows(&db, &q), ["[Integer(0), Integer(100000000000)]"]);
        // two chains from the same node: more than an integer can hold
        let q = format!("MATCH {chain} MATCH {} RETURN count(*)", chain.replace("(a:L {l: 0})", "(a)"));
        assert!(matches!(db.execute(&q, params! {}), Err(MyGraphError::Execution(e)) if e.contains("overflow")));
    }
}

#[test]
fn a_step_that_ends_at_a_known_node_finds_every_relationship() {
    for db in databases() {
        db.execute(
            "CREATE (h:Hub)-[:R]->(h) WITH h UNWIND range(1, 50) AS i CREATE (h)-[:R {i: i}]->(:N {i: i})",
            params! {},
        )
        .unwrap();
        db.execute(
            "MATCH (h:Hub), (n:N {i: 7}) CREATE (n)-[:R {i: 100}]->(h), (h)-[:S]->(n), (n)-[:R]->(n)",
            params! {},
        )
        .unwrap();
        for (pattern, n) in [
            ("(h)-[r]->(n)", 2),
            ("(h)<-[r]-(n)", 1),
            ("(h)-[r]-(n)", 3),
            ("(n)-[r:R]-(h)", 2),
            ("(n)-[r:R {i: 100}]-(h)", 1),
            ("(h)-[r]-(h)", 1),
            ("(n)<-[r]-(n)", 1),
            ("(h)-[:R]-(n)-[r]-(h)", 4),
        ] {
            let q = format!("MATCH (h:Hub), (n:N {{i: 7}}) MATCH {pattern} RETURN count(r)");
            assert_eq!(number(&db, &q), n, "{q}");
        }
    }
}
