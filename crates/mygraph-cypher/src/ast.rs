//! Abstract syntax tree for the supported Cypher subset and MyGraph
//! administrative extensions.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

pub use mygraph_core::ConstraintKind;
use mygraph_core::Value;

/// A variable or column name. The parser numbers the distinct names of a
/// script, so the executor finds variables by comparing integers.
#[derive(Debug, Clone)]
pub struct Name {
    id: u32,
    text: Arc<str>,
}

impl Name {
    /// Ids from here on belong to variables the executor adds. No name in a
    /// script gets one, and `RETURN *` does not list them.
    const RESERVED: u32 = 1 << 31;

    pub(crate) fn new(id: u32, text: &str) -> Name {
        assert!(id < Self::RESERVED, "too many names in one script");
        Name { id, text: text.into() }
    }

    /// The `n`th variable added by the executor.
    pub(crate) fn hidden(n: usize) -> Name {
        Name { id: Self::RESERVED + n as u32, text: "".into() }
    }

    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn is_hidden_id(id: u32) -> bool {
        id >= Self::RESERVED
    }
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Name {}

impl Hash for Name {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl Deref for Name {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Query(Query),
    Admin(AdminCommand),
    Begin,
    Commit,
    Rollback,
}

/// MyGraph administrative extensions (not part of openCypher).
#[derive(Debug, Clone, PartialEq)]
pub enum AdminCommand {
    CreateDatabase {
        name: String,
        if_not_exists: bool,
    },
    DropDatabase {
        name: String,
        if_exists: bool,
    },
    UseDatabase(String),
    CreateSchema {
        name: String,
        if_not_exists: bool,
    },
    DropSchema {
        name: String,
        if_exists: bool,
    },
    UseSchema(String),
    ShowDatabases,
    ShowSchemas,
    /// Equality index on `(label, key)` in the current schema.
    CreateIndex {
        name: Option<String>,
        label: String,
        key: String,
        if_not_exists: bool,
    },
    DropIndex {
        target: IndexTarget,
        if_exists: bool,
    },
    ShowIndexes,
    /// Node constraint on `(label, key)` in the current schema.
    CreateConstraint {
        name: Option<String>,
        label: String,
        key: String,
        kind: ConstraintKind,
        if_not_exists: bool,
    },
    DropConstraint {
        name: String,
        if_exists: bool,
    },
    ShowConstraints,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IndexTarget {
    Name(String),
    On { label: String, key: String },
}

/// A query: one or more single queries joined by `UNION` / `UNION ALL`.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    pub parts: Vec<SingleQuery>,
    /// `UNION ALL` keeps duplicate rows; plain `UNION` removes them.
    /// Meaningless when there is only one part.
    pub union_all: bool,
    /// Every name in the script this query comes from, by id.
    pub names: Arc<[Name]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SingleQuery {
    pub clauses: Vec<Clause>,
}

impl Query {
    pub fn is_read_only(&self) -> bool {
        self.parts.iter().flat_map(|p| &p.clauses).all(|c| {
            !matches!(
                c,
                Clause::Create { .. }
                    | Clause::Merge { .. }
                    | Clause::Set { .. }
                    | Clause::Remove { .. }
                    | Clause::Delete { .. }
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Clause {
    Match {
        optional: bool,
        patterns: Vec<PathPattern>,
        filter: Option<Expr>,
    },
    Create {
        patterns: Vec<PathPattern>,
    },
    /// `MERGE pattern [ON CREATE SET …] [ON MATCH SET …]`
    Merge {
        pattern: PathPattern,
        on_create: Vec<SetItem>,
        on_match: Vec<SetItem>,
    },
    Set {
        items: Vec<SetItem>,
    },
    Remove {
        items: Vec<RemoveItem>,
    },
    Delete {
        detach: bool,
        exprs: Vec<Expr>,
    },
    Unwind {
        expr: Expr,
        variable: Name,
    },
    /// `CALL procedure(args) [YIELD …] [WHERE …]`
    Call {
        procedure: String,
        args: Vec<Expr>,
        /// `(output column, alias)`; `None` for no `YIELD` or `YIELD *`,
        /// which yields every output column under its own name.
        yields: Option<Vec<(String, Option<Name>)>>,
        /// The variables it binds, one per yielded column. Empty when the
        /// procedure does not exist, which the semantic checks report.
        columns: Vec<Name>,
        filter: Option<Expr>,
    },
    With {
        projection: Projection,
        filter: Option<Expr>,
    },
    Return(Projection),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PathPattern {
    /// `p = (a)-->(b)`: binds the matched path to `p`.
    pub name: Option<Name>,
    pub shortest: Option<Shortest>,
    /// `shortestPath(..., {weight: 'cost'})`: the relationship property whose
    /// sum the path minimises, instead of the number of relationships.
    pub weight: Option<String>,
    pub start: NodePattern,
    pub steps: Vec<(RelPattern, NodePattern)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortest {
    /// `shortestPath(...)`: one shortest path per pair of end nodes.
    One,
    /// `allShortestPaths(...)`: every path of the minimum length.
    All,
}

impl PathPattern {
    /// Variables introduced by the pattern, in order of appearance.
    pub fn variables(&self) -> Vec<&Name> {
        let all = std::iter::once(&self.name)
            .chain(std::iter::once(&self.start.variable))
            .chain(self.steps.iter().flat_map(|(r, n)| [&r.variable, &n.variable]));
        let mut vars: Vec<&Name> = Vec::new();
        for v in all.flatten() {
            if !vars.contains(&v) {
                vars.push(v);
            }
        }
        vars
    }

    /// The inline property maps of its nodes and relationships.
    pub fn properties(&self) -> impl Iterator<Item = &Expr> {
        std::iter::once(&self.start.properties)
            .chain(self.steps.iter().flat_map(|(r, n)| [&r.properties, &n.properties]))
            .flatten()
    }

    /// How deep the search for it recurses, at most.
    pub(crate) fn elements(&self) -> usize {
        1 + self.steps.len()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodePattern {
    pub variable: Option<Name>,
    pub labels: Vec<String>,
    pub properties: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Outgoing,
    Incoming,
    Both,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RelPattern {
    pub variable: Option<Name>,
    pub types: Vec<String>,
    pub properties: Option<Expr>,
    pub direction: Direction,
    /// `*min..max` for variable-length relationships; the variable then binds
    /// to a list of relationships.
    pub length: Option<VarLength>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VarLength {
    pub min: u32,
    /// `None`: no upper bound (relationship uniqueness still ends the search).
    pub max: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetItem {
    Property {
        variable: Name,
        key: String,
        value: Expr,
    },
    /// `SET n = {map}`
    Replace {
        variable: Name,
        value: Expr,
    },
    /// `SET n += {map}`
    Merge {
        variable: Name,
        value: Expr,
    },
    Labels {
        variable: Name,
        labels: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoveItem {
    Property { variable: Name, key: String },
    Labels { variable: Name, labels: Vec<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    pub distinct: bool,
    /// `RETURN *` / `WITH *`
    pub star: bool,
    pub items: Vec<ProjectionItem>,
    pub order_by: Vec<SortItem>,
    pub skip: Option<Expr>,
    pub limit: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectionItem {
    pub expr: Expr,
    /// Column name: the alias, or the expression's source text.
    pub name: Name,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SortItem {
    pub expr: Expr,
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Value),
    Parameter(String),
    Variable(Name),
    Property(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    List(Vec<Expr>),
    Map(Vec<(String, Expr)>),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    HasLabels(Box<Expr>, Vec<String>),
    FunctionCall {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
    },
    CountStar,
    Case {
        operand: Option<Box<Expr>>,
        branches: Vec<(Expr, Expr)>,
        default: Option<Box<Expr>>,
    },
    /// `[variable IN list WHERE filter | body]`. The variable only exists in
    /// `filter` and `body`, where it hides an outer one with the same name.
    ListComprehension {
        variable: Name,
        list: Box<Expr>,
        filter: Option<Box<Expr>>,
        body: Option<Box<Expr>>,
    },
    /// `(a)-[:R]->(b)` as a condition: whether the pattern has a match with
    /// the variables it uses, which are all bound. Only in `WHERE`.
    Pattern(Box<PathPattern>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Not,
    Neg,
    Pos,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Or,
    Xor,
    And,
    Eq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    In,
    StartsWith,
    EndsWith,
    Contains,
    /// `=~`: the whole string matches a regular expression.
    RegexMatch,
}

pub const AGGREGATE_FUNCTIONS: &[&str] = &["count", "sum", "avg", "min", "max", "collect"];

pub fn is_aggregate_function(name: &str) -> bool {
    AGGREGATE_FUNCTIONS.iter().any(|f| f.eq_ignore_ascii_case(name))
}

impl Expr {
    /// Whether the expression contains an aggregate function call.
    pub fn contains_aggregate(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| {
            found |= matches!(e, Expr::CountStar)
                || matches!(e, Expr::FunctionCall { name, .. } if is_aggregate_function(name));
        });
        found
    }

    /// Pre-order traversal of the expression tree. The variables of a pattern
    /// are visited as [`Expr::Variable`]s. The variable of a list comprehension
    /// is not visited: every variable visited comes from outside the expression.
    pub fn walk(&self, f: &mut dyn FnMut(&Expr)) {
        f(self);
        match self {
            Expr::Literal(_) | Expr::Parameter(_) | Expr::Variable(_) | Expr::CountStar => {}
            Expr::Property(e, _) | Expr::Unary(_, e) | Expr::HasLabels(e, _) => e.walk(f),
            Expr::IsNull { expr, .. } => expr.walk(f),
            Expr::Index(a, b) | Expr::Binary(_, a, b) => {
                a.walk(f);
                b.walk(f);
            }
            Expr::List(items) | Expr::FunctionCall { args: items, .. } => items.iter().for_each(|e| e.walk(f)),
            Expr::Map(entries) => entries.iter().for_each(|(_, e)| e.walk(f)),
            Expr::Case { operand, branches, default } => {
                if let Some(o) = operand {
                    o.walk(f);
                }
                for (w, t) in branches {
                    w.walk(f);
                    t.walk(f);
                }
                if let Some(d) = default {
                    d.walk(f);
                }
            }
            Expr::ListComprehension { variable, list, filter, body } => {
                list.walk(f);
                for e in [filter, body].into_iter().flatten() {
                    e.walk(&mut |x| {
                        if !matches!(x, Expr::Variable(v) if v == variable) {
                            f(x);
                        }
                    });
                }
            }
            Expr::Pattern(p) => {
                p.variables().into_iter().for_each(|v| f(&Expr::Variable(v.clone())));
                p.properties().for_each(|e| e.walk(f));
            }
        }
    }
}
