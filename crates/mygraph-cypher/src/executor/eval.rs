//! Runtime values and expression evaluation.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use mygraph_core::{Graph, MyGraphError, NodeId, RelId, Result, Tuning, Value, MAX_VALUE_NESTING};
use regex::Regex;

use crate::ast::{is_aggregate_function, BinaryOp, Expr, Name, UnaryOp};
use crate::executor::{functions, matcher};
use crate::limits::Meter;

/// Executor-internal value. Unlike [`Value`], nodes and relationships are
/// references by id, so bindings stay cheap and always see current data.
/// Lists, maps and paths are shared: copying a row does not copy them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Val {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Bytes(Vec<u8>),
    List(Arc<Vec<Val>>),
    Map(Arc<BTreeMap<String, Val>>),
    Node(NodeId),
    Rel(RelId),
    Path(Arc<PathIds>),
}

/// `nodes.len() == rels.len() + 1`; rel `i` joins nodes `i` and `i + 1`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PathIds {
    pub nodes: Vec<NodeId>,
    pub rels: Vec<RelId>,
}

/// The variables bound so far, in the order they were bound. Queries have few
/// variables, so a linear search beats hashing, and a copy is one allocation.
#[derive(Debug, Default)]
pub(crate) struct Row(Vec<(u32, Val)>);

impl Clone for Row {
    /// Leaves room for the next variables: most copies are made to add some.
    fn clone(&self) -> Self {
        let mut vars = Vec::with_capacity(self.0.len() + 2);
        vars.extend(self.0.iter().cloned());
        Row(vars)
    }
}

impl Row {
    pub fn new() -> Self {
        Row::default()
    }

    pub fn get(&self, name: &Name) -> Option<&Val> {
        self.0.iter().find(|(id, _)| *id == name.id()).map(|(_, v)| v)
    }

    pub fn contains(&self, name: &Name) -> bool {
        self.get(name).is_some()
    }

    /// Binds `name`, replacing its previous value.
    pub fn insert(&mut self, name: &Name, v: Val) {
        match self.0.iter_mut().find(|(id, _)| *id == name.id()) {
            Some((_, old)) => *old = v,
            None => self.0.push((name.id(), v)),
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Unbinds every variable bound since the row had `len` of them.
    pub fn truncate(&mut self, len: usize) {
        self.0.truncate(len);
    }

    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().map(|(id, _)| *id)
    }

    pub fn values(&self) -> impl Iterator<Item = &Val> {
        self.0.iter().map(|(_, v)| v)
    }

    /// A copy without the variables added by the executor.
    pub fn visible(&self) -> Row {
        Row(self.0.iter().filter(|(id, _)| !Name::is_hidden_id(*id)).cloned().collect())
    }

    /// Like [`Row::visible`], with room to bind more, as [`Row::clone`].
    pub fn visible_to_extend(&self) -> Row {
        let mut vars = Vec::with_capacity(self.0.len() + 2);
        vars.extend(self.0.iter().filter(|(id, _)| !Name::is_hidden_id(*id)).cloned());
        Row(vars)
    }

    /// Binds everything `other` binds, replacing previous values.
    pub fn extend(&mut self, other: &Row) {
        for (id, v) in &other.0 {
            match self.0.iter_mut().find(|(i, _)| i == id) {
                Some((_, old)) => *old = v.clone(),
                None => self.0.push((*id, v.clone())),
            }
        }
    }
}

pub(crate) fn type_err(msg: impl Into<String>) -> MyGraphError {
    MyGraphError::Type(msg.into())
}

impl Val {
    pub fn list(items: Vec<Val>) -> Val {
        Val::List(Arc::new(items))
    }

    pub fn map(entries: BTreeMap<String, Val>) -> Val {
        Val::Map(Arc::new(entries))
    }

    pub fn path(nodes: Vec<NodeId>, rels: Vec<RelId>) -> Val {
        Val::Path(Arc::new(PathIds { nodes, rels }))
    }

    pub fn from_value(v: &Value) -> Val {
        match v {
            Value::Null => Val::Null,
            Value::Boolean(b) => Val::Bool(*b),
            Value::Integer(i) => Val::Int(*i),
            Value::Float(f) => Val::Float(*f),
            Value::String(s) => Val::Str(s.clone()),
            Value::Bytes(b) => Val::Bytes(b.clone()),
            Value::List(l) => Val::list(l.iter().map(Val::from_value).collect()),
            Value::Map(m) => Val::map(m.iter().map(|(k, v)| (k.clone(), Val::from_value(v))).collect()),
            Value::Node(n) => Val::Node(n.id),
            Value::Relationship(r) => Val::Rel(r.id),
            Value::Path(p) => {
                Val::path(p.nodes.iter().map(|n| n.id).collect(), p.relationships.iter().map(|r| r.id).collect())
            }
        }
    }

    /// Fails when lists and maps nest too deep to be stored. Applied to every
    /// projected value: otherwise each `WITH [x] AS x` adds a level, and
    /// values are copied, compared and freed recursively.
    pub fn check_nesting(&self) -> Result<()> {
        fn deeper(v: &Val, levels: usize) -> bool {
            match v {
                Val::List(items) => levels == 0 || items.iter().any(|v| deeper(v, levels - 1)),
                Val::Map(map) => levels == 0 || map.values().any(|v| deeper(v, levels - 1)),
                _ => false,
            }
        }
        if deeper(self, MAX_VALUE_NESTING) {
            return Err(type_err(format!("lists and maps cannot nest more than {MAX_VALUE_NESTING} levels deep")));
        }
        Ok(())
    }

    /// Converts to a storable property value.
    pub fn into_property(self) -> Result<Value> {
        Ok(match self {
            Val::Null => Value::Null,
            Val::Bool(b) => Value::Boolean(b),
            Val::Int(i) => Value::Integer(i),
            Val::Float(f) => Value::Float(f),
            Val::Str(s) => Value::String(s),
            Val::Bytes(b) => Value::Bytes(b),
            Val::List(l) => {
                Value::List(Arc::unwrap_or_clone(l).into_iter().map(Val::into_property).collect::<Result<_>>()?)
            }
            Val::Map(m) => Value::Map(
                Arc::unwrap_or_clone(m).into_iter().map(|(k, v)| Ok((k, v.into_property()?))).collect::<Result<_>>()?,
            ),
            Val::Node(_) | Val::Rel(_) | Val::Path(_) => {
                return Err(type_err("nodes, relationships and paths cannot be stored as property values"))
            }
        })
    }

    /// Converts to a result value, reading node/relationship data from the graph.
    pub fn materialize(&self, g: &Graph) -> Result<Value> {
        Ok(match self {
            Val::Node(id) => Value::Node(Box::new(
                g.node_value(*id).ok_or_else(|| MyGraphError::Execution(format!("node {id} has been deleted")))?,
            )),
            Val::Rel(id) => Value::Relationship(Box::new(
                g.relationship_value(*id)
                    .ok_or_else(|| MyGraphError::Execution(format!("relationship {id} has been deleted")))?,
            )),
            Val::Path(p) => {
                let gone = || MyGraphError::Execution("a path element has been deleted".into());
                Value::Path(Box::new(mygraph_core::PathValue {
                    nodes: p.nodes.iter().map(|n| g.node_value(*n).ok_or_else(gone)).collect::<Result<_>>()?,
                    relationships: p
                        .rels
                        .iter()
                        .map(|r| g.relationship_value(*r).ok_or_else(gone))
                        .collect::<Result<_>>()?,
                }))
            }
            Val::List(l) => Value::List(l.iter().map(|v| v.materialize(g)).collect::<Result<_>>()?),
            Val::Map(m) => {
                Value::Map(m.iter().map(|(k, v)| Ok((k.clone(), v.materialize(g)?))).collect::<Result<_>>()?)
            }
            other => other.clone().into_property()?,
        })
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Val::Null => "NULL",
            Val::Bool(_) => "BOOLEAN",
            Val::Int(_) => "INTEGER",
            Val::Float(_) => "FLOAT",
            Val::Str(_) => "STRING",
            Val::Bytes(_) => "BYTES",
            Val::List(_) => "LIST",
            Val::Map(_) => "MAP",
            Val::Node(_) => "NODE",
            Val::Rel(_) => "RELATIONSHIP",
            Val::Path(_) => "PATH",
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Val::Int(i) => Some(*i as f64),
            Val::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// Text used when concatenating with a string.
    pub fn to_display_string(&self) -> String {
        match self {
            Val::Str(s) => s.clone(),
            Val::Int(i) => i.to_string(),
            Val::Float(f) => Value::Float(*f).to_string(),
            Val::Bool(b) => b.to_string(),
            other => format!("{other:?}"),
        }
    }
}

/// Key used for grouping and DISTINCT, as bytes. Values that are equal under
/// Cypher equivalence have the same key (integers and equal floats included).
pub(crate) type GroupKey = Vec<u8>;

/// Appends the key of `v` to `out`. Every value starts with a tag and has a
/// known length, so different sequences of values never share a key.
pub(crate) fn push_key(v: &Val, out: &mut GroupKey) {
    let mut tagged = |tag: u8, bytes: &[u8]| {
        out.push(tag);
        out.extend_from_slice(bytes);
    };
    match v {
        Val::Null => tagged(0, &[]),
        Val::Bool(b) => tagged(1, &[u8::from(*b)]),
        Val::Int(i) => tagged(2, &i.to_le_bytes()),
        Val::Float(f) if f.fract() == 0.0 && f.abs() < 9.0e15 => tagged(2, &(*f as i64).to_le_bytes()),
        Val::Float(f) if f.is_nan() => tagged(3, &f64::NAN.to_bits().to_le_bytes()),
        Val::Float(f) => tagged(3, &f.to_bits().to_le_bytes()),
        Val::Str(s) => {
            tagged(4, &s.len().to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        Val::Bytes(b) => {
            tagged(5, &b.len().to_le_bytes());
            out.extend_from_slice(b);
        }
        Val::Node(id) => tagged(6, &id.to_le_bytes()),
        Val::Rel(id) => tagged(7, &id.to_le_bytes()),
        Val::Path(p) => {
            tagged(8, &p.nodes.len().to_le_bytes());
            p.nodes.iter().chain(&p.rels).for_each(|id| out.extend_from_slice(&id.to_le_bytes()));
        }
        Val::List(items) => {
            tagged(9, &items.len().to_le_bytes());
            items.iter().for_each(|v| push_key(v, out));
        }
        Val::Map(m) => {
            tagged(10, &m.len().to_le_bytes());
            for (k, v) in m.iter() {
                out.extend_from_slice(&k.len().to_le_bytes());
                out.extend_from_slice(k.as_bytes());
                push_key(v, out);
            }
        }
    }
}

pub(crate) fn group_key<'v>(vals: impl IntoIterator<Item = &'v Val>) -> GroupKey {
    let mut out = GroupKey::new();
    vals.into_iter().for_each(|v| push_key(v, &mut out));
    out
}

/// Cypher equality: `None` means `null` (unknown).
pub(crate) fn equals(a: &Val, b: &Val) -> Option<bool> {
    match (a, b) {
        (Val::Null, _) | (_, Val::Null) => None,
        (Val::Int(x), Val::Int(y)) => Some(x == y),
        (Val::Int(_) | Val::Float(_), Val::Int(_) | Val::Float(_)) => Some(a.as_f64() == b.as_f64()),
        (Val::List(x), Val::List(y)) => {
            if x.len() != y.len() {
                return Some(false);
            }
            let mut result = Some(true);
            for (p, q) in x.iter().zip(y.iter()) {
                match equals(p, q) {
                    Some(false) => return Some(false),
                    None => result = None,
                    Some(true) => {}
                }
            }
            result
        }
        (Val::Map(x), Val::Map(y)) => {
            if x.len() != y.len() || x.keys().ne(y.keys()) {
                return Some(false);
            }
            let mut result = Some(true);
            for (p, q) in x.values().zip(y.values()) {
                match equals(p, q) {
                    Some(false) => return Some(false),
                    None => result = None,
                    Some(true) => {}
                }
            }
            result
        }
        _ => Some(a == b),
    }
}

/// Comparison for `<`, `<=`, `>`, `>=`. `None` means the values are not comparable (null).
pub(crate) fn compare(a: &Val, b: &Val) -> Option<Ordering> {
    match (a, b) {
        (Val::Int(x), Val::Int(y)) => Some(x.cmp(y)),
        (Val::Int(_) | Val::Float(_), Val::Int(_) | Val::Float(_)) => a.as_f64()?.partial_cmp(&b.as_f64()?),
        (Val::Str(x), Val::Str(y)) => Some(x.cmp(y)),
        (Val::Bool(x), Val::Bool(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn order_rank(v: &Val) -> u8 {
    match v {
        Val::Map(_) => 0,
        Val::Node(_) => 1,
        Val::Rel(_) => 2,
        Val::Path(_) => 8,
        Val::List(_) => 3,
        Val::Str(_) => 4,
        Val::Bool(_) => 5,
        Val::Int(_) | Val::Float(_) => 6,
        Val::Bytes(_) => 7,
        Val::Null => 9,
    }
}

/// Total order used by ORDER BY (nulls sort last in ascending order).
pub(crate) fn order_cmp(a: &Val, b: &Val) -> Ordering {
    let (ra, rb) = (order_rank(a), order_rank(b));
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Val::Int(x), Val::Int(y)) => x.cmp(y),
        (Val::Int(_) | Val::Float(_), _) => a.as_f64().unwrap().total_cmp(&b.as_f64().unwrap()),
        (Val::Str(x), Val::Str(y)) => x.cmp(y),
        (Val::Bool(x), Val::Bool(y)) => x.cmp(y),
        (Val::Bytes(x), Val::Bytes(y)) => x.cmp(y),
        (Val::Node(x), Val::Node(y)) | (Val::Rel(x), Val::Rel(y)) => x.cmp(y),
        (Val::Path(x), Val::Path(y)) => x.nodes.cmp(&y.nodes).then_with(|| x.rels.cmp(&y.rels)),
        (Val::List(x), Val::List(y)) => {
            for (p, q) in x.iter().zip(y.iter()) {
                let c = order_cmp(p, q);
                if c != Ordering::Equal {
                    return c;
                }
            }
            x.len().cmp(&y.len())
        }
        (Val::Map(x), Val::Map(y)) => {
            for ((ka, va), (kb, vb)) in x.iter().zip(y.iter()) {
                let c = ka.cmp(kb).then_with(|| order_cmp(va, vb));
                if c != Ordering::Equal {
                    return c;
                }
            }
            x.len().cmp(&y.len())
        }
        _ => Ordering::Equal,
    }
}

fn truth(v: &Val, op: &str) -> Result<Option<bool>> {
    match v {
        Val::Null => Ok(None),
        Val::Bool(b) => Ok(Some(*b)),
        other => Err(type_err(format!("{op} expects BOOLEAN operands, got {}", other.type_name()))),
    }
}

fn from_truth(t: Option<bool>) -> Val {
    t.map_or(Val::Null, Val::Bool)
}

pub(crate) fn arithmetic(op: BinaryOp, l: Val, r: Val) -> Result<Val> {
    use Val::*;
    let overflow = || MyGraphError::Execution("integer overflow".into());
    let (l, r) = match (op, l, r) {
        (BinaryOp::Add, List(a), b) => {
            let mut a = Arc::unwrap_or_clone(a);
            match b {
                List(b) => a.extend(b.iter().cloned()),
                other => a.push(other),
            }
            return Ok(Val::list(a));
        }
        (BinaryOp::Add, a, List(b)) => {
            let mut out = vec![a];
            out.extend(b.iter().cloned());
            return Ok(Val::list(out));
        }
        (_, l, r) => (l, r),
    };
    if matches!(l, Null) || matches!(r, Null) {
        return Ok(Null);
    }
    Ok(match (op, &l, &r) {
        (BinaryOp::Add, Str(a), b @ (Str(_) | Int(_) | Float(_))) => Str(format!("{a}{}", b.to_display_string())),
        (BinaryOp::Add, a @ (Int(_) | Float(_)), Str(b)) => Str(format!("{}{b}", a.to_display_string())),
        (BinaryOp::Add, Int(a), Int(b)) => Int(a.checked_add(*b).ok_or_else(overflow)?),
        (BinaryOp::Sub, Int(a), Int(b)) => Int(a.checked_sub(*b).ok_or_else(overflow)?),
        (BinaryOp::Mul, Int(a), Int(b)) => Int(a.checked_mul(*b).ok_or_else(overflow)?),
        (BinaryOp::Div, Int(a), Int(b)) => {
            if *b == 0 {
                return Err(MyGraphError::Execution("division by zero".into()));
            }
            Int(a.checked_div(*b).ok_or_else(overflow)?)
        }
        (BinaryOp::Mod, Int(a), Int(b)) => {
            if *b == 0 {
                return Err(MyGraphError::Execution("division by zero".into()));
            }
            Int(a.checked_rem(*b).ok_or_else(overflow)?)
        }
        (_, Int(_) | Float(_), Int(_) | Float(_)) => {
            let (a, b) = (l.as_f64().unwrap(), r.as_f64().unwrap());
            Float(match op {
                BinaryOp::Add => a + b,
                BinaryOp::Sub => a - b,
                BinaryOp::Mul => a * b,
                BinaryOp::Div => a / b,
                BinaryOp::Mod => a % b,
                BinaryOp::Pow => a.powf(b),
                _ => unreachable!("not arithmetic"),
            })
        }
        _ => return Err(type_err(format!("cannot apply {op:?} to {} and {}", l.type_name(), r.type_name()))),
    })
}

/// Evaluation environment: the graph being queried and the query parameters.
pub(crate) struct Env<'a> {
    pub graph: &'a Graph,
    pub params: &'a BTreeMap<String, Val>,
    /// Compiled `=~` patterns, shared by every row of one query.
    pub regexes: &'a RegexCache,
    pub tuning: &'a Tuning,
    /// Counts the work of this thread against the limits of the query.
    pub meter: &'a Meter<'a>,
    /// Of the nodes that conditions keep asking about.
    pub neighbours: matcher::Neighbours,
}

/// Cache of compiled regular expressions, keyed by the source pattern.
#[derive(Default)]
pub(crate) struct RegexCache(RefCell<HashMap<String, Regex>>);

impl RegexCache {
    /// Whether `pattern` matches the whole of `text` (Cypher `=~` semantics).
    fn is_full_match(&self, pattern: &str, text: &str) -> Result<bool> {
        let mut cache = self.0.borrow_mut();
        if !cache.contains_key(pattern) {
            let re = Regex::new(&format!("^(?:{pattern})$"))
                .map_err(|e| type_err(format!("invalid regular expression {pattern:?}: {e}")))?;
            cache.insert(pattern.to_string(), re);
        }
        Ok(cache[pattern].is_match(text))
    }
}

/// The operand an operator evaluates first; `None` for everything else.
fn first_operand(e: &Expr) -> Option<&Expr> {
    match e {
        Expr::Property(x, _) | Expr::Index(x, _) | Expr::Unary(_, x) | Expr::Binary(_, x, _) => Some(x),
        Expr::IsNull { expr: x, .. } | Expr::HasLabels(x, _) => Some(x),
        _ => None,
    }
}

/// Operator chains up to this long are evaluated by recursion, which saves
/// allocating a list of operators for every row.
const SHORT_CHAIN: usize = 3;

impl Env<'_> {
    pub fn eval(&self, e: &Expr, row: &Row) -> Result<Val> {
        let Some(first) = first_operand(e) else { return self.eval_operand(e, row) };
        if std::iter::successors(Some(first), |x| first_operand(x)).nth(SHORT_CHAIN).is_none() {
            let v = self.eval(first, row)?;
            return self.apply(e, v, row);
        }
        // A chain such as `1 + 2 + 3 + …` is as deep as it is long: go down to
        // its first operand and apply the operators in a loop, so that only
        // nested expressions use the call stack.
        let mut operators = vec![e];
        let mut operand = first;
        while let Some(next) = first_operand(operand) {
            operators.push(operand);
            operand = next;
        }
        let mut v = self.eval_operand(operand, row)?;
        for op in operators.into_iter().rev() {
            v = self.apply(op, v, row)?;
        }
        Ok(v)
    }

    /// Applies operator `e` to `v`, the value of its [`first_operand`].
    fn apply(&self, e: &Expr, v: Val, row: &Row) -> Result<Val> {
        match e {
            Expr::Property(_, key) => self.property(&v, key),
            Expr::Index(_, idx) => {
                let (b, i) = (v, self.eval(idx, row)?);
                match (&b, &i) {
                    (Val::Null, _) | (_, Val::Null) => Ok(Val::Null),
                    (Val::List(items), Val::Int(i)) => {
                        let len = items.len() as i64;
                        let idx = if *i < 0 { len + i } else { *i };
                        Ok(if (0..len).contains(&idx) { items[idx as usize].clone() } else { Val::Null })
                    }
                    (Val::Map(_) | Val::Node(_) | Val::Rel(_), Val::Str(k)) => self.property(&b, k),
                    _ => Err(type_err(format!("cannot index {} with {}", b.type_name(), i.type_name()))),
                }
            }
            Expr::Unary(op, _) => match (op, v) {
                (UnaryOp::Not, v) => Ok(from_truth(truth(&v, "NOT")?.map(|b| !b))),
                (_, Val::Null) => Ok(Val::Null),
                (UnaryOp::Neg, Val::Int(i)) => {
                    Ok(Val::Int(i.checked_neg().ok_or_else(|| MyGraphError::Execution("integer overflow".into()))?))
                }
                (UnaryOp::Neg, Val::Float(f)) => Ok(Val::Float(-f)),
                (UnaryOp::Pos, v @ (Val::Int(_) | Val::Float(_))) => Ok(v),
                (_, v) => Err(type_err(format!("unary {op:?} expects a number, got {}", v.type_name()))),
            },
            Expr::Binary(op, _, r) => self.binary(*op, v, r, row),
            Expr::IsNull { negated, .. } => Ok(Val::Bool(matches!(v, Val::Null) != *negated)),
            Expr::HasLabels(_, labels) => match v {
                Val::Null => Ok(Val::Null),
                Val::Node(id) => Ok(Val::Bool(
                    self.graph.node(id).is_some_and(|n| labels.iter().all(|l| self.graph.node_has_label(n, l))),
                )),
                other => Err(type_err(format!("label check expects a NODE, got {}", other.type_name()))),
            },
            _ => unreachable!("only called for expressions with a first operand"),
        }
    }

    /// Evaluates an expression without a [`first_operand`].
    fn eval_operand(&self, e: &Expr, row: &Row) -> Result<Val> {
        match e {
            Expr::Literal(v) => Ok(Val::from_value(v)),
            Expr::Parameter(name) => self
                .params
                .get(name)
                .cloned()
                .ok_or_else(|| MyGraphError::Semantic(format!("missing parameter `${name}`"))),
            Expr::Variable(name) => row
                .get(name)
                .cloned()
                .ok_or_else(|| MyGraphError::Semantic(format!("variable `{name}` is not defined"))),
            Expr::List(items) => Ok(Val::list(items.iter().map(|i| self.eval(i, row)).collect::<Result<_>>()?)),
            Expr::Map(entries) => {
                Ok(Val::map(entries.iter().map(|(k, v)| Ok((k.clone(), self.eval(v, row)?))).collect::<Result<_>>()?))
            }
            Expr::FunctionCall { name, args, .. } => {
                if is_aggregate_function(name) {
                    return Err(MyGraphError::Semantic(format!(
                        "aggregate function `{name}` is only allowed in RETURN and WITH"
                    )));
                }
                let args = args.iter().map(|a| self.eval(a, row)).collect::<Result<Vec<_>>>()?;
                functions::call(self, name, args)
            }
            Expr::CountStar => Err(MyGraphError::Semantic("count(*) is only allowed in RETURN and WITH".into())),
            Expr::Case { operand, branches, default } => {
                let operand = operand.as_ref().map(|o| self.eval(o, row)).transpose()?;
                for (when, then) in branches {
                    let w = self.eval(when, row)?;
                    let hit = match &operand {
                        Some(o) => equals(o, &w) == Some(true),
                        None => w == Val::Bool(true),
                    };
                    if hit {
                        return self.eval(then, row);
                    }
                }
                default.as_ref().map_or(Ok(Val::Null), |d| self.eval(d, row))
            }
            Expr::ListComprehension { variable, list, filter, body } => {
                self.list_comprehension(variable, list, filter.as_deref(), body.as_deref(), row)
            }
            Expr::Pattern(p) => matcher::exists(self, p, row).map(Val::Bool),
            Expr::Property(..)
            | Expr::Index(..)
            | Expr::Unary(..)
            | Expr::Binary(..)
            | Expr::IsNull { .. }
            | Expr::HasLabels(..) => unreachable!("evaluated by apply"),
        }
    }

    /// Apart from [`Env::eval_operand`] to keep the stack frame of that one small.
    #[inline(never)]
    fn list_comprehension(
        &self,
        variable: &Name,
        list: &Expr,
        filter: Option<&Expr>,
        body: Option<&Expr>,
        row: &Row,
    ) -> Result<Val> {
        let items = match self.eval(list, row)? {
            Val::Null => return Ok(Val::Null),
            Val::List(items) => items,
            other => {
                return Err(type_err(format!("a list comprehension expects a LIST, got {}", other.type_name())));
            }
        };
        let mut scope = row.clone();
        let mut out = Vec::new();
        for item in items.iter() {
            self.meter.work(1)?;
            scope.insert(variable, item.clone());
            if let Some(f) = filter {
                match self.eval(f, &scope)? {
                    Val::Bool(true) => {}
                    Val::Bool(false) | Val::Null => continue,
                    other => return Err(type_err(format!("WHERE expects a BOOLEAN, got {}", other.type_name()))),
                }
            }
            out.push(match body {
                Some(b) => self.eval(b, &scope)?,
                None => item.clone(),
            });
        }
        Ok(Val::list(out))
    }

    pub fn property(&self, base: &Val, key: &str) -> Result<Val> {
        Ok(match base {
            Val::Null => Val::Null,
            Val::Node(id) => {
                self.graph.node(*id).and_then(|n| n.properties.get(key)).map_or(Val::Null, Val::from_value)
            }
            Val::Rel(id) => {
                self.graph.relationship(*id).and_then(|r| r.properties.get(key)).map_or(Val::Null, Val::from_value)
            }
            Val::Map(m) => m.get(key).cloned().unwrap_or(Val::Null),
            other => return Err(type_err(format!("cannot read property `{key}` of a {}", other.type_name()))),
        })
    }

    fn binary(&self, op: BinaryOp, a: Val, r: &Expr, row: &Row) -> Result<Val> {
        match op {
            BinaryOp::And => {
                let a = truth(&a, "AND")?;
                if a == Some(false) {
                    return Ok(Val::Bool(false));
                }
                let b = truth(&self.eval(r, row)?, "AND")?;
                return Ok(match (a, b) {
                    (_, Some(false)) => Val::Bool(false),
                    (Some(true), Some(true)) => Val::Bool(true),
                    _ => Val::Null,
                });
            }
            BinaryOp::Or => {
                let a = truth(&a, "OR")?;
                if a == Some(true) {
                    return Ok(Val::Bool(true));
                }
                let b = truth(&self.eval(r, row)?, "OR")?;
                return Ok(match (a, b) {
                    (_, Some(true)) => Val::Bool(true),
                    (Some(false), Some(false)) => Val::Bool(false),
                    _ => Val::Null,
                });
            }
            BinaryOp::Xor => {
                let a = truth(&a, "XOR")?;
                let b = truth(&self.eval(r, row)?, "XOR")?;
                return Ok(match (a, b) {
                    (Some(a), Some(b)) => Val::Bool(a != b),
                    _ => Val::Null,
                });
            }
            _ => {}
        }
        let b = self.eval(r, row)?;
        Ok(match op {
            BinaryOp::Eq => from_truth(equals(&a, &b)),
            BinaryOp::Neq => from_truth(equals(&a, &b).map(|x| !x)),
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => match compare(&a, &b) {
                None => Val::Null,
                Some(o) => Val::Bool(match op {
                    BinaryOp::Lt => o == Ordering::Less,
                    BinaryOp::Le => o != Ordering::Greater,
                    BinaryOp::Gt => o == Ordering::Greater,
                    _ => o != Ordering::Less,
                }),
            },
            BinaryOp::In => match b {
                Val::Null => Val::Null,
                Val::List(items) => {
                    let mut result = Some(false);
                    for item in items.iter() {
                        match equals(&a, item) {
                            Some(true) => return Ok(Val::Bool(true)),
                            None => result = None,
                            Some(false) => {}
                        }
                    }
                    from_truth(result)
                }
                other => return Err(type_err(format!("IN expects a LIST, got {}", other.type_name()))),
            },
            BinaryOp::StartsWith | BinaryOp::EndsWith | BinaryOp::Contains => match (&a, &b) {
                (Val::Str(s), Val::Str(t)) => Val::Bool(match op {
                    BinaryOp::StartsWith => s.starts_with(t.as_str()),
                    BinaryOp::EndsWith => s.ends_with(t.as_str()),
                    _ => s.contains(t.as_str()),
                }),
                _ => Val::Null,
            },
            BinaryOp::RegexMatch => match (&a, &b) {
                (Val::Str(s), Val::Str(pattern)) => Val::Bool(self.regexes.is_full_match(pattern, s)?),
                _ => Val::Null,
            },
            _ => arithmetic(op, a, b)?,
        })
    }
}
