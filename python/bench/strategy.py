"""Benchmark of the size-dependent strategies, against running servers.

Loads graphs on both sides of every threshold (three relationships per node),
times queries that each strategy should or should not change, and, on servers
with `db.strategy()`, checks that the strategy used is the expected one.

    python3 python/bench/strategy.py run --port 6660 --out new.json [--max 6000000]
    python3 python/bench/strategy.py compare old.json new.json

`compare` prints both and fails if any query returned different rows.
"""

import argparse
import hashlib
import json
import statistics
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))  # run from a checkout without installing

import mygraph

# nodes plus relationships, and the class each must get
SIZES = [(2_000, "small"), (9_000, "small"), (12_000, "medium"), (100_000, "medium"),
         (1_000_000, "medium"), (6_000_000, "large")]
BATCH = 10_000

# name, query, whether it is long enough to be split: False never, True from
# 100,000 elements on, None not checked
QUERIES = [
    ("lookup", "MATCH (n:N {id: 7}) RETURN n.g", False),
    ("2 hops", "MATCH (:N {id: 7})-[:R]->()-[:R]->(b) RETURN count(b)", False),
    ("reach *1..4", "MATCH (:N {id: 7})-[:R*1..4]->(b) RETURN count(DISTINCT b)", False),
    ("reach *1..9", "MATCH (:N {id: 7})-[:R*1..9]->(b) RETURN count(DISTINCT b)", False),
    ("scan, count", "MATCH (n:N) WHERE n.g = 3 RETURN count(n)", True),
    ("scan, group", "MATCH (n:N) RETURN n.g, count(*), avg(n.id)", True),
    ("rels, group", "MATCH (a:N)-[:R]->(b) RETURN b.g, count(a)", True),
    ("first 10", "MATCH (a:N)-[:R]->(b) RETURN a.id, b.id LIMIT 10", False),
    ("update one", "MATCH (n:N {id: 7}) SET n.v = 1", False),
    ("update 1%", "MATCH (n:N) WHERE n.id % 100 = 0 SET n.v = 2", False),
]


def load(db, size):
    nodes = size // 4
    db.run("CREATE INDEX FOR (n:N) ON (n.id)")
    for lo in range(0, nodes, BATCH):
        hi = min(lo + BATCH, nodes)
        db.run("UNWIND range($lo, $hi - 1) AS i CREATE (:N {id: i, g: i % 10})", {"lo": lo, "hi": hi})
    seed = 0x9E3779B9
    for lo in range(0, nodes, BATCH):
        pairs = []
        for a in range(lo, min(lo + BATCH, nodes)):
            for _ in range(3):
                seed = (seed * 6364136223846793005 + 1442695040888963407) % 2**64
                pairs.append([a, (seed >> 33) % nodes])
        db.run("UNWIND $p AS p MATCH (a:N {id: p[0]}), (b:N {id: p[1]}) CREATE (a)-[:R]->(b)", {"p": pairs})


def strategy(db):
    """The row of `db.strategy()`, or None on servers without it."""
    try:
        return dict(db.run("CALL db.strategy()").single())
    except mygraph.MyGraphError:
        return None


def digest(result):
    rows = sorted(repr([round(v, 6) if isinstance(v, float) else v for v in dict(r).values()]) for r in result.records())
    return hashlib.sha256("\n".join(rows).encode()).hexdigest()[:16]


def measure(db, query):
    rows = digest(db.run(query))
    times, began = [], time.perf_counter()
    while len(times) < 5 or (len(times) < 300 and time.perf_counter() - began < 0.5):
        t = time.perf_counter()
        db.run(query)
        times.append(time.perf_counter() - t)
    return {"ms": statistics.median(times) * 1e3, "rows": rows}


def concurrent(connect, schema, query, clients=4, seconds=2):
    """Queries per second with several connections at once."""
    done = [0] * clients
    end = time.perf_counter() + seconds

    def client(i):
        with connect() as db:
            db.run(f"USE SCHEMA {schema}")
            while time.perf_counter() < end:
                db.run(query)
                done[i] += 1

    threads = [threading.Thread(target=client, args=(i,)) for i in range(clients)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return sum(done) / seconds


def run(args):
    def connect():
        return mygraph.connect(args.host, args.port, timeout=600)

    out, wrong = {"sizes": {}}, []

    def expect(what, got, wanted):
        if got != wanted:
            wrong.append(f"{what}: {got!r}, expected {wanted!r}")

    with connect() as db:
        out["version"] = db.server_info["version"]
        for size, tier in SIZES:
            if size > args.max:
                continue
            schema = f"s{size}"
            db.run(f"CREATE SCHEMA {schema}")
            db.run(f"USE SCHEMA {schema}")
            t = time.perf_counter()
            load(db, size)
            res = {"load_s": time.perf_counter() - t, "queries": {}}
            state = strategy(db)
            if state:
                expect(f"{size}: tier", state["tier"], tier)
            for name, query, long in QUERIES:
                before = strategy(db)
                m = res["queries"][name] = measure(db, query)
                if before:
                    m["split"] = strategy(db)["parallelQueries"] > before["parallelQueries"]
                    if long is False or tier == "small":
                        expect(f"{size}: {name}: split", m["split"], False)
                    elif long and size >= 100_000 and before["threads"] > 1:
                        expect(f"{size}: {name}: split", m["split"], True)
            res["4 clients, lookups/s"] = concurrent(connect, schema, QUERIES[0][1])
            res["4 clients, scans/s"] = concurrent(connect, schema, QUERIES[5][1])
            if state and size == 12_000:
                # a graph goes down a class only 30% below the threshold
                for delete, then in [(4_000, "medium"), (2_000, "small")]:
                    db.run("MATCH ()-[r:R]->() WITH r LIMIT $n DELETE r", {"n": delete})
                    expect(f"{size}: tier after deleting {delete}", strategy(db)["tier"], then)
            out["sizes"][str(size)] = res
            db.run("USE SCHEMA public")
            db.run(f"DROP SCHEMA {schema}")
            print(f"{size:>9} {tier:<7} loaded in {res['load_s']:.1f} s", file=sys.stderr)
    out["wrong"] = wrong
    Path(args.out).write_text(json.dumps(out, indent=1))
    for w in wrong:
        print("WRONG", w)
    return bool(wrong)


def compare(args):
    old, new = (json.loads(Path(p).read_text()) for p in (args.old, args.new))
    different = []
    for size, n in new["sizes"].items():
        o = old["sizes"].get(size)
        if not o:
            continue
        print(f"\n{int(size):,} elements{'':<12}{old['version']:>12}{new['version']:>12}   gain  split")
        lines = [("load, s", o["load_s"], n["load_s"], "")]
        for name, q in n["queries"].items():
            if q["rows"] != o["queries"][name]["rows"]:
                different.append(f"{size}: {name}")
            lines.append((name + ", ms", o["queries"][name]["ms"], q["ms"], "yes" if q.get("split") else ""))
        for name, a, b, split in lines:
            print(f"  {name:<26}{a:>12.3f}{b:>12.3f} {a / b:>5.1f}x  {split}")
        for name in ("4 clients, lookups/s", "4 clients, scans/s"):
            print(f"  {name:<26}{o[name]:>12.0f}{n[name]:>12.0f} {n[name] / max(o[name], 1e-9):>5.1f}x")
    print("\ndifferent rows:", ", ".join(different) or "none")
    return bool(different)


parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
sub = parser.add_subparsers(required=True)
p = sub.add_parser("run")
p.add_argument("--host", default="localhost")
p.add_argument("--port", type=int, default=6660)
p.add_argument("--out", required=True)
p.add_argument("--max", type=int, default=6_000_000, help="largest graph, in nodes plus relationships")
p.set_defaults(do=run)
p = sub.add_parser("compare")
p.add_argument("old")
p.add_argument("new")
p.set_defaults(do=compare)
args = parser.parse_args()
sys.exit(args.do(args))
