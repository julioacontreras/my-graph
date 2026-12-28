"""Runs LSQB, the subgraph query benchmark of LDBC, and checks the results.

    git clone https://github.com/ldbc/lsqb
    mygraph-server start --port 6660
    python bench/lsqb.py LSQB_REPOSITORY DATA_DIRECTORY --scale 0.1

The data directory holds the "projected-fk" CSV files of one scale factor; the
repository has those of `example`, and says where to download the others. The
server must be empty. Exits with 1 if a query fails or its count is wrong.
"""

import argparse
import csv
import re
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import mygraph  # noqa: E402

BATCH = 20_000


def batches(path):
    with open(path, newline="") as f:
        rows = csv.reader(f, delimiter="|")
        next(rows)
        batch = []
        for row in rows:
            batch.append([int(v) for v in row[:2]])
            if len(batch) == BATCH:
                yield batch
                batch = []
        if batch:
            yield batch


def load(db, data):
    """Loads nodes (`Person.csv`), then relationships (`Person_knows_Person.csv`)."""
    files = sorted(data.glob("[A-Z]*.csv"))
    nodes = relationships = 0
    for f in files:
        if "_" in f.stem:
            continue
        db.run(f"CREATE INDEX FOR (n:{f.stem}) ON (n.id)")
        labels = f.stem + (":Message" if f.stem in ("Post", "Comment") else "")
        for batch in batches(f):
            db.run(f"UNWIND $rows AS r CREATE (:{labels} {{id: r[0]}})", {"rows": batch})
            nodes += len(batch)
    for f in files:
        if "_" not in f.stem:
            continue
        start, name, end = f.stem.split("_")
        rel_type = re.sub("([A-Z])", r"_\1", name).upper()
        query = (
            f"UNWIND $rows AS r MATCH (a:{start} {{id: r[0]}}), (b:{end} {{id: r[1]}}) CREATE (a)-[:{rel_type}]->(b)"
        )
        for batch in batches(f):
            db.run(query, {"rows": batch})
            relationships += len(batch)
    return nodes, relationships


def expected_counts(repository, scale):
    counts = {}
    for line in (repository / "expected-output" / "expected-output.csv").read_text().splitlines():
        _, _, line_scale, query, _, count = line.split("\t")
        if line_scale == scale:
            counts[int(query)] = int(count)
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("repository", type=Path)
    parser.add_argument("data", type=Path)
    parser.add_argument("--scale", default="example", help="scale factor of the data, as in the expected output")
    parser.add_argument("--host", default="localhost")
    parser.add_argument("--port", type=int, default=6660)
    parser.add_argument("--queries", default="1,2,3,4,5,6,7,8,9")
    parser.add_argument("--timeout", type=float, default=900, help="seconds to wait for each query")
    args = parser.parse_args()

    expected = expected_counts(args.repository, args.scale)
    if not expected:
        parser.error(f"the repository has no expected output for scale {args.scale}")
    db = mygraph.connect(args.host, args.port, timeout=args.timeout)
    began = time.perf_counter()
    nodes, relationships = load(db, args.data)
    print(f"loaded {nodes} nodes and {relationships} relationships in {time.perf_counter() - began:.1f} s", flush=True)
    correct = True
    for q in map(int, args.queries.split(",")):
        query = (args.repository / "cypher" / f"q{q}.cypher").read_text()
        began = time.perf_counter()
        try:
            count = list(db.run(query))[0]["count"]
            result = "ok" if count == expected[q] else f"WRONG, expected {expected[q]}"
        except (mygraph.MyGraphError, OSError) as e:
            count, result = "-", f"{type(e).__name__}: {e}"
        correct &= result == "ok"
        print(f"q{q}  {count:>12}  {time.perf_counter() - began:8.3f} s  {result}", flush=True)
    return 0 if correct else 1


if __name__ == "__main__":
    sys.exit(main())
