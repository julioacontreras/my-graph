//! Mixed-load benchmark: concurrent reads and writes, skewed graphs, hubs,
//! checkpoints and recovery. `bench.rs` covers single-query latency in memory.
//!
//! ```text
//! cargo run --release -p mygraph --example bench_mixed -- \
//!     [--nodes N] [--rels N] [--graph uniform|powerlaw] [--threads N]
//!     [--secs N] [--data DIR] [--no-sync] [--contention]
//! ```
//!
//! Defaults: 100,000 nodes, 1,000,000 relationships, uniform, 4 threads, 3 s
//! per profile, in memory. `--data` must name an empty or new directory; it
//! adds the checkpoint and recovery measurements. `--no-sync` skips the fsync
//! on commit, to see how much of the write latency it is. `--contention` runs
//! only the reads of 1, 8 and 32 threads: alone, next to a writer, and next to
//! transactions that stay open for a while.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mygraph::{params, Config, Database, Params, Value};

const BATCH: usize = 10_000;

/// Deterministic pseudo-random generator (xorshift), so runs are comparable.
struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn unit(&mut self) -> f64 {
        self.next(1 << 53) as f64 / (1u64 << 53) as f64
    }
}

struct Args {
    nodes: u64,
    rels: u64,
    powerlaw: bool,
    threads: usize,
    secs: u64,
    data: Option<PathBuf>,
    sync: bool,
    contention: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        nodes: 100_000,
        rels: 1_000_000,
        powerlaw: false,
        threads: 4,
        secs: 3,
        data: None,
        sync: true,
        contention: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        if flag == "--no-sync" {
            a.sync = false;
            continue;
        }
        if flag == "--contention" {
            a.contention = true;
            continue;
        }
        let v = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let number = || v.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| format!("{flag}: bad number `{v}`"));
        match flag.as_str() {
            "--nodes" => a.nodes = number()?,
            "--rels" => a.rels = number()?,
            "--threads" => a.threads = number()? as usize,
            "--secs" => a.secs = number()?,
            "--data" => a.data = Some(PathBuf::from(&v)),
            "--graph" => {
                a.powerlaw = match v.as_str() {
                    "uniform" => false,
                    "powerlaw" => true,
                    _ => return Err(format!("--graph: `{v}` is not uniform or powerlaw")),
                }
            }
            _ => return Err(format!("unknown argument `{flag}`")),
        }
    }
    if let Some(dir) = &a.data {
        if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
            return Err(format!("{} is not empty", dir.display()));
        }
    }
    Ok(a)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Prints throughput over `window` and the latency percentiles.
fn report(name: &str, mut v: Vec<Duration>, window: Duration) {
    if v.is_empty() {
        println!("  {name:<8} none completed");
        return;
    }
    v.sort_unstable();
    let pick = |q: f64| ms(v[((q * v.len() as f64).ceil() as usize).clamp(1, v.len()) - 1]);
    println!(
        "  {name:<8} {:>9.0}/s  p50 {:>8.3}  p95 {:>8.3}  p99 {:>8.3}  max {:>9.3} ms",
        v.len() as f64 / window.as_secs_f64(),
        pick(0.50),
        pick(0.95),
        pick(0.99),
        ms(v[v.len() - 1])
    );
}

/// Runs `query` five times (after one warm-up) and prints the median.
fn time_query(db: &Database, name: &str, query: &str) -> mygraph::Result<()> {
    let rows = db.execute(query, params! {})?.rows.len();
    let mut times = Vec::new();
    for _ in 0..5 {
        let t = Instant::now();
        db.execute(query, params! {})?;
        times.push(t.elapsed());
    }
    times.sort_unstable();
    println!("  {name:<34} p50 {:>10.3} ms  rows {rows}", ms(times[2]));
    Ok(())
}

fn rows(items: impl Iterator<Item = Value>) -> Params {
    params! { "rows" => Value::List(items.collect()) }
}

fn pair(a: u64, b: u64) -> Value {
    Value::List(vec![Value::Integer(a as i64), Value::Integer(b as i64)])
}

/// The database is new, so node ids are 0..nodes in creation order.
fn load(db: &Database, a: &Args) -> mygraph::Result<()> {
    db.execute("CREATE INDEX FOR (n:Item) ON (n.key); CREATE INDEX FOR (n:Item) ON (n.score)", params! {})?;
    let start = Instant::now();
    for first in (0..a.nodes).step_by(BATCH) {
        let last = (first + BATCH as u64).min(a.nodes);
        db.execute(
            "UNWIND range($first, $last) AS i CREATE (:Item {key: 'k' + toString(i), score: i})",
            params! { "first" => first as i64, "last" => last as i64 - 1 },
        )?;
    }
    let nodes = start.elapsed();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut left = a.rels;
    while left > 0 {
        let n = left.min(BATCH as u64);
        let batch = rows((0..n).map(|_| {
            // u^3 sends about n^(2/3) times the average to the first node
            let to = if a.powerlaw { (rng.unit().powi(3) * a.nodes as f64) as u64 } else { rng.next(a.nodes) };
            pair(rng.next(a.nodes), to)
        }));
        db.execute("UNWIND $rows AS e MATCH (a), (b) WHERE id(a) = e[0] AND id(b) = e[1] CREATE (a)-[:R]->(b)", batch)?;
        left -= n;
    }
    println!(
        "load: {} nodes in {:.1} s, {} relationships in {:.1} s",
        a.nodes,
        nodes.as_secs_f64(),
        a.rels,
        (start.elapsed() - nodes).as_secs_f64()
    );
    Ok(())
}

fn hubs(db: &Database) -> mygraph::Result<()> {
    println!("\n-- DETACH DELETE of a hub");
    for degree in [1_000i64, 10_000, 100_000] {
        db.execute("CREATE (:Hub {d: $d})", params! { "d" => degree })?;
        for first in (0..degree).step_by(BATCH) {
            let last = (first + BATCH as i64).min(degree) - 1;
            db.execute(
                "MATCH (h:Hub) UNWIND range($first, $last) AS i CREATE (h)-[:H]->(:Leaf)",
                params! { "first" => first, "last" => last },
            )?;
        }
        let t = Instant::now();
        db.execute("MATCH (h:Hub) DETACH DELETE h", params! {})?;
        println!("  degree {degree:<27} {:>14.3} ms", ms(t.elapsed()));
    }
    Ok(())
}

/// One read: half key lookups, half neighbourhoods.
fn read(db: &Database, rng: &mut Rng, nodes: u64) {
    let id = rng.next(nodes);
    let r = if rng.next(2) == 0 {
        db.execute("MATCH (n:Item {key: $k}) RETURN n.score", params! { "k" => format!("k{id}") })
    } else {
        db.execute("MATCH (a)-[:R]->(b) WHERE id(a) = $id RETURN id(b)", params! { "id" => id as i64 })
    };
    r.expect("read");
}

/// One write: half property updates, half new relationships.
fn write(db: &Database, rng: &mut Rng, nodes: u64) {
    let (a, b) = (rng.next(nodes) as i64, rng.next(nodes) as i64);
    let r = if rng.next(2) == 0 {
        db.execute("MATCH (n) WHERE id(n) = $a SET n.seen = $b", params! { "a" => a, "b" => b })
    } else {
        db.execute(
            "MATCH (a), (b) WHERE id(a) = $a AND id(b) = $b CREATE (a)-[:R]->(b)",
            params! { "a" => a, "b" => b },
        )
    };
    r.expect("write");
}

fn mixed(db: &Database, a: &Args, threads: usize, read_percent: u64) {
    let stop = AtomicBool::new(false);
    let start = Instant::now();
    let results: Vec<(Vec<Duration>, Vec<Duration>)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                let stop = &stop;
                s.spawn(move || {
                    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ (t as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03));
                    let (mut reads, mut writes) = (Vec::new(), Vec::new());
                    while !stop.load(Ordering::Relaxed) {
                        let is_read = rng.next(100) < read_percent;
                        let t = Instant::now();
                        if is_read {
                            read(db, &mut rng, a.nodes);
                            reads.push(t.elapsed());
                        } else {
                            write(db, &mut rng, a.nodes);
                            writes.push(t.elapsed());
                        }
                    }
                    (reads, writes)
                })
            })
            .collect();
        std::thread::sleep(Duration::from_secs(a.secs));
        stop.store(true, Ordering::Relaxed);
        workers.into_iter().map(|w| w.join().expect("worker")).collect()
    });
    let window = start.elapsed();
    let (mut reads, mut writes) = (Vec::new(), Vec::new());
    for (r, w) in results {
        reads.extend(r);
        writes.extend(w);
    }
    println!("{read_percent}% reads, {threads} thread(s)");
    if read_percent > 0 {
        report("reads", reads, window);
    }
    report("writes", writes, window);
}

/// What runs next to the readers of [`contention`].
#[derive(Clone, Copy, PartialEq)]
enum Beside {
    Nothing,
    /// One thread that writes without a pause.
    Writer,
    /// One thread that keeps a transaction open for `HOLD`, commits it, and
    /// waits as long before the next one.
    Transactions,
}

const HOLD: Duration = Duration::from_millis(20);

/// The latency of `readers` threads that only read, next to `beside`.
fn contention(db: &Database, a: &Args, readers: usize, beside: Beside) {
    let stop = AtomicBool::new(false);
    let start = Instant::now();
    let (reads, writes) = std::thread::scope(|s| {
        let stop = &stop;
        let workers: Vec<_> = (0..readers)
            .map(|t| {
                s.spawn(move || {
                    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ (t as u64 + 1).wrapping_mul(0xD1B5_4A32_D192_ED03));
                    let mut times = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let t = Instant::now();
                        read(db, &mut rng, a.nodes);
                        times.push(t.elapsed());
                    }
                    times
                })
            })
            .collect();
        let writer = s.spawn(move || {
            let mut rng = Rng(0x2545_F491_4F6C_DD1D);
            let mut times = Vec::new();
            while beside != Beside::Nothing && !stop.load(Ordering::Relaxed) {
                let t = Instant::now();
                if beside == Beside::Writer {
                    write(db, &mut rng, a.nodes);
                    times.push(t.elapsed());
                    continue;
                }
                let mut tx = db.begin_transaction().expect("begin");
                let id = rng.next(a.nodes) as i64;
                tx.execute("MATCH (n) WHERE id(n) = $a SET n.seen = 1", params! { "a" => id }).expect("write");
                std::thread::sleep(HOLD);
                tx.commit().expect("commit");
                times.push(t.elapsed());
                std::thread::sleep(HOLD);
            }
            times
        });
        std::thread::sleep(Duration::from_secs(a.secs));
        stop.store(true, Ordering::Relaxed);
        let reads: Vec<Duration> = workers.into_iter().flat_map(|w| w.join().expect("reader")).collect();
        (reads, writer.join().expect("writer"))
    });
    let window = start.elapsed();
    let (what, unit) = match beside {
        Beside::Nothing => ("alone", ""),
        Beside::Writer => ("next to a writer", "writes"),
        Beside::Transactions => ("next to open transactions", "commits"),
    };
    println!("{readers} reader(s) {what}");
    report("reads", reads, window);
    if beside != Beside::Nothing {
        report(unit, writes, window);
    }
}

/// Copies the data directory of an open database, as a crash would leave it,
/// and times opening the copy.
fn time_recovery(dir: &Path, name: &str) -> mygraph::Result<()> {
    let copy = tempfile::tempdir()?;
    let mut bytes = 0;
    for file in ["snapshot.dat", "wal.log"] {
        if dir.join(file).exists() {
            bytes += std::fs::copy(dir.join(file), copy.path().join(file))?;
        }
    }
    let t = Instant::now();
    let db = Database::open(copy.path())?;
    let elapsed = t.elapsed();
    let info = db.recovery_info().unwrap_or_default();
    println!("  {name:<34} {:>14.3} ms  {} MB, {} WAL records", ms(elapsed), bytes >> 20, info.replayed_records);
    Ok(())
}

fn durability(db: &Database, a: &Args, dir: &Path) -> mygraph::Result<()> {
    println!("\n-- checkpoint and recovery");
    time_recovery(dir, "open: snapshot + WAL")?;
    let done = AtomicBool::new(false);
    let started = AtomicBool::new(false);
    let (checkpoint, slowest) = std::thread::scope(|s| {
        let reader = s.spawn(|| {
            let mut rng = Rng(0x2545_F491_4F6C_DD1D);
            let mut slowest = Duration::ZERO;
            while !done.load(Ordering::Relaxed) {
                let t = Instant::now();
                read(db, &mut rng, a.nodes);
                slowest = slowest.max(t.elapsed());
                started.store(true, Ordering::Relaxed);
            }
            slowest
        });
        while !started.load(Ordering::Relaxed) {
            std::thread::yield_now();
        }
        let t = Instant::now();
        let r = db.checkpoint().map(|()| t.elapsed());
        done.store(true, Ordering::Relaxed);
        (r, reader.join().expect("reader"))
    });
    println!("  {:<34} {:>14.3} ms", "checkpoint", ms(checkpoint?));
    println!("  {:<34} {:>14.3} ms", "slowest read meanwhile", ms(slowest));
    time_recovery(dir, "open: snapshot only")
}

fn main() -> mygraph::Result<()> {
    let a = parse_args().unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2)
    });
    let db = match &a.data {
        Some(dir) => Database::open(Config::default().storage_path(dir).sync_on_commit(a.sync))?,
        None => Database::in_memory()?,
    };
    println!(
        "graph: {}, storage: {}",
        if a.powerlaw { "powerlaw" } else { "uniform" },
        match (&a.data, a.sync) {
            (None, _) => "memory",
            (Some(_), true) => "disk, fsync on commit",
            (Some(_), false) => "disk, no fsync",
        }
    );
    load(&db, &a)?;

    if a.contention {
        println!("\n-- readers next to writes, {} s each", a.secs);
        for beside in [Beside::Nothing, Beside::Writer, Beside::Transactions] {
            for readers in [1, 8, 32] {
                contention(&db, &a, readers, beside);
            }
        }
        return Ok(());
    }

    println!("\n-- queries");
    time_query(&db, "MATCH (n) RETURN n LIMIT 10", "MATCH (n) RETURN n LIMIT 10")?;
    time_query(&db, "MATCH (n:Item) RETURN n LIMIT 10", "MATCH (n:Item) RETURN n LIMIT 10")?;
    time_query(
        &db,
        "range, 100 rows (indexed property)",
        "MATCH (n:Item) WHERE n.score >= 500 AND n.score < 600 RETURN n.key",
    )?;
    time_query(&db, "STARTS WITH (indexed property)", "MATCH (n:Item) WHERE n.key STARTS WITH 'k1234' RETURN n.key")?;

    println!("\n-- mixed load, {} s each", a.secs);
    for read_percent in [95, 70, 30] {
        mixed(&db, &a, a.threads, read_percent);
    }
    mixed(&db, &a, 1, 0);
    if a.threads > 1 {
        mixed(&db, &a, a.threads, 0);
    }
    if let Some(dir) = &a.data {
        durability(&db, &a, dir)?;
    }
    hubs(&db)
}
