//! Compares the execution strategies on graphs of growing size, to choose the
//! thresholds in `mygraph_core::Tuning`. Every graph has three relationships
//! per node; "power-law" ones have a few nodes with most of them.
//!
//! ```text
//! cargo run --release -p mygraph --example bench_adaptive -- [--max ELEMENTS] [--threads N]
//! ```
//!
//! Columns, median milliseconds: `serial` never splits a read, `split` always
//! does, `late` does after the default delay at any size, and `auto` is the
//! default. The last column is `auto` against the best of the others.

use std::hint::black_box;
use std::time::{Duration, Instant};

use mygraph::{params, Config, Database, Params, Tuning, Value};

const QUERIES: &[(&str, &str)] = &[
    ("lookup", "MATCH (n:N {id: 7}) RETURN n.g"),
    ("2 hops", "MATCH (:N {id: 7})-[:R]->()-[:R]->(b) RETURN count(b)"),
    ("reach *1..6", "MATCH (:N {id: 7})-[:R*1..6]->(b) RETURN count(DISTINCT b)"),
    ("scan, count", "MATCH (n:N) WHERE n.g = 3 RETURN count(n)"),
    ("scan, group", "MATCH (n:N) RETURN n.g, count(*), avg(n.id)"),
    ("rels, group", "MATCH (a:N)-[:R]->(b) RETURN b.g, count(a)"),
    ("rels, rows", "MATCH (a:N)-[:R]->(b) WHERE b.g = 3 RETURN a.id, b.id"),
];

fn arg(name: &str) -> Option<usize> {
    let args: Vec<String> = std::env::args().collect();
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok())
}

/// Loads `nodes` nodes and three relationships from each.
fn load(config: Config, nodes: u64, power_law: bool) -> mygraph::Result<()> {
    let db = Database::open(config)?;
    db.execute("CREATE INDEX FOR (n:N) ON (n.id)", Params::new())?;
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    for lo in (0..nodes).step_by(20_000) {
        let hi = (lo + 20_000).min(nodes) as i64;
        db.execute(
            "UNWIND range($lo, $hi - 1) AS i CREATE (:N {id: i, g: i % 10})",
            params! { "lo" => lo as i64, "hi" => hi },
        )?;
    }
    for lo in (0..nodes).step_by(20_000) {
        let mut pairs = Vec::new();
        for a in lo..(lo + 20_000).min(nodes) {
            for _ in 0..3 {
                let r = if power_law { random().powi(4) } else { random() };
                let b = (r * nodes as f64) as i64;
                pairs.push(Value::List(vec![Value::Integer(a as i64), Value::Integer(b)]));
            }
        }
        db.execute(
            "UNWIND $pairs AS p MATCH (a:N {id: p[0]}), (b:N {id: p[1]}) CREATE (a)-[:R]->(b)",
            params! { "pairs" => Value::List(pairs) },
        )?;
    }
    db.checkpoint()
}

/// Median of the runs that fit in a short time, at least five.
fn measure(db: &Database, query: &str) -> mygraph::Result<f64> {
    black_box(db.execute(query, Params::new())?);
    let (mut times, began) = (Vec::new(), Instant::now());
    while times.len() < 5 || (times.len() < 2_000 && began.elapsed() < Duration::from_millis(60)) {
        let t = Instant::now();
        black_box(db.execute(query, Params::new())?);
        times.push(t.elapsed());
    }
    times.sort_unstable();
    Ok(times[times.len() / 2].as_secs_f64() * 1e3)
}

fn main() -> mygraph::Result<()> {
    let max = arg("--max").unwrap_or(1_000_000);
    let auto = Tuning { threads: arg("--threads").unwrap_or(Tuning::default().threads), ..Tuning::default() };
    let strategies = [
        Tuning { medium: usize::MAX, large: usize::MAX, ..auto.clone() },
        Tuning { medium: 0, parallel_after: Duration::ZERO, ..auto.clone() },
        Tuning { medium: 0, ..auto.clone() },
        auto.clone(),
    ];
    println!("{} threads", auto.threads);
    let sizes = [1_000, 10_000, 30_000, 100_000, 300_000, 1_000_000, 10_000_000];
    for size in sizes.into_iter().filter(|s| *s <= max) {
        for power_law in [false, true] {
            let dir = tempfile::tempdir()?;
            let config = || Config::default().storage_path(dir.path());
            load(config(), size as u64 / 4, power_law)?;
            // one database at a time: a large one takes gigabytes
            let mut times = Vec::new();
            for tuning in &strategies {
                let db = Database::open(config().tuning(tuning.clone()))?;
                times.push(QUERIES.iter().map(|(_, q)| measure(&db, q)).collect::<mygraph::Result<Vec<f64>>>()?);
            }
            let shape = if power_law { "power-law" } else { "uniform" };
            println!("\n{size} elements, {shape}\n{:<14}   serial    split     late     auto  auto/best", "");
            for (i, (name, _)) in QUERIES.iter().enumerate() {
                let best = times[..3].iter().map(|t| t[i]).fold(f64::INFINITY, f64::min);
                print!("{name:<14}");
                times.iter().for_each(|t| print!(" {:>8.3}", t[i]));
                println!("  {:>8.2}x", times[3][i] / best);
            }
        }
    }
    Ok(())
}
