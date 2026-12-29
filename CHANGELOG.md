# Changelog

## 0.7.0

Reads no longer wait for writes, a single query can no longer take the whole
server down, and graphs take half the memory: 217 bytes per node or
relationship instead of 448 in the tree of `tree_volume`. With an fsync per
commit, 32 threads and 5% writes, on 6 processors and 60,000 elements:

| `bench_mixed` | Before | Now |
|---|---|---|
| Reads | 107,000/s, p99 3.5 ms | 372,000/s, p99 0.02 ms |
| Writes | 5,600/s, p99 3.6 ms | 19,800/s, p99 3.9 ms |
| Slowest read during a checkpoint | 7.1 ms | 0.1 ms |

All nine queries of LSQB, the subgraph benchmark of LDBC, now give the right
result:

| LSQB | Elements | Memory limit | Correct |
|---|---|---|---|
| SF0.1, version 0.6.0 | 2.5M | 4 GB | 6 of 9: two syntax errors, one out of memory |
| SF0.1 | 2.5M | 4 GB | 9 of 9 |
| SF0.3 | 7.4M | 4 GB | 9 of 9 |
| SF1 | 26M | 8 GB | 9 of 9, with a peak of 2.9 GiB |

Upgrade notes:

- The server now limits the rows that each clause of a query keeps in memory, by
  default to those that fit in half of it (about 2 million in 4 GiB). A larger
  query fails with `LimitExceeded` instead of risking the whole server. Raise
  the limit with `--query-max-rows N` or remove it with `--query-max-rows 0`.
  The embedded library has no limit by default.
- Version 0.6 cannot open a data directory that this one left after a crash
  during a checkpoint. After a normal close it can.
- While a long read runs, the data it reads that others change is kept twice.
- The limit counts rows, not bytes: very long lists, or several large queries at
  once, can still exhaust the memory.
- The order of rows without `ORDER BY` can differ in queries with several
  `MATCH` clauses.
- `(a) - -(b)` is now the pattern `(a)--(b)`, as in other Cypher databases, and
  no longer a double minus.
- `[x IN list]` is now a list comprehension, as in other Cypher databases, and no
  longer a list with one boolean. For that, write `[(x IN list)]`.

### Added

- List comprehensions: `[n IN nodes(p) WHERE n.age > 30 | n.name]`.
- Patterns as conditions in `WHERE`: `WHERE NOT (a)-[:KNOWS]->(b)`. They can
  only use variables that already exist.
- Limits per query: `Config::query_timeout` and `Config::query_max_rows`, or
  `--query-timeout SECONDS` and `--query-max-rows N` in the server. A statement
  beyond a limit is undone and fails with the new error `LimitExceeded`
  (`LimitError` in the Python client); the connection can still be used.
- Benchmarks: `python/bench/lsqb.py` runs LSQB and checks the results.
  `bench_mixed --contention` measures the read latency of 1, 8 and 32 threads
  next to a writer and next to open transactions. `tree_volume` reports the
  bytes per node or relationship and, on Linux, the peak memory.

### Changed

- Reads see the database as it was when they started, and go on while a
  transaction is open, a long write runs or a checkpoint is written. A write
  with nobody reading changes the data in place, as fast as before; a read that
  arrives then waits for it to end or to be undone, usually microseconds and in
  the worst case, during a bulk load, about 0.1 s. Any other write works on a
  copy that shares what it does not touch. Writes still run one at a time.
- Large deletes are faster: `DETACH DELETE` of 50,000 nodes and 100,000
  relationships takes 180 ms instead of 300 in version 0.4. A write with too many
  changes to make in place uses a copy from the start.
- Commits that arrive during an fsync share the next one. With 32 threads
  writing, from 6,300 to 26,600 commits per second. If an fsync fails, all the
  commits it was for fail and are undone.
- Automatic checkpoints run in the background, and `Database::checkpoint` does
  not stop other threads. The WAL is moved to `wal.prev.log` meanwhile.
- In exchange for the above, some searches over long adjacency lists are up to
  20% slower. Finding the distinct nodes within 9 hops takes as long as before
  with 100,000 elements, but twice as long with 6 million: from 9 to 17-19 ms.
  An embedded program that loads the relationships of `tree_volume` by
  property takes 50% longer; the server loads it 8% faster.
  In memory, eight threads of short reads next to one that never stops writing
  go from 1,034,000 to about 300,000 reads per second, while the writes go from
  12,800 to 34,000.
- `MATCH` clauses that follow each other are searched together when the result
  is the same, instead of storing the rows of each one for the next. A `LIMIT`
  stops all of them, and the search starts from the most selective node of any.
  In a tie, paths between nodes already found are followed first.
- `OPTIONAL MATCH`, and any other `MATCH` clauses that cannot be searched
  together, no longer store their rows for the clause after them when there are
  more than a few hundred: each row goes through all of them as it is found, in
  several threads if the search is long. A `LIMIT` stops them all. Query 7 of
  LSQB SF0.1 goes from 633 to 110 ms.
- Nodes, relationships and their properties are stored in compact blocks, and
  elements with the same labels or the same property keys share them. Opening a
  database reads the WAL record by record instead of loading the whole file.
  The files on disk do not change.
- Node and relationship ids go up to 2^48 - 1. Ids are assigned in order, so no
  existing database is near the limit.
- In the `mygraph-core` crate, `Node` and `Relationship` no longer carry their
  id: `Graph::nodes()` and `Graph::relationships()` return it next to each one.
- `Node::outgoing()` and `Node::incoming()` return an `Adjacents` instead of a
  slice, and cloning a `Graph` or a `Catalog` is cheap.
- `count(*)` no longer visits every match when the last steps of a pattern only
  add to the count: the ways to complete it are counted once per node. Query 1
  of LSQB SF0.1 goes from 6.6 s to 55 ms.
- Conditions such as `NOT (a)-[:KNOWS]-(b)` remember the neighbours of a node
  that many rows ask about, instead of searching its relationships for each
  row. Query 9 of LSQB SF0.1 goes from 306 to 88 ms, and in SF1 from 15.4
  to 2.4 s.
- Closing a cycle looks at the shorter of two adjacency lists, and paths that
  share a node with others are followed in the order that discards most. Query 3
  of LSQB SF0.1 goes from 3.9 to 0.4 s.

## 0.6.0

The engine adapts to the size of the graph, and large scans, traversals and
loads are several times faster. Measured against 0.5.0 on 6 processors:

| | 0.5.0 | 0.6.0 |
|---|---|---|
| Tree of 1M nodes: count every descendant of the root | 273 ms | 11.5 ms |
| Same, grouped by level | 618 ms | 88 ms |
| Count 1M nodes by level | 963 ms | 84 ms |
| Load 111,000 relationships, indexing a list from every row | 21.3 s, 4.9 GB | 0.6 s, 109 MB |
| 95% reads and 5% writes, 4 threads | 193,000 reads/s | 255,000 reads/s |

Index lookups and small graphs are as fast as before or faster.

Upgrade notes: the snapshot, WAL and protocol formats are unchanged. The order
of rows without `ORDER BY` can differ from 0.5 in queries that return the
`DISTINCT` nodes reached by a variable-length relationship.

### Added

- Reads on graphs with 10,000 nodes plus relationships or more are split
  between threads when they take over 0.25 ms. Results and their order are the
  same as with one thread. `Config::threads(n)` and `mygraph-server --threads N`
  limit the threads.
- `CALL db.strategy()` shows the size class of the schema, the threads and how
  many queries were split. `Config::adaptive(false)` turns the split reads and
  the checkpoint spacing off.
- Benchmark `examples/bench_adaptive.rs`: every strategy on graphs of growing
  size. `python/bench/strategy.py`: the same through the server, on both sides
  of every threshold; it checks the strategy used and compares two versions.
  `examples/tree_volume.rs --collect` loads relationships from a list.

### Changed

- `MATCH (a)-[:T*1..k]->(b)` followed by `DISTINCT`, `count(DISTINCT b)` or
  another aggregate that ignores repeated values visits each node once instead
  of following every path, if the path itself is not used. On graphs with
  cycles this goes from exponential to linear time.
- Rows are compact and share their lists and maps, and aggregates no longer
  store the matches first. Loads that index a list from every row
  (`WITH collect(n) AS ns UNWIND $rows AS r ... ns[r.s]`) no longer copy it
  each time.
- Automatic checkpoints wait until the WAL is as large as the last snapshot, at
  least 64 MiB and at most 1 GiB. Before, the whole database was written every
  64 MiB. Recovery after a crash of a large database can take longer; set
  `Config::checkpoint_wal_bytes` for a fixed size.

## 0.5.0

Range indexes, faster `LIMIT` and deletes, and a database that no longer
loses data silently or stops on a deep query.

Upgrade notes: the snapshot, WAL and protocol formats are unchanged, so 0.5
and 0.4 read each other's data and the existing clients keep working. A data
directory whose WAL is damaged before its last record now fails to open
instead of losing the later transactions: restore a backup, or copy the
directory before trying to recover it. The same happens with a list or map
nested more than 64 levels deep that 0.4 stored: remove it before upgrading.

### Added

- Property indexes also answer `<`, `<=`, `>`, `>=` and `STARTS WITH`.
  Existing indexes do so after the upgrade, with no change to the data
  format. The index is used when the range holds clearly fewer nodes than
  the scan it replaces.
- Benchmark `examples/bench_mixed.rs`: mixed reads and writes, power-law
  graphs, nodes with many relationships, checkpoints and recovery.

### Changed

- `LIMIT` stops the search early when it directly follows a `MATCH` and there
  is no `ORDER BY`, `DISTINCT` or aggregate: `MATCH (n) RETURN n LIMIT 10` no
  longer builds a row for every node. A type error in rows that are no longer
  visited is not reported.
- Deleting a node with many relationships, and undoing a large load, take time
  proportional to the number of relationships instead of its square.
- New limits, which return an error instead of overflowing the stack: 100
  levels of nesting in an expression, 1,000 chained operators (`AND`, `OR`,
  `XOR` and comparisons are not limited), 300 paths plus relationships in the
  patterns of one `MATCH` or `MERGE`, and 64 levels of nested lists and maps
  in a value.
- An equality lookup on an index takes about 0.3 µs longer; an index on
  strings uses about 20% less memory.

### Fixed

- **Data loss:** a list or map nested more than 64 levels deep could be
  stored, but not read back. After a restart, recovery dropped that write and
  every later one, or could not open the snapshot. Storing such a value is
  now an error, and the statement changes nothing.
- One query could abort the whole server (or the program embedding MyGraph)
  by overflowing the call stack. Variable-length relationships (`-[:T*]->`)
  now follow paths of any length, and long chains of operators are evaluated
  without recursion.
- A damaged record in the middle of the WAL no longer discards the committed
  transactions after it without a word: opening the database fails with a
  corruption error and leaves the file unchanged. The same applies to a
  complete record this version cannot read, such as one written by a newer
  version. A torn write at the end of the WAL is still discarded, and with
  `sync_on_commit(false)` everything after the first damaged record is.
- A crash while a new data directory was being created could leave a WAL that
  could not be opened, or lose the file after a power failure.

## 0.4.0

Cypher gains `MERGE`, `UNION`, constraints, `CALL` procedures and regular
expressions.

Upgrade notes: 0.4.0 reads the data of every earlier version. It writes
snapshot format 3, and its WAL can hold constraint changes, so 0.3 cannot
read data written by 0.4. Back up the data directory before upgrading.

### Added

- Rust client crate `mygraph-client`, published on crates.io
  (`cargo add mygraph-client`): connect with timeouts and auth, queries
  with parameters (`params!`), transactions (rolled back when dropped),
  ping, and database/schema helpers. Errors separate query errors, which
  keep the connection, from connection and protocol errors.
- `mygraph-core` and `mygraph-protocol` are published too, as dependencies
  of the client.
- Cypher `MERGE` with `ON CREATE SET` / `ON MATCH SET`: finds the whole
  pattern or creates it. Rows merged earlier in the same clause are found,
  so `UNWIND` + `MERGE` does not create duplicates.
- Cypher `UNION` and `UNION ALL`.
- Regular expressions: `s =~ 'pattern'` matches the whole string, with the
  syntax of the Rust `regex` crate (linear time, `(?i)` and other flags).
- Constraints on a node label and property: `CREATE CONSTRAINT [name]
  [IF NOT EXISTS] FOR (n:L) REQUIRE n.p IS UNIQUE | IS NOT NULL` (and the
  Memgraph `ON (n:L) ASSERT ...` form), `DROP CONSTRAINT`, `SHOW
  CONSTRAINTS`. They are checked at the end of each statement; a violation
  undoes the statement and returns the new error code `ConstraintViolation`
  (`ConstraintError` in Python, `QueryError::is_constraint_violation()` in
  the Rust client).
- `CALL` with built-in procedures: `db.labels()`, `db.relationshipTypes()`,
  `db.propertyKeys()`, `db.indexes()`, `db.constraints()`,
  `dbms.procedures()`, with `YIELD ... [AS ...]` and `WHERE`.
- Python client 0.3.0 (`pip install -U mygraph-client`): `ConstraintError`
  for the new `ConstraintViolation` error code.

### Changed

- The `mygraph` CLI uses `mygraph-client` to talk to a server.
- Snapshot format version 3 (adds constraints). Versions 1 and 2 are still
  read. WAL records with constraint changes cannot be read by older
  versions.

## 0.3.1

About half the memory for large graphs. A tree of 1,082,401 nodes and
1,082,400 relationships (the volume test of the benchmark report, where
0.3.0 ran out of memory in a 6 GB container) now loads with a 1.5 GB peak
instead of 2.8 GB.

### Changed

- Node and relationship properties are stored in one exact-size array
  sorted by key, and each key name is stored once per graph and shared.
  Before, every node with properties allocated a whole tree node (~650
  bytes) and its own copy of every key. Memory after loading the tree:
  2,025 MB → 1,055 MB.
- A property index stores a value held by a single node without a set per
  value, so unique properties such as ids cost a few bytes per node.
- Checkpoints write the snapshot to disk in 1 MB chunks, and startup reads
  it the same way, instead of building the whole file in memory (twice
  when writing). A checkpoint of the tree used 413 MB more memory before
  and uses 8 MB now.
- A commit moves its changes into the WAL record instead of copying them.
- Query latencies are unchanged.
- New example `examples/tree_volume.rs` loads the tree and prints memory
  as it goes.

### Upgrade notes

- The snapshot, WAL and protocol formats are unchanged: 0.3.1 and 0.3.0
  read each other's data.

## 0.3.0

Faster searches and weighted shortest paths, following the search engine
plan in `docs/seacrh.md`.

### Added

- Weighted shortest paths: `shortestPath((a)-[*]->(b), {weight: 'cost'})`
  finds the path with the smallest sum of a relationship property
  (bidirectional Dijkstra). Weights must be non-negative numbers; a weight
  needs `*` without a maximum, and is not supported with `allShortestPaths`.
- A per-schema cache of shortest-path searches
  (`Config::path_cache_entries`, default 10,000, 0 disables it). An answer
  is dropped only when a change could affect it, so it stays useful while
  the graph is updated.
- Relationship lookups: `MATCH (a)-[r]->(b) WHERE id(r) = $id` (or `IN`, or
  an already bound `r`) goes straight to the relationship instead of
  scanning every node (137 ms → 0.007 ms at 200k relationships). The Python
  client's relationship helpers use this pattern.
- An automatic relationship-type index: `MATCH (a)-[:RARE]->(b)` starts
  from those relationships when they are fewer than the nodes to scan.
- Read-only scripts (no `CREATE`, `SET`, `REMOVE`, `DELETE`) run
  concurrently, embedded and in the server; writes still run one at a time.
- The benchmark (`examples/bench.rs`) reports p50/p95/p99, random pairs,
  updates per second and concurrent readers.

### Changed

- Unweighted `shortestPath` between random pairs: 0.47 ms → 0.15 ms
  (100k nodes). Adjacency lists carry the relationship type and neighbour,
  and nodes and relationships are stored in hash maps keyed by id.
- About 7% more memory per graph for the richer adjacency lists.

### Upgrade notes

- The snapshot and protocol formats are unchanged: 0.3 and 0.2 read each
  other's data, and the Python client 0.2 works with this server.

## 0.2.0

Search performance and traversals, following the graph database benchmark
(load 28.1 s → under 1 s at 50,677 nodes / 100,525 relationships once the
lookup key is indexed).

### Added

- Property equality indexes: `CREATE INDEX FOR (n:L) ON (n.p)`,
  `CREATE INDEX ON :L(p)`, `DROP INDEX`, `SHOW INDEXES`. **They are not
  created automatically**: create one on every property used to find nodes.
- A rule-based planner: each path starts from its most selective node
  (bound variable, `id()`, index, smallest label). `WHERE` conditions run as
  soon as their variables are bound, so `MATCH (a), (b) WHERE ...` no
  longer builds the full cross product. `id(n) = x` and `id(n) IN list`
  go straight to the node.
- Variable-length relationships (`-[:A|B*1..8]->`, `*`, `*n`, `*n..`, `*..m`).
- Named paths (`p = (a)-->(b)`), `shortestPath` (bidirectional search) and
  `allShortestPaths`, with `length(p)`, `nodes(p)` and `relationships(p)`.
- Path values in results: wire protocol tag 10, `mygraph.Path` in the
  Python client, a JSON shape in the CLI.
- Python client `mygraph-client` 0.2.0 (PyPI, tag `py-v0.2.0`): reads paths.

### Upgrade notes

- Snapshot format version 2 (it stores the index definitions). 0.2 reads
  0.1 data directories; 0.1 cannot read a snapshot written by 0.2.
- Clients older than this version fail to decode a result that contains a
  path. Other results are unchanged.
- In `shortestPath`, `WHERE` is applied after the shortest path is found.
  Neo4j instead looks for the shortest path that satisfies it.

## 0.1.0

First release: property graph, Cypher subset, WAL and snapshots, embedded
API, CLI, TCP server and Python client.
