// Fills src/data/benchmarks.json with new results, so no number is copied by hand.
//
//   node scripts/import-benchmarks.mjs --engines latest.json --version 0.7.0   # five engines
//   node scripts/import-benchmarks.mjs --sizes old.json new.json                # two MyGraph versions
//
// `--engines` takes the output of the graph database benchmark (its `latest.json`);
// `--sizes`, two outputs of `python/bench/strategy.py run`. Labels, licenses and links are kept.
import { readFile, writeFile } from "node:fs/promises";

const file = new URL("../src/data/benchmarks.json", import.meta.url);
const data = JSON.parse(await readFile(file, "utf8"));
const args = process.argv.slice(2);
const after = (flag, i = 1) => (args.includes(flag) ? args[args.indexOf(flag) + i] : undefined);
const read = async (path) => JSON.parse(await readFile(path, "utf8"));

const three = (n) => Number(n.toPrecision(3));
const ms = (r) => (r.error ? null : three(r.p50_ms ?? r.cold_ms));
const int = (n) => Math.round(n).toLocaleString("en-US");
const sum = (xs) => xs.reduce((a, b) => a + b, 0);
const best = (xs, pick = Math.min) => {
  const known = xs.filter((x) => x !== null);
  return xs.flatMap((x, i) => (x !== null && x === pick(...known) ? [i] : []));
};
const list = (xs) => (xs.length < 2 ? xs.join("") : `${xs.slice(0, -1).join(", ")} and ${xs.at(-1)}`);

if (after("--engines")) {
  const d = await read(after("--engines"));
  const version = after("--version");
  if (!version) throw new Error("--version is missing");
  if (d.row_mismatches?.length || d.deep.row_mismatches?.length) throw new Error("the engines returned different rows");
  const ids = data.engines.map((e) => e.id);
  const my = ids.indexOf("mygraph");
  const name = (i) => data.engines[i].name.replace(/ v[\d.]+$/, "");
  const scales = Object.keys(d.scales);
  const big = scales.at(-1);
  const at = (scale) => ids.map((id) => d.results[id][scale]);
  const tests = (group, rows) => rows.map((r) => ({ ...r, values: at(big).map((e) => ms(e[group][r.id])) }));

  data.source = `Graph database benchmark report, ${d.generated_at.slice(0, 10).split("-").reverse().join("-")}`;
  data.mygraphVersion = version;
  data.engines[my].name = `MyGraph v${version.split(".").slice(0, 2).join(".")}`;
  data.versions = ids.map((id) => d.images[id].replace("imagen local", "local image"));
  data.load.rows = scales.map((s) => ({
    scale: `×${s}`,
    nodes: d.scales[s].nodes,
    relationships: d.scales[s].edges,
    values: at(s).map((e) => e.create.elements_per_s),
  }));
  data.memoryMB = at(big).map((e) => Math.round(e.create.mem_mb_after_load));
  data.searches.rows = tests("search", data.searches.rows).map((r) => ({
    ...r,
    rowCount: d.results.mygraph[big].search[r.id].rows,
  }));
  data.updates.rows = tests("update", data.updates.rows);
  const total = (group) => at(big).map((e) => Math.round(sum(Object.values(e[group]).map((r) => (r.error ? 0 : r.p50_ms ?? r.cold_ms)))));
  data.searches.sums = total("search");
  const updates = total("update");
  const won = (rows) => ids.map((_, i) => rows.filter((r) => best(r.values)[0] === i).length);
  const [searchesWon, updatesWon] = [won(data.searches.rows), won(data.updates.rows)];
  const errors = at(big).map((e) => [...Object.values(e.search), ...Object.values(e.update)].filter((r) => r.error).length);
  const load = at(big).map((e) => e.create.load_ms / 1000);

  data.summary.caption = `Largest graph, ×${big}: ${int(d.scales[big].nodes)} nodes / ${int(d.scales[big].edges)} relationships`;
  const row = (start, values, winners) =>
    Object.assign(data.summary.rows.find((r) => r.label.startsWith(start)), { values, best: winners });
  row("Load", load.map((s) => `${s.toFixed(1)} s`), best(load));
  row("Sum of 13", data.searches.sums.map((n) => `${int(n)} ms`), best(data.searches.sums));
  row("Searches won", searchesWon.map(String), best(searchesWon, Math.max));
  row("Updates won", updatesWon.map(String), best(updatesWon, Math.max));
  row("Memory", data.memoryMB.map((n) => `${int(n)} MB`), best(data.memoryMB));
  row("Stability", errors.map((n) => (n ? `${n} test${n > 1 ? "s" : ""} failed` : "No issues")), []);

  const t = d.deep;
  const tree = ids.map((id) => t.results[id]);
  data.volume.caption = `A full tree of ${int(t.nodes)} nodes and ${int(t.edges)} relationships: a root, ${t.depth} levels below it, ${t.fanout} children per node`;
  data.volume.loadSeconds = tree.map((e) => (e ? Number((e.create.load_ms / 1000).toFixed(1)) : null));
  data.volume.memoryMB = tree.map((e) => (e ? Math.round(e.create.mem_mb_after_load) : null));
  data.volume.rows = data.volume.rows.map((r) => ({
    ...r,
    values: tree.map((e) => (e ? ms(e.search[r.id] ?? e.update[r.id]) : null)),
  }));
  const fastest = data.volume.rows.filter((r) => best(r.values).includes(my)).map((r) => r.id);
  const failed = ids.map((_, i) => i).filter((i) => data.volume.rows.some((r) => r.values[i] === null));
  const place = (xs) => ["fastest", "second", "third", "fourth", "slowest"][xs.filter((x) => x !== null && x < xs[my]).length];
  data.volume.note = [
    `MyGraph loads the tree in ${data.volume.loadSeconds[my]} s (${place(data.volume.loadSeconds)}) with ${int(data.volume.memoryMB[my])} MB.`,
    fastest.length ? `It is the fastest in ${list(fastest)}.` : "",
    ...failed.map((i) =>
      data.volume.rows.every((r) => r.values[i] === null)
        ? `${name(i)} loaded the tree but ran out of memory (6 GB) in the tests.`
        : `${name(i)} did not complete every test.`),
    failed.length ? "" : "Every engine completes every test.",
  ].filter(Boolean).join(" ");

  const others = (values) => `${list(values.flatMap((v, i) => (i === my ? [] : [`${int(v)} (${name(i)})`])))}`;
  const wins = data.searches.rows.filter((r) => best(r.values)[0] === my).map((r) => r.id);
  data.highlights = [
    { value: `${int(data.memoryMB[my])} MB`, text: `after loading 100k relationships, versus ${others(data.memoryMB)} MB.` },
    { value: `${int(data.searches.sums[my])} ms`, text: `for the 13 searches in total, versus ${others(data.searches.sums)} ms.` },
    { value: `${wins.length} of 13`, text: wins.length ? `searches where MyGraph is the fastest of the five (${list(wins)}).` : "searches won by MyGraph: another engine is faster in each." },
    { value: `${int(updates[my])} ms`, text: `for the 7 updates in total, versus ${others(updates)} ms.` },
  ];
}

if (after("--sizes")) {
  const [old, now] = [await read(after("--sizes")), await read(after("--sizes", 2))];
  const queries = [
    ["lookup", "Find a node by an indexed property"],
    ["reach *1..9", "Distinct nodes within 9 hops"],
    ["scan, group", "Scan all nodes and group"],
    ["rels, group", "Follow all relationships and group"],
  ];
  const sizes = ["12000", "100000", "1000000", "6000000"].filter((s) => old.sizes[s] && now.sizes[s]);
  for (const s of sizes)
    for (const [q] of queries)
      if (old.sizes[s].queries[q].rows !== now.sizes[s].queries[q].rows) throw new Error(`${s}: ${q}: different rows`);
  data.bySize = {
    versions: [old.version, now.version],
    sizes: sizes.map(Number),
    rows: queries.map(([id, label]) => ({
      label,
      values: sizes.map((s) => [old, now].map((v) => three(v.sizes[s].queries[id].ms))),
    })),
  };
}

await writeFile(file, `${JSON.stringify(data, null, 2)}\n`);
console.log("import-benchmarks: updated src/data/benchmarks.json");
