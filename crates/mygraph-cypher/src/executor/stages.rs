//! `MATCH` and `OPTIONAL MATCH` clauses that follow each other.
//!
//! They are a list of [`Stage`]s, and the rows of each one are the input of the
//! next. A few rows are stored in between. When there are more than
//! [`MAX_STORED`], each row goes through all the other stages as soon as it is
//! found, so the memory does not grow with the rows, and a `LIMIT` stops every
//! stage. The rows and their order are the same either way.
//!
//! The order depends on the plans, so these cannot depend on which rows a
//! thread finds first. Up to [`MAX_STORED`] rows, a stage is planned with its
//! first input row. With more, the stages after it are planned without looking
//! at any (see [`Later::matcher`]), whether or not a thread had to pass rows on.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use mygraph_core::{Graph, Result};

use super::eval::{Env, Row, Val};
use super::matcher::{self, Match, Matcher, Plan, Rows, Sink};
use super::{as_match, joinable, Counted, Executor, Group, Groups, Output, Projected};
use crate::ast::*;
use crate::semantic::{search_depth, MAX_PATTERN_ELEMENTS};

/// How many rows a stage, or each part of it when it is split between threads,
/// stores before it passes them on. Few rows are better stored: the search of
/// each can then be split.
const MAX_STORED: usize = 256;

/// One `MATCH`, or several searched together, or one `OPTIONAL MATCH`.
pub(super) struct Stage<'q> {
    optional: bool,
    matches: Vec<Match<'q>>,
}

impl Stage<'_> {
    fn variables(&self) -> impl Iterator<Item = &Name> {
        self.matches.iter().flat_map(|(patterns, _)| *patterns).flat_map(|p| p.variables())
    }

    /// Binds the variables of an `OPTIONAL MATCH` that found nothing.
    fn bind_nulls(&self, row: &mut Row) {
        for v in self.variables() {
            if !row.contains(v) {
                row.insert(v, Val::Null);
            }
        }
    }
}

/// The stages at the start of `clauses`, which begin with a MATCH, and how many
/// clauses they take. `row` is an input row.
pub(super) fn split<'q>(clauses: &'q [Clause], row: Option<&Row>) -> (Vec<Stage<'q>>, usize) {
    let is_match = |i: usize| matches!(clauses.get(i), Some(Clause::Match { .. }));
    let mut stages: Vec<Stage<'q>> = Vec::with_capacity(1);
    let mut bound: HashSet<&Name> = HashSet::new();
    let (mut used, mut depth) = (0, 0);
    while let Some(Clause::Match { optional, .. }) = clauses.get(used) {
        let known = |v: &Name| row.is_some_and(|r| r.contains(v)) || bound.contains(v);
        let joined = if row.is_some() { joinable(&clauses[used..], &known) } else { 1 };
        let matches: Vec<Match<'q>> = clauses[used..used + joined].iter().filter_map(as_match).collect();
        // passing a row on recurses too
        depth += 2 + matches.iter().map(|(patterns, filter)| search_depth(patterns, *filter)).sum::<usize>();
        if used > 0 && depth > MAX_PATTERN_ELEMENTS {
            break;
        }
        used += joined;
        if is_match(used) {
            bound.extend(matches.iter().flat_map(|(patterns, _)| *patterns).flat_map(|p| p.variables()));
        }
        stages.push(Stage { optional: *optional, matches });
        if row.is_none() {
            break;
        }
    }
    (stages, used)
}

/// What the parts of a split search need to pass rows on.
struct Later<'q> {
    stages: &'q [Stage<'q>],
    /// The first input row of the first stage.
    sample: Row,
    next: Option<&'q Projection>,
    /// The plan of every stage but the first.
    plans: OnceLock<Vec<Arc<Plan>>>,
}

impl Later<'_> {
    /// Runs stage `at`, not the first. Planned without the values of the rows
    /// that reach it: only which variables they bind.
    fn matcher<'e, 'g>(&self, env: &'e Env<'g>, at: usize) -> Matcher<'e, 'g> {
        let plans = self.plans.get_or_init(|| {
            let mut sample = self.sample.clone();
            let mut plans = Vec::with_capacity(self.stages.len() - 1);
            for (i, stage) in self.stages.iter().enumerate() {
                if i > 0 {
                    plans.push(plan(env, stage, self.next_of(i), &sample).into_plan());
                }
                for v in stage.variables().filter(|v| !self.sample.contains(v)) {
                    // no estimate can be computed from an empty path
                    sample.insert(v, Val::path(Vec::new(), Vec::new()));
                }
            }
            plans
        });
        Matcher::with_plan(env, Arc::clone(&plans[at - 1]))
    }

    /// The projection right after stage `at`, if any.
    fn next_of(&self, at: usize) -> Option<&Projection> {
        self.next.filter(|_| at + 1 == self.stages.len())
    }
}

fn plan<'e, 'g>(env: &'e Env<'g>, stage: &Stage<'_>, next: Option<&Projection>, sample: &Row) -> Matcher<'e, 'g> {
    let matcher = Matcher::join(env, &stage.matches, sample);
    let matcher = match &stage.matches[..] {
        [(patterns, filter)] if matcher::only_reachability(patterns, *filter, next, sample) => matcher.reach_only(),
        _ => matcher,
    };
    matcher.counting(next, sample)
}

impl Executor<'_> {
    /// Sends to `out` the rows that `stages` give for `rows`. `next` is the
    /// projection that receives them, if any.
    pub(super) fn match_stages(
        &self,
        graph: &Graph,
        mut rows: Vec<Row>,
        stages: &[Stage<'_>],
        next: Option<&Projection>,
        mut out: Output<'_, '_, '_>,
    ) -> Result<()> {
        let env = self.env(graph);
        let (Some(first), Some((last, before))) = (rows.first(), stages.split_last()) else { return Ok(()) };
        let mut many = false;
        let mut matcher = None;
        if !before.is_empty() {
            let later = Later { stages, sample: first.clone(), next, plans: OnceLock::new() };
            // with a LIMIT, the first matches are enough
            let split = self.adaptive && !matches!(&out, Output::Rows(r) if r.max != usize::MAX);
            for (at, stage) in before.iter().enumerate() {
                let Some(sample) = rows.first() else { return Ok(()) };
                self.meter.next_clause();
                let matcher = if many { later.matcher(&env, at) } else { plan(&env, stage, None, sample) };
                let mut relay = Relay::new(&env, &later, at + 1, &mut out);
                for mut row in rows {
                    if relay.full() {
                        break;
                    }
                    if relay.search(&matcher, &row, split)? == 0 && stage.optional {
                        stage.bind_nulls(&mut row);
                        relay.push(&row)?;
                    }
                }
                if relay.links.is_some() {
                    return Ok(()); // every row went through all the stages
                }
                rows = relay.rows;
                many |= rows.len() > MAX_STORED;
            }
            self.meter.next_clause();
            if many {
                matcher = Some(later.matcher(&env, before.len()));
            }
        }
        let Some(sample) = rows.first() else { return Ok(()) };
        let matcher = matcher.unwrap_or_else(|| plan(&env, last, next, sample));
        for mut row in rows {
            if out.sink().full() {
                break;
            }
            if out.matches(&matcher, &row, self.adaptive)? == 0 && last.optional {
                last.bind_nulls(&mut row);
                out.sink().push(&row)?;
            }
        }
        Ok(())
    }
}

/// A stage ready to run, in one thread.
struct Link<'r, 'e, 'g> {
    stage: &'r Stage<'r>,
    matcher: Matcher<'e, 'g>,
}

/// Sends to `out` what `links`, one after another, give for `row`.
fn pass(links: &[Link<'_, '_, '_>], row: &Row, out: &mut dyn Sink) -> Result<()> {
    let Some((link, rest)) = links.split_first() else { return out.push(row) };
    let mut row = row.visible_to_extend();
    let mut found = Counted { out: &mut Pass { links: rest, out }, rows: 0 };
    link.matcher.run_in(&mut row, &mut found)?;
    if found.rows == 0 && link.stage.optional && !out.full() {
        link.stage.bind_nulls(&mut row);
        pass(rest, &row, out)?;
    }
    Ok(())
}

struct Pass<'s, 'r, 'e, 'g> {
    links: &'s [Link<'r, 'e, 'g>],
    out: &'s mut dyn Sink,
}

impl Sink for Pass<'_, '_, '_, '_> {
    fn push(&mut self, row: &Row) -> Result<()> {
        pass(self.links, row, self.out)
    }

    fn push_many(&mut self, row: &Row, n: i64) -> Result<()> {
        // only the last stage counts
        self.out.push_many(row, n)
    }

    fn full(&self) -> bool {
        self.out.full()
    }
}

/// Receives the rows of a stage: stores the first ones, and passes all of them
/// through the stages from `at` on when they are too many.
struct Relay<'r, 'e, 'g, 'o, 'oe, 'og> {
    env: &'e Env<'g>,
    later: &'r Later<'r>,
    at: usize,
    rows: Vec<Row>,
    /// Set once rows are passed on; `rows` is then empty.
    links: Option<Vec<Link<'r, 'e, 'g>>>,
    out: &'r mut Output<'o, 'oe, 'og>,
}

/// What a part of a split search found.
struct Part {
    count: usize,
    /// The rows it stored, or if there were too many, what the stages gave.
    stored: Vec<Row>,
    passed: Option<Passed>,
}

enum Passed {
    Rows(Vec<Row>),
    Groups(Vec<Group>),
}

impl<'r, 'e, 'g, 'o, 'oe, 'og> Relay<'r, 'e, 'g, 'o, 'oe, 'og> {
    fn new(env: &'e Env<'g>, later: &'r Later<'r>, at: usize, out: &'r mut Output<'o, 'oe, 'og>) -> Self {
        Relay { env, later, at, rows: Vec::new(), links: None, out }
    }

    /// Passes on the rows stored and, from now on, every other.
    fn pass_on(&mut self) -> Result<()> {
        let (env, later, at) = (self.env, self.later, self.at);
        let links = self.links.get_or_insert_with(|| {
            let stages = later.stages.iter().enumerate().skip(at);
            stages.map(|(i, stage)| Link { stage, matcher: later.matcher(env, i) }).collect()
        });
        for row in std::mem::take(&mut self.rows) {
            pass(links, &row, self.out.sink())?;
        }
        Ok(())
    }

    /// Receives the matches of `row` and returns how many there are.
    fn search(&mut self, matcher: &Matcher<'_, '_>, row: &Row, split: bool) -> Result<usize> {
        if !split {
            let mut counted = Counted { out: self, rows: 0 };
            matcher.run(row, &mut counted)?;
            return Ok(counted.rows);
        }
        let (later, at) = (self.later, self.at);
        let projected: Option<Arc<Projected>> = match &self.out {
            Output::Rows(_) => None,
            Output::Groups(g) => Some(Arc::clone(&g.projected)),
        };
        let mut counted = Counted { out: self, rows: 0 };
        let parts = matcher.run_split(row, &mut counted, &|env, search| match &projected {
            None => {
                let mut rows = Rows { rows: Vec::new(), max: usize::MAX, meter: env.meter };
                let (count, stored, passed) = run_part(env, later, at, Output::Rows(&mut rows), search)?;
                Ok(Part { count, stored, passed: passed.then_some(Passed::Rows(rows.rows)) })
            }
            Some(projected) => {
                let mut groups = Groups::new(env, Arc::clone(projected));
                groups.partial = true;
                let (count, stored, passed) = run_part(env, later, at, Output::Groups(&mut groups), search)?;
                Ok(Part { count, stored, passed: passed.then_some(Passed::Groups(groups.groups)) })
            }
        })?;
        let mut count = counted.rows;
        for part in parts {
            count += part.count;
            self.rows.extend(part.stored);
            if part.passed.is_some() || self.links.is_some() {
                self.pass_on()?;
            }
            match (part.passed, &mut *self.out) {
                (Some(Passed::Rows(rows)), Output::Rows(out)) => out.rows.extend(rows),
                (Some(Passed::Groups(groups)), Output::Groups(out)) => out.absorb(groups)?,
                _ => {}
            }
        }
        Ok(count)
    }
}

/// Runs `search`, a part of a stage. Returns how many rows it found, those that
/// are stored, and whether they were passed on to `out` instead.
fn run_part(
    env: &Env<'_>,
    later: &Later<'_>,
    at: usize,
    mut out: Output<'_, '_, '_>,
    search: &mut dyn FnMut(&mut dyn Sink) -> Result<()>,
) -> Result<(usize, Vec<Row>, bool)> {
    let mut relay = Relay::new(env, later, at, &mut out);
    let mut counted = Counted { out: &mut relay, rows: 0 };
    search(&mut counted)?;
    let count = counted.rows;
    Ok((count, relay.rows, relay.links.is_some()))
}

impl Sink for Relay<'_, '_, '_, '_, '_, '_> {
    fn push(&mut self, row: &Row) -> Result<()> {
        if self.links.is_none() && self.rows.len() < MAX_STORED {
            self.rows.push(row.visible());
            return Ok(());
        }
        if self.links.is_none() {
            self.pass_on()?;
        }
        match &self.links {
            Some(links) => pass(links, row, self.out.sink()),
            None => Ok(()),
        }
    }

    fn full(&self) -> bool {
        self.links.is_some() && self.out.full()
    }
}
