//! Recursive-descent parser for the supported Cypher subset.

use std::collections::HashMap;

use mygraph_core::{MyGraphError, Result, Value};

use crate::ast::*;
use crate::lexer::{tokenize, Tok, Token};

/// Deepest nesting of parentheses, lists, maps, function calls, `CASE`, `NOT`
/// and signs. Each level is a round of recursion in this parser, and running
/// out of stack aborts the whole process, so it must be an error before that.
pub const MAX_NESTING: usize = 100;

/// Tallest expression tree. Long chains such as `1 + 1 + …` do not nest, but
/// they build a tree as tall as the chain, which later stages walk recursively.
/// Chains of `AND`, `OR` and `XOR` are balanced, so they are not limited.
pub const MAX_HEIGHT: usize = 1000;

/// Parses a script of `;`-separated statements.
pub fn parse(src: &str) -> Result<Vec<Statement>> {
    let mut p = Parser { src, toks: tokenize(src)?, pos: 0, nesting: 0, height: 0, names: HashMap::new() };
    let mut stmts = Vec::new();
    loop {
        while p.eat(&Tok::Semi) {}
        if p.at_eof() {
            let mut names: Vec<Name> = p.names.into_values().collect();
            names.sort_unstable_by_key(Name::id);
            let names: std::sync::Arc<[Name]> = names.into();
            for s in &mut stmts {
                if let Statement::Query(q) = s {
                    q.names = names.clone();
                }
            }
            return Ok(stmts);
        }
        stmts.push(p.statement()?);
        if !p.eat(&Tok::Semi) && !p.at_eof() {
            return Err(p.error("expected `;` or end of input"));
        }
    }
}

struct Parser<'a> {
    src: &'a str,
    toks: Vec<Token>,
    pos: usize,
    /// Current nesting, at most [`MAX_NESTING`].
    nesting: usize,
    /// Height of the expression parsed last, at most [`MAX_HEIGHT`].
    height: usize,
    /// The names seen so far.
    names: HashMap<String, Name>,
}

fn describe(t: &Tok) -> String {
    match t {
        Tok::Ident(s) => format!("`{s}`"),
        Tok::QuotedIdent(s) => format!("`{s}`"),
        Tok::Str(s) => format!("string {s:?}"),
        Tok::Int(i) => format!("`{i}`"),
        Tok::Float(f) => format!("`{f}`"),
        Tok::Param(p) => format!("`${p}`"),
        Tok::Eof => "end of input".into(),
        other => format!("{other:?}"),
    }
}

impl Parser<'_> {
    // ---- token helpers ----

    fn peek(&self) -> &Tok {
        &self.toks[self.pos].tok
    }

    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.pos + n).min(self.toks.len() - 1)].tok
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek(), Tok::Eof)
    }

    fn advance(&mut self) -> &Token {
        let t = &self.toks[self.pos];
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn error(&self, message: impl Into<String>) -> MyGraphError {
        let t = &self.toks[self.pos];
        MyGraphError::Syntax {
            message: format!("{} (found {})", message.into(), describe(&t.tok)),
            line: t.line,
            column: t.column,
        }
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        if self.peek() == tok {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, tok: &Tok, what: &str) -> Result<()> {
        if self.eat(tok) {
            Ok(())
        } else {
            Err(self.error(format!("expected {what}")))
        }
    }

    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Tok::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn is_kw(&self, kw: &str) -> bool {
        self.is_kw_at(0, kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.error(format!("expected `{kw}`")))
        }
    }

    /// The [`Name`] for `text`, the same one every time.
    fn name(&mut self, text: String) -> Name {
        let id = self.names.len() as u32;
        self.names.entry(text).or_insert_with_key(|t| Name::new(id, t)).clone()
    }

    fn variable(&mut self, what: &str) -> Result<Name> {
        let text = self.ident(what)?;
        Ok(self.name(text))
    }

    fn ident(&mut self, what: &str) -> Result<String> {
        match self.peek().clone() {
            Tok::Ident(s) | Tok::QuotedIdent(s) => {
                self.advance();
                Ok(s)
            }
            _ => Err(self.error(format!("expected {what}"))),
        }
    }

    fn prev_end(&self) -> usize {
        self.toks[self.pos.saturating_sub(1)].end
    }

    // ---- statements ----

    fn statement(&mut self) -> Result<Statement> {
        if self.is_kw("CREATE")
            && (self.is_kw_at(1, "INDEX") || (self.is_kw_at(1, "RANGE") && self.is_kw_at(2, "INDEX")))
        {
            return self.create_index();
        }
        if self.is_kw("CREATE") && self.is_kw_at(1, "CONSTRAINT") {
            return self.create_constraint();
        }
        if self.is_kw("DROP") && self.is_kw_at(1, "CONSTRAINT") {
            self.advance();
            self.advance();
            let name = self.ident("a constraint name")?;
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            return Ok(Statement::Admin(AdminCommand::DropConstraint { name, if_exists }));
        }
        if self.is_kw("DROP") && self.is_kw_at(1, "INDEX") {
            self.advance();
            self.advance();
            let target = if self.eat_kw("ON") {
                let (label, key) = self.memgraph_index_target()?;
                IndexTarget::On { label, key }
            } else {
                IndexTarget::Name(self.ident("an index name or `ON`")?)
            };
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            return Ok(Statement::Admin(AdminCommand::DropIndex { target, if_exists }));
        }
        if self.is_kw("CREATE") && (self.is_kw_at(1, "DATABASE") || self.is_kw_at(1, "SCHEMA")) {
            self.advance();
            let is_db = self.eat_kw("DATABASE");
            if !is_db {
                self.expect_kw("SCHEMA")?;
            }
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.ident("a name")?;
            return Ok(Statement::Admin(if is_db {
                AdminCommand::CreateDatabase { name, if_not_exists }
            } else {
                AdminCommand::CreateSchema { name, if_not_exists }
            }));
        }
        if self.eat_kw("DROP") {
            let is_db = self.eat_kw("DATABASE");
            if !is_db && !self.eat_kw("SCHEMA") {
                return Err(self.error("expected `DATABASE`, `SCHEMA` or `INDEX`"));
            }
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.ident("a name")?;
            return Ok(Statement::Admin(if is_db {
                AdminCommand::DropDatabase { name, if_exists }
            } else {
                AdminCommand::DropSchema { name, if_exists }
            }));
        }
        if self.eat_kw("USE") {
            if self.eat_kw("SCHEMA") {
                return Ok(Statement::Admin(AdminCommand::UseSchema(self.ident("a schema name")?)));
            }
            self.eat_kw("DATABASE");
            return Ok(Statement::Admin(AdminCommand::UseDatabase(self.ident("a database name")?)));
        }
        if self.eat_kw("SHOW") {
            if self.eat_kw("DATABASES") {
                return Ok(Statement::Admin(AdminCommand::ShowDatabases));
            }
            if self.eat_kw("SCHEMAS") {
                return Ok(Statement::Admin(AdminCommand::ShowSchemas));
            }
            if self.eat_kw("INDEXES") || self.eat_kw("INDEX") {
                return Ok(Statement::Admin(AdminCommand::ShowIndexes));
            }
            if self.eat_kw("CONSTRAINTS") || self.eat_kw("CONSTRAINT") {
                return Ok(Statement::Admin(AdminCommand::ShowConstraints));
            }
            return Err(self.error("expected `DATABASES`, `SCHEMAS`, `INDEXES` or `CONSTRAINTS`"));
        }
        if self.eat_kw("BEGIN") {
            return Ok(Statement::Begin);
        }
        if self.eat_kw("COMMIT") {
            return Ok(Statement::Commit);
        }
        if self.eat_kw("ROLLBACK") {
            return Ok(Statement::Rollback);
        }
        Ok(Statement::Query(self.query()?))
    }

    /// `CREATE [RANGE] INDEX [name] [IF NOT EXISTS] FOR (n:Label) ON (n.key)` (Neo4j)
    /// or `CREATE INDEX ON :Label(key)` (Memgraph).
    fn create_index(&mut self) -> Result<Statement> {
        self.expect_kw("CREATE")?;
        self.eat_kw("RANGE");
        self.expect_kw("INDEX")?;
        if self.eat_kw("ON") {
            let (label, key) = self.memgraph_index_target()?;
            // Memgraph treats an existing index as success
            return Ok(Statement::Admin(AdminCommand::CreateIndex { name: None, label, key, if_not_exists: true }));
        }
        let name = if self.is_kw("IF") || self.is_kw("FOR") { None } else { Some(self.ident("an index name")?) };
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        self.expect_kw("FOR")?;
        self.expect(&Tok::LParen, "`(`")?;
        let var = self.ident("a variable")?;
        self.expect(&Tok::Colon, "`:`")?;
        let label = self.ident("a label")?;
        self.expect(&Tok::RParen, "`)`")?;
        self.expect_kw("ON")?;
        self.expect(&Tok::LParen, "`(`")?;
        let v2 = self.ident("a variable")?;
        if v2 != var {
            return Err(self.error(format!("expected variable `{var}`")));
        }
        self.expect(&Tok::Dot, "`.`")?;
        let key = self.ident("a property name")?;
        if self.peek() == &Tok::Comma {
            return Err(self.error("composite indexes are not supported yet"));
        }
        self.expect(&Tok::RParen, "`)`")?;
        Ok(Statement::Admin(AdminCommand::CreateIndex { name, label, key, if_not_exists }))
    }

    /// `CREATE CONSTRAINT [name] [IF NOT EXISTS] FOR (n:L) REQUIRE n.k IS UNIQUE | IS NOT NULL` (Neo4j)
    /// or `CREATE CONSTRAINT ON (n:L) ASSERT n.k IS UNIQUE | ASSERT EXISTS (n.k)` (Memgraph).
    fn create_constraint(&mut self) -> Result<Statement> {
        self.expect_kw("CREATE")?;
        self.expect_kw("CONSTRAINT")?;
        let memgraph = self.is_kw("ON") && self.peek_at(1) == &Tok::LParen;
        let (name, if_not_exists) = if memgraph {
            // Memgraph treats an existing constraint as success
            (None, true)
        } else {
            let name =
                if self.is_kw("IF") || self.is_kw("FOR") { None } else { Some(self.ident("a constraint name")?) };
            let if_not_exists = if self.eat_kw("IF") {
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            (name, if_not_exists)
        };
        self.expect_kw(if memgraph { "ON" } else { "FOR" })?;
        self.expect(&Tok::LParen, "`(`")?;
        let var = self.ident("a variable")?;
        self.expect(&Tok::Colon, "`:`")?;
        let label = self.ident("a label")?;
        self.expect(&Tok::RParen, "`)`")?;
        self.expect_kw(if memgraph { "ASSERT" } else { "REQUIRE" })?;
        if memgraph && self.eat_kw("EXISTS") {
            self.expect(&Tok::LParen, "`(`")?;
            let key = self.constraint_property(&var)?;
            self.expect(&Tok::RParen, "`)`")?;
            return Ok(Statement::Admin(AdminCommand::CreateConstraint {
                name,
                label,
                key,
                kind: ConstraintKind::NotNull,
                if_not_exists,
            }));
        }
        let parens = self.eat(&Tok::LParen);
        let key = self.constraint_property(&var)?;
        if self.peek() == &Tok::Comma {
            return Err(self.error("composite constraints are not supported yet"));
        }
        if parens {
            self.expect(&Tok::RParen, "`)`")?;
        }
        self.expect_kw("IS")?;
        let kind = if self.eat_kw("UNIQUE") {
            ConstraintKind::Unique
        } else if self.eat_kw("NOT") {
            self.expect_kw("NULL")?;
            ConstraintKind::NotNull
        } else {
            return Err(self.error("expected `UNIQUE` or `NOT NULL`"));
        };
        Ok(Statement::Admin(AdminCommand::CreateConstraint { name, label, key, kind, if_not_exists }))
    }

    /// `var.key`, where `var` must be the constraint's variable.
    fn constraint_property(&mut self, var: &str) -> Result<String> {
        let v = self.ident("a variable")?;
        if v != var {
            return Err(self.error(format!("expected variable `{var}`")));
        }
        self.expect(&Tok::Dot, "`.`")?;
        self.ident("a property name")
    }

    /// `:Label(key)`
    fn memgraph_index_target(&mut self) -> Result<(String, String)> {
        self.expect(&Tok::Colon, "`:`")?;
        let label = self.ident("a label")?;
        self.expect(&Tok::LParen, "`(`")?;
        let key = self.ident("a property name")?;
        self.expect(&Tok::RParen, "`)`")?;
        Ok((label, key))
    }

    fn query(&mut self) -> Result<Query> {
        let mut parts = vec![self.single_query()?];
        let mut union_all: Option<bool> = None;
        while self.is_kw("UNION") {
            if !matches!(parts.last().and_then(|p| p.clauses.last()), Some(Clause::Return(_))) {
                return Err(self.error("each part of a UNION must end with RETURN"));
            }
            self.advance();
            let all = self.eat_kw("ALL");
            if union_all.is_some_and(|a| a != all) {
                return Err(self.error("UNION and UNION ALL cannot be mixed in one query"));
            }
            union_all = Some(all);
            let part = self.single_query()?;
            if !matches!(part.clauses.last(), Some(Clause::Return(_))) {
                return Err(self.error("each part of a UNION must end with RETURN"));
            }
            parts.push(part);
        }
        Ok(Query { parts, union_all: union_all.unwrap_or(false), names: Vec::new().into() })
    }

    fn single_query(&mut self) -> Result<SingleQuery> {
        let mut clauses = Vec::new();
        while !matches!(self.peek(), Tok::Semi | Tok::Eof) && !self.is_kw("UNION") {
            if matches!(clauses.last(), Some(Clause::Return(_))) {
                return Err(self.error("RETURN must be the last clause of a query"));
            }
            clauses.push(self.clause()?);
        }
        match clauses.last() {
            None => Err(self.error("expected a query")),
            Some(Clause::Match { .. } | Clause::With { .. } | Clause::Unwind { .. }) => {
                Err(self.error("a query cannot end with MATCH, WITH or UNWIND; add a RETURN or an updating clause"))
            }
            Some(Clause::Call { .. }) if clauses.len() > 1 => {
                Err(self.error("a CALL inside a query must be followed by RETURN or an updating clause"))
            }
            _ => Ok(SingleQuery { clauses }),
        }
    }

    fn clause(&mut self) -> Result<Clause> {
        if self.is_kw("OPTIONAL") || self.is_kw("MATCH") {
            let optional = self.eat_kw("OPTIONAL");
            self.expect_kw("MATCH")?;
            let patterns = self.patterns()?;
            let filter = if self.eat_kw("WHERE") { Some(self.expr()?) } else { None };
            return Ok(Clause::Match { optional, patterns, filter });
        }
        if self.eat_kw("CREATE") {
            return Ok(Clause::Create { patterns: self.patterns()? });
        }
        if self.eat_kw("MERGE") {
            let pattern = self.path()?;
            if self.peek() == &Tok::Comma {
                return Err(self.error("MERGE takes a single pattern; use one MERGE per pattern"));
            }
            let (mut on_create, mut on_match) = (Vec::new(), Vec::new());
            while self.eat_kw("ON") {
                let target = if self.eat_kw("CREATE") {
                    &mut on_create
                } else if self.eat_kw("MATCH") {
                    &mut on_match
                } else {
                    return Err(self.error("expected `CREATE` or `MATCH` after `ON`"));
                };
                self.expect_kw("SET")?;
                let items = self.set_items()?;
                target.extend(items);
            }
            return Ok(Clause::Merge { pattern, on_create, on_match });
        }
        if self.eat_kw("SET") {
            return Ok(Clause::Set { items: self.set_items()? });
        }
        if self.eat_kw("REMOVE") {
            let mut items = vec![self.remove_item()?];
            while self.eat(&Tok::Comma) {
                items.push(self.remove_item()?);
            }
            return Ok(Clause::Remove { items });
        }
        if self.is_kw("DETACH") || self.is_kw("DELETE") {
            let detach = self.eat_kw("DETACH");
            self.expect_kw("DELETE")?;
            let mut exprs = vec![self.expr()?];
            while self.eat(&Tok::Comma) {
                exprs.push(self.expr()?);
            }
            return Ok(Clause::Delete { detach, exprs });
        }
        if self.eat_kw("UNWIND") {
            let expr = self.expr()?;
            self.expect_kw("AS")?;
            let variable = self.variable("a variable")?;
            return Ok(Clause::Unwind { expr, variable });
        }
        if self.eat_kw("WITH") {
            let projection = self.projection(true)?;
            let filter = if self.eat_kw("WHERE") { Some(self.expr()?) } else { None };
            return Ok(Clause::With { projection, filter });
        }
        if self.eat_kw("RETURN") {
            return Ok(Clause::Return(self.projection(false)?));
        }
        if self.eat_kw("CALL") {
            return self.call();
        }
        Err(self.error("expected a clause (MATCH, CREATE, MERGE, SET, REMOVE, DELETE, UNWIND, WITH, CALL or RETURN)"))
    }

    /// After `CALL`: `ns.name(args) [YIELD a [AS b], … | YIELD *] [WHERE expr]`.
    fn call(&mut self) -> Result<Clause> {
        if self.peek() == &Tok::LBrace {
            return Err(self.error("CALL subqueries are not supported yet"));
        }
        let mut procedure = self.ident("a procedure name")?;
        while self.eat(&Tok::Dot) {
            procedure.push('.');
            procedure.push_str(&self.ident("a procedure name")?);
        }
        self.expect(&Tok::LParen, "`(`")?;
        let mut args = Vec::new();
        if !self.eat(&Tok::RParen) {
            args.push(self.expr()?);
            while self.eat(&Tok::Comma) {
                args.push(self.expr()?);
            }
            self.expect(&Tok::RParen, "`)`")?;
        }
        let mut yields = None;
        let mut filter = None;
        if self.eat_kw("YIELD") {
            if !self.eat(&Tok::Star) {
                let mut items = Vec::new();
                loop {
                    let name = self.ident("an output column")?;
                    let alias = if self.eat_kw("AS") { Some(self.variable("a variable")?) } else { None };
                    items.push((name, alias));
                    if !self.eat(&Tok::Comma) {
                        break;
                    }
                }
                yields = Some(items);
            }
            if self.eat_kw("WHERE") {
                filter = Some(self.expr()?);
            }
        }
        let columns: Vec<String> = match &yields {
            None => crate::executor::procedure(&procedure)
                .map(|p| p.outputs.iter().map(|o| o.to_string()).collect())
                .unwrap_or_default(),
            Some(items) => {
                items.iter().map(|(name, alias)| alias.as_ref().map_or(name.clone(), |a| a.to_string())).collect()
            }
        };
        let columns = columns.into_iter().map(|c| self.name(c)).collect();
        Ok(Clause::Call { procedure, args, yields, columns, filter })
    }

    fn set_items(&mut self) -> Result<Vec<SetItem>> {
        let mut items = vec![self.set_item()?];
        while self.eat(&Tok::Comma) {
            items.push(self.set_item()?);
        }
        Ok(items)
    }

    fn set_item(&mut self) -> Result<SetItem> {
        let variable = self.variable("a variable")?;
        if self.eat(&Tok::Dot) {
            let key = self.ident("a property name")?;
            self.expect(&Tok::Eq, "`=`")?;
            return Ok(SetItem::Property { variable, key, value: self.expr()? });
        }
        if self.eat(&Tok::Eq) {
            return Ok(SetItem::Replace { variable, value: self.expr()? });
        }
        if self.eat(&Tok::PlusEq) {
            return Ok(SetItem::Merge { variable, value: self.expr()? });
        }
        if matches!(self.peek(), Tok::Colon) {
            return Ok(SetItem::Labels { variable, labels: self.labels()? });
        }
        Err(self.error("expected `.property =`, `=`, `+=` or `:Label`"))
    }

    fn remove_item(&mut self) -> Result<RemoveItem> {
        let variable = self.variable("a variable")?;
        if self.eat(&Tok::Dot) {
            return Ok(RemoveItem::Property { variable, key: self.ident("a property name")? });
        }
        if matches!(self.peek(), Tok::Colon) {
            return Ok(RemoveItem::Labels { variable, labels: self.labels()? });
        }
        Err(self.error("expected `.property` or `:Label`"))
    }

    fn labels(&mut self) -> Result<Vec<String>> {
        let mut labels = Vec::new();
        while self.eat(&Tok::Colon) {
            labels.push(self.ident("a label")?);
        }
        Ok(labels)
    }

    fn projection(&mut self, is_with: bool) -> Result<Projection> {
        let distinct = self.eat_kw("DISTINCT");
        let mut star = false;
        let mut items = Vec::new();
        if self.eat(&Tok::Star) {
            star = true;
            while self.eat(&Tok::Comma) {
                items.push(self.projection_item(is_with)?);
            }
        } else {
            items.push(self.projection_item(is_with)?);
            while self.eat(&Tok::Comma) {
                items.push(self.projection_item(is_with)?);
            }
        }
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.expr()?;
                let descending = if self.eat_kw("DESC") || self.eat_kw("DESCENDING") {
                    true
                } else {
                    let _ = self.eat_kw("ASC") || self.eat_kw("ASCENDING");
                    false
                };
                order_by.push(SortItem { expr, descending });
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        let skip = if self.eat_kw("SKIP") { Some(self.expr()?) } else { None };
        let limit = if self.eat_kw("LIMIT") { Some(self.expr()?) } else { None };
        Ok(Projection { distinct, star, items, order_by, skip, limit })
    }

    fn projection_item(&mut self, is_with: bool) -> Result<ProjectionItem> {
        let start_tok = self.pos;
        let start = self.toks[self.pos].start;
        let expr = self.expr()?;
        let end = self.prev_end();
        if self.eat_kw("AS") {
            return Ok(ProjectionItem { expr, name: self.variable("an alias")? });
        }
        if let Expr::Variable(v) = &expr {
            return Ok(ProjectionItem { name: v.clone(), expr });
        }
        if is_with {
            let t = &self.toks[start_tok];
            return Err(MyGraphError::Syntax {
                message: "expressions in WITH must be aliased (use AS)".into(),
                line: t.line,
                column: t.column,
            });
        }
        let name = self.name(self.src[start..end].trim().to_string());
        Ok(ProjectionItem { expr, name })
    }

    // ---- patterns ----

    fn patterns(&mut self) -> Result<Vec<PathPattern>> {
        let mut out = vec![self.path()?];
        while self.eat(&Tok::Comma) {
            out.push(self.path()?);
        }
        Ok(out)
    }

    fn path(&mut self) -> Result<PathPattern> {
        let mut name = None;
        if matches!(self.peek(), Tok::Ident(_) | Tok::QuotedIdent(_)) && matches!(self.peek_at(1), Tok::Eq) {
            name = Some(self.variable("a path name")?);
            self.advance();
        }
        let shortest = if self.is_kw("shortestPath") && matches!(self.peek_at(1), Tok::LParen) {
            Some(Shortest::One)
        } else if self.is_kw("allShortestPaths") && matches!(self.peek_at(1), Tok::LParen) {
            Some(Shortest::All)
        } else {
            None
        };
        if shortest.is_some() {
            self.advance();
            self.advance();
        }
        let start = self.node_pattern()?;
        let mut steps = Vec::new();
        while matches!(self.peek(), Tok::Minus | Tok::Lt) {
            let rel = self.rel_pattern()?;
            let node = self.node_pattern()?;
            steps.push((rel, node));
        }
        let mut weight = None;
        if shortest.is_some() {
            if self.eat(&Tok::Comma) {
                weight = Some(self.shortest_options()?);
            }
            self.expect(&Tok::RParen, "`)` to close shortestPath")?;
            if steps.len() != 1 {
                return Err(self.error("shortestPath needs a pattern with exactly one relationship"));
            }
            if steps[0].0.length.is_some_and(|l| l.min > 1) {
                return Err(self.error("shortestPath supports a minimum length of 0 or 1 only"));
            }
            if weight.is_some() {
                if shortest == Some(Shortest::All) {
                    return Err(self.error("allShortestPaths does not support a weight yet"));
                }
                if steps[0].0.length.is_none_or(|l| l.max.is_some()) {
                    return Err(self.error("a weighted shortestPath needs a relationship of any length, like `-[*]->`"));
                }
            }
        }
        Ok(PathPattern { name, shortest, weight, start, steps })
    }

    /// Whether the `(` of an expression starts a path pattern: a node followed
    /// by a relationship and another `(`. It only looks at the tokens ahead,
    /// since parsing nested parentheses twice would take exponential time.
    /// `(a) - 1`, `(a) < -1` and `(a) - [1][0]` stay arithmetic.
    fn at_pattern(&self) -> bool {
        let is = |i: usize, t: &Tok| self.toks.get(i).is_some_and(|x| x.tok == *t);
        let is_name = |i: usize| matches!(self.toks.get(i).map(|x| &x.tok), Some(Tok::Ident(_) | Tok::QuotedIdent(_)));
        let mut i = self.pos + 1;
        i += usize::from(is_name(i));
        while is(i, &Tok::Colon) && is_name(i + 1) {
            i += 2;
        }
        if is(i, &Tok::LBrace) {
            i = self.after_group(i);
        } else if matches!(self.toks.get(i).map(|x| &x.tok), Some(Tok::Param(_))) {
            i += 1;
        }
        if !is(i, &Tok::RParen) {
            return false;
        }
        i += 1;
        i += usize::from(is(i, &Tok::Lt));
        if !is(i, &Tok::Minus) {
            return false;
        }
        i += 1;
        if is(i, &Tok::LBracket) {
            i = self.after_group(i);
        }
        if !is(i, &Tok::Minus) {
            return false;
        }
        i += 1;
        i += usize::from(is(i, &Tok::Gt));
        is(i, &Tok::LParen)
    }

    /// The position after the bracket that closes the one at `open`.
    fn after_group(&self, open: usize) -> usize {
        let mut depth = 0;
        for (i, t) in self.toks.iter().enumerate().skip(open) {
            match t.tok {
                Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
                Tok::RParen | Tok::RBracket | Tok::RBrace => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return i + 1;
            }
        }
        self.toks.len()
    }

    /// `{weight: 'property'}` after the pattern of a shortest path. Returns the
    /// property name.
    fn shortest_options(&mut self) -> Result<String> {
        let Expr::Map(entries) = self.map_literal()? else { unreachable!("map_literal returns a map") };
        let mut weight = None;
        for (key, value) in entries {
            match (key.as_str(), value) {
                ("weight", Expr::Literal(Value::String(p))) => weight = Some(p),
                ("weight", _) => return Err(self.error("the shortestPath `weight` must be a property name string")),
                (other, _) => return Err(self.error(format!("unknown shortestPath option `{other}`"))),
            }
        }
        weight.ok_or_else(|| self.error("shortestPath options need a `weight`"))
    }

    /// After `*`: `n`, `n..`, `..m`, `n..m` or nothing.
    fn var_length(&mut self) -> Result<VarLength> {
        let int = |p: &mut Self| -> Result<Option<u32>> {
            match p.peek().clone() {
                Tok::Int(i) => {
                    p.advance();
                    u32::try_from(i).map(Some).map_err(|_| p.error("relationship length out of range"))
                }
                _ => Ok(None),
            }
        };
        let first = int(self)?;
        if self.peek() == &Tok::Dot && self.peek_at(1) == &Tok::Dot {
            self.advance();
            self.advance();
            let max = int(self)?;
            let min = first.unwrap_or(1);
            if max.is_some_and(|m| m < min) {
                return Err(self.error("the maximum length is smaller than the minimum"));
            }
            return Ok(VarLength { min, max });
        }
        Ok(match first {
            Some(n) => VarLength { min: n, max: Some(n) },
            None => VarLength { min: 1, max: None },
        })
    }

    fn properties(&mut self) -> Result<Option<Expr>> {
        match self.peek() {
            Tok::LBrace => {
                let before = self.height; // of the maps earlier in the pattern
                let map = self.map_literal()?;
                self.height = self.height.max(before);
                Ok(Some(map))
            }
            Tok::Param(p) => {
                let p = p.clone();
                self.advance();
                Ok(Some(Expr::Parameter(p)))
            }
            _ => Ok(None),
        }
    }

    fn node_pattern(&mut self) -> Result<NodePattern> {
        self.expect(&Tok::LParen, "`(` to start a node pattern")?;
        let variable = match self.peek() {
            Tok::Ident(_) | Tok::QuotedIdent(_) => Some(self.variable("a variable")?),
            _ => None,
        };
        let labels = self.labels()?;
        let properties = self.properties()?;
        self.expect(&Tok::RParen, "`)` to close the node pattern")?;
        Ok(NodePattern { variable, labels, properties })
    }

    fn rel_pattern(&mut self) -> Result<RelPattern> {
        let left = self.eat(&Tok::Lt);
        self.expect(&Tok::Minus, "`-`")?;
        let (mut variable, mut types, mut properties, mut length) = (None, Vec::new(), None, None);
        if self.eat(&Tok::LBracket) {
            if matches!(self.peek(), Tok::Ident(_) | Tok::QuotedIdent(_)) {
                variable = Some(self.variable("a variable")?);
            }
            if self.eat(&Tok::Colon) {
                types.push(self.ident("a relationship type")?);
                while self.eat(&Tok::Pipe) {
                    self.eat(&Tok::Colon);
                    types.push(self.ident("a relationship type")?);
                }
            }
            if self.eat(&Tok::Star) {
                length = Some(self.var_length()?);
            }
            properties = self.properties()?;
            self.expect(&Tok::RBracket, "`]` to close the relationship pattern")?;
        }
        self.expect(&Tok::Minus, "`-`")?;
        let right = self.eat(&Tok::Gt);
        let direction = match (left, right) {
            (false, true) => Direction::Outgoing,
            (true, false) => Direction::Incoming,
            (false, false) => Direction::Both,
            (true, true) => return Err(self.error("a relationship cannot point in both directions")),
        };
        Ok(RelPattern { variable, types, properties, direction, length })
    }

    // ---- expressions (lowest to highest precedence) ----

    pub(crate) fn expr(&mut self) -> Result<Expr> {
        self.nested(Self::or_expr)
    }

    /// Runs `parse` one nesting level deeper. Every recursive call goes
    /// through here.
    fn nested(&mut self, parse: fn(&mut Self) -> Result<Expr>) -> Result<Expr> {
        if self.nesting == MAX_NESTING {
            return Err(self.error(format!("the expression is nested more than {MAX_NESTING} levels deep")));
        }
        self.nesting += 1;
        let e = parse(self);
        self.nesting -= 1;
        e
    }

    /// Records the height of an expression whose tallest operand has height `operands`.
    fn grow(&mut self, operands: usize) -> Result<()> {
        if operands >= MAX_HEIGHT {
            return Err(self.error(format!("the expression chains more than {MAX_HEIGHT} operations")));
        }
        self.height = operands + 1;
        Ok(())
    }

    /// `left op right`, where `right` was parsed last and `left` has height `left_height`.
    fn binary(&mut self, op: BinaryOp, left: Expr, left_height: usize, right: Expr) -> Result<Expr> {
        self.grow(left_height.max(self.height))?;
        Ok(Expr::Binary(op, Box::new(left), Box::new(right)))
    }

    fn unary_op(&mut self, op: UnaryOp, operand: fn(&mut Self) -> Result<Expr>) -> Result<Expr> {
        let e = self.nested(operand)?;
        self.grow(self.height)?;
        Ok(Expr::Unary(op, Box::new(e)))
    }

    /// Operands joined by an associative logical operator.
    fn logical(&mut self, op: BinaryOp, kw: &str, operand: fn(&mut Self) -> Result<Expr>) -> Result<Expr> {
        let first = operand(self)?;
        if !self.is_kw(kw) {
            return Ok(first);
        }
        let mut operands = vec![(first, self.height)];
        while self.eat_kw(kw) {
            let e = operand(self)?;
            operands.push((e, self.height));
        }
        self.balanced(op, operands)
    }

    /// Joins `(expression, height)` operands into a tree of logarithmic
    /// height. The operands keep their order, so they are evaluated (and
    /// short-circuited) as in a left-to-right chain.
    fn balanced(&mut self, op: BinaryOp, mut operands: Vec<(Expr, usize)>) -> Result<Expr> {
        while operands.len() > 1 {
            let mut joined = Vec::with_capacity(operands.len().div_ceil(2));
            let mut it = operands.into_iter();
            while let Some((left, left_height)) = it.next() {
                joined.push(match it.next() {
                    Some((right, right_height)) => {
                        self.height = right_height;
                        (self.binary(op, left, left_height, right)?, self.height)
                    }
                    None => (left, left_height),
                });
            }
            operands = joined;
        }
        let (e, height) = operands.pop().expect("at least one operand");
        self.height = height;
        Ok(e)
    }

    fn or_expr(&mut self) -> Result<Expr> {
        self.logical(BinaryOp::Or, "OR", Self::xor_expr)
    }

    fn xor_expr(&mut self) -> Result<Expr> {
        self.logical(BinaryOp::Xor, "XOR", Self::and_expr)
    }

    fn and_expr(&mut self) -> Result<Expr> {
        self.logical(BinaryOp::And, "AND", Self::not_expr)
    }

    fn not_expr(&mut self) -> Result<Expr> {
        if self.eat_kw("NOT") {
            return self.unary_op(UnaryOp::Not, Self::not_expr);
        }
        self.comparison()
    }

    /// Chained comparisons (`a < b < c`) expand to `a < b AND b < c`.
    fn comparison(&mut self) -> Result<Expr> {
        let mut left = self.predicate()?;
        let mut left_height = self.height;
        let mut parts: Vec<(Expr, usize)> = Vec::new();
        loop {
            let op = match self.peek() {
                Tok::Eq => BinaryOp::Eq,
                Tok::Neq => BinaryOp::Neq,
                Tok::Lt => BinaryOp::Lt,
                Tok::Le => BinaryOp::Le,
                Tok::Gt => BinaryOp::Gt,
                Tok::Ge => BinaryOp::Ge,
                _ => break,
            };
            self.advance();
            let right = self.predicate()?;
            let right_height = self.height;
            let part = self.binary(op, left, left_height, right.clone())?;
            parts.push((part, self.height));
            (left, left_height) = (right, right_height);
        }
        if parts.is_empty() {
            return Ok(left);
        }
        self.balanced(BinaryOp::And, parts)
    }

    /// String, list and null predicates.
    fn predicate(&mut self) -> Result<Expr> {
        let mut e = self.additive()?;
        loop {
            let height = self.height;
            let op = if self.is_kw("STARTS") && self.is_kw_at(1, "WITH") {
                self.advance();
                self.advance();
                BinaryOp::StartsWith
            } else if self.is_kw("ENDS") && self.is_kw_at(1, "WITH") {
                self.advance();
                self.advance();
                BinaryOp::EndsWith
            } else if self.eat_kw("CONTAINS") {
                BinaryOp::Contains
            } else if self.eat(&Tok::RegexMatch) {
                BinaryOp::RegexMatch
            } else if self.eat_kw("IN") {
                BinaryOp::In
            } else if self.eat_kw("IS") {
                let negated = self.eat_kw("NOT");
                self.expect_kw("NULL")?;
                self.grow(height)?;
                e = Expr::IsNull { expr: Box::new(e), negated };
                continue;
            } else {
                return Ok(e);
            };
            let right = self.additive()?;
            e = self.binary(op, e, height, right)?;
        }
    }

    fn additive(&mut self) -> Result<Expr> {
        let mut e = self.multiplicative()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => BinaryOp::Add,
                Tok::Minus => BinaryOp::Sub,
                _ => return Ok(e),
            };
            self.advance();
            let height = self.height;
            let right = self.multiplicative()?;
            e = self.binary(op, e, height, right)?;
        }
    }

    fn multiplicative(&mut self) -> Result<Expr> {
        let mut e = self.power()?;
        loop {
            let op = match self.peek() {
                Tok::Star => BinaryOp::Mul,
                Tok::Slash => BinaryOp::Div,
                Tok::Percent => BinaryOp::Mod,
                _ => return Ok(e),
            };
            self.advance();
            let height = self.height;
            let right = self.power()?;
            e = self.binary(op, e, height, right)?;
        }
    }

    fn power(&mut self) -> Result<Expr> {
        let mut e = self.unary()?;
        while self.eat(&Tok::Caret) {
            let height = self.height;
            let right = self.unary()?;
            e = self.binary(BinaryOp::Pow, e, height, right)?;
        }
        Ok(e)
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat(&Tok::Minus) {
            // Fold negative numeric literals so i64::MIN is representable.
            if let Tok::Int(i) = self.peek() {
                let i = *i;
                self.advance();
                self.height = 1;
                return self.postfix(Expr::Literal(Value::Integer(-i)));
            }
            return self.unary_op(UnaryOp::Neg, Self::unary);
        }
        if self.eat(&Tok::Plus) {
            return self.unary_op(UnaryOp::Pos, Self::unary);
        }
        let atom = self.atom()?;
        self.postfix(atom)
    }

    fn postfix(&mut self, mut e: Expr) -> Result<Expr> {
        loop {
            let height = self.height;
            match self.peek() {
                Tok::Dot => {
                    self.advance();
                    self.grow(height)?;
                    e = Expr::Property(Box::new(e), self.ident("a property name")?);
                }
                Tok::LBracket => {
                    self.advance();
                    if matches!(self.peek(), Tok::Dot) {
                        return Err(self.error("list slicing is not supported yet"));
                    }
                    let idx = self.expr()?;
                    if matches!(self.peek(), Tok::Dot) {
                        return Err(self.error("list slicing is not supported yet"));
                    }
                    self.expect(&Tok::RBracket, "`]`")?;
                    self.grow(height.max(self.height))?;
                    e = Expr::Index(Box::new(e), Box::new(idx));
                }
                Tok::Colon => {
                    self.grow(height)?;
                    e = Expr::HasLabels(Box::new(e), self.labels()?);
                }
                _ => return Ok(e),
            }
        }
    }

    fn map_literal(&mut self) -> Result<Expr> {
        self.expect(&Tok::LBrace, "`{`")?;
        let mut entries = Vec::new();
        let mut height = 0;
        if !self.eat(&Tok::RBrace) {
            loop {
                let key = match self.peek().clone() {
                    Tok::Str(s) => {
                        self.advance();
                        s
                    }
                    _ => self.ident("a map key")?,
                };
                self.expect(&Tok::Colon, "`:` after map key")?;
                entries.push((key, self.expr()?));
                height = height.max(self.height);
                if self.eat(&Tok::RBrace) {
                    break;
                }
                self.expect(&Tok::Comma, "`,` or `}`")?;
            }
        }
        self.grow(height)?;
        Ok(Expr::Map(entries))
    }

    /// Comma-separated expressions up to `close`, for lists and arguments.
    fn exprs_until(&mut self, close: &Tok, what: &str) -> Result<Vec<Expr>> {
        let mut items = Vec::new();
        let mut height = 0;
        if !self.eat(close) {
            loop {
                items.push(self.expr()?);
                height = height.max(self.height);
                if self.eat(close) {
                    break;
                }
                self.expect(&Tok::Comma, what)?;
            }
        }
        self.grow(height)?;
        Ok(items)
    }

    fn atom(&mut self) -> Result<Expr> {
        self.height = 1; // composite expressions update it
        match self.peek().clone() {
            Tok::Int(i) => {
                self.advance();
                Ok(Expr::Literal(Value::Integer(i)))
            }
            Tok::Float(f) => {
                self.advance();
                Ok(Expr::Literal(Value::Float(f)))
            }
            Tok::Str(s) => {
                self.advance();
                Ok(Expr::Literal(Value::String(s)))
            }
            Tok::Param(p) => {
                self.advance();
                Ok(Expr::Parameter(p))
            }
            Tok::LParen if self.at_pattern() => {
                let p = self.path()?;
                self.grow(self.height)?;
                Ok(Expr::Pattern(Box::new(p)))
            }
            Tok::LParen => {
                self.advance();
                let e = self.expr()?;
                self.expect(&Tok::RParen, "`)`")?;
                Ok(e)
            }
            Tok::LBracket if self.at_comprehension() => self.list_comprehension(),
            Tok::LBracket => {
                self.advance();
                Ok(Expr::List(self.exprs_until(&Tok::RBracket, "`,` or `]`")?))
            }
            Tok::LBrace => self.map_literal(),
            Tok::QuotedIdent(s) => {
                self.advance();
                Ok(Expr::Variable(self.name(s)))
            }
            Tok::Ident(s) => {
                let followed_by_paren = matches!(self.peek_at(1), Tok::LParen);
                if !followed_by_paren {
                    if s.eq_ignore_ascii_case("true") {
                        self.advance();
                        return Ok(Expr::Literal(Value::Boolean(true)));
                    }
                    if s.eq_ignore_ascii_case("false") {
                        self.advance();
                        return Ok(Expr::Literal(Value::Boolean(false)));
                    }
                    if s.eq_ignore_ascii_case("null") {
                        self.advance();
                        return Ok(Expr::Literal(Value::Null));
                    }
                    if s.eq_ignore_ascii_case("case") {
                        self.advance();
                        return self.case_expr();
                    }
                    self.advance();
                    return Ok(Expr::Variable(self.name(s)));
                }
                self.advance();
                self.advance(); // (
                if s.eq_ignore_ascii_case("count") && matches!(self.peek(), Tok::Star) {
                    self.advance();
                    self.expect(&Tok::RParen, "`)`")?;
                    return Ok(Expr::CountStar);
                }
                let distinct = self.eat_kw("DISTINCT");
                let args = self.exprs_until(&Tok::RParen, "`,` or `)`")?;
                Ok(Expr::FunctionCall { name: s, args, distinct })
            }
            _ => Err(self.error("expected an expression")),
        }
    }

    /// Whether the `[` of an expression starts a list comprehension: a variable,
    /// `IN`, and no comma before the `WHERE`, `|` or `]` that ends the list.
    /// `[x IN a, y]` is a list of two values. It only looks at the tokens ahead,
    /// for the same reason as [`Parser::at_pattern`].
    fn at_comprehension(&self) -> bool {
        let is_variable = match self.peek_at(1) {
            Tok::Ident(s) => !["true", "false", "null"].iter().any(|k| s.eq_ignore_ascii_case(k)),
            Tok::QuotedIdent(_) => true,
            _ => false,
        };
        if !is_variable || !self.is_kw_at(2, "IN") {
            return false;
        }
        let mut i = self.pos + 3;
        while let Some(t) = self.toks.get(i) {
            match &t.tok {
                Tok::LParen | Tok::LBracket | Tok::LBrace => {
                    i = self.after_group(i);
                    continue;
                }
                Tok::Comma => return false,
                Tok::Pipe | Tok::RBracket => return true,
                // not the property `x.where` nor the label `x:Where`
                Tok::Ident(s)
                    if s.eq_ignore_ascii_case("WHERE") && !matches!(self.toks[i - 1].tok, Tok::Dot | Tok::Colon) =>
                {
                    return true;
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// `[x IN list WHERE condition | expression]`; the last two are optional.
    fn list_comprehension(&mut self) -> Result<Expr> {
        self.expect(&Tok::LBracket, "`[`")?;
        let variable = self.variable("a variable")?;
        self.expect_kw("IN")?;
        let list = Box::new(self.expr()?);
        let mut height = self.height;
        let mut part = |p: &mut Self, present: bool| -> Result<Option<Box<Expr>>> {
            if !present {
                return Ok(None);
            }
            let e = p.expr()?;
            height = height.max(p.height);
            Ok(Some(Box::new(e)))
        };
        let has_filter = self.eat_kw("WHERE");
        let filter = part(self, has_filter)?;
        let has_body = self.eat(&Tok::Pipe);
        let body = part(self, has_body)?;
        self.expect(&Tok::RBracket, if has_body { "`]`" } else { "`|` or `]`" })?;
        self.grow(height)?;
        Ok(Expr::ListComprehension { variable, list, filter, body })
    }

    fn case_expr(&mut self) -> Result<Expr> {
        let mut height = 0;
        let mut part = |p: &mut Self| -> Result<Expr> {
            let e = p.expr()?;
            height = height.max(p.height);
            Ok(e)
        };
        let operand = if self.is_kw("WHEN") { None } else { Some(Box::new(part(self)?)) };
        let mut branches = Vec::new();
        while self.eat_kw("WHEN") {
            let when = part(self)?;
            self.expect_kw("THEN")?;
            branches.push((when, part(self)?));
        }
        if branches.is_empty() {
            return Err(self.error("expected `WHEN`"));
        }
        let default = if self.eat_kw("ELSE") { Some(Box::new(part(self)?)) } else { None };
        self.expect_kw("END")?;
        self.grow(height)?;
        Ok(Expr::Case { operand, branches, default })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(src: &str) -> Statement {
        let mut s = parse(src).unwrap();
        assert_eq!(s.len(), 1);
        s.remove(0)
    }

    #[test]
    fn parses_create_and_match() {
        let stmts = parse(
            "CREATE (a:User {name: \"Alice\"}) CREATE (b:User {name: 'Bob'}) CREATE (a)-[:KNOWS]->(b);\n\
             MATCH (u:User)-[:KNOWS]->(f) RETURN u.name, f.name;",
        )
        .unwrap();
        assert_eq!(stmts.len(), 2);
        let Statement::Query(q) = &stmts[1] else { panic!() };
        let Clause::Return(p) = &q.parts[0].clauses[1] else { panic!() };
        assert_eq!(&*p.items[0].name, "u.name");
        let Clause::Match { patterns, .. } = &q.parts[0].clauses[0] else { panic!() };
        assert_eq!(patterns[0].steps[0].0.direction, Direction::Outgoing);
    }

    #[test]
    fn precedence() {
        let Statement::Query(q) = one("RETURN 1 + 2 * 3 = 7 AND NOT false AS x") else { panic!() };
        let Clause::Return(p) = &q.parts[0].clauses[0] else { panic!() };
        assert!(matches!(&p.items[0].expr, Expr::Binary(BinaryOp::And, _, _)));
        assert_eq!(&*p.items[0].name, "x");
    }

    fn error(src: &str) -> String {
        parse(src).unwrap_err().to_string()
    }

    #[test]
    fn deep_nesting_is_a_syntax_error() {
        let nested = |open: &str, close: &str, n: usize| format!("RETURN {}1{} AS x", open.repeat(n), close.repeat(n));
        for (open, close) in [("(", ")"), ("[", "]"), ("{a: ", "}"), ("abs(", ")"), ("CASE WHEN true THEN ", " END")] {
            // the expression itself is the first level
            assert!(parse(&nested(open, close, MAX_NESTING - 1)).is_ok(), "{open}");
            for n in [MAX_NESTING, 100_000] {
                assert!(error(&nested(open, close, n)).contains("nested more than"), "{open} x {n}");
            }
        }
        for sign in ["NOT ", "- ", "+ "] {
            assert!(parse(&nested(sign, "", MAX_NESTING - 1)).is_ok(), "{sign}");
            assert!(error(&nested(sign, "", 100_000)).contains("nested more than"), "{sign}");
        }
        // the levels are given back: many shallow expressions are fine
        assert!(parse(&format!("RETURN [{}1] AS x", "((1)), ".repeat(5000))).is_ok());
    }

    #[test]
    fn long_chains_are_a_syntax_error() {
        for link in [" + 1", " * 1", " ^ 1", " IN 1", " IS NULL", ".a", "[0]"] {
            let chain = |n: usize| format!("RETURN x{} AS x", link.repeat(n));
            assert!(parse(&chain(MAX_HEIGHT - 1)).is_ok(), "{link}");
            for n in [MAX_HEIGHT, 100_000] {
                assert!(error(&chain(n)).contains("chains more than"), "{link} x {n}");
            }
        }
        // chains inside nested expressions add up
        let mut e = "1".to_string();
        for _ in 0..20 {
            e = format!("({e}{})", " + 1".repeat(60));
        }
        assert!(error(&format!("RETURN {e} AS x")).contains("chains more than"));
    }

    #[test]
    fn logical_chains_are_balanced() {
        fn leaves(e: &Expr, op: BinaryOp, out: &mut Vec<String>) {
            match e {
                Expr::Binary(o, a, b) if *o == op => {
                    leaves(a, op, out);
                    leaves(b, op, out);
                }
                Expr::Variable(v) => out.push(v.to_string()),
                other => panic!("{other:?}"),
            }
        }
        for (kw, op) in [("AND", BinaryOp::And), ("OR", BinaryOp::Or), ("XOR", BinaryOp::Xor)] {
            let names: Vec<String> = (0..50_001).map(|i| format!("v{i}")).collect();
            let Statement::Query(q) = one(&format!("RETURN {} AS x", names.join(&format!(" {kw} ")))) else { panic!() };
            let Clause::Return(p) = &q.parts[0].clauses[0] else { panic!() };
            let mut found = Vec::new();
            leaves(&p.items[0].expr, op, &mut found);
            assert_eq!(found, names, "{kw} keeps the order of its operands");
        }
        assert!(parse(&format!("RETURN 1{} AS x", " < 2".repeat(50_000))).is_ok());
    }

    #[test]
    fn regex_binds_tighter_than_and() {
        let Statement::Query(q) = one("RETURN 'ab' =~ 'a.' AND true AS x") else { panic!() };
        let Clause::Return(p) = &q.parts[0].clauses[0] else { panic!() };
        let Expr::Binary(BinaryOp::And, l, _) = &p.items[0].expr else { panic!() };
        assert!(matches!(**l, Expr::Binary(BinaryOp::RegexMatch, _, _)));
    }

    #[test]
    fn admin_commands() {
        assert_eq!(
            one("CREATE DATABASE IF NOT EXISTS shop"),
            Statement::Admin(AdminCommand::CreateDatabase { name: "shop".into(), if_not_exists: true })
        );
        assert_eq!(one("use schema products"), Statement::Admin(AdminCommand::UseSchema("products".into())));
    }

    #[test]
    fn constraint_commands() {
        let unique = |name: Option<&str>, if_not_exists| {
            Statement::Admin(AdminCommand::CreateConstraint {
                name: name.map(str::to_string),
                label: "User".into(),
                key: "email".into(),
                kind: ConstraintKind::Unique,
                if_not_exists,
            })
        };
        assert_eq!(
            one("CREATE CONSTRAINT u IF NOT EXISTS FOR (n:User) REQUIRE n.email IS UNIQUE"),
            unique(Some("u"), true)
        );
        assert_eq!(one("CREATE CONSTRAINT FOR (n:User) REQUIRE (n.email) IS UNIQUE"), unique(None, false));
        assert_eq!(one("CREATE CONSTRAINT ON (n:User) ASSERT n.email IS UNIQUE"), unique(None, true));
        let Statement::Admin(AdminCommand::CreateConstraint { kind, .. }) =
            one("CREATE CONSTRAINT ON (n:User) ASSERT EXISTS (n.email)")
        else {
            panic!()
        };
        assert_eq!(kind, ConstraintKind::NotNull);
        let Statement::Admin(AdminCommand::CreateConstraint { kind, .. }) =
            one("CREATE CONSTRAINT FOR (n:User) REQUIRE n.email IS NOT NULL")
        else {
            panic!()
        };
        assert_eq!(kind, ConstraintKind::NotNull);
        assert_eq!(
            one("DROP CONSTRAINT u IF EXISTS"),
            Statement::Admin(AdminCommand::DropConstraint { name: "u".into(), if_exists: true })
        );
        assert_eq!(one("SHOW CONSTRAINTS"), Statement::Admin(AdminCommand::ShowConstraints));
        assert!(parse("CREATE CONSTRAINT FOR (n:User) REQUIRE m.email IS UNIQUE").is_err());
        assert!(parse("CREATE CONSTRAINT FOR (n:User) REQUIRE (n.a, n.b) IS UNIQUE").is_err());
    }

    #[test]
    fn errors_carry_positions() {
        let err = parse("MATCH (n)\nRETURN n.").unwrap_err();
        assert!(matches!(err, MyGraphError::Syntax { line: 2, column: 10, .. }), "{err}");
        assert!(parse("MATCH (n)").is_err());
        assert!(parse("WITH 1 + 1 RETURN 1").is_err());
    }
}
