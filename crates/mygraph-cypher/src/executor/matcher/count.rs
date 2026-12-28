//! Counting matches without visiting each of them.
//!
//! When only `count(*)` uses the last steps of a search, what matters of them
//! is how many ways there are to complete it. If that depends only on the node
//! where the steps start, it is computed once per node: the sum, over its
//! relationships, of the ways to go on from the node at the other end. A chain
//! of steps then takes time in proportion to the relationships it can follow,
//! not to the number of matches, which grows with the product of the degrees.

use std::cell::RefCell;
use std::sync::Arc;

use super::*;

/// Nodes remembered at most by each thread of a search: some 32 MiB. Beyond
/// that, the ways from other nodes are computed each time.
const MAX_REMEMBERED: usize = 1 << 20;

/// The steps of a path that are counted, ready to follow. `None` when nothing
/// can match them.
type Steps = Option<Vec<Step>>;

struct Step {
    /// Empty means any.
    types: Vec<u32>,
    direction: Direction,
    rel_props: Option<Arc<BTreeMap<String, Val>>>,
    end: NodeCheck,
    /// Ways to complete the path, by the node this step leaves.
    ways: IdMap<NodeId, i64>,
}

/// What a thread knows about the counted steps. Nothing in them depends on the
/// row, so it holds for the whole query.
#[derive(Default)]
pub(super) struct Counter(RefCell<Option<Paths>>);

struct Paths {
    /// For each path from the first counted one: the check of its start node
    /// and its counted steps.
    paths: Vec<(NodeCheck, Steps)>,
    remembered: usize,
}

/// Whether `next` only wants to know how many rows there are, in total or in
/// groups. Then, the variables that it does use.
fn used_by_count(next: &Projection) -> Option<HashSet<Name>> {
    let mut counts = false;
    let mut others = next.star;
    let exprs = || next.items.iter().map(|i| &i.expr).chain(next.order_by.iter().map(|o| &o.expr));
    for e in exprs() {
        e.walk(&mut |x| match x {
            Expr::CountStar => counts = true,
            Expr::FunctionCall { name, .. } => others |= is_aggregate_function(name),
            _ => {}
        });
    }
    (counts && !others).then(|| exprs().flat_map(expr_vars).collect())
}

/// Whether two steps could follow the same relationship.
fn may_repeat(a: &RelPattern, b: &RelPattern) -> bool {
    a.types.is_empty() || b.types.is_empty() || a.types.iter().any(|t| b.types.contains(t))
}

impl Plan {
    /// Where the steps that can be counted start: a path and a step. From there
    /// on, the search binds no variable that is used later or that a condition
    /// needs, and no relationship that another step could have used.
    fn countable_from(&self, next: &Projection, sample: &Row) -> Option<(usize, usize)> {
        let mut needed = used_by_count(next)?;
        if self.reach_only {
            return None;
        }
        needed.extend(self.conj.iter().flat_map(|c| c.vars.iter().cloned()));
        let constant = |e: &Option<Expr>| e.as_ref().is_none_or(|e| expr_vars(e).is_empty());
        let binds = |pat: &PathPattern, steps: usize, v: &Name| {
            let is = |x: &Option<Name>| x.as_ref() == Some(v);
            is(&pat.start.variable) || pat.steps[..steps].iter().any(|(r, n)| is(&r.variable) || is(&n.variable))
        };
        let bound_before_path = |v: &Name, p: usize| {
            sample.contains(v) || self.pats[..p].iter().any(|q| binds(&q.pat, q.pat.steps.len(), v))
        };
        let mut from = None;
        for (p, planned) in self.pats.iter().enumerate().rev() {
            let pat = &planned.pat;
            if pat.shortest.is_some() || planned.written.is_some() {
                break;
            }
            for (s, (rel, node)) in pat.steps.iter().enumerate().rev() {
                let mut vars = [&rel.variable, &node.variable].into_iter().flatten();
                let mut others = (self.pats.iter().enumerate())
                    .filter(|(_, q)| q.clause == planned.clause)
                    .flat_map(|(i, q)| q.pat.steps.iter().enumerate().map(move |(j, (r, _))| ((i, j), r)));
                // a variable that is bound already is a condition too
                if rel.length.is_some()
                    || !constant(&rel.properties)
                    || !constant(&node.properties)
                    || vars.any(|v| needed.contains(v) || bound_before_path(v, p) || binds(pat, s, v))
                    || (rel.variable.is_some() && rel.variable == node.variable)
                    || others.any(|(at, r)| at != (p, s) && may_repeat(rel, r))
                {
                    return from;
                }
                from = Some((p, s));
            }
            // the paths before can be counted too if this one starts at a node
            // that they do not have to bind for it
            match &pat.start.variable {
                Some(v) if constant(&pat.start.properties) && bound_before_path(v, p) => needed.insert(v.clone()),
                _ => return from,
            };
        }
        from
    }
}

impl Matcher<'_, '_> {
    /// Counts the last steps instead of searching them, where `next`, the
    /// projection that receives the rows, allows it. `sample` is the row that
    /// the search was planned with.
    pub fn counting(mut self, next: Option<&Projection>, sample: &Row) -> Self {
        let from = next.and_then(|next| self.plan.countable_from(next, sample));
        if from.is_some() {
            Arc::get_mut(&mut self.plan).expect("not shared yet").count_from = from;
        }
        self
    }

    /// How many ways there are to complete the search from node `cur`, reached
    /// by the first `step` steps of path `pi`, both in the counted part.
    pub(super) fn ways(&self, pi: usize, step: usize, cur: NodeId, row: &Row) -> Result<i64> {
        let (first, _) = self.plan.count_from.expect("only called when counting");
        let mut counter = self.counter.0.borrow_mut();
        let Paths { paths, remembered } = match &mut *counter {
            Some(paths) => paths,
            empty => empty.insert(Paths { paths: self.counted_paths(first)?, remembered: 0 }),
        };
        let mut ways = match &mut paths[pi - first].1 {
            Some(steps) => self.ways_along(&mut steps[step..], cur, remembered)?,
            None => 0,
        };
        for (p, (start, steps)) in paths.iter_mut().enumerate().skip(pi - first + 1) {
            if ways == 0 {
                break;
            }
            let v = self.plan.pats[first + p].pat.start.variable.as_ref().expect("checked by countable_from");
            let id = match row.get(v) {
                Some(Val::Node(id)) => *id,
                None | Some(Val::Null) => return Ok(0),
                Some(other) => {
                    return Err(type_err(format!("variable `{v}` is a {}, expected a NODE", other.type_name())))
                }
            };
            ways = match steps {
                Some(steps) if start.matches(self.env.graph, id) => {
                    ways.checked_mul(self.ways_along(steps, id, remembered)?).ok_or_else(too_many)?
                }
                _ => 0,
            };
        }
        Ok(ways)
    }

    fn counted_paths(&self, first: usize) -> Result<Vec<(NodeCheck, Steps)>> {
        let env = self.env;
        let row = Row::new(); // the properties are constant
        let step = |(rel, node): &(RelPattern, NodePattern)| {
            let Some(ctx) = StepCtx::new(env, rel, node, &row)? else { return Ok(None) };
            let StepCtx { types, rel_props, node_check, .. } = ctx;
            Ok(Some(Step { types, direction: rel.direction, rel_props, end: node_check, ways: IdMap::default() }))
        };
        let path = |p: &Planned| {
            let steps = p.pat.steps.iter().map(step).collect::<Result<Option<Vec<_>>>>()?;
            Ok::<_, MyGraphError>((NodeCheck::new(env, &p.pat.start, &row)?, steps))
        };
        // the steps of the first path before the counted ones can use the row
        let (_, from) = self.plan.count_from.expect("only called when counting");
        let mut paths = Vec::new();
        for (i, p) in self.plan.pats[first..].iter().enumerate() {
            if i > 0 || from == 0 {
                paths.push(path(p)?);
                continue;
            }
            let any = || Step {
                types: Vec::new(),
                direction: Direction::Both,
                rel_props: None,
                end: NodeCheck { labels: None, props: None },
                ways: IdMap::default(),
            };
            let counted = p.pat.steps[from..].iter().map(step).collect::<Result<Option<Vec<_>>>>()?;
            let steps = counted.map(|steps| (0..from).map(|_| any()).chain(steps).collect());
            paths.push((NodeCheck { labels: None, props: None }, steps));
        }
        Ok(paths)
    }

    fn ways_along(&self, steps: &mut [Step], cur: NodeId, remembered: &mut usize) -> Result<i64> {
        let Some((step, rest)) = steps.split_first_mut() else { return Ok(1) };
        if let Some(ways) = step.ways.get(&cur) {
            return Ok(*ways);
        }
        let g = self.env.graph;
        let Some(node) = g.node(cur) else { return Ok(0) };
        self.env.meter.work(1 + node.degree())?;
        let free = rest.is_empty() && step.end.accepts_any();
        let mut ways = 0_i64;
        let mut follow = |a: &Adjacent| {
            if !step.types.is_empty() && !step.types.contains(&a.rel_type) {
                return Ok(());
            }
            if let Some(m) = &step.rel_props {
                if !g.relationship(a.rel()).is_some_and(|r| props_equal(m, &r.properties)) {
                    return Ok(());
                }
            }
            if free {
                ways += 1;
            } else if step.end.matches(g, a.other()) {
                let more = self.ways_along(rest, a.other(), remembered)?;
                ways = ways.checked_add(more).ok_or_else(too_many)?;
            }
            Ok::<_, MyGraphError>(())
        };
        if step.direction != Direction::Incoming {
            node.outgoing().iter().try_for_each(&mut follow)?;
        }
        if step.direction != Direction::Outgoing {
            // a self-loop is already among the outgoing relationships
            let both = step.direction == Direction::Both;
            node.incoming().iter().filter(|a| !both || a.other() != cur).try_for_each(&mut follow)?;
        }
        if *remembered < MAX_REMEMBERED {
            *remembered += 1;
            step.ways.insert(cur, ways);
        }
        Ok(ways)
    }
}

pub(crate) fn too_many() -> MyGraphError {
    MyGraphError::Execution("integer overflow: too many matches to count".into())
}
