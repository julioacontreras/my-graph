//! Clause-by-clause query executor.
//!
//! Clauses run in order over a materialized row set. MATCH is planned by
//! [`matcher::Matcher`]: it anchors each path on its most selective node
//! (bound variable, `id()`, property index, smallest label) and applies
//! `WHERE` conjuncts as soon as their variables are bound.

mod eval;
mod functions;
mod matcher;
mod paths;
mod procedures;
mod stages;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::AddAssign;
use std::sync::Arc;

use mygraph_core::{Graph, MyGraphError, NodeId, PropertyMap, Result, Tier, Tuning, Value, WriteContext};

use crate::ast::*;
use crate::limits::{Budget, Limits, Meter};
use eval::{arithmetic, group_key, order_cmp, push_key, type_err, Env, GroupKey, RegexCache, Row, Val};
use matcher::{Match, Matcher, Rows, Sink};

/// Counters describing what a query changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryStats {
    pub nodes_created: u64,
    pub nodes_deleted: u64,
    pub relationships_created: u64,
    pub relationships_deleted: u64,
    pub properties_set: u64,
    pub labels_added: u64,
    pub labels_removed: u64,
}

impl QueryStats {
    pub fn contains_updates(&self) -> bool {
        *self != QueryStats::default()
    }
}

impl AddAssign<&QueryStats> for QueryStats {
    fn add_assign(&mut self, o: &QueryStats) {
        self.nodes_created += o.nodes_created;
        self.nodes_deleted += o.nodes_deleted;
        self.relationships_created += o.relationships_created;
        self.relationships_deleted += o.relationships_deleted;
        self.properties_set += o.properties_set;
        self.labels_added += o.labels_added;
        self.labels_removed += o.labels_removed;
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub stats: QueryStats,
}

/// The built-in procedure called `name`, for the semantic checks.
pub(crate) fn procedure(name: &str) -> Option<&'static procedures::Procedure> {
    procedures::lookup(name)
}

/// Runs a query against one schema graph. All changes go through `ctx`, so the
/// caller can commit or roll them back. A query beyond `limits` is an error.
pub fn execute(
    query: &Query,
    ctx: &mut WriteContext<'_>,
    params: &BTreeMap<String, Value>,
    tuning: &Tuning,
    limits: &Limits,
) -> Result<ExecResult> {
    run(query, &mut Target::Write(ctx), params, tuning, limits)
}

/// Runs a read-only query (see [`Query::is_read_only`]) against a shared
/// graph, so several can run at once. A writing query is an error. The query
/// may use the strategies that `tuning` allows for the size of the graph.
pub fn execute_read(
    query: &Query,
    graph: &Graph,
    params: &BTreeMap<String, Value>,
    tuning: &Tuning,
    limits: &Limits,
) -> Result<ExecResult> {
    run(query, &mut Target::Read(graph), params, tuning, limits)
}

fn run(
    query: &Query,
    target: &mut Target<'_, '_>,
    params: &BTreeMap<String, Value>,
    tuning: &Tuning,
    limits: &Limits,
) -> Result<ExecResult> {
    crate::semantic::check_query(query)?;
    let params: BTreeMap<String, Val> = params.iter().map(|(k, v)| (k.clone(), Val::from_value(v))).collect();
    let regexes = RegexCache::default();
    let budget = Budget::new(limits);
    let adaptive = matches!(target, Target::Read(g) if g.tier(tuning) > Tier::Small);
    let mut exec = Executor {
        tuning,
        adaptive,
        params: &params,
        stats: QueryStats::default(),
        regexes: &regexes,
        meter: &Meter::new(&budget),
        names: &query.names,
    };
    exec.run(query, target)
}

/// What a query runs against: a shared graph it may only read, or a write
/// context that journals its changes.
enum Target<'a, 'w> {
    Read(&'a Graph),
    Write(&'a mut WriteContext<'w>),
}

impl<'w> Target<'_, 'w> {
    fn graph(&self) -> &Graph {
        match self {
            Target::Read(g) => g,
            Target::Write(ctx) => ctx.graph(),
        }
    }

    fn writer(&mut self) -> Result<&mut WriteContext<'w>> {
        match self {
            Target::Read(_) => Err(MyGraphError::Execution("this query writes, but runs in read-only mode".into())),
            Target::Write(ctx) => Ok(ctx),
        }
    }
}

struct Executor<'p> {
    tuning: &'p Tuning,
    /// Whether the query may use the strategies for larger graphs.
    adaptive: bool,
    params: &'p BTreeMap<String, Val>,
    stats: QueryStats,
    regexes: &'p RegexCache,
    meter: &'p Meter<'p>,
    /// The names used in the script, by id.
    names: &'p [Name],
}

fn bind(row: &mut Row, var: &Option<Name>, val: Val) {
    if let Some(v) = var {
        row.insert(v, val);
    }
}

fn filter_rows(env: &Env<'_>, rows: Vec<Row>, filter: &Expr) -> Result<Vec<Row>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        env.meter.work(1)?;
        match env.eval(filter, &row)? {
            Val::Bool(true) => out.push(row),
            Val::Bool(false) | Val::Null => {}
            other => return Err(type_err(format!("WHERE expects a BOOLEAN, got {}", other.type_name()))),
        }
    }
    Ok(out)
}

impl Executor<'_> {
    fn env<'g>(&self, graph: &'g Graph) -> Env<'g>
    where
        Self: 'g,
    {
        Env {
            graph,
            params: self.params,
            regexes: self.regexes,
            tuning: self.tuning,
            meter: self.meter,
            neighbours: matcher::Neighbours::default(),
        }
    }

    fn run(&mut self, q: &Query, target: &mut Target<'_, '_>) -> Result<ExecResult> {
        let mut out = self.run_single(&q.parts[0], target)?;
        if q.parts.len() > 1 {
            for part in &q.parts[1..] {
                let next = self.run_single(part, target)?;
                if next.columns != out.columns {
                    return Err(crate::semantic::union_columns_error(&out.columns, &next.columns));
                }
                out.rows.extend(next.rows);
            }
            if !q.union_all {
                let mut seen = HashSet::new();
                out.rows.retain(|row| {
                    let vals: Vec<Val> = row.iter().map(Val::from_value).collect();
                    seen.insert(group_key(&vals))
                });
            }
        }
        out.stats = self.stats.clone();
        Ok(out)
    }

    fn run_single(&mut self, q: &SingleQuery, target: &mut Target<'_, '_>) -> Result<ExecResult> {
        let mut rows: Vec<Row> = vec![Row::new()];
        let mut out = ExecResult::default();
        let mut clauses = q.clauses.iter().enumerate();
        while let Some((i, clause)) = clauses.next() {
            self.meter.next_clause();
            rows = match clause {
                Clause::Match { .. } => {
                    let (stages, used) = stages::split(&q.clauses[i..], rows.first());
                    clauses.by_ref().take(used - 1).for_each(drop);
                    let next = q.clauses.get(i + used);
                    let g = target.graph();
                    if let Some(p) = aggregated(next) {
                        // group the matches as they are found, without storing them
                        clauses.next();
                        let env = self.env(g);
                        let mut groups = Groups::new(&env, Arc::new(Projected::new(self.names, p, None)?));
                        self.match_stages(g, rows, &stages, Some(p), Output::Groups(&mut groups))?;
                        let projected = self.finish_projection(g, groups.finish()?, p)?;
                        match next {
                            Some(Clause::With { filter: Some(f), .. }) => filter_rows(&self.env(g), projected, f)?,
                            Some(Clause::Return(_)) => {
                                let columns: Vec<Name> = p.items.iter().map(|i| i.name.clone()).collect();
                                out.rows = materialize(&self.env(g), &columns, &projected)?;
                                out.columns = texts(&columns);
                                Vec::new()
                            }
                            _ => projected,
                        }
                    } else {
                        let next = match next {
                            Some(Clause::Return(p) | Clause::With { projection: p, .. }) => Some(p),
                            _ => None,
                        };
                        let mut found = Rows { rows: Vec::new(), max: self.rows_needed(g, next), meter: self.meter };
                        self.match_stages(g, rows, &stages, next, Output::Rows(&mut found))?;
                        found.rows
                    }
                }
                Clause::Create { patterns } => {
                    let ctx = target.writer()?;
                    self.meter.expect(rows.len().saturating_mul(patterns.len()))?;
                    for row in rows.iter_mut() {
                        self.meter.work(1)?;
                        for p in patterns {
                            self.create_path(ctx, row, p)?;
                        }
                    }
                    rows
                }
                Clause::Call { procedure, args, yields, columns, filter } => {
                    let produced = self.do_call(target.graph(), rows, procedure, args, yields.as_deref(), columns)?;
                    let produced = match filter {
                        Some(f) => filter_rows(&self.env(target.graph()), produced, f)?,
                        None => produced,
                    };
                    if q.clauses.len() == 1 {
                        // A standalone CALL returns what it yields.
                        let g = target.graph();
                        out.rows = produced
                            .iter()
                            .map(|row| {
                                columns.iter().map(|c| bound(row, c)?.materialize(g)).collect::<Result<Vec<_>>>()
                            })
                            .collect::<Result<_>>()?;
                        out.columns = texts(columns);
                        Vec::new()
                    } else {
                        produced
                    }
                }
                Clause::Merge { pattern, on_create, on_match } => {
                    self.do_merge(target.writer()?, rows, pattern, on_create, on_match)?
                }
                Clause::Set { items } => {
                    let ctx = target.writer()?;
                    self.meter.expect(rows.len().saturating_mul(items.len()))?;
                    for row in &rows {
                        self.meter.work(1)?;
                        self.do_set(ctx, row, items)?;
                    }
                    rows
                }
                Clause::Remove { items } => {
                    let ctx = target.writer()?;
                    self.meter.expect(rows.len().saturating_mul(items.len()))?;
                    for row in &rows {
                        self.meter.work(1)?;
                        self.do_remove(ctx, row, items)?;
                    }
                    rows
                }
                Clause::Delete { detach, exprs } => {
                    self.do_delete(target.writer()?, &rows, *detach, exprs)?;
                    rows
                }
                Clause::Unwind { expr, variable } => {
                    let env = self.env(target.graph());
                    let mut out = Vec::new();
                    for row in rows {
                        match env.eval(expr, &row)? {
                            Val::Null => {}
                            Val::List(items) => {
                                for item in items.iter() {
                                    self.meter.work(1)?;
                                    self.meter.keep_row()?;
                                    let mut r = row.clone();
                                    r.insert(variable, item.clone());
                                    out.push(r);
                                }
                            }
                            other => {
                                let mut r = row;
                                r.insert(variable, other);
                                out.push(r);
                            }
                        }
                    }
                    out
                }
                Clause::With { projection, filter } => {
                    let projected = self.project(target.graph(), rows, projection)?.1;
                    match filter {
                        Some(f) => filter_rows(&self.env(target.graph()), projected, f)?,
                        None => projected,
                    }
                }
                Clause::Return(projection) => {
                    let (columns, projected) = self.project(target.graph(), rows, projection)?;
                    out.rows = materialize(&self.env(target.graph()), &columns, &projected)?;
                    out.columns = texts(&columns);
                    Vec::new()
                }
            };
        }
        Ok(out)
    }

    // ---- MATCH ----

    /// How many rows of a MATCH the clause after it uses: `SKIP` + `LIMIT`
    /// when it is a projection that takes rows as they come, otherwise all.
    fn rows_needed(&self, graph: &Graph, next: Option<&Projection>) -> usize {
        let Some(p) = next else { return usize::MAX };
        if p.distinct || !p.order_by.is_empty() || p.items.iter().any(|i| i.expr.contains_aggregate()) {
            return usize::MAX;
        }
        // an invalid count is reported by the projection
        let count = |e: &Expr| match self.env(graph).eval(e, &Row::new()) {
            Ok(Val::Int(i)) => usize::try_from(i).ok(),
            _ => None,
        };
        let Some(limit) = p.limit.as_ref().and_then(count) else { return usize::MAX };
        let Some(skip) = p.skip.as_ref().map_or(Some(0), count) else { return usize::MAX };
        // `RETURN *` takes its columns from the first row, even with LIMIT 0
        limit.saturating_add(skip).max(1)
    }

    // ---- CREATE ----

    fn eval_properties(&self, graph: &Graph, expr: Option<&Expr>, row: &Row) -> Result<PropertyMap> {
        let Some(e) = expr else { return Ok(PropertyMap::new()) };
        match self.env(graph).eval(e, row)? {
            Val::Map(m) => {
                let entries = Arc::unwrap_or_clone(m).into_iter();
                entries.filter(|(_, v)| *v != Val::Null).map(|(k, v)| Ok((k, v.into_property()?))).collect()
            }
            other => Err(type_err(format!("properties must be a MAP, got {}", other.type_name()))),
        }
    }

    fn create_node(&mut self, ctx: &mut WriteContext<'_>, row: &mut Row, np: &NodePattern) -> Result<NodeId> {
        if let Some(v) = &np.variable {
            if let Some(bound) = row.get(v) {
                if !np.labels.is_empty() || np.properties.is_some() {
                    return Err(MyGraphError::Semantic(format!(
                        "variable `{v}` is already declared; it cannot be created again with labels or properties"
                    )));
                }
                return match bound {
                    Val::Node(id) => Ok(*id),
                    other => Err(type_err(format!("variable `{v}` is a {}, expected a NODE", other.type_name()))),
                };
            }
        }
        let props = self.eval_properties(ctx.graph(), np.properties.as_ref(), row)?;
        let mut labels = np.labels.clone();
        labels.dedup();
        self.stats.labels_added += labels.iter().collect::<HashSet<_>>().len() as u64;
        self.stats.properties_set += props.len() as u64;
        let id = ctx.create_node(labels, props)?;
        self.stats.nodes_created += 1;
        bind(row, &np.variable, Val::Node(id));
        Ok(id)
    }

    fn create_path(&mut self, ctx: &mut WriteContext<'_>, row: &mut Row, p: &PathPattern) -> Result<()> {
        let mut prev = self.create_node(ctx, row, &p.start)?;
        for (rp, np) in &p.steps {
            let next = self.create_node(ctx, row, np)?;
            let props = self.eval_properties(ctx.graph(), rp.properties.as_ref(), row)?;
            let (start, end) = match rp.direction {
                Direction::Outgoing => (prev, next),
                Direction::Incoming => (next, prev),
                Direction::Both => {
                    return Err(MyGraphError::Semantic("only directed relationships can be created".into()))
                }
            };
            let rel_type = rp.types.first().ok_or_else(|| {
                MyGraphError::Semantic("exactly one relationship type must be given in CREATE".into())
            })?;
            self.stats.properties_set += props.len() as u64;
            let id = ctx.create_relationship(start, end, rel_type, props)?;
            self.stats.relationships_created += 1;
            bind(row, &rp.variable, Val::Rel(id));
            prev = next;
        }
        Ok(())
    }

    // ---- CALL ----

    /// Runs the procedure once per input row and binds the yielded columns
    /// under `columns` (the yielded names, aliases applied).
    fn do_call(
        &self,
        graph: &Graph,
        rows: Vec<Row>,
        procedure: &str,
        args: &[Expr],
        yields: Option<&[(String, Option<Name>)]>,
        columns: &[Name],
    ) -> Result<Vec<Row>> {
        let p = procedures::lookup(procedure).expect("checked by the semantic pass");
        let picks: Vec<usize> = match yields {
            None => (0..p.outputs.len()).collect(),
            Some(items) => items
                .iter()
                .map(|(name, _)| p.outputs.iter().position(|o| o == name).expect("checked by the semantic pass"))
                .collect(),
        };
        let env = self.env(graph);
        let mut out = Vec::new();
        for row in rows {
            let vals = args.iter().map(|a| env.eval(a, &row)).collect::<Result<Vec<_>>>()?;
            for record in p.run(&env, &vals)? {
                let mut r = row.clone();
                self.meter.keep_row()?;
                for (col, &i) in columns.iter().zip(&picks) {
                    r.insert(col, record[i].clone());
                }
                out.push(r);
            }
        }
        Ok(out)
    }

    // ---- MERGE ----

    fn do_merge(
        &mut self,
        ctx: &mut WriteContext<'_>,
        rows: Vec<Row>,
        pattern: &PathPattern,
        on_create: &[SetItem],
        on_match: &[SetItem],
    ) -> Result<Vec<Row>> {
        // An undirected relationship is matched both ways and created left to right.
        let mut to_create = pattern.clone();
        for (r, _) in &mut to_create.steps {
            if r.direction == Direction::Both {
                r.direction = Direction::Outgoing;
            }
        }
        self.meter.expect(rows.len())?;
        let mut out = Vec::new();
        for row in rows {
            self.meter.work(1)?;
            self.check_merge_properties(ctx.graph(), pattern, &row)?;
            // Planned on every row: rows merged earlier in this clause are
            // already in the graph, so equal rows find them instead of
            // creating duplicates.
            let matches = {
                let env = self.env(ctx.graph());
                let mut found = matcher::Rows { rows: Vec::new(), max: usize::MAX, meter: self.meter };
                matcher::Matcher::new(&env, std::slice::from_ref(pattern), None, &row).run(&row, &mut found)?;
                found.rows
            };
            if matches.is_empty() {
                self.meter.keep_row()?;
                let mut r = row;
                self.create_path(ctx, &mut r, &to_create)?;
                self.do_set(ctx, &r, on_create)?;
                out.push(r);
            } else {
                for r in matches {
                    self.do_set(ctx, &r, on_match)?;
                    out.push(r);
                }
            }
        }
        Ok(out)
    }

    /// MERGE cannot match or create a pattern with a null property value.
    fn check_merge_properties(&self, graph: &Graph, p: &PathPattern, row: &Row) -> Result<()> {
        for e in p.properties() {
            match self.env(graph).eval(e, row)? {
                Val::Map(m) => {
                    if let Some((k, _)) = m.iter().find(|(_, v)| **v == Val::Null) {
                        return Err(MyGraphError::Semantic(format!(
                            "cannot merge using a null property value (`{k}` is null)"
                        )));
                    }
                }
                other => return Err(type_err(format!("properties must be a MAP, got {}", other.type_name()))),
            }
        }
        Ok(())
    }

    // ---- SET / REMOVE ----

    fn set_property(&mut self, ctx: &mut WriteContext<'_>, target: &Val, key: &str, value: Value) -> Result<()> {
        match target {
            Val::Null => return Ok(()),
            Val::Node(id) => ctx.set_node_property(*id, key, value)?,
            Val::Rel(id) => ctx.set_relationship_property(*id, key, value)?,
            other => return Err(type_err(format!("cannot set property `{key}` on a {}", other.type_name()))),
        }
        self.stats.properties_set += 1;
        Ok(())
    }

    fn lookup(row: &Row, var: &Name) -> Result<Val> {
        bound(row, var).cloned()
    }

    fn do_set(&mut self, ctx: &mut WriteContext<'_>, row: &Row, items: &[SetItem]) -> Result<()> {
        for item in items {
            match item {
                SetItem::Property { variable, key, value } => {
                    let target = Self::lookup(row, variable)?;
                    let v = self.env(ctx.graph()).eval(value, row)?.into_property()?;
                    self.set_property(ctx, &target, key, v)?;
                }
                SetItem::Replace { variable, value } | SetItem::Merge { variable, value } => {
                    let target = Self::lookup(row, variable)?;
                    if target == Val::Null {
                        continue;
                    }
                    let env = self.env(ctx.graph());
                    let new_props: Arc<BTreeMap<String, Val>> = match env.eval(value, row)? {
                        Val::Map(m) => m,
                        v @ (Val::Node(_) | Val::Rel(_)) => match functions::call(&env, "properties", vec![v])? {
                            Val::Map(m) => m,
                            _ => unreachable!("properties() returns a map"),
                        },
                        other => {
                            return Err(type_err(format!(
                                "SET {variable} = ... expects a MAP, got {}",
                                other.type_name()
                            )))
                        }
                    };
                    if matches!(item, SetItem::Replace { .. }) {
                        let existing: Vec<String> = match target {
                            Val::Node(id) => {
                                env.graph.node(id).map(|n| n.properties.keys().map(str::to_string).collect())
                            }
                            Val::Rel(id) => {
                                env.graph.relationship(id).map(|r| r.properties.keys().map(str::to_string).collect())
                            }
                            _ => None,
                        }
                        .unwrap_or_default();
                        for k in existing.into_iter().filter(|k| !new_props.contains_key(k)) {
                            self.set_property(ctx, &target, &k, Value::Null)?;
                        }
                    }
                    for (k, v) in Arc::unwrap_or_clone(new_props) {
                        self.set_property(ctx, &target, &k, v.into_property()?)?;
                    }
                }
                SetItem::Labels { variable, labels } => match Self::lookup(row, variable)? {
                    Val::Null => {}
                    Val::Node(id) => {
                        for l in labels {
                            if ctx.add_label(id, l)? {
                                self.stats.labels_added += 1;
                            }
                        }
                    }
                    other => return Err(type_err(format!("cannot set labels on a {}", other.type_name()))),
                },
            }
        }
        Ok(())
    }

    fn do_remove(&mut self, ctx: &mut WriteContext<'_>, row: &Row, items: &[RemoveItem]) -> Result<()> {
        for item in items {
            match item {
                RemoveItem::Property { variable, key } => {
                    let target = Self::lookup(row, variable)?;
                    let exists = match target {
                        Val::Node(id) => ctx.graph().node(id).is_some_and(|n| n.properties.contains_key(key)),
                        Val::Rel(id) => ctx.graph().relationship(id).is_some_and(|r| r.properties.contains_key(key)),
                        _ => false,
                    };
                    if exists {
                        self.set_property(ctx, &target, key, Value::Null)?;
                    } else if !matches!(target, Val::Null | Val::Node(_) | Val::Rel(_)) {
                        return Err(type_err(format!("cannot remove property `{key}` from a {}", target.type_name())));
                    }
                }
                RemoveItem::Labels { variable, labels } => match Self::lookup(row, variable)? {
                    Val::Null => {}
                    Val::Node(id) => {
                        for l in labels {
                            if ctx.remove_label(id, l)? {
                                self.stats.labels_removed += 1;
                            }
                        }
                    }
                    other => return Err(type_err(format!("cannot remove labels from a {}", other.type_name()))),
                },
            }
        }
        Ok(())
    }

    // ---- DELETE ----

    fn do_delete(&mut self, ctx: &mut WriteContext<'_>, rows: &[Row], detach: bool, exprs: &[Expr]) -> Result<()> {
        let (mut nodes, mut rels) = (Vec::new(), Vec::new());
        {
            let env = self.env(ctx.graph());
            for row in rows {
                self.meter.work(1)?;
                for e in exprs {
                    match env.eval(e, row)? {
                        Val::Null => {}
                        Val::Node(id) => {
                            nodes.push(id);
                        }
                        Val::Rel(id) => {
                            rels.push(id);
                        }
                        other => {
                            return Err(type_err(format!(
                                "DELETE expects a NODE or RELATIONSHIP, got {}",
                                other.type_name()
                            )))
                        }
                    }
                }
            }
            nodes.sort_unstable();
            nodes.dedup();
            if detach {
                // each relationship is in the lists of two nodes at most
                let degrees = nodes.iter().filter_map(|n| env.graph.node(*n)).map(|n| n.degree()).sum::<usize>();
                self.meter.expect(nodes.len() + degrees / 2)?;
                for n in &nodes {
                    if let Some(node) = env.graph.node(*n) {
                        rels.extend(node.outgoing().iter().map(|a| a.rel()));
                        rels.extend(node.incoming().iter().map(|a| a.rel()));
                    }
                }
            }
        }
        rels.sort_unstable();
        rels.dedup();
        self.meter.expect(rels.len() + nodes.len())?;
        // newest first: see `AdjacencyList::remove` in the graph
        for r in rels.into_iter().rev() {
            self.meter.work(1)?;
            if ctx.graph().relationship(r).is_some() {
                ctx.delete_relationship(r)?;
                self.stats.relationships_deleted += 1;
            }
        }
        for n in nodes {
            self.meter.work(1)?;
            if ctx.graph().node(n).is_some() {
                ctx.delete_node(n)?;
                self.stats.nodes_deleted += 1;
            }
        }
        Ok(())
    }

    // ---- RETURN / WITH ----

    fn project(&self, graph: &Graph, rows: Vec<Row>, p: &Projection) -> Result<(Vec<Name>, Vec<Row>)> {
        let env = self.env(graph);
        let projected = Projected::new(self.names, p, rows.first())?;
        let columns = projected.columns();
        let produced = if projected.aggs.is_empty() {
            let mut produced = Vec::with_capacity(rows.len());
            for row in rows {
                self.meter.work(1)?;
                let mut pr = Row::new();
                for (n, e, _) in &projected.items {
                    pr.insert(n, env.eval(e, &row)?);
                }
                // only ORDER BY still needs the variables in scope
                produced.push((pr, if p.order_by.is_empty() { Row::new() } else { row }));
            }
            produced
        } else {
            let mut groups = Groups::new(&env, Arc::new(projected));
            for row in &rows {
                self.meter.work(1)?;
                groups.push(row)?;
            }
            groups.finish()?
        };
        let rows = self.finish_projection_of(graph, &columns, produced, p)?;
        Ok((columns, rows))
    }

    fn finish_projection(&self, graph: &Graph, produced: Vec<(Row, Row)>, p: &Projection) -> Result<Vec<Row>> {
        let columns: Vec<Name> = p.items.iter().map(|i| i.name.clone()).collect();
        self.finish_projection_of(graph, &columns, produced, p)
    }

    /// Applies DISTINCT, ORDER BY, SKIP and LIMIT to the projected rows, each
    /// with the row it comes from (the scope of ORDER BY).
    fn finish_projection_of(
        &self,
        graph: &Graph,
        columns: &[Name],
        mut produced: Vec<(Row, Row)>,
        p: &Projection,
    ) -> Result<Vec<Row>> {
        let env = self.env(graph);
        for v in produced.iter().flat_map(|(pr, _)| pr.values()) {
            v.check_nesting()?;
        }

        if p.distinct {
            // every projected row binds the same columns in the same order
            let mut seen = HashSet::new();
            produced.retain(|(pr, _)| seen.insert(group_key(pr.values())));
        }

        if !p.order_by.is_empty() {
            // ORDER BY an expression that is also a projected item (e.g. an aggregate)
            let same: Vec<Option<&Name>> = p
                .order_by
                .iter()
                .map(|o| {
                    let star = columns.len() - p.items.len();
                    let item = p.items.iter().position(|i| i.expr == o.expr).map(|i| &columns[star + i]);
                    item.or_else(|| columns[..star].iter().find(|c| o.expr == Expr::Variable((*c).clone())))
                })
                .collect();
            let mut keyed: Vec<(Vec<Val>, Row)> = Vec::with_capacity(produced.len());
            for (pr, mut scope) in produced {
                self.meter.work(1)?;
                if same.iter().any(Option::is_none) {
                    scope.extend(&pr);
                }
                let mut keys = Vec::with_capacity(p.order_by.len());
                for (o, same) in p.order_by.iter().zip(&same) {
                    keys.push(match same {
                        Some(c) => bound(&pr, c)?.clone(),
                        None => env.eval(&o.expr, &scope)?,
                    });
                }
                keyed.push((keys, pr));
            }
            keyed.sort_by(|a, b| {
                for (i, o) in p.order_by.iter().enumerate() {
                    let c = order_cmp(&a.0[i], &b.0[i]);
                    let c = if o.descending { c.reverse() } else { c };
                    if c.is_ne() {
                        return c;
                    }
                }
                std::cmp::Ordering::Equal
            });
            produced = keyed.into_iter().map(|(_, pr)| (pr, Row::new())).collect();
        }

        let count = |e: &Option<Expr>, what: &str| -> Result<Option<usize>> {
            match e {
                None => Ok(None),
                Some(e) => match env.eval(e, &Row::new())? {
                    Val::Int(i) if i >= 0 => Ok(Some(i as usize)),
                    other => Err(type_err(format!("{what} expects a non-negative INTEGER, got {other:?}"))),
                },
            }
        };
        let skip = count(&p.skip, "SKIP")?.unwrap_or(0);
        let limit = count(&p.limit, "LIMIT")?.unwrap_or(usize::MAX);
        Ok(produced.into_iter().skip(skip).take(limit).map(|(pr, _)| pr).collect())
    }
}

fn texts(names: &[Name]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

/// The value of `name` in `row`.
fn bound<'r>(row: &'r Row, name: &Name) -> Result<&'r Val> {
    row.get(name).ok_or_else(|| MyGraphError::Semantic(format!("variable `{name}` is not defined")))
}

/// The result values of the projected `rows`.
fn materialize(env: &Env<'_>, columns: &[Name], rows: &[Row]) -> Result<Vec<Vec<Value>>> {
    let values = |row| columns.iter().map(|c| bound(row, c)?.materialize(env.graph)).collect();
    rows.iter().map(|row| env.meter.work(1).and_then(|()| values(row))).collect()
}

/// The projection of `clause`, if it aggregates and its columns do not depend
/// on the rows (as those of `*` do).
fn aggregated(clause: Option<&Clause>) -> Option<&Projection> {
    let (Clause::Return(p) | Clause::With { projection: p, .. }) = clause? else { return None };
    (!p.star && p.items.iter().any(|i| i.expr.contains_aggregate())).then_some(p)
}

fn as_match(clause: &Clause) -> Option<Match<'_>> {
    match clause {
        Clause::Match { patterns, filter, .. } => Some((patterns, filter.as_ref())),
        _ => None,
    }
}

/// How many of `clauses`, the first of which is a MATCH, can be searched
/// together: always 1 or more. Together, the rows of one MATCH are not stored
/// to run the next, a `LIMIT` stops all of them, and the search can start from
/// the most selective node of any. `bound` tells the variables of earlier clauses.
///
/// They are only joined when the rows found are the same:
/// - `OPTIONAL MATCH` keeps rows that others discard.
/// - Variable-length and shortest paths have strategies of their own.
/// - Inline properties that use a variable of the group would force the search
///   to follow the written order.
/// - A condition that can fail must not run for rows that an earlier MATCH
///   discards.
/// - The search recurses for each element of the patterns.
fn joinable(clauses: &[Clause], bound: &dyn Fn(&Name) -> bool) -> usize {
    if !matches!(clauses.get(1), Some(Clause::Match { optional: false, .. })) {
        return 1; // the usual case, without looking further
    }
    let mut local: HashSet<Name> = HashSet::new();
    let mut path_names: HashSet<Name> = HashSet::new();
    let mut depth = 0;
    for (n, clause) in clauses.iter().enumerate() {
        let Clause::Match { optional: false, patterns, filter } = clause else { return n.max(1) };
        let vars = || patterns.iter().flat_map(|p| p.variables());
        let names = || patterns.iter().filter_map(|p| p.name.as_ref());
        let plain = patterns.iter().all(|p| p.shortest.is_none() && p.steps.iter().all(|(r, _)| r.length.is_none()));
        // a path name is bound once, by the first clause that has it
        let clash = vars().any(|v| path_names.contains(v)) || names().any(|v| local.contains(v));
        local.extend(vars().filter(|v| !bound(v)).cloned());
        path_names.extend(names().cloned());
        depth += crate::semantic::search_depth(patterns, filter.as_ref());
        if !plain
            || clash
            || depth > crate::semantic::MAX_PATTERN_ELEMENTS
            || matcher::inline_props_depend_on(patterns, &local)
            || !patterns.iter().flat_map(PathPattern::properties).all(is_plain_value)
            || !filter.as_ref().is_none_or(is_plain_condition)
        {
            return n.max(1);
        }
    }
    clauses.len()
}

/// Whether `e` is a condition made of comparisons, which give null instead of
/// failing when the types do not fit.
fn is_plain_condition(e: &Expr) -> bool {
    use BinaryOp::*;
    match e {
        Expr::Literal(Value::Boolean(_)) => true,
        Expr::Unary(UnaryOp::Not, x) => is_plain_condition(x),
        Expr::Binary(And | Or | Xor, a, b) => is_plain_condition(a) && is_plain_condition(b),
        Expr::Binary(Eq | Neq | Lt | Le | Gt | Ge | StartsWith | EndsWith | Contains, a, b) => {
            is_plain_value(a) && is_plain_value(b)
        }
        Expr::Binary(In, a, b) => {
            is_plain_value(a) && matches!(**b, Expr::List(_) | Expr::Parameter(_)) && is_plain_value(b)
        }
        Expr::IsNull { expr, .. } => is_plain_value(expr),
        Expr::HasLabels(x, _) => matches!(**x, Expr::Variable(_)),
        Expr::Pattern(p) => p.properties().all(is_plain_value),
        _ => false,
    }
}

/// Whether `e` only reads values. It can still fail if a variable has the wrong
/// type for the whole query, as `x.name` when `x` is a number.
fn is_plain_value(e: &Expr) -> bool {
    match e {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::Variable(_) => true,
        Expr::Property(x, _) => is_plain_value(x),
        Expr::Index(a, b) => is_plain_value(a) && is_plain_value(b),
        Expr::List(items) => items.iter().all(is_plain_value),
        Expr::Map(entries) => entries.iter().all(|(_, x)| is_plain_value(x)),
        Expr::FunctionCall { name, args, .. } => {
            name.eq_ignore_ascii_case("id") && matches!(args[..], [Expr::Variable(_)])
        }
        _ => false,
    }
}

/// Where the matches of a MATCH clause go.
enum Output<'o, 'e, 'g> {
    Rows(&'o mut Rows<'e>),
    Groups(&'o mut Groups<'e, 'g>),
}

impl Output<'_, '_, '_> {
    /// Whether it needs no more rows.
    fn full(&self) -> bool {
        match self {
            Output::Rows(r) => r.full(),
            Output::Groups(g) => g.full(),
        }
    }

    fn sink(&mut self) -> &mut dyn Sink {
        match self {
            Output::Rows(r) => *r,
            Output::Groups(g) => *g,
        }
    }

    /// Adds the matches of `row` and returns how many there are. With `split`,
    /// a long search uses several threads; the outcome is the same.
    fn matches(&mut self, matcher: &Matcher<'_, '_>, row: &Row, split: bool) -> Result<usize> {
        let mut counted = Counted { out: self.sink(), rows: 0 };
        if !split {
            matcher.run(row, &mut counted)?;
            return Ok(counted.rows);
        }
        match self {
            // with a LIMIT, the first matches are enough
            Output::Rows(r) if r.max != usize::MAX => {
                let mut counted = Counted { out: *r, rows: 0 };
                matcher.run(row, &mut counted)?;
                Ok(counted.rows)
            }
            Output::Rows(r) => {
                let before = r.rows.len();
                let parts = matcher.run_split(row, *r, &|env, search| {
                    let mut rows = Rows { rows: Vec::new(), max: usize::MAX, meter: env.meter };
                    search(&mut rows)?;
                    Ok(rows.rows)
                })?;
                r.rows.extend(parts.into_iter().flatten());
                Ok(r.rows.len() - before)
            }
            Output::Groups(g) => {
                let projected = Arc::clone(&g.projected);
                let mut counted = Counted { out: *g, rows: 0 };
                let parts = matcher.run_split(row, &mut counted, &|env, search| {
                    let mut part = Groups::new(env, Arc::clone(&projected));
                    part.partial = true;
                    let mut counted = Counted { out: &mut part, rows: 0 };
                    search(&mut counted)?;
                    let rows = counted.rows;
                    Ok((rows, part.groups))
                })?;
                let mut found = counted.rows;
                for (rows, groups) in parts {
                    found += rows;
                    g.absorb(groups)?;
                }
                Ok(found)
            }
        }
    }
}

/// Counts the rows sent to another sink.
struct Counted<'s> {
    out: &'s mut dyn Sink,
    rows: usize,
}

impl Sink for Counted<'_> {
    fn push(&mut self, row: &Row) -> Result<()> {
        self.rows += 1;
        self.out.push(row)
    }

    fn push_many(&mut self, row: &Row, n: i64) -> Result<()> {
        self.rows = self.rows.saturating_add(usize::try_from(n).unwrap_or(usize::MAX));
        self.out.push_many(row, n)
    }

    fn full(&self) -> bool {
        self.out.full()
    }
}

// ---- aggregation ----

#[derive(Debug, Clone, Copy, PartialEq)]
enum AggFn {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Collect,
}

struct AggSpec {
    func: AggFn,
    arg: Option<Expr>,
    distinct: bool,
}

/// The items of a projection, with their aggregates taken out.
struct Projected {
    /// Column, expression, and whether it uses an aggregate.
    items: Vec<(Name, Expr, bool)>,
    aggs: Vec<AggSpec>,
}

impl Projected {
    /// `first` is the first input row, which gives the columns of `*`.
    fn new(names: &[Name], p: &Projection, first: Option<&Row>) -> Result<Self> {
        let mut star: Vec<&Name> = Vec::new();
        if p.star {
            let ids = first.into_iter().flat_map(Row::ids).filter(|id| !Name::is_hidden_id(*id));
            star.extend(ids.map(|id| &names[id as usize]));
            star.sort_unstable_by(|a, b| a[..].cmp(&b[..]));
        }
        let mut aggs = Vec::new();
        let mut items: Vec<(Name, Expr, bool)> =
            star.into_iter().map(|n| (n.clone(), Expr::Variable(n.clone()), false)).collect();
        for i in &p.items {
            let before = aggs.len();
            let e = extract_aggregates(&i.expr, &mut aggs)?;
            items.push((i.name.clone(), e, aggs.len() > before));
        }
        Ok(Projected { items, aggs })
    }

    fn columns(&self) -> Vec<Name> {
        self.items.iter().map(|(n, _, _)| n.clone()).collect()
    }
}

struct Group {
    /// The values of the items without aggregates.
    key: Vec<Val>,
    accs: Vec<Accumulator>,
    /// The first row of the group.
    scope: Row,
}

/// Groups rows and aggregates each group, one row at a time.
struct Groups<'e, 'g> {
    env: &'e Env<'g>,
    projected: Arc<Projected>,
    /// These groups will be added to others: see [`Accumulator::absorb`].
    partial: bool,
    /// In order of their first row.
    groups: Vec<Group>,
    index: HashMap<GroupKey, usize>,
    /// Groups and values kept, only counted when there is a limit. The parts of
    /// a split search count apart, and again when they are put together: the
    /// same group can be in several.
    kept: usize,
    /// Reused for every row.
    key: Vec<Val>,
    key_bytes: GroupKey,
}

impl<'e, 'g> Groups<'e, 'g> {
    fn new(env: &'e Env<'g>, projected: Arc<Projected>) -> Self {
        Groups {
            env,
            projected,
            partial: false,
            groups: Vec::new(),
            index: HashMap::new(),
            kept: 0,
            key: Vec::new(),
            key_bytes: GroupKey::new(),
        }
    }

    /// Runs `add` on group `gi`, new or not, and counts what it kept.
    fn add_to(&mut self, gi: usize, new: bool, add: impl FnOnce(&mut Self, usize) -> Result<()>) -> Result<()> {
        if !self.env.meter.limits_rows() {
            return add(self, gi);
        }
        let kept = |g: &Self| g.groups[gi].accs.iter().map(Accumulator::kept).sum::<usize>();
        let before = kept(self);
        add(self, gi)?;
        self.kept += kept(self) - before + usize::from(new);
        self.env.meter.check_rows(self.kept)
    }

    fn new_accs(&self) -> Vec<Accumulator> {
        self.projected.aggs.iter().map(Accumulator::new).collect()
    }

    /// Adds groups made from the rows that follow the ones seen so far.
    fn absorb(&mut self, partial: Vec<Group>) -> Result<()> {
        for group in partial {
            let key = group_key(&group.key);
            self.env.meter.work(1)?;
            let (gi, new) = match self.index.get(&key) {
                Some(&gi) => (gi, false),
                None => {
                    self.groups.push(Group { key: group.key, accs: self.new_accs(), scope: group.scope });
                    self.index.insert(key, self.groups.len() - 1);
                    (self.groups.len() - 1, true)
                }
            };
            self.add_to(gi, new, |groups, gi| {
                groups.groups[gi].accs.iter_mut().zip(group.accs).try_for_each(|(acc, other)| acc.absorb(other))
            })?;
        }
        Ok(())
    }

    /// The projected row of each group, with its scope for ORDER BY.
    fn finish(mut self) -> Result<Vec<(Row, Row)>> {
        if self.groups.is_empty() && self.projected.items.iter().all(|x| x.2) {
            self.groups.push(Group { key: Vec::new(), accs: self.new_accs(), scope: Row::new() });
        }
        let mut produced = Vec::with_capacity(self.groups.len());
        for Group { key, accs, mut scope } in self.groups {
            for (i, acc) in accs.into_iter().enumerate() {
                scope.insert(&agg_var(i), acc.finish());
            }
            let mut pr = Row::new();
            let mut keys = key.into_iter();
            for (n, e, has_agg) in &self.projected.items {
                let v = if *has_agg { self.env.eval(e, &scope)? } else { keys.next().expect("one key per item") };
                pr.insert(n, v);
            }
            produced.push((pr, scope));
        }
        Ok(produced)
    }
}

impl Sink for Groups<'_, '_> {
    fn push(&mut self, row: &Row) -> Result<()> {
        self.push_many(row, 1)
    }

    /// With `n` over 1 there is no aggregate but `count(*)`.
    fn push_many(&mut self, row: &Row, n: i64) -> Result<()> {
        self.key.clear();
        self.key_bytes.clear();
        for (_, e, _) in self.projected.items.iter().filter(|x| !x.2) {
            let v = self.env.eval(e, row)?;
            push_key(&v, &mut self.key_bytes);
            self.key.push(v);
        }
        let (gi, new) = match self.index.get(&self.key_bytes) {
            Some(&gi) => (gi, false),
            None => {
                self.groups.push(Group {
                    key: std::mem::take(&mut self.key),
                    accs: self.new_accs(),
                    scope: row.visible(),
                });
                self.index.insert(self.key_bytes.clone(), self.groups.len() - 1);
                (self.groups.len() - 1, true)
            }
        };
        self.add_to(gi, new, |groups, gi| {
            for (acc, spec) in groups.groups[gi].accs.iter_mut().zip(&groups.projected.aggs) {
                if spec.arg.is_none() {
                    acc.count_rows(n)?;
                    continue;
                }
                let v = spec.arg.as_ref().map(|a| groups.env.eval(a, row)).transpose()?;
                if groups.partial {
                    acc.defer(v)?;
                } else {
                    acc.update(v)?;
                }
            }
            Ok(())
        })
    }
}

/// Row variable holding the result of aggregate `i`.
fn agg_var(i: usize) -> Name {
    Name::hidden(i)
}

/// Replaces aggregate calls with references to synthetic variables.
fn extract_aggregates(e: &Expr, aggs: &mut Vec<AggSpec>) -> Result<Expr> {
    let mut out = e.clone();
    let mut pending = vec![&mut out];
    while let Some(x) = pending.pop() {
        if let Some(spec) = as_aggregate(x)? {
            aggs.push(spec);
            *x = Expr::Variable(agg_var(aggs.len() - 1));
            continue;
        }
        match x {
            Expr::Literal(_) | Expr::Parameter(_) | Expr::Variable(_) | Expr::CountStar | Expr::Pattern(_) => {}
            Expr::Property(x, _) | Expr::Unary(_, x) | Expr::HasLabels(x, _) | Expr::IsNull { expr: x, .. } => {
                pending.push(x)
            }
            Expr::Index(a, b) | Expr::Binary(_, a, b) => pending.extend([&mut **a, &mut **b]),
            Expr::List(items) | Expr::FunctionCall { args: items, .. } => pending.extend(items),
            // the rest of a comprehension has no aggregates: they run per item
            Expr::ListComprehension { list, .. } => pending.push(list),
            Expr::Map(entries) => pending.extend(entries.iter_mut().map(|(_, v)| v)),
            Expr::Case { operand, branches, default } => {
                pending.extend(operand.as_deref_mut());
                pending.extend(branches.iter_mut().flat_map(|(w, t)| [w, t]));
                pending.extend(default.as_deref_mut());
            }
        }
    }
    Ok(out)
}

/// The aggregation `e` asks for, if it is an aggregate function call.
fn as_aggregate(e: &Expr) -> Result<Option<AggSpec>> {
    let (name, args, distinct) = match e {
        Expr::CountStar => return Ok(Some(AggSpec { func: AggFn::Count, arg: None, distinct: false })),
        Expr::FunctionCall { name, args, distinct } if is_aggregate_function(name) => (name, args, *distinct),
        _ => return Ok(None),
    };
    let func = match name.to_ascii_lowercase().as_str() {
        "count" => AggFn::Count,
        "sum" => AggFn::Sum,
        "avg" => AggFn::Avg,
        "min" => AggFn::Min,
        "max" => AggFn::Max,
        _ => AggFn::Collect,
    };
    if args.len() != 1 {
        return Err(MyGraphError::Semantic(format!("`{name}` expects exactly one argument")));
    }
    if args[0].contains_aggregate() {
        return Err(MyGraphError::Semantic("aggregate functions cannot be nested".into()));
    }
    Ok(Some(AggSpec { func, arg: Some(args[0].clone()), distinct }))
}

struct Accumulator {
    func: AggFn,
    distinct: bool,
    seen: HashSet<GroupKey>,
    count: i64,
    sum: Val,
    float_sum: f64,
    best: Option<Val>,
    items: Vec<Val>,
}

impl Accumulator {
    fn new(spec: &AggSpec) -> Self {
        Accumulator {
            func: spec.func,
            distinct: spec.distinct,
            seen: HashSet::new(),
            count: 0,
            sum: Val::Int(0),
            float_sum: 0.0,
            best: None,
            items: Vec::new(),
        }
    }

    /// The values it must keep, the same in a part and in the whole. Numbers a
    /// part only keeps to add them up in order do not count.
    fn kept(&self) -> usize {
        match self.func {
            _ if self.distinct => self.seen.len(),
            AggFn::Collect => self.items.len(),
            _ => 0,
        }
    }

    /// `None` is a `count(*)` row.
    fn count_rows(&mut self, n: i64) -> Result<()> {
        self.count = self.count.checked_add(n).ok_or_else(matcher::too_many)?;
        Ok(())
    }

    fn update(&mut self, v: Option<Val>) -> Result<()> {
        let Some(v) = v else { return self.count_rows(1) };
        if v == Val::Null {
            return Ok(());
        }
        if self.distinct && !self.seen.insert(group_key([&v])) {
            return Ok(());
        }
        self.check_type(&v)?;
        match self.func {
            AggFn::Count => self.count += 1,
            AggFn::Sum => {
                self.sum = arithmetic(BinaryOp::Add, std::mem::replace(&mut self.sum, Val::Null), v)?;
            }
            AggFn::Avg => match v {
                Val::Int(i) => {
                    self.float_sum += i as f64;
                    self.count += 1;
                }
                Val::Float(f) => {
                    self.float_sum += f;
                    self.count += 1;
                }
                _ => unreachable!("checked above"),
            },
            AggFn::Min | AggFn::Max => self.keep_best(v),
            AggFn::Collect => self.items.push(v),
        }
        Ok(())
    }

    /// [`Accumulator::update`] for a part of the rows, to [`absorb`] later.
    /// Counts and extremes are worked out here. The rest only keeps its values:
    /// adding floats in another order would change the result.
    ///
    /// [`absorb`]: Accumulator::absorb
    fn defer(&mut self, v: Option<Val>) -> Result<()> {
        let Some(v) = v else { return self.count_rows(1) };
        if v == Val::Null || (self.distinct && !self.seen.insert(group_key([&v]))) {
            return Ok(());
        }
        self.check_type(&v)?;
        match self.func {
            _ if self.distinct => self.items.push(v),
            AggFn::Count => self.count += 1,
            AggFn::Min | AggFn::Max => self.keep_best(v),
            AggFn::Sum | AggFn::Avg | AggFn::Collect => self.items.push(v),
        }
        Ok(())
    }

    /// Adds what `other` gathered with [`Accumulator::defer`] from later rows.
    fn absorb(&mut self, other: Accumulator) -> Result<()> {
        self.count_rows(other.count)?;
        if let Some(v) = other.best {
            self.keep_best(v);
        }
        other.items.into_iter().try_for_each(|v| self.update(Some(v)))
    }

    fn check_type(&self, v: &Val) -> Result<()> {
        let name = match self.func {
            AggFn::Sum => "sum",
            AggFn::Avg => "avg",
            _ => return Ok(()),
        };
        match v {
            Val::Int(_) | Val::Float(_) => Ok(()),
            _ => Err(type_err(format!("{name}() expects numbers, got {}", v.type_name()))),
        }
    }

    fn keep_best(&mut self, v: Val) {
        let better = |c: std::cmp::Ordering| if self.func == AggFn::Min { c.is_lt() } else { c.is_gt() };
        if self.best.as_ref().is_none_or(|b| better(order_cmp(&v, b))) {
            self.best = Some(v);
        }
    }

    fn finish(self) -> Val {
        match self.func {
            AggFn::Count => Val::Int(self.count),
            AggFn::Sum => self.sum,
            AggFn::Avg => {
                if self.count == 0 {
                    Val::Null
                } else {
                    Val::Float(self.float_sum / self.count as f64)
                }
            }
            AggFn::Min | AggFn::Max => self.best.unwrap_or(Val::Null),
            AggFn::Collect => Val::list(self.items),
        }
    }
}
