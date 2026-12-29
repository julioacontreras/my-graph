//! MATCH execution: a small rule-based planner plus a backtracking matcher.
//!
//! Planning (once per MATCH clause, or per group of them that `joinable` finds):
//! - `WHERE` is split into its `AND`-ed conjuncts. Each conjunct runs as soon
//!   as every variable it uses is bound, so failing branches are pruned early
//!   instead of after the whole pattern (and any cross product) is enumerated.
//! - Each path is anchored on its most selective node: a bound variable, then
//!   an `id(n) = …` lookup, then a property index (an equality before a
//!   range), then the smallest label.
//!   A path anchored on its last node is reversed; one anchored in the middle
//!   is split into two paths that share the anchor. Named paths are only
//!   reversed, never split, and `shortestPath` patterns run last.
//!
//! Variable-length relationships (`*min..max`) are expanded depth-first with
//! relationship uniqueness; shortest paths use a breadth-first search.
//!
//! Matching uses the same rules as before (relationship uniqueness across the
//! whole MATCH clause, node and relationship checks on every step), so the plan only
//! changes how fast results are found, not which results are found.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use mygraph_core::{
    Adjacent, Adjacents, Graph, Helpers, IdMap, IdSet, LabelId, MyGraphError, Node, NodeId, PathKey, Properties, RelId,
    RelTypeId, Result, Value, ValueRange,
};

use crate::ast::*;
use crate::executor::eval::{equals, type_err, Env, RegexCache, Row, Val};
use crate::executor::paths::{self, Path};
use crate::limits::Meter;

mod count;
pub(crate) use count::too_many;

/// What one part of a split search returns, given its environment and a
/// function that runs the search into a sink.
pub(crate) type Part<'a, P> = dyn Fn(&Env<'_>, &mut dyn FnMut(&mut dyn Sink) -> Result<()>) -> Result<P> + Sync + 'a;

/// Parts per thread when a search is split. More than one, because parts can
/// take very different times.
const PARTS_PER_THREAD: usize = 4;

/// The independent pieces a search can be split into, in result order.
enum Tasks {
    /// Start candidates of the first path.
    Starts(Vec<NodeId>),
    /// Relationships followed from the only start candidate.
    Edges(Vec<(RelId, NodeId)>),
}

impl Tasks {
    fn len(&self) -> usize {
        match self {
            Tasks::Starts(ids) => ids.len(),
            Tasks::Edges(edges) => edges.len(),
        }
    }
}

/// The relationships used by the pattern so far, for each of the MATCH clauses
/// that are searched together: only within one clause they must be different.
type Used = [Vec<RelId>];

/// The patterns and the condition of one MATCH clause.
pub(crate) type Match<'q> = (&'q [PathPattern], Option<&'q Expr>);

/// Where the matcher sends the rows it finds. The row is the matcher's working
/// copy: it may hold hidden variables, and it changes after the call.
pub(crate) trait Sink {
    fn push(&mut self, row: &Row) -> Result<()>;

    /// Receives `n` rows that only differ in variables nobody uses.
    fn push_many(&mut self, row: &Row, n: i64) -> Result<()> {
        (0..n).try_for_each(|_| self.push(row))
    }

    /// Whether the sink needs no more rows, so the search can stop.
    fn full(&self) -> bool {
        false
    }
}

/// Collects rows: all of them, or the first `max`.
pub(crate) struct Rows<'m> {
    pub rows: Vec<Row>,
    pub max: usize,
    pub meter: &'m Meter<'m>,
}

impl Sink for Rows<'_> {
    fn push(&mut self, row: &Row) -> Result<()> {
        self.meter.keep_row()?;
        self.rows.push(row.visible());
        Ok(())
    }

    fn full(&self) -> bool {
        self.rows.len() >= self.max
    }
}

/// Remembers whether there was any row.
struct Any(bool);

impl Sink for Any {
    fn push(&mut self, _: &Row) -> Result<()> {
        self.0 = true;
        Ok(())
    }

    fn full(&self) -> bool {
        self.0
    }
}

/// Whether `p`, a condition, has a match with the variables bound in `row`.
/// The relationships that the MATCH around it uses can be used again.
pub(crate) fn exists(env: &Env<'_>, p: &PathPattern, row: &Row) -> Result<bool> {
    if let Some(found) = adjacent(env, p, row)? {
        return Ok(found);
    }
    // without the hidden variables of the MATCH, which this search names too
    let row = row.visible();
    let mut matcher = Matcher::new(env, std::slice::from_ref(p), None, &row);
    if matches!(&p.steps[..], [(r, _)] if r.variable.is_none() && r.length.is_some_and(|l| l.min <= 1)) {
        matcher = matcher.reach_only();
    }
    let mut any = Any(false);
    matcher.run(&row, &mut any)?;
    Ok(any.0)
}

/// Types in a condition that [`adjacent`] can check.
const MAX_TYPES: usize = 4;

/// Remembers the neighbours of a node while conditions such as
/// `NOT (a)-[:R]-(b)` ask about it row after row with another node each time,
/// instead of going through one of the two lists for each row. It lives as
/// long as an [`Env`], in which the graph does not change.
#[derive(Default)]
pub(crate) struct Neighbours(RefCell<[Remembered; 2]>);

#[derive(Default)]
struct Remembered {
    of: Option<NeighboursOf>,
    /// Relationships visited since it is the same node.
    visited: usize,
    /// Once that has cost as much as collecting them.
    nodes: Option<IdSet<NodeId>>,
}

/// The nodes next to `id` through relationships of `types`, or of any.
#[derive(Clone, Copy, PartialEq)]
struct NeighboursOf {
    id: NodeId,
    direction: Direction,
    any: bool,
    types: [Option<RelTypeId>; MAX_TYPES],
}

impl Neighbours {
    /// Shorter lists are not worth remembering.
    const SHORT: usize = 16;
    /// Longer ones could take too much memory.
    const LONG: usize = 1 << 20;

    /// Whether the two ends are neighbours, if it is known for either of them:
    /// each comes with its node and the id of the other. If not, the caller
    /// visits `cost` relationships to find out.
    fn find(&self, ends: [(NeighboursOf, &Node, NodeId); 2], cost: usize) -> Option<bool> {
        if cost <= Self::SHORT {
            return None;
        }
        let mut remembered = self.0.borrow_mut();
        for (r, (of, node, other)) in remembered.iter_mut().zip(ends) {
            if r.of != Some(of) {
                *r = Remembered { of: Some(of), visited: 0, nodes: None };
            }
            if r.nodes.is_none() && r.visited > node.degree() && node.degree() <= Self::LONG {
                r.nodes = Some(of.collect(node));
            }
            if let Some(nodes) = &r.nodes {
                return Some(nodes.contains(&other));
            }
            r.visited += cost;
        }
        None
    }
}

impl NeighboursOf {
    fn collect(&self, node: &Node) -> IdSet<NodeId> {
        let mut nodes = IdSet::default();
        let mut add = |list: Adjacents<'_>| {
            let wanted = list.iter().filter(|a| self.any || self.types.contains(&Some(a.rel_type)));
            nodes.extend(wanted.map(Adjacent::other));
        };
        if self.direction != Direction::Incoming {
            add(node.outgoing());
        }
        if self.direction != Direction::Outgoing {
            add(node.incoming());
        }
        nodes
    }
}

/// [`exists`] for the usual conditions, `(a)-[:R]->(b)` and `(a)-[:R]->()`,
/// without planning or allocating. `None` when `p` is not one of them.
fn adjacent(env: &Env<'_>, p: &PathPattern, row: &Row) -> Result<Option<bool>> {
    let [(rel, end)] = &p.steps[..] else { return Ok(None) };
    if rel.variable.is_some() || rel.length.is_some() || rel.types.len() > MAX_TYPES || p.properties().next().is_some()
    {
        return Ok(None);
    }
    let g = env.graph;
    let find = |np: &NodePattern| match np.variable.as_ref().map(|v| row.get(v)) {
        None => Some(None),
        Some(Some(Val::Node(id))) => Some(g.node(*id).map(|n| (*id, n))),
        Some(_) => None,
    };
    // null, a deleted node or another type: left to the matcher
    let (from, to) = match (find(&p.start), find(end)) {
        (Some(a), Some(b)) if a.is_some() == p.start.variable.is_some() && b.is_some() == end.variable.is_some() => {
            (a, b)
        }
        _ => return Ok(None),
    };
    let has_labels = |n: &Node, np: &NodePattern| np.labels.iter().all(|l| g.node_has_label(n, l));
    if from.is_some_and(|(_, n)| !has_labels(n, &p.start)) || to.is_some_and(|(_, n)| !has_labels(n, end)) {
        return Ok(Some(false));
    }
    // look from the bound node with fewer relationships
    let (near, far, far_pattern, direction) = match (from, to) {
        (Some((id, a)), Some((_, b))) if b.degree() < a.degree() => (b, Some(id), &p.start, flip(rel.direction)),
        (Some((_, a)), b) => (a, b.map(|(id, _)| id), end, rel.direction),
        (None, Some((_, b))) => (b, None, &p.start, flip(rel.direction)),
        (None, None) => return Ok(None),
    };
    let mut types = [None; MAX_TYPES];
    for (id, name) in types.iter_mut().zip(&rel.types) {
        *id = g.rel_type_id(name);
    }
    let matches = |a: &Adjacent| {
        (rel.types.is_empty() || types.contains(&Some(a.rel_type)))
            && match far {
                Some(id) => a.other() == id,
                None => far_pattern.labels.is_empty() || g.node(a.other()).is_some_and(|n| has_labels(n, far_pattern)),
            }
    };
    if let (Some((a_id, a)), Some((b_id, b))) = (from, to) {
        let key = |id, direction| NeighboursOf { id, direction, any: rel.types.is_empty(), types };
        let ends = [(key(a_id, rel.direction), a, b_id), (key(b_id, flip(rel.direction)), b, a_id)];
        if let Some(found) = env.neighbours.find(ends, near.degree()) {
            env.meter.work(1)?;
            return Ok(Some(found));
        }
    }
    env.meter.work(1 + near.degree())?;
    Ok(Some(
        (direction != Direction::Incoming && near.outgoing().any(matches))
            || (direction != Direction::Outgoing && near.incoming().any(matches)),
    ))
}

/// One path of the plan: a written path, possibly reversed or split.
struct Planned {
    /// Steps in traversal order. `name` and `shortest` are taken from the
    /// written path; pieces of a split path have neither.
    pat: PathPattern,
    /// The steps run against the written direction, so variable-length
    /// relationship lists are reversed before they are bound.
    reversed: bool,
    /// For a named path: the written pattern, used to assemble the path once
    /// all of its elements are bound.
    written: Option<PathPattern>,
    /// The MATCH clause it comes from: an index into [`Used`].
    clause: usize,
}

/// Gives every unnamed node and relationship of `p` a hidden variable, so a
/// named or shortest path can be assembled from the row.
fn name_elements(p: &mut PathPattern, counter: &mut usize) {
    let mut name = |v: &mut Option<Name>| {
        if v.is_none() {
            *v = Some(Name::hidden(*counter));
            *counter += 1;
        }
    };
    name(&mut p.start.variable);
    for (r, n) in &mut p.steps {
        name(&mut r.variable);
        name(&mut n.variable);
    }
}

struct Conjunct {
    expr: Expr,
    vars: Vec<Name>,
}

/// How a conjunct can narrow the start candidates of a variable.
enum Lookup {
    Id(Expr),
    IdIn(Expr),
    Prop(String, Expr),
    PropIn(String, Expr),
    /// `low <= n.key <= high`, with at least one side. Strict comparisons use
    /// it too: the conjunct itself is still checked on every candidate.
    Range {
        key: String,
        low: Option<Expr>,
        high: Option<Expr>,
    },
    Prefix(String, Expr),
}

/// Ranges longer than this are not counted while planning.
const MAX_PLANNED_RANGE: usize = 1_000;

struct Hint {
    var: Name,
    lookup: Lookup,
    /// Variables the lookup expression needs.
    deps: Vec<Name>,
    /// The conjunct it comes from (an index into [`Plan::conj`]) when every
    /// node found by the lookup satisfies it, so it need not be checked again.
    implies: Option<usize>,
}

pub(crate) struct Matcher<'e, 'g> {
    env: &'e Env<'g>,
    plan: Arc<Plan>,
    counter: count::Counter,
}

/// How to run one MATCH clause, or several in a row. Independent of the thread that runs it.
pub(crate) struct Plan {
    pats: Vec<Planned>,
    /// Conjuncts needing no pattern variable: checked once per input row.
    pre: Vec<Conjunct>,
    /// Conjuncts checked when their last variable becomes bound.
    conj: Vec<Conjunct>,
    hints: Vec<Hint>,
    /// How many MATCH clauses it runs.
    clauses: usize,
    /// See [`Matcher::reach_only`].
    reach_only: bool,
    /// The path and step from which matches are only counted.
    count_from: Option<(usize, usize)>,
}

/// Whether a MATCH of `patterns` followed by `next` gives the same result when
/// each node a variable-length step reaches is found once, instead of once per
/// path: nothing uses the relationships, and duplicates make no difference.
pub(crate) fn only_reachability(
    patterns: &[PathPattern],
    filter: Option<&Expr>,
    next: Option<&Projection>,
    sample: &Row,
) -> bool {
    let ([p], Some(next)) = (patterns, next) else { return false };
    let [(rp, end)] = &p.steps[..] else { return false };
    if p.name.is_some() || p.shortest.is_some() || rp.length.is_none_or(|len| len.min > 1) {
        return false;
    }
    // aggregates that ignore repeated values
    let mut all_ignore = true;
    let mut aggregates = false;
    for item in &next.items {
        item.expr.walk(&mut |e| match e {
            Expr::CountStar => all_ignore = false,
            Expr::FunctionCall { name, distinct, .. } if is_aggregate_function(name) => {
                aggregates = true;
                all_ignore &= *distinct || name.eq_ignore_ascii_case("min") || name.eq_ignore_ascii_case("max");
            }
            _ => {}
        });
    }
    if !all_ignore || !(aggregates || next.distinct) {
        return false;
    }
    let Some(rel) = &rp.variable else { return true };
    let used = (next.items.iter().map(|i| &i.expr))
        .chain(next.order_by.iter().map(|o| &o.expr))
        .chain(filter)
        .chain([&p.start.properties, &rp.properties, &end.properties].into_iter().flatten());
    !next.star && !sample.contains(rel) && !used.into_iter().any(|e| expr_vars(e).contains(rel))
}

fn expr_vars(e: &Expr) -> Vec<Name> {
    let mut out: Vec<Name> = Vec::new();
    e.walk(&mut |x| {
        if let Expr::Variable(v) = x {
            if !out.contains(v) {
                out.push(v.clone());
            }
        }
    });
    out
}

fn split_and(e: &Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Binary(BinaryOp::And, a, b) => {
            split_and(a, out);
            split_and(b, out);
        }
        other => out.push(other.clone()),
    }
}

/// `n.key` → (n, key)
fn as_property(e: &Expr) -> Option<(&Name, &str)> {
    match e {
        Expr::Property(b, k) => match b.as_ref() {
            Expr::Variable(v) => Some((v, k)),
            _ => None,
        },
        _ => None,
    }
}

/// `id(n)` → n
fn as_id_call(e: &Expr) -> Option<&Name> {
    match e {
        Expr::FunctionCall { name, args, distinct: false } if name.eq_ignore_ascii_case("id") && args.len() == 1 => {
            match &args[0] {
                Expr::Variable(v) => Some(v),
                _ => None,
            }
        }
        _ => None,
    }
}

fn hint_from(e: &Expr) -> Option<Hint> {
    let Expr::Binary(op, l, r) = e else { return None };
    let make = |var: &Name, lookup: Lookup, other: &Expr| {
        let deps = expr_vars(other);
        (!deps.iter().any(|d| d == var)).then(|| Hint { var: var.clone(), lookup, deps, implies: None })
    };
    match op {
        BinaryOp::Eq => {
            for (a, b) in [(l, r), (r, l)] {
                if let Some(v) = as_id_call(a) {
                    return make(v, Lookup::Id((**b).clone()), b);
                }
                if let Some((v, k)) = as_property(a) {
                    return make(v, Lookup::Prop(k.to_string(), (**b).clone()), b);
                }
            }
            None
        }
        BinaryOp::In => {
            if let Some(v) = as_id_call(l) {
                return make(v, Lookup::IdIn((**r).clone()), r);
            }
            if let Some((v, k)) = as_property(l) {
                return make(v, Lookup::PropIn(k.to_string(), (**r).clone()), r);
            }
            None
        }
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            let less = matches!(op, BinaryOp::Lt | BinaryOp::Le);
            let ((v, k), other, below) = match (as_property(l), as_property(r)) {
                (Some(p), _) => (p, r, less),
                (None, Some(p)) => (p, l, !less),
                (None, None) => return None,
            };
            let bound = Some((**other).clone());
            let (low, high) = if below { (None, bound) } else { (bound, None) };
            make(v, Lookup::Range { key: k.to_string(), low, high }, other)
        }
        BinaryOp::StartsWith => {
            let (v, k) = as_property(l)?;
            make(v, Lookup::Prefix(k.to_string(), (**r).clone()), r)
        }
        _ => None,
    }
}

/// Adds `new` to `hints`. The two sides of a range (`n.x > 1 AND n.x < 5`)
/// become one lookup when they can be computed at the same time.
fn add_hint(hints: &mut Vec<Hint>, new: Hint) {
    if let Lookup::Range { key, low, high } = &new.lookup {
        for h in hints.iter_mut().filter(|h| h.var == new.var && h.deps == new.deps) {
            let Lookup::Range { key: k, low: l, high: u } = &mut h.lookup else { continue };
            let free = if low.is_some() { &mut *l } else { &mut *u };
            if k == key && free.is_none() {
                *free = low.clone().or_else(|| high.clone());
                return;
            }
        }
    }
    hints.push(new);
}

/// A node or relationship id given in a query: `Some(None)` for null (matches
/// nothing), `None` for a value that is not an id (the lookup is not used).
fn id_of(v: &Val) -> Option<Option<u64>> {
    match v {
        Val::Int(i) => Some((*i >= 0).then_some(*i as u64)),
        Val::Float(f) if f.fract() == 0.0 && *f >= 0.0 && *f < 9.0e15 => Some(Some(*f as u64)),
        Val::Null => Some(None),
        _ => None,
    }
}

fn flip(d: Direction) -> Direction {
    match d {
        Direction::Outgoing => Direction::Incoming,
        Direction::Incoming => Direction::Outgoing,
        Direction::Both => Direction::Both,
    }
}

/// Node `i` of a path (0 = start).
fn node_at(p: &PathPattern, i: usize) -> &NodePattern {
    if i == 0 {
        &p.start
    } else {
        &p.steps[i - 1].1
    }
}

/// Splits paths at the inner nodes that other paths use too. The plan can then
/// follow another path as soon as such a node is bound, which often discards it
/// before the rest of the path multiplies it.
fn split_at_shared(patterns: Vec<(usize, PathPattern)>) -> Vec<(usize, PathPattern)> {
    // each piece makes the search recurse deeper
    const MAX_STEPS: usize = 100;
    let can_split = |(_, p): &(usize, PathPattern)| p.steps.len() > 1 && p.name.is_none() && p.shortest.is_none();
    if patterns.len() < 2
        || !patterns.iter().any(can_split)
        || patterns.iter().map(|(_, p)| p.steps.len()).sum::<usize>() > MAX_STEPS
    {
        return patterns;
    }
    let shared = |v: &Name, path: usize| {
        patterns
            .iter()
            .enumerate()
            .any(|(i, (_, p))| i != path && (0..=p.steps.len()).any(|n| node_at(p, n).variable.as_ref() == Some(v)))
    };
    let mut out = Vec::with_capacity(patterns.len());
    for (i, (clause, p)) in patterns.iter().enumerate() {
        let mut rest = p.clone();
        let first = out.len();
        if p.name.is_none() && p.shortest.is_none() {
            for n in (1..p.steps.len()).rev() {
                if node_at(p, n).variable.as_ref().is_some_and(|v| shared(v, i)) {
                    out.push((*clause, suffix(&rest, n)));
                    rest.steps.truncate(n);
                }
            }
        }
        out.push((*clause, rest));
        out[first..].reverse(); // as written
    }
    out
}

/// The path read backwards from node `upto` to the start.
fn reversed_prefix(p: &PathPattern, upto: usize) -> PathPattern {
    let mut steps = Vec::with_capacity(upto);
    for i in (1..=upto).rev() {
        let (rel, _) = &p.steps[i - 1];
        let mut rel = rel.clone();
        rel.direction = flip(rel.direction);
        steps.push((rel, node_at(p, i - 1).clone()));
    }
    PathPattern { name: None, shortest: None, weight: None, start: node_at(p, upto).clone(), steps }
}

fn suffix(p: &PathPattern, from: usize) -> PathPattern {
    PathPattern {
        name: None,
        shortest: None,
        weight: None,
        start: node_at(p, from).clone(),
        steps: p.steps[from..].to_vec(),
    }
}

/// Whether any inline property map uses a variable bound by this MATCH. Such
/// patterns keep their written order, so the variable is bound before use.
pub(crate) fn inline_props_depend_on<'p>(
    patterns: impl IntoIterator<Item = &'p PathPattern>,
    local: &HashSet<Name>,
) -> bool {
    patterns.into_iter().flat_map(PathPattern::properties).any(|e| expr_vars(e).iter().any(|v| local.contains(v)))
}

impl<'e, 'g> Matcher<'e, 'g> {
    /// Plans a MATCH. `sample` is a representative input row: it tells which
    /// variables are already bound and gives values to estimate selectivity.
    pub fn new(env: &'e Env<'g>, patterns: &[PathPattern], filter: Option<&Expr>, sample: &Row) -> Self {
        Self::join(env, &[(patterns, filter)], sample)
    }

    /// Plans MATCH clauses that follow each other as a single search. The
    /// caller makes sure that it finds the same rows (see `joinable`).
    pub fn join(env: &'e Env<'g>, matches: &[Match<'_>], sample: &Row) -> Self {
        let local: HashSet<Name> = (matches.iter().flat_map(|(patterns, _)| *patterns))
            .flat_map(|p| p.variables())
            .filter(|v| !sample.contains(v))
            .cloned()
            .collect();

        let mut conjuncts = Vec::new();
        for filter in matches.iter().filter_map(|(_, f)| *f) {
            split_and(filter, &mut conjuncts);
        }
        let mut pre = Vec::new();
        let mut conj = Vec::new();
        let mut hints = Vec::new();
        for expr in conjuncts {
            if let Some(mut h) = hint_from(&expr) {
                if local.contains(&h.var) {
                    // range lookups can return a few nodes outside the range
                    let exact = !matches!(h.lookup, Lookup::Range { .. } | Lookup::Prefix(..));
                    h.implies = exact.then_some(conj.len());
                    add_hint(&mut hints, h);
                }
            }
            let vars = expr_vars(&expr);
            if vars.iter().any(|v| local.contains(v)) {
                conj.push(Conjunct { expr, vars });
            } else {
                pre.push(Conjunct { expr, vars });
            }
        }

        let mut counter = 0;
        let patterns: Vec<(usize, PathPattern)> = (matches.iter().enumerate())
            .flat_map(|(clause, (patterns, _))| patterns.iter().map(move |p| (clause, p.clone())))
            .map(|(clause, mut p)| {
                if p.name.is_some() || p.shortest.is_some() {
                    name_elements(&mut p, &mut counter);
                }
                (clause, p)
            })
            .collect();
        let plan =
            Plan { pats: Vec::new(), pre, conj, hints, clauses: matches.len(), reach_only: false, count_from: None };
        let mut m = Self::with_plan(env, Arc::new(plan));
        let pats = if inline_props_depend_on(patterns.iter().map(|(_, p)| p), &local) {
            patterns.into_iter().map(|(clause, p)| m.written_order(clause, p)).collect()
        } else {
            m.plan(split_at_shared(patterns), sample, &mut counter)
        };
        Arc::get_mut(&mut m.plan).expect("not shared yet").pats = pats;
        m
    }

    /// Finds each node that the variable-length step reaches once per start
    /// node. Only when [`only_reachability`] holds.
    pub fn reach_only(mut self) -> Self {
        let plan = Arc::get_mut(&mut self.plan).expect("not shared yet");
        plan.reach_only = true;
        plan.pats[0].pat.steps[0].0.variable = None;
        self
    }

    /// The plan, to run it in other threads.
    pub fn into_plan(self) -> Arc<Plan> {
        self.plan
    }

    pub fn with_plan(env: &'e Env<'g>, plan: Arc<Plan>) -> Self {
        Matcher { env, plan, counter: count::Counter::default() }
    }

    /// A path planned in written order (anchored on its first node).
    fn written_order(&self, clause: usize, p: PathPattern) -> Planned {
        let written = p.name.is_some().then(|| p.clone());
        Planned { pat: p, reversed: false, written, clause }
    }

    /// Estimated number of start candidates for node pattern `np`, given the
    /// variables in `bound`. Lower is better.
    fn cost(&self, np: &NodePattern, bound: &HashSet<Name>, sample: &Row) -> usize {
        let g = self.env.graph;
        if np.variable.as_ref().is_some_and(|v| bound.contains(v)) {
            return 1;
        }
        let ready = |deps: &[Name]| deps.iter().all(|d| bound.contains(d));
        let mut best = np.labels.iter().map(|l| g.label_count(l)).min().unwrap_or(g.node_count()) + 2;
        if let Some(v) = &np.variable {
            for h in self.plan.hints.iter().filter(|h| &h.var == v && ready(&h.deps)) {
                let c = match &h.lookup {
                    Lookup::Id(_) => 1,
                    Lookup::IdIn(_) => 2,
                    Lookup::Prop(k, e) => match np.labels.iter().find(|l| g.has_index(l, k)) {
                        Some(l) => self.estimate_lookup(l, k, e, sample),
                        None => continue,
                    },
                    Lookup::PropIn(k, _) => match np.labels.iter().any(|l| g.has_index(l, k)) {
                        true => 10,
                        false => continue,
                    },
                    // too long to count here: assume a third of the nodes
                    Lookup::Range { .. } | Lookup::Prefix(..) => {
                        match self.count_range(np, &h.lookup, sample, MAX_PLANNED_RANGE) {
                            Some(n) if n <= MAX_PLANNED_RANGE => n + 1,
                            Some(_) => (best / 3).max(MAX_PLANNED_RANGE),
                            None => continue,
                        }
                    }
                };
                best = best.min(c);
            }
        }
        if let Some(Expr::Map(entries)) = &np.properties {
            for (k, e) in entries {
                if let Some(l) = np.labels.iter().find(|l| g.has_index(l, k)) {
                    best = best.min(self.estimate_lookup(l, k, e, sample));
                }
            }
        }
        best
    }

    /// Exact index hit count when the value can be computed from `sample`,
    /// otherwise a small constant (an index lookup is assumed selective).
    fn estimate_lookup(&self, label: &str, key: &str, e: &Expr, sample: &Row) -> usize {
        let exact = self
            .env
            .eval(e, sample)
            .ok()
            .and_then(|v| v.into_property().ok())
            .and_then(|v| self.env.graph.count_by_property(label, key, &v));
        exact.map_or(3, |n| n + 1)
    }

    /// The key and values of a range lookup, or `None` for other lookups and
    /// for bounds that cannot be computed or stored.
    fn range_of<'l>(&self, lookup: &'l Lookup, row: &Row) -> Option<(&'l str, ValueRange)> {
        let value = |e: &Expr| self.env.eval(e, row).ok()?.into_property().ok();
        match lookup {
            Lookup::Range { key, low, high } => {
                let side = |e: &Option<Expr>| match e {
                    None => Some(None),
                    Some(e) => value(e).map(Some),
                };
                Some((key, ValueRange::Between { low: side(low)?, high: side(high)? }))
            }
            Lookup::Prefix(key, e) => match value(e)? {
                Value::String(s) => Some((key, ValueRange::Prefix(s))),
                _ => None,
            },
            _ => None,
        }
    }

    /// How many nodes a range lookup finds, counting up to about `max`.
    /// `None` when it is not a range or no index can answer it.
    fn count_range(&self, np: &NodePattern, lookup: &Lookup, row: &Row, max: usize) -> Option<usize> {
        let (key, range) = self.range_of(lookup, row)?;
        np.labels.iter().find_map(|l| self.env.graph.count_by_range(l, key, &range, max))
    }

    /// The nodes of the shortest ready range lookup on `np`, if it finds fewer
    /// than `max`.
    fn range_candidates(&self, np: &NodePattern, row: &Row, max: usize) -> Option<Vec<NodeId>> {
        let v = np.variable.as_ref()?;
        let mut best = None;
        let mut max = max;
        for h in self.plan.hints.iter().filter(|h| &h.var == v && h.deps.iter().all(|d| row.contains(d))) {
            if let Some(n) = self.count_range(np, &h.lookup, row, max).filter(|n| *n < max) {
                (best, max) = (Some(&h.lookup), n);
            }
        }
        let (key, range) = self.range_of(best?, row)?;
        np.labels.iter().find_map(|l| self.env.graph.nodes_by_range(l, key, &range))
    }

    /// Estimated number of start candidates when a path is started from the
    /// relationship `rp` next to its start node (see [`Matcher::rel_candidates`]).
    fn rel_cost(&self, rp: &RelPattern, bound: &HashSet<Name>) -> usize {
        if rp.length.is_some() {
            return usize::MAX;
        }
        if let Some(v) = &rp.variable {
            if bound.contains(v) {
                return 1;
            }
            let ready = |h: &&Hint| &h.var == v && h.deps.iter().all(|d| bound.contains(d));
            for h in self.plan.hints.iter().filter(ready) {
                match h.lookup {
                    Lookup::Id(_) => return 1,
                    Lookup::IdIn(_) => return 2,
                    _ => {}
                }
            }
        }
        if rp.types.is_empty() {
            return usize::MAX;
        }
        // doubled to match the threshold in `start_candidates`
        rp.types.iter().map(|t| self.env.graph.rel_type_count(t)).sum::<usize>().saturating_mul(2) + 2
    }

    /// The relationship that becomes the first step when the path is started
    /// at node `i`: the one after it for the first node, otherwise the one
    /// before it (the path is then reversed or split there).
    fn first_rel_from(p: &PathPattern, i: usize) -> Option<&RelPattern> {
        if i == 0 {
            p.steps.first().map(|(r, _)| r)
        } else {
            Some(&p.steps[i - 1].0)
        }
    }

    fn plan(&self, patterns: Vec<(usize, PathPattern)>, sample: &Row, counter: &mut usize) -> Vec<Planned> {
        let mut bound: HashSet<Name> =
            patterns.iter().flat_map(|(_, p)| p.variables()).filter(|v| sample.contains(v)).cloned().collect();
        // variables of earlier clauses that lookups use
        bound.extend(self.plan.hints.iter().flat_map(|h| &h.deps).filter(|d| sample.contains(d)).cloned());
        // shortest paths need their end nodes bound: they run after everything else
        let (shortest, mut remaining): (Vec<_>, Vec<_>) = patterns.into_iter().partition(|(_, p)| p.shortest.is_some());
        let mut out = Vec::new();
        while !remaining.is_empty() {
            // (cost, pattern index, node position). In a tie, a path between
            // two bound nodes goes first: it only discards or repeats what is
            // bound, while another could multiply it. Then the one with fewer
            // steps, as each can multiply it, and then the written order.
            let mut best = ((usize::MAX, true, usize::MAX), 0, 0);
            let several = remaining.len() > 1;
            for (pi, (_, p)) in remaining.iter().enumerate() {
                let len = p.steps.len();
                let is_bound = |np: &NodePattern| np.variable.as_ref().is_some_and(|v| bound.contains(v));
                let open = several && !(is_bound(&p.start) && is_bound(node_at(p, len)));
                for i in 0..=len {
                    if p.name.is_some() && i != 0 && i != len {
                        continue; // named paths are never split
                    }
                    let rel = Self::first_rel_from(p, i).map_or(usize::MAX, |r| self.rel_cost(r, &bound));
                    let c = self.cost(node_at(p, i), &bound, sample).min(rel);
                    if (c, open, len) < best.0 {
                        best = ((c, open, len), pi, i);
                    }
                }
            }
            let (_, pi, i) = best;
            let (clause, mut p) = remaining.remove(pi);
            for v in p.variables() {
                bound.insert(v.clone());
            }
            let len = p.steps.len();
            if i == 0 {
                out.push(self.written_order(clause, p));
            } else if i == len {
                let mut rev = reversed_prefix(&p, i);
                rev.name = p.name.clone();
                let written = p.name.is_some().then_some(p);
                out.push(Planned { pat: rev, reversed: true, written, clause });
            } else {
                let anchor = &mut p.steps[i - 1].1;
                if anchor.variable.is_none() {
                    anchor.variable = Some(Name::hidden(*counter));
                    *counter += 1;
                }
                out.push(Planned { pat: reversed_prefix(&p, i), reversed: true, written: None, clause });
                out.push(Planned { pat: suffix(&p, i), reversed: false, written: None, clause });
            }
        }
        out.extend(shortest.into_iter().map(|(clause, p)| self.written_order(clause, p)));
        out
    }

    /// Sends the matches for one input row to `out`, until it is full.
    pub fn run(&self, row: &Row, out: &mut dyn Sink) -> Result<()> {
        self.run_in(&mut row.clone(), out)
    }

    /// Like [`Matcher::run`], in a row that it extends and then restores.
    pub fn run_in(&self, row: &mut Row, out: &mut dyn Sink) -> Result<()> {
        if self.admits(row)? {
            if self.plan.clauses == 1 {
                self.match_patterns(0, row, &mut [Vec::new()], out)?; // the usual case, without allocating
            } else {
                self.match_patterns(0, row, &mut self.none_used(), out)?;
            }
        }
        Ok(())
    }

    fn none_used(&self) -> Vec<Vec<RelId>> {
        vec![Vec::new(); self.plan.clauses]
    }

    /// Like [`Matcher::run`], but splits the search between threads once it
    /// has run for `parallel_after`. What was found until then is in `out`; the
    /// result holds the rest, one `part` after another in the same order.
    /// `out` must want every row.
    pub fn run_split<P: Send>(&self, row: &Row, out: &mut dyn Sink, part: &Part<'_, P>) -> Result<Vec<P>> {
        let tuning = self.env.tuning;
        let first = &self.plan.pats[0].pat;
        if tuning.threads < 2 || first.shortest.is_some() {
            self.run(row, out)?;
            return Ok(Vec::new());
        }
        if !self.admits(row)? {
            return Ok(Vec::new());
        }
        let check = NodeCheck::new(self.env, &first.start, row)?;
        if check.never() {
            return Ok(Vec::new());
        }
        let began = Instant::now();
        let starts = self.start_candidates(&first.start, first.steps.first().map(|(r, _)| r), row)?;
        let implies = starts.implies;
        let mut row = row.clone();
        let tasks = match (&starts.ids[..], first.steps.is_empty()) {
            // a single step is counted at once
            (&[start], false)
                if !self.plan.reach_only && !(first.steps.len() == 1 && self.plan.count_from.is_some()) =>
            {
                if !check.matches(self.env.graph, start)
                    || !self.bind_known(&mut row, &first.start.variable, Val::Node(start), implies)?
                {
                    return Ok(Vec::new());
                }
                let (rp, np) = &first.steps[0];
                let Some(st) = StepCtx::new(self.env, rp, np, &row)? else { return Ok(Vec::new()) };
                if let Some(len) = rp.length {
                    self.reach_var(0, 0, &st, len, start, &mut row, &mut self.none_used(), &[], out)?;
                    if len.max == Some(0) {
                        return Ok(Vec::new());
                    }
                }
                Tasks::Edges(st.edges(self.env.graph, start, &[]))
            }
            _ => Tasks::Starts(starts.ids),
        };
        // the clock is read once per batch; the tasks of a scan are short
        let batch = if matches!(tasks, Tasks::Starts(_)) { 64 } else { 1 };
        let mut next = 0;
        while next < tasks.len() {
            if tasks.len() - next >= 2 && began.elapsed() >= tuning.parallel_after {
                let helpers = Helpers::reserve((tuning.threads - 1).min(tasks.len() - next - 1), tuning.threads - 1);
                if helpers.count() > 0 {
                    self.env.graph.strategy().count_parallel_query();
                    return self.run_parts(&tasks, next, implies, &row, helpers.count() + 1, part);
                }
                // every thread is busy with other queries: go on in this one
            }
            let end = (next + batch).min(tasks.len());
            self.run_tasks(&tasks, next..end, &check, implies, &mut row, out)?;
            next = end;
        }
        Ok(Vec::new())
    }

    /// Runs the tasks from `next` on in `threads` threads, this one included.
    fn run_parts<P: Send>(
        &self,
        tasks: &Tasks,
        next: usize,
        implies: Option<usize>,
        row: &Row,
        threads: usize,
        part: &Part<'_, P>,
    ) -> Result<Vec<P>> {
        let size = (tasks.len() - next).div_ceil(threads * PARTS_PER_THREAD);
        let (claimed, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
        let done: Mutex<Vec<(usize, Result<P>)>> = Mutex::new(Vec::new());
        let (graph, params, tuning, plan) = (self.env.graph, self.env.params, self.env.tuning, &self.plan);
        let budget = self.env.meter.budget;
        let work = || {
            let regexes = RegexCache::default(); // not shared: threads would wait for each other
            let meter = Meter::new(budget);
            let neighbours = Neighbours::default();
            let env = Env { graph, params, regexes: &regexes, tuning, meter: &meter, neighbours };
            let m = Matcher::with_plan(&env, Arc::clone(plan));
            let mut row = row.clone();
            while !failed.load(Ordering::Relaxed) {
                let i = claimed.fetch_add(1, Ordering::Relaxed);
                let from = next + i * size;
                if from >= tasks.len() {
                    break;
                }
                let range = from..(from + size).min(tasks.len());
                let result = NodeCheck::new(&env, &m.plan.pats[0].pat.start, &row).and_then(|check| {
                    part(&env, &mut |sink| m.run_tasks(tasks, range.clone(), &check, implies, &mut row, sink))
                });
                failed.fetch_or(result.is_err(), Ordering::Relaxed);
                done.lock().unwrap_or_else(|e| e.into_inner()).push((i, result));
            }
        };
        std::thread::scope(|s| {
            for _ in 1..threads {
                s.spawn(work);
            }
            work();
        });
        let mut done = done.into_inner().unwrap_or_else(|e| e.into_inner());
        // Parts are claimed in order, so the first error in result order is
        // always here, whichever thread failed first.
        done.sort_unstable_by_key(|(i, _)| *i);
        done.into_iter().map(|(_, r)| r).collect()
    }

    fn run_tasks(
        &self,
        tasks: &Tasks,
        range: std::ops::Range<usize>,
        check: &NodeCheck,
        implies: Option<usize>,
        row: &mut Row,
        out: &mut dyn Sink,
    ) -> Result<()> {
        let mut used = self.none_used();
        match tasks {
            Tasks::Starts(ids) => self.match_from(0, check, &ids[range], implies, row, &mut used, out),
            Tasks::Edges(edges) => {
                let (rp, np) = &self.plan.pats[0].pat.steps[0];
                let Some(st) = StepCtx::new(self.env, rp, np, row)? else { return Ok(()) };
                match rp.length {
                    Some(len) => self.expand_var(0, 0, &st, len, edges[range].to_vec(), row, &mut used, out),
                    None => self.expand_edges(0, 0, &st, &edges[range], row, &mut used, out),
                }
            }
        }
    }

    /// Whether `row` passes the conjuncts that use no variable of the pattern.
    fn admits(&self, row: &Row) -> Result<bool> {
        for c in &self.plan.pre {
            if !self.holds(&c.expr, row)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn holds(&self, e: &Expr, row: &Row) -> Result<bool> {
        match self.env.eval(e, row)? {
            Val::Bool(b) => Ok(b),
            Val::Null => Ok(false),
            other => Err(type_err(format!("WHERE expects a BOOLEAN, got {}", other.type_name()))),
        }
    }

    /// Binds `var` and runs the conjuncts it completes. `false` prunes the
    /// branch. The caller unbinds it with [`Row::truncate`].
    fn bind(&self, row: &mut Row, var: &Option<Name>, val: Val) -> Result<bool> {
        self.bind_known(row, var, val, None)
    }

    /// [`Matcher::bind`], skipping the conjunct `known` to hold for `val`.
    fn bind_known(&self, row: &mut Row, var: &Option<Name>, val: Val, known: Option<usize>) -> Result<bool> {
        let Some(v) = var else { return Ok(true) };
        if row.contains(v) {
            return Ok(true); // already bound: its conjuncts already ran
        }
        row.insert(v, val);
        for (i, c) in self.plan.conj.iter().enumerate() {
            if known != Some(i)
                && c.vars.contains(v)
                && c.vars.iter().all(|x| row.contains(x))
                && !self.holds(&c.expr, row)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // The functions below extend `row` while they search and leave it as they
    // found it (except after an error, which ends the query).

    fn match_patterns(&self, pi: usize, row: &mut Row, used: &mut Used, out: &mut dyn Sink) -> Result<()> {
        if pi == self.plan.pats.len() {
            return out.push(row);
        }
        let p = &self.plan.pats[pi].pat;
        if let Some(kind) = p.shortest {
            return self.match_shortest(pi, kind, row, used, out);
        }
        let check = NodeCheck::new(self.env, &p.start, row)?;
        if check.never() {
            return Ok(());
        }
        let starts = self.start_candidates(&p.start, p.steps.first().map(|(r, _)| r), row)?;
        self.match_from(pi, &check, &starts.ids, starts.implies, row, used, out)
    }

    /// Matches path `pi` from each of `ids`.
    #[allow(clippy::too_many_arguments)]
    fn match_from(
        &self,
        pi: usize,
        check: &NodeCheck,
        ids: &[NodeId],
        implies: Option<usize>,
        row: &mut Row,
        used: &mut Used,
        out: &mut dyn Sink,
    ) -> Result<()> {
        let start = &self.plan.pats[pi].pat.start;
        let bound = row.len();
        for &nid in ids {
            if out.full() {
                break;
            }
            self.env.meter.work(1)?;
            if !check.matches(self.env.graph, nid) {
                continue;
            }
            if self.bind_known(row, &start.variable, Val::Node(nid), implies)? {
                self.expand(pi, 0, nid, row, used, out)?;
            }
            row.truncate(bound);
        }
        Ok(())
    }

    /// Nodes the path starting at `np` may start from. `first` is the path's
    /// first relationship step, if any: when it is pinned or rarer than the
    /// node's label, candidates come from the relationships instead.
    fn start_candidates(&self, np: &NodePattern, first: Option<&RelPattern>, row: &Row) -> Result<Starts> {
        let g = self.env.graph;
        if let Some(v) = &np.variable {
            if let Some(bound) = row.get(v) {
                return match bound {
                    Val::Node(id) => Ok(vec![*id].into()),
                    Val::Null => Ok(vec![].into()),
                    other => Err(type_err(format!("variable `{v}` is a {}, expected a NODE", other.type_name()))),
                };
            }
            let ready = |h: &&Hint| &h.var == v && h.deps.iter().all(|d| row.contains(d));
            for h in self.plan.hints.iter().filter(ready) {
                if let Some(ids) = self.lookup(np, &h.lookup, row)? {
                    return Ok(Starts { ids, implies: h.implies });
                }
            }
        }
        if let Some(Expr::Map(entries)) = &np.properties {
            for (k, e) in entries {
                if let Some(ids) = self.lookup(np, &Lookup::Prop(k.clone(), e.clone()), row)? {
                    return Ok(ids.into());
                }
            }
        }
        if let Some(ids) = first.map(|rp| self.rel_by_id(rp, row)).transpose()?.flatten() {
            return Ok(ids.into());
        }
        let smallest = np.labels.iter().min_by_key(|l| g.label_count(l));
        let label_count = smallest.map_or(g.node_count(), |l| g.label_count(l));
        let typed_rel = first.filter(|rp| rp.length.is_none() && !rp.types.is_empty());
        let typed = typed_rel.map_or(usize::MAX, |rp| rp.types.iter().map(|t| g.rel_type_count(t)).sum());
        // a range must be clearly shorter than the scan: its ids are sorted
        if let Some(ids) = self.range_candidates(np, row, label_count.min(typed.saturating_mul(2)) / 2) {
            return Ok(ids.into());
        }
        if let Some(rp) = typed_rel {
            // collecting endpoints costs a lookup per relationship: only worth
            // it when the type is clearly rarer than the scan it replaces
            if typed.saturating_mul(2) < label_count {
                let rels = rp.types.iter().flat_map(|t| g.relationship_ids_with_type(t));
                return Ok(self.rel_endpoints(rp, rels).into());
            }
        }
        Ok(match smallest {
            Some(label) => g.node_ids_with_label(label).into(),
            None => g.node_ids().into(),
        })
    }

    /// Start candidates of a path whose first step `rp` is pinned to known
    /// relationships: a bound variable or an `id(r) = …` / `IN` lookup.
    /// `None` when `rp` is not pinned.
    fn rel_by_id(&self, rp: &RelPattern, row: &Row) -> Result<Option<Vec<NodeId>>> {
        let Some(v) = rp.variable.as_ref().filter(|_| rp.length.is_none()) else { return Ok(None) };
        if let Some(bound) = row.get(v) {
            return Ok(match bound {
                Val::Rel(r) => Some(self.rel_endpoints(rp, [*r])),
                _ => None, // the expansion reports the type error, or matches nothing
            });
        }
        let ready = |h: &&Hint| &h.var == v && h.deps.iter().all(|d| row.contains(d));
        for h in self.plan.hints.iter().filter(ready) {
            let ids = match &h.lookup {
                Lookup::Id(e) => match id_of(&self.env.eval(e, row)?) {
                    Some(id) => id.into_iter().collect::<Vec<_>>(),
                    None => continue,
                },
                Lookup::IdIn(e) => match self.env.eval(e, row)? {
                    Val::Null => Vec::new(),
                    Val::List(items) => match items.iter().map(id_of).collect::<Option<Vec<_>>>() {
                        Some(ids) => ids.into_iter().flatten().collect(),
                        None => continue,
                    },
                    _ => continue,
                },
                _ => continue,
            };
            return Ok(Some(self.rel_endpoints(rp, ids)));
        }
        Ok(None)
    }

    /// The nodes a path can start from when its first step is one of `rels`:
    /// the end of each relationship the step leaves from, in id order.
    fn rel_endpoints(&self, rp: &RelPattern, rels: impl IntoIterator<Item = RelId>) -> Vec<NodeId> {
        let g = self.env.graph;
        let mut out = Vec::new();
        for r in rels.into_iter().filter_map(|id| g.relationship(id)) {
            match rp.direction {
                Direction::Outgoing => out.push(r.start_node()),
                Direction::Incoming => out.push(r.end_node()),
                Direction::Both => out.extend([r.start_node(), r.end_node()]),
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Candidates from one lookup, or `None` when it cannot be used (no index,
    /// or a value of a type the index does not cover).
    fn lookup(&self, np: &NodePattern, lookup: &Lookup, row: &Row) -> Result<Option<Vec<NodeId>>> {
        let g = self.env.graph;
        let by_prop = |key: &str, v: Val| -> Option<Vec<NodeId>> {
            let v = v.into_property().ok()?;
            np.labels.iter().find_map(|l| g.nodes_by_property(l, key, &v))
        };
        Ok(match lookup {
            Lookup::Id(e) => {
                id_of(&self.env.eval(e, row)?).map(|id| id.filter(|id| g.node(*id).is_some()).into_iter().collect())
            }
            Lookup::IdIn(e) => match self.env.eval(e, row)? {
                Val::Null => Some(Vec::new()),
                Val::List(items) => {
                    let mut ids = Vec::with_capacity(items.len());
                    for item in items.iter() {
                        match id_of(item) {
                            Some(id) => ids.extend(id.filter(|id| g.node(*id).is_some())),
                            None => return Ok(None),
                        }
                    }
                    ids.sort_unstable();
                    ids.dedup();
                    Some(ids)
                }
                _ => None,
            },
            // ranges are only worth it when short: see `range_candidates`
            Lookup::Range { .. } | Lookup::Prefix(..) => None,
            Lookup::Prop(k, e) => {
                if !np.labels.iter().any(|l| g.has_index(l, k)) {
                    return Ok(None);
                }
                by_prop(k, self.env.eval(e, row)?)
            }
            Lookup::PropIn(k, e) => {
                if !np.labels.iter().any(|l| g.has_index(l, k)) {
                    return Ok(None);
                }
                match self.env.eval(e, row)? {
                    Val::Null => Some(Vec::new()),
                    Val::List(items) => {
                        let mut ids = Vec::new();
                        for item in items.iter() {
                            match by_prop(k, item.clone()) {
                                Some(found) => ids.extend(found),
                                None => return Ok(None),
                            }
                        }
                        ids.sort_unstable();
                        ids.dedup();
                        Some(ids)
                    }
                    _ => None,
                }
            }
        })
    }

    fn expand(
        &self,
        pi: usize,
        step: usize,
        cur: NodeId,
        row: &mut Row,
        used: &mut Used,
        out: &mut dyn Sink,
    ) -> Result<()> {
        if self.plan.count_from.is_some_and(|from| (pi, step) >= from) {
            return match self.ways(pi, step, cur, row)? {
                0 => Ok(()),
                n => out.push_many(row, n),
            };
        }
        let planned = &self.plan.pats[pi];
        let (p, clause) = (&planned.pat, planned.clause);
        let bound = row.len();
        if step == p.steps.len() {
            if let Some(written) = &planned.written {
                let path = self.assemble(written, row)?;
                if !self.bind(row, &written.name, path)? {
                    row.truncate(bound);
                    return Ok(());
                }
            }
            self.match_patterns(pi + 1, row, used, out)?;
            row.truncate(bound);
            return Ok(());
        }
        let (rp, np) = &p.steps[step];
        let Some(st) = StepCtx::new(self.env, rp, np, row)? else { return Ok(()) };
        if let Some(len) = rp.length {
            if self.plan.reach_only {
                return self.reach_nodes(&st, len, cur, row, out);
            }
            self.reach_var(pi, step, &st, len, cur, row, used, &[], out)?;
            let first = if len.max == Some(0) { Vec::new() } else { st.edges(self.env.graph, cur, &used[clause]) };
            return self.expand_var(pi, step, &st, len, first, row, used, out);
        }
        let edges = match st.bound_node {
            Some(Val::Node(end)) => st.edges_between(self.env.graph, cur, end, &used[clause]),
            _ => st.edges(self.env.graph, cur, &used[clause]),
        };
        self.expand_edges(pi, step, &st, &edges, row, used, out)
    }

    /// Takes each of `edges` as the relationship of a single-relationship step.
    #[allow(clippy::too_many_arguments)]
    fn expand_edges(
        &self,
        pi: usize,
        step: usize,
        st: &StepCtx<'_>,
        edges: &[(RelId, NodeId)],
        row: &mut Row,
        used: &mut Used,
        out: &mut dyn Sink,
    ) -> Result<()> {
        let bound = row.len();
        let planned = &self.plan.pats[pi];
        let clause = planned.clause;
        // after the last step the row is complete, and nobody reads `used`
        let last = pi + 1 == self.plan.pats.len() && step + 1 == planned.pat.steps.len() && planned.written.is_none();
        for &(rid, other) in edges {
            if out.full() {
                break;
            }
            self.env.meter.work(1)?;
            match &st.bound_rel {
                None => {}
                Some(Val::Rel(b)) if *b == rid => {}
                Some(Val::Rel(_) | Val::Null) => continue,
                Some(v) => return Err(type_err(format!("expected a RELATIONSHIP, got {}", v.type_name()))),
            }
            if !st.reached_ok(self.env.graph, other)? {
                continue;
            }
            if self.bind(row, &st.rel.variable, Val::Rel(rid))?
                && self.bind(row, &st.node.variable, Val::Node(other))?
            {
                if last {
                    out.push(row)?;
                } else {
                    used[clause].push(rid);
                    self.expand(pi, step + 1, other, row, used, out)?;
                    used[clause].pop();
                }
            }
            row.truncate(bound);
        }
        Ok(())
    }

    /// Depth-first expansion of a variable-length step through each of the
    /// relationships `first` of its start node. Paths can be as long as the
    /// graph, so the pending branches are kept in a `Vec`, not on the call stack.
    #[allow(clippy::too_many_arguments)]
    fn expand_var(
        &self,
        pi: usize,
        step: usize,
        st: &StepCtx<'_>,
        len: VarLength,
        first: Vec<(RelId, NodeId)>,
        row: &mut Row,
        used: &mut Used,
        out: &mut dyn Sink,
    ) -> Result<()> {
        let clause = self.plan.pats[pi].clause;
        // relationships taken so far, in traversal order
        let mut trail = Vec::new();
        // relationships to follow from the node at each depth of the current path
        let mut pending = vec![first.into_iter()];
        while let Some(edges) = pending.last_mut() {
            if out.full() {
                break; // the callers stop too, so `used` is not read again
            }
            if let Some((rid, other)) = edges.next() {
                self.env.meter.work(1)?;
                used[clause].push(rid);
                trail.push(rid);
                self.reach_var(pi, step, st, len, other, row, used, &trail, out)?;
                if len.max.is_none_or(|m| trail.len() < m as usize) {
                    pending.push(st.edges(self.env.graph, other, &used[clause]).into_iter());
                } else {
                    trail.pop();
                    used[clause].pop();
                }
            } else {
                pending.pop();
                // the first entry leaves the start node, which no relationship led to
                if trail.pop().is_some() {
                    used[clause].pop();
                }
            }
        }
        Ok(())
    }

    /// Breadth-first alternative to [`Matcher::expand_var`] that takes every
    /// node within reach of `start` once, nearest first. The number of paths
    /// can grow exponentially with their length; this visits each relationship
    /// at most twice.
    fn reach_nodes(
        &self,
        st: &StepCtx<'_>,
        len: VarLength,
        start: NodeId,
        row: &mut Row,
        out: &mut dyn Sink,
    ) -> Result<()> {
        let g = self.env.graph;
        let any = VarLength { min: 0, max: len.max };
        // whether `out` needs no more
        let mut take = |n: NodeId| {
            self.reach_var(0, 0, st, any, n, row, &mut [Vec::new()], &[], out)?;
            Ok::<_, MyGraphError>(out.full())
        };
        // The shortest way to any other node repeats no relationship, but going
        // back to the start could: undirected, over the one just followed. A
        // real cycle joins two branches of the search tree, so each node keeps
        // the relationship its branch leaves the start by, and its depth.
        let mut start_pending = len.min > 0;
        let mut branches = (start_pending && st.rel.direction == Direction::Both).then(IdMap::default);
        if !start_pending && take(start)? {
            return Ok(());
        }
        let mut seen = IdSet::default();
        seen.insert(start);
        let (mut level, mut next, mut edges) = (vec![start], Vec::new(), Vec::new());
        let mut depth = 0u32;
        while !level.is_empty() && len.max.is_none_or(|m| depth < m) {
            for &cur in &level {
                edges.clear();
                st.edges_into(g, cur, &[], st.rel.direction, &mut edges);
                self.env.meter.work(1)?;
                for &(rel, other) in &edges {
                    let new = seen.insert(other);
                    if new {
                        next.push(other);
                        if take(other)? {
                            return Ok(());
                        }
                    }
                    if !start_pending {
                        continue;
                    }
                    let closes = match &mut branches {
                        None => other == start,
                        Some(branches) => {
                            let (branch, _) = *branches.get(&cur).unwrap_or(&(rel, 0));
                            if new {
                                branches.insert(other, (branch, depth + 1));
                                false
                            } else if other == start {
                                cur == start || branch != rel
                            } else {
                                let (theirs, their_depth) = branches[&other];
                                theirs != branch && len.max.is_none_or(|m| depth + their_depth < m)
                            }
                        }
                    };
                    if closes {
                        start_pending = false;
                        if take(start)? {
                            return Ok(());
                        }
                    }
                }
            }
            std::mem::swap(&mut level, &mut next);
            next.clear();
            depth += 1;
        }
        Ok(())
    }

    /// Continues with the next step if the variable-length step may end at
    /// `cur`, reached through `trail`.
    #[allow(clippy::too_many_arguments)]
    fn reach_var(
        &self,
        pi: usize,
        step: usize,
        st: &StepCtx<'_>,
        len: VarLength,
        cur: NodeId,
        row: &mut Row,
        used: &mut Used,
        trail: &[RelId],
        out: &mut dyn Sink,
    ) -> Result<()> {
        if trail.len() < len.min as usize || !st.reached_ok(self.env.graph, cur)? {
            return Ok(());
        }
        let bound = row.len();
        if st.rel.variable.is_some() {
            let mut rels: Vec<Val> = trail.iter().map(|r| Val::Rel(*r)).collect();
            if self.plan.pats[pi].reversed {
                rels.reverse();
            }
            let list = Val::list(rels);
            if st.bound_rel.as_ref().is_some_and(|b| *b != list) {
                return Ok(());
            }
            if !self.bind(row, &st.rel.variable, list)? {
                row.truncate(bound);
                return Ok(());
            }
        }
        if self.bind(row, &st.node.variable, Val::Node(cur))? {
            self.expand(pi, step + 1, cur, row, used, out)?;
        }
        row.truncate(bound);
        Ok(())
    }

    /// Builds the value of a named path from the elements bound in `row`.
    fn assemble(&self, written: &PathPattern, row: &Row) -> Result<Val> {
        let g = self.env.graph;
        let get = |v: &Option<Name>| v.as_ref().and_then(|v| row.get(v)).cloned().unwrap_or(Val::Null);
        let Val::Node(first) = get(&written.start.variable) else {
            return Err(type_err("a path must start with a node"));
        };
        let (mut nodes, mut rels) = (vec![first], Vec::new());
        for (rp, np) in &written.steps {
            match get(&rp.variable) {
                Val::Rel(r) => {
                    rels.push(r);
                    let Val::Node(n) = get(&np.variable) else { return Err(type_err("a path node is not bound")) };
                    nodes.push(n);
                }
                Val::List(items) => {
                    for item in items.iter() {
                        let Val::Rel(r) = *item else { return Err(type_err("a path relationship is not bound")) };
                        let rel = g.relationship(r).ok_or_else(|| type_err("a path relationship has been deleted"))?;
                        let cur = *nodes.last().expect("starts with a node");
                        nodes.push(if rel.start_node() == cur { rel.end_node() } else { rel.start_node() });
                        rels.push(r);
                    }
                }
                other => {
                    return Err(type_err(format!("expected a RELATIONSHIP in the path, got {}", other.type_name())))
                }
            }
        }
        Ok(Val::path(nodes, rels))
    }

    /// `shortestPath((a)-[*..n]->(b))` / `allShortestPaths(...)`.
    fn match_shortest(
        &self,
        pi: usize,
        kind: Shortest,
        row: &mut Row,
        used: &mut Used,
        out: &mut dyn Sink,
    ) -> Result<()> {
        let g = self.env.graph;
        let (p, clause) = (&self.plan.pats[pi].pat, self.plan.pats[pi].clause);
        let (rp, end) = &p.steps[0];
        let len = rp.length.unwrap_or(VarLength { min: 1, max: Some(1) });
        let start_check = NodeCheck::new(self.env, &p.start, row)?;
        if start_check.never() {
            return Ok(());
        }
        let bound = row.len();
        let starts = self.start_candidates(&p.start, None, row)?;
        for s in starts.ids {
            if out.full() {
                break;
            }
            row.truncate(bound);
            if !start_check.matches(g, s) || !self.bind_known(row, &p.start.variable, Val::Node(s), starts.implies)? {
                continue;
            }
            let Some(st) = StepCtx::new(self.env, rp, end, row)? else { break };
            let with_start = row.len();
            let ends = self.start_candidates(end, None, row)?;
            for e in ends.ids {
                if out.full() {
                    break;
                }
                self.env.meter.work(1)?;
                row.truncate(with_start);
                if !st.node_ok(g, e)? || !self.bind_known(row, &end.variable, Val::Node(e), ends.implies)? {
                    continue;
                }
                let with_end = row.len();
                let (all, weight) = (kind == Shortest::All, p.weight.as_deref());
                for (nodes, rels) in st.paths_between(g, s, e, len, all, weight, &used[clause])? {
                    row.truncate(with_end);
                    let list = Val::list(rels.iter().map(|r| Val::Rel(*r)).collect());
                    if st.bound_rel.as_ref().is_some_and(|b| *b != list) {
                        continue;
                    }
                    if !self.bind(row, &rp.variable, list)?
                        || !self.bind(row, &p.name, Val::path(nodes, rels.clone()))?
                    {
                        continue;
                    }
                    if pi + 1 == self.plan.pats.len() {
                        out.push(row)?;
                        continue;
                    }
                    let before = used[clause].len();
                    used[clause].extend(&rels);
                    self.match_patterns(pi + 1, row, used, out)?;
                    used[clause].truncate(before);
                }
            }
        }
        row.truncate(bound);
        Ok(())
    }
}

/// Start candidates of a path.
struct Starts {
    ids: Vec<NodeId>,
    /// See [`Hint::implies`].
    implies: Option<usize>,
}

impl From<Vec<NodeId>> for Starts {
    fn from(ids: Vec<NodeId>) -> Self {
        Starts { ids, implies: None }
    }
}

/// What one relationship step needs, resolved once per row.
struct StepCtx<'a> {
    rel: &'a RelPattern,
    node: &'a NodePattern,
    /// Allowed relationship types; empty means any.
    types: Vec<u32>,
    rel_props: Option<Arc<BTreeMap<String, Val>>>,
    node_check: NodeCheck,
    bound_rel: Option<Val>,
    bound_node: Option<Val>,
    meter: &'a Meter<'a>,
}

impl<'a> StepCtx<'a> {
    /// `None` when nothing can match (an unknown type or label).
    fn new(env: &'a Env<'_>, rel: &'a RelPattern, node: &'a NodePattern, row: &Row) -> Result<Option<Self>> {
        let types: Vec<u32> = rel.types.iter().filter_map(|t| env.graph.rel_type_id(t)).collect();
        if !rel.types.is_empty() && types.is_empty() {
            return Ok(None);
        }
        let node_check = NodeCheck::new(env, node, row)?;
        if node_check.never() {
            return Ok(None);
        }
        Ok(Some(StepCtx {
            rel,
            node,
            types,
            rel_props: eval_props(env, &rel.properties, row)?,
            node_check,
            bound_rel: rel.variable.as_ref().and_then(|v| row.get(v)).cloned(),
            bound_node: node.variable.as_ref().and_then(|v| row.get(v)).cloned(),
            meter: env.meter,
        }))
    }

    /// Relationships of `cur` this step may follow (direction, type,
    /// properties, uniqueness), with the node at their other end.
    fn edges(&self, g: &Graph, cur: NodeId, used: &[RelId]) -> Vec<(RelId, NodeId)> {
        self.edges_towards(g, cur, used, self.rel.direction)
    }

    /// Like [`StepCtx::edges`], only those to node `end`. It looks at the
    /// shorter of the two adjacency lists; the order is the same.
    fn edges_between(&self, g: &Graph, cur: NodeId, end: NodeId, used: &[RelId]) -> Vec<(RelId, NodeId)> {
        let (Some(a), Some(b)) = (g.node(cur), g.node(end)) else { return Vec::new() };
        let (near, far, outgoing, incoming) = match b.degree() < a.degree() {
            true => (b, cur, b.incoming(), b.outgoing()),
            false => (a, end, a.outgoing(), a.incoming()),
        };
        self.meter.spend(near.degree());
        let ok = |a: &&Adjacent| {
            a.other() == far
                && (self.types.is_empty() || self.types.contains(&a.rel_type))
                && !used.contains(&a.rel())
                && self
                    .rel_props
                    .as_ref()
                    .is_none_or(|m| g.relationship(a.rel()).is_some_and(|r| props_equal(m, &r.properties)))
        };
        let dir = self.rel.direction;
        let outgoing = outgoing.iter().filter(|_| dir != Direction::Incoming);
        // a self-loop is already listed among the outgoing relationships
        let incoming = incoming.iter().filter(|_| dir == Direction::Incoming || (dir == Direction::Both && cur != end));
        let mut found = Vec::new();
        // `for_each` goes through each block in a tight loop; `collect` would not
        outgoing.chain(incoming).filter(ok).for_each(|a| found.push((a.rel(), end)));
        found
    }

    /// Like [`StepCtx::edges`], following `dir` instead of the pattern's direction.
    fn edges_towards(&self, g: &Graph, cur: NodeId, used: &[RelId], dir: Direction) -> Vec<(RelId, NodeId)> {
        let mut out = Vec::new();
        self.edges_into(g, cur, used, dir, &mut out);
        out
    }

    /// Like [`StepCtx::edges_towards`], appending to `out` (searches reuse one
    /// buffer instead of allocating per node).
    fn edges_into(&self, g: &Graph, cur: NodeId, used: &[RelId], dir: Direction, out: &mut Vec<(RelId, NodeId)>) {
        let Some(node) = g.node(cur) else { return };
        self.meter.spend(node.degree());
        let mut consider = |a: &Adjacent, outgoing: bool| {
            // a self-loop is already listed among the outgoing relationships
            if !outgoing && dir == Direction::Both && a.other() == cur {
                return;
            }
            if !self.types.is_empty() && !self.types.contains(&a.rel_type) {
                return;
            }
            if used.contains(&a.rel()) {
                return;
            }
            if let Some(m) = &self.rel_props {
                // only property filters need the relationship itself
                if !g.relationship(a.rel()).is_some_and(|r| props_equal(m, &r.properties)) {
                    return;
                }
            }
            out.push((a.rel(), a.other()));
        };
        if matches!(dir, Direction::Outgoing | Direction::Both) {
            node.outgoing().iter().for_each(|a| consider(a, true));
        }
        if matches!(dir, Direction::Incoming | Direction::Both) {
            node.incoming().iter().for_each(|a| consider(a, false));
        }
    }

    /// Whether `n` can be the step's end node: the node pattern matches and,
    /// if its variable is bound, it is that node.
    fn node_ok(&self, g: &Graph, n: NodeId) -> Result<bool> {
        match &self.bound_node {
            None => {}
            Some(Val::Node(b)) if *b == n => {}
            Some(Val::Node(_) | Val::Null) => return Ok(false),
            Some(v) => return Err(type_err(format!("expected a NODE, got {}", v.type_name()))),
        }
        Ok(self.node_check.matches(g, n))
    }

    /// [`StepCtx::node_ok`] for a node reached through an adjacency list (or
    /// the path's already checked start node), which is known to exist: a
    /// pattern without labels or properties then needs no lookup.
    fn reached_ok(&self, g: &Graph, n: NodeId) -> Result<bool> {
        if self.bound_node.is_none() && self.node_check.accepts_any() {
            return Ok(true);
        }
        self.node_ok(g, n)
    }

    /// Shortest paths from `s` to `e`: by total `weight` when given (one
    /// path), otherwise by number of relationships (one, or all when `all`).
    /// Answers come from the graph's path cache when the search is fully
    /// described by its key: no relationship property filter and no
    /// relationship excluded by other patterns of the MATCH.
    #[allow(clippy::too_many_arguments)]
    fn paths_between(
        &self,
        g: &Graph,
        s: NodeId,
        e: NodeId,
        len: VarLength,
        all: bool,
        weight: Option<&str>,
        used: &[RelId],
    ) -> Result<Vec<Path>> {
        let key = (used.is_empty() && self.rel_props.is_none()).then(|| {
            let mut types = self.types.clone();
            types.sort_unstable();
            types.dedup();
            PathKey {
                start: s,
                end: e,
                outgoing: matches!(self.rel.direction, Direction::Outgoing | Direction::Both),
                incoming: matches!(self.rel.direction, Direction::Incoming | Direction::Both),
                types,
                min: len.min,
                max: len.max,
                all,
                weight: weight.map(str::to_string),
            }
        });
        if let Some(hit) = key.as_ref().and_then(|k| g.cached_paths(k)) {
            return Ok(hit);
        }
        let found = match weight {
            Some(w) => self.lightest(g, s, e, len, w, used)?,
            None => self.shortest(g, s, e, len, all, used)?,
        };
        if let Some(k) = key {
            g.cache_paths(k, found.clone());
        }
        Ok(found)
    }

    /// Shortest paths from `s` to `e` by number of relationships: one, or
    /// all of them when `all`.
    fn shortest(
        &self,
        g: &Graph,
        s: NodeId,
        e: NodeId,
        len: VarLength,
        all: bool,
        used: &[RelId],
    ) -> Result<Vec<Path>> {
        if s == e {
            return Ok(if len.min == 0 { vec![(vec![s], Vec::new())] } else { Vec::new() });
        }
        let max = len.max.unwrap_or(u32::MAX);
        if all {
            let edges = |u, out: &mut Vec<_>| {
                self.edges_into(g, u, used, self.rel.direction, out);
                self.meter.work(1)
            };
            let found = |paths| self.meter.work(1).and_then(|()| self.meter.check_rows(paths));
            return paths::breadth_first(s, e, max, true, edges, found);
        }
        let dirs = [self.rel.direction, flip(self.rel.direction)];
        let found = paths::bidirectional_bfs(s, e, max, |u, backward, out| {
            self.edges_into(g, u, used, dirs[usize::from(backward)], out);
            self.meter.work(1)
        })?;
        Ok(found.into_iter().collect())
    }

    /// The path from `s` to `e` whose relationships have the smallest sum
    /// of the `weight` property. Every relationship the search follows must
    /// have a non-negative number there, otherwise the query fails.
    fn lightest(
        &self,
        g: &Graph,
        s: NodeId,
        e: NodeId,
        len: VarLength,
        weight: &str,
        used: &[RelId],
    ) -> Result<Vec<Path>> {
        if s == e {
            return Ok(if len.min == 0 { vec![(vec![s], Vec::new())] } else { Vec::new() });
        }
        let dirs = [self.rel.direction, flip(self.rel.direction)];
        let mut plain = Vec::new();
        let found = paths::bidirectional_dijkstra(s, e, |u, backward, out| {
            plain.clear();
            self.edges_into(g, u, used, dirs[usize::from(backward)], &mut plain);
            self.meter.work(1)?;
            for &(rid, v) in &plain {
                out.push((rid, v, rel_weight(g, rid, weight)?));
            }
            Ok(())
        })?;
        Ok(found.map(|(path, _cost)| path).into_iter().collect())
    }
}

/// The weight of relationship `rid` for a weighted shortest path: its `key`
/// property, which must be a non-negative number.
fn rel_weight(g: &Graph, rid: RelId, key: &str) -> Result<f64> {
    let value = g.relationship(rid).and_then(|r| r.properties.get(key));
    let w = match value {
        Some(Value::Integer(i)) => *i as f64,
        Some(Value::Float(f)) => *f,
        Some(other) => {
            return Err(type_err(format!(
                "shortestPath weight `{key}` of relationship {rid} must be a number, got {}",
                other.type_name()
            )))
        }
        None => return Err(type_err(format!("relationship {rid} has no shortestPath weight `{key}`"))),
    };
    if w.is_nan() || w < 0.0 || w.is_infinite() {
        return Err(type_err(format!(
            "shortestPath weight `{key}` of relationship {rid} must be non-negative, got {w}"
        )));
    }
    Ok(w)
}

fn eval_props(env: &Env<'_>, expr: &Option<Expr>, row: &Row) -> Result<Option<Arc<BTreeMap<String, Val>>>> {
    match expr {
        None => Ok(None),
        Some(e) => match env.eval(e, row)? {
            Val::Map(m) => Ok(Some(m)),
            _ => Err(type_err("pattern properties must be a MAP")),
        },
    }
}

/// Whether every expected entry equals the stored property (Cypher equality).
fn props_equal(expected: &BTreeMap<String, Val>, props: &Properties) -> bool {
    expected.iter().all(|(k, v)| {
        props.get(k).is_some_and(|actual| match (actual, v) {
            // fast paths that avoid converting the stored value
            (Value::String(a), Val::Str(b)) => a == b,
            (Value::Integer(a), Val::Int(b)) => a == b,
            (Value::Boolean(a), Val::Bool(b)) => a == b,
            _ => equals(&Val::from_value(actual), v) == Some(true),
        })
    })
}

/// A node pattern's labels and inline properties, resolved once per row
/// instead of once per candidate node.
struct NodeCheck {
    /// `None` when a required label does not exist: nothing can match.
    labels: Option<Vec<LabelId>>,
    props: Option<Arc<BTreeMap<String, Val>>>,
}

impl NodeCheck {
    fn new(env: &Env<'_>, np: &NodePattern, row: &Row) -> Result<Self> {
        let labels = np.labels.iter().map(|l| env.graph.label_id(l)).collect::<Option<Vec<_>>>();
        Ok(NodeCheck { labels, props: eval_props(env, &np.properties, row)? })
    }

    fn never(&self) -> bool {
        self.labels.is_none()
    }

    /// No labels and no properties: every existing node matches.
    fn accepts_any(&self) -> bool {
        self.labels.as_ref().is_some_and(Vec::is_empty) && self.props.is_none()
    }

    fn matches(&self, g: &Graph, nid: NodeId) -> bool {
        let Some(node) = g.node(nid) else { return false };
        let Some(labels) = &self.labels else { return false };
        labels.iter().all(|l| node.labels.contains(l))
            && self.props.as_ref().is_none_or(|m| props_equal(m, &node.properties))
    }
}
