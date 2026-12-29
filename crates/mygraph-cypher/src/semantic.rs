//! Static checks run before execution: variable scoping and clause rules.

use std::collections::HashSet;

use mygraph_core::{MyGraphError, Result};

use crate::ast::*;

/// Most paths plus relationships in the patterns of one `MATCH` or `MERGE`.
/// Matching recurses once for each, and running out of stack aborts the process.
pub const MAX_PATTERN_ELEMENTS: usize = 300;

/// How deep a search for `patterns` recurses, at most. The patterns in `filter`
/// are matched one at a time, in the middle of the search.
pub(crate) fn search_depth(patterns: &[PathPattern], filter: Option<&Expr>) -> usize {
    let mut largest = 0;
    if let Some(f) = filter {
        f.walk(&mut |e| {
            if let Expr::Pattern(p) = e {
                largest = largest.max(p.elements());
            }
        });
    }
    patterns.iter().map(PathPattern::elements).sum::<usize>() + largest
}

/// Checks the size of patterns that are matched against the graph.
fn check_pattern_size(patterns: &[PathPattern], filter: Option<&Expr>) -> Result<()> {
    let elements = search_depth(patterns, filter);
    if elements > MAX_PATTERN_ELEMENTS {
        return Err(MyGraphError::Semantic(format!(
            "the pattern has {elements} paths and relationships, more than the {MAX_PATTERN_ELEMENTS} supported; \
             split it into several clauses"
        )));
    }
    Ok(())
}

pub fn check_query(q: &Query) -> Result<()> {
    let mut first_columns: Option<Vec<Name>> = None;
    for (i, part) in q.parts.iter().enumerate() {
        let columns = check_single(part)?;
        if q.parts.len() > 1 {
            if let Some(cols) = columns {
                match &first_columns {
                    Some(first) if *first != cols => return Err(union_columns_error(first, &cols)),
                    None if i == 0 => first_columns = Some(cols),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn union_columns_error<S: AsRef<str>>(first: &[S], other: &[S]) -> MyGraphError {
    let join = |names: &[S]| names.iter().map(S::as_ref).collect::<Vec<_>>().join(", ");
    MyGraphError::Semantic(format!(
        "all parts of a UNION must return the same columns in the same order: [{}] vs [{}]",
        join(first),
        join(other)
    ))
}

/// Checks one part of a query. Returns its column names when they are known
/// statically (a final RETURN without `*`).
fn check_single(q: &SingleQuery) -> Result<Option<Vec<Name>>> {
    let mut scope: HashSet<Name> = HashSet::new();
    let mut columns = None;
    for clause in &q.clauses {
        match clause {
            Clause::Match { patterns, filter, .. } => {
                check_pattern_size(patterns, filter.as_ref())?;
                for p in patterns {
                    for v in p.variables() {
                        scope.insert(v.clone());
                    }
                }
                check_patterns(patterns, &scope)?;
                if let Some(f) = filter {
                    check_filter(f, &scope)?;
                }
            }
            Clause::Create { patterns } => {
                for p in patterns {
                    if p.name.is_some() || p.shortest.is_some() {
                        return Err(MyGraphError::Semantic(
                            "named paths and shortestPath are not supported in CREATE".into(),
                        ));
                    }
                    for (r, _) in &p.steps {
                        if r.length.is_some() {
                            return Err(MyGraphError::Semantic(
                                "variable-length relationships cannot be created".into(),
                            ));
                        }
                        if let Some(v) = &r.variable {
                            if scope.contains(v) {
                                return Err(MyGraphError::Semantic(format!(
                                    "variable `{v}` is already declared; CREATE needs a new relationship variable"
                                )));
                            }
                        }
                        if r.types.len() != 1 {
                            return Err(MyGraphError::Semantic(
                                "exactly one relationship type must be given in CREATE".into(),
                            ));
                        }
                        if r.direction == Direction::Both {
                            return Err(MyGraphError::Semantic("only directed relationships can be created".into()));
                        }
                    }
                    for v in p.variables() {
                        scope.insert(v.clone());
                    }
                }
                check_patterns(patterns, &scope)?;
            }
            Clause::Merge { pattern, on_create, on_match } => {
                check_pattern_size(std::slice::from_ref(pattern), None)?;
                check_merge_pattern(pattern, &scope)?;
                check_patterns(std::slice::from_ref(pattern), &scope)?;
                for v in pattern.variables() {
                    scope.insert(v.clone());
                }
                check_set_items(on_create, &scope)?;
                check_set_items(on_match, &scope)?;
            }
            Clause::Set { items } => check_set_items(items, &scope)?,
            Clause::Call { procedure, args, yields, columns, filter } => {
                for a in args {
                    check_expr(a, &scope, false)?;
                }
                check_call(procedure, args.len(), yields.as_deref(), columns)?;
                for v in columns {
                    if !scope.insert(v.clone()) {
                        return Err(MyGraphError::Semantic(format!(
                            "variable `{v}` is already declared; rename it with `YIELD … AS`"
                        )));
                    }
                }
                if let Some(f) = filter {
                    check_filter(f, &scope)?;
                }
            }
            Clause::Remove { items } => {
                for item in items {
                    match item {
                        RemoveItem::Property { variable, .. } | RemoveItem::Labels { variable, .. } => {
                            check_var(variable, &scope)?
                        }
                    }
                }
            }
            Clause::Delete { exprs, .. } => {
                for e in exprs {
                    check_expr(e, &scope, false)?;
                }
            }
            Clause::Unwind { expr, variable } => {
                check_expr(expr, &scope, false)?;
                scope.insert(variable.clone());
            }
            Clause::With { projection, filter } => {
                scope = check_projection(projection, &scope)?;
                if let Some(f) = filter {
                    check_filter(f, &scope)?;
                }
            }
            Clause::Return(projection) => {
                check_projection(projection, &scope)?;
                if !projection.star {
                    columns = Some(projection.items.iter().map(|i| i.name.clone()).collect());
                }
            }
        }
    }
    Ok(columns)
}

/// Checks that the procedure of a `CALL` exists, its arity and the `YIELD` names.
fn check_call(
    procedure: &str,
    nargs: usize,
    yields: Option<&[(String, Option<Name>)]>,
    columns: &[Name],
) -> Result<()> {
    let p = crate::executor::procedure(procedure)
        .ok_or_else(|| MyGraphError::Semantic(format!("there is no procedure `{procedure}`")))?;
    if nargs != p.arity {
        return Err(MyGraphError::Semantic(format!(
            "procedure `{}` expects {} argument(s), got {nargs}",
            p.name, p.arity
        )));
    }
    for (i, (name, _)) in yields.unwrap_or_default().iter().enumerate() {
        if !p.outputs.contains(&name.as_str()) {
            return Err(MyGraphError::Semantic(format!(
                "procedure `{}` has no output `{name}`; it yields {}",
                p.name,
                p.outputs.join(", ")
            )));
        }
        if columns[..i].contains(&columns[i]) {
            return Err(MyGraphError::Semantic(format!("`{}` is yielded twice", columns[i])));
        }
    }
    Ok(())
}

fn check_set_items(items: &[SetItem], scope: &HashSet<Name>) -> Result<()> {
    for item in items {
        match item {
            SetItem::Property { variable, value, .. }
            | SetItem::Replace { variable, value }
            | SetItem::Merge { variable, value } => {
                check_var(variable, scope)?;
                check_expr(value, scope, false)?;
            }
            SetItem::Labels { variable, .. } => check_var(variable, scope)?,
        }
    }
    Ok(())
}

fn check_merge_pattern(p: &PathPattern, scope: &HashSet<Name>) -> Result<()> {
    let err = |m: String| Err(MyGraphError::Semantic(m));
    if p.name.is_some() || p.shortest.is_some() {
        return err("named paths and shortestPath are not supported in MERGE".into());
    }
    let nodes = std::iter::once(&p.start).chain(p.steps.iter().map(|(_, n)| n));
    for n in nodes {
        if let Some(v) = n.variable.as_ref().filter(|v| scope.contains(*v)) {
            if !n.labels.is_empty() || n.properties.is_some() {
                return err(format!(
                    "variable `{v}` is already declared; it cannot be merged again with labels or properties"
                ));
            }
        }
    }
    if p.steps.is_empty() && p.start.variable.as_ref().is_some_and(|v| scope.contains(v)) {
        return err("MERGE needs a new node or relationship; every variable in the pattern is already bound".into());
    }
    for (r, _) in &p.steps {
        if r.length.is_some() {
            return err("variable-length relationships cannot be merged".into());
        }
        if let Some(v) = r.variable.as_ref().filter(|v| scope.contains(*v)) {
            return err(format!("variable `{v}` is already declared; MERGE needs a new relationship variable"));
        }
        if r.types.len() != 1 {
            return err("exactly one relationship type must be given in MERGE".into());
        }
    }
    Ok(())
}

fn check_var(v: &Name, scope: &HashSet<Name>) -> Result<()> {
    if scope.contains(v) {
        Ok(())
    } else {
        Err(MyGraphError::Semantic(format!("variable `{v}` is not defined")))
    }
}

fn check_patterns(patterns: &[PathPattern], scope: &HashSet<Name>) -> Result<()> {
    for p in patterns {
        for e in p.properties() {
            check_expr(e, scope, false)?;
        }
    }
    Ok(())
}

/// Returns the scope visible after the projection.
fn check_projection(p: &Projection, scope: &HashSet<Name>) -> Result<HashSet<Name>> {
    let mut out: HashSet<Name> = if p.star { scope.clone() } else { HashSet::new() };
    let mut seen = HashSet::new();
    for item in &p.items {
        check_expr(&item.expr, scope, true)?;
        if !seen.insert(item.name.clone()) {
            return Err(MyGraphError::Semantic(format!("duplicate column name `{}`", item.name)));
        }
        out.insert(item.name.clone());
    }
    if p.star && scope.is_empty() {
        return Err(MyGraphError::Semantic("`*` is not allowed when there are no variables in scope".into()));
    }
    let sort_scope: HashSet<Name> = scope.union(&out).cloned().collect();
    for s in &p.order_by {
        check_expr(&s.expr, &sort_scope, true)?;
    }
    for e in p.skip.iter().chain(p.limit.iter()) {
        check_expr(e, &HashSet::new(), false)?;
    }
    Ok(out)
}

/// Checks a `WHERE` condition, the only place for patterns in expressions.
fn check_filter(e: &Expr, scope: &HashSet<Name>) -> Result<()> {
    check(e, scope, false, true)
}

fn check_expr(e: &Expr, scope: &HashSet<Name>, aggregates_allowed: bool) -> Result<()> {
    check(e, scope, aggregates_allowed, false)
}

fn check_condition_pattern(p: &PathPattern, scope: &HashSet<Name>) -> Result<()> {
    if let Some(v) = p.variables().into_iter().find(|v| !scope.contains(*v)) {
        return Err(MyGraphError::Semantic(format!(
            "variable `{v}` is not defined; a pattern in WHERE cannot introduce variables"
        )));
    }
    check_pattern_size(std::slice::from_ref(p), None)?;
    check_patterns(std::slice::from_ref(p), scope)
}

/// Checks the condition or the result of a list comprehension, which run once
/// per item. Their variables are checked with the rest of the expression.
fn check_comprehension_part(e: &Expr) -> Result<()> {
    if e.contains_aggregate() {
        return Err(MyGraphError::Semantic(
            "aggregate functions cannot be used for each item of a list comprehension, only in its list".into(),
        ));
    }
    let mut has_pattern = false;
    e.walk(&mut |x| has_pattern |= matches!(x, Expr::Pattern(_)));
    if has_pattern {
        return Err(MyGraphError::Semantic("a pattern cannot be a condition inside a list comprehension".into()));
    }
    Ok(())
}

fn check(e: &Expr, scope: &HashSet<Name>, aggregates_allowed: bool, patterns_allowed: bool) -> Result<()> {
    let mut err = None;
    e.walk(&mut |sub| {
        if err.is_some() {
            return;
        }
        match sub {
            Expr::Pattern(_) if !patterns_allowed => {
                err = Some(MyGraphError::Semantic("a pattern can only be a condition in WHERE".into()));
            }
            Expr::Pattern(p) => err = check_condition_pattern(p, scope).err(),
            Expr::Variable(v) if !scope.contains(v) => {
                err = Some(MyGraphError::Semantic(format!("variable `{v}` is not defined")));
            }
            Expr::ListComprehension { filter, body, .. } => {
                err = [filter, body].into_iter().flatten().find_map(|e| check_comprehension_part(e).err());
            }
            Expr::CountStar if !aggregates_allowed => {
                err = Some(MyGraphError::Semantic("aggregate functions are only allowed in RETURN and WITH".into()));
            }
            Expr::FunctionCall { name, .. } if !aggregates_allowed && is_aggregate_function(name) => {
                err = Some(MyGraphError::Semantic("aggregate functions are only allowed in RETURN and WITH".into()));
            }
            _ => {}
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
