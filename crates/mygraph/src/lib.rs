//! MyGraph embedded API.
//!
//! ```
//! use mygraph::{params, Database};
//!
//! let db = Database::in_memory()?;
//! db.execute("CREATE (:User {name: $name, age: $age})", params! { "name" => "Alice", "age" => 25 })?;
//! let result = db.execute("MATCH (u:User) RETURN u.name AS name", params! {})?;
//! assert_eq!(result.value(0, "name").and_then(|v| v.as_str()), Some("Alice"));
//! # Ok::<(), mygraph::MyGraphError>(())
//! ```
//!
//! Concurrency: a [`Database`] is `Send + Sync`. Scripts made only of
//! read-only queries (no CREATE, MERGE, SET, REMOVE or DELETE) see the database
//! as it was when they started, and do not wait for transactions nor for long
//! writes, only for the moment that a short one takes. Writes run one at a
//! time. An explicit [`Transaction`] makes other writes wait until it is
//! committed or rolled back, and nobody sees its changes before that.

mod config;
mod result;
mod shared;

use std::sync::{Arc, Mutex, MutexGuard};

use mygraph_core::{Catalog, Change, ConstraintKind, Journal, Op, WriteContext, DEFAULT_DATABASE, DEFAULT_SCHEMA};
use mygraph_cypher::{AdminCommand, ExecResult, IndexTarget, Limits, Query, Statement};

/// Whether a parsed script only reads, so it can share the database.
fn read_only(statements: &[Statement]) -> bool {
    statements.iter().all(|s| matches!(s, Statement::Query(q) if q.is_read_only()))
}

/// Whether a parsed script can change the database or schema of its session.
fn moves_session(statements: &[Statement]) -> bool {
    use AdminCommand::{DropDatabase, UseDatabase, UseSchema};
    statements.iter().any(|s| matches!(s, Statement::Admin(UseDatabase(_) | UseSchema(_) | DropDatabase { .. })))
}
use mygraph_storage::{RecoveryInfo, Store, StoreConfig};
use shared::{Base, Commit, Shared, Writer};

pub use config::Config;
#[doc(hidden)]
pub use mygraph_core::Tuning;
pub use mygraph_core::{MyGraphError, NodeValue, PropertyMap, RelationshipValue, Result, Value};
pub use mygraph_cypher::QueryStats;
pub use result::QueryResult;

/// Query parameters, referenced in Cypher as `$name`.
pub type Params = std::collections::BTreeMap<String, Value>;

/// Builds [`Params`]: `params! { "name" => "Alice", "age" => 25 }`.
#[macro_export]
macro_rules! params {
    () => { $crate::Params::new() };
    ($($key:expr => $value:expr),+ $(,)?) => {{
        let mut p = $crate::Params::new();
        $( p.insert(::std::string::ToString::to_string(&$key), $crate::Value::from($value)); )+
        p
    }};
}

/// An open MyGraph instance (all of its databases).
pub struct Database {
    shared: Arc<Shared>,
    /// The session used by [`Database::execute`] and friends.
    default_session: Mutex<SessionState>,
}

/// The database and schema a session runs statements against.
#[derive(Debug, Clone)]
struct SessionState {
    database: String,
    schema: String,
}

impl Default for SessionState {
    fn default() -> Self {
        SessionState { database: DEFAULT_DATABASE.into(), schema: DEFAULT_SCHEMA.into() }
    }
}

/// A catalog that a write may change.
struct Work<'a> {
    catalog: &'a mut Catalog,
    store: Option<&'a mut Store>,
    config: &'a Config,
    limits: Limits,
    /// Others see the changes as soon as it ends, so they must be on disk.
    in_place: bool,
}

impl Database {
    /// A purely in-memory instance; nothing is written to disk.
    pub fn in_memory() -> Result<Self> {
        Ok(Self::from_parts(Catalog::new(), None, Config::default()))
    }

    /// Opens (or creates) a persistent instance. Accepts a path or a [`Config`].
    pub fn open(config: impl Into<Config>) -> Result<Self> {
        let config = config.into();
        let Some(path) = config.storage_path.clone() else {
            return Ok(Self::from_parts(Catalog::new(), None, config));
        };
        let (store, catalog) = Store::open(&path, &StoreConfig { sync_on_commit: config.sync_on_commit })?;
        Ok(Self::from_parts(catalog, Some(store), config))
    }

    fn from_parts(catalog: Catalog, store: Option<Store>, config: Config) -> Self {
        Database {
            shared: Arc::new(Shared::new(catalog, store, config)),
            default_session: Mutex::new(SessionState::default()),
        }
    }

    fn default_session(&self) -> MutexGuard<'_, SessionState> {
        self.default_session.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens an independent session. Each session has its own current
    /// database and schema, so `USE DATABASE` in one session does not affect
    /// the others. The server opens one session per connection.
    pub fn session(&self) -> Session<'_> {
        Session { db: self, state: SessionState::default() }
    }

    /// Executes a script of one or more `;`-separated statements. Each
    /// statement runs in its own transaction (auto-commit). The whole script is
    /// parsed before anything runs. Returns the last statement's rows, with
    /// stats summed over all statements.
    pub fn execute(&self, query: &str, params: Params) -> Result<QueryResult> {
        let statements = mygraph_cypher::parse(query)?;
        if read_only(&statements) {
            // a read cannot change the session: release it so other threads
            // using the default session can read at the same time
            let session = self.default_session().clone();
            return self.read_script(&session, &statements, &params);
        }
        if moves_session(&statements) {
            return self.write_script(&mut self.default_session(), &statements, &params);
        }
        let mut session = self.default_session().clone();
        self.write_script(&mut session, &statements, &params)
    }

    fn execute_in_session(&self, session: &mut SessionState, query: &str, params: &Params) -> Result<QueryResult> {
        let statements = mygraph_cypher::parse(query)?;
        if read_only(&statements) {
            return self.read_script(session, &statements, params);
        }
        self.write_script(session, &statements, params)
    }

    /// Runs a script of read-only queries on the database as it is now.
    fn read_script(&self, session: &SessionState, statements: &[Statement], params: &Params) -> Result<QueryResult> {
        let catalog = self.shared.snapshot();
        let config = &self.shared.config;
        let mut result = QueryResult::default();
        for stmt in statements {
            let Statement::Query(q) = stmt else { unreachable!("checked by read_only") };
            let graph = &catalog.database(&session.database)?.schema(&session.schema)?.graph;
            graph.set_path_cache_capacity(config.path_cache_entries);
            result = mygraph_cypher::execute_read(q, graph, params, &config.tuning, &config.limits)?.into();
        }
        Ok(result)
    }

    /// Runs a script that may write, with no other write in between. It
    /// returns once everything it did is on disk.
    fn write_script(
        &self,
        session: &mut SessionState,
        statements: &[Statement],
        params: &Params,
    ) -> Result<QueryResult> {
        let mut last = Commit::default();
        let mut run = || {
            let mut writer = self.shared.writer();
            let mut result = QueryResult::default();
            for stmt in statements {
                let (r, commit) = self.write_statement(&mut writer, session, stmt, params)?;
                last = commit;
                let stats = std::mem::take(&mut result.stats);
                result = r;
                result.stats += &stats;
            }
            Ok(result)
        };
        let result = run();
        // the statements before one that fails are kept
        self.shared.wait(last)?;
        result
    }

    fn write_statement(
        &self,
        writer: &mut Writer<'_>,
        session: &mut SessionState,
        stmt: &Statement,
        params: &Params,
    ) -> Result<(QueryResult, Commit)> {
        let config = &self.shared.config;
        if let Statement::Query(_) = stmt {
            let in_place = self.shared.in_place(writer, |catalog, store, limits| {
                let ids = catalog.database(&session.database).ok()?.ids.clone();
                let mut work = Work { catalog, store, config, limits, in_place: true };
                match work.run_statement(session, stmt, params) {
                    Err(MyGraphError::LimitExceeded(_)) => {
                        // it was undone: the copy gives out the same ids
                        catalog.database_mut(&session.database).ok()?.ids = ids;
                        None
                    }
                    result => Some(result),
                }
            });
            if let Some(result) = in_place {
                return Ok((result?, self.shared.ended_in_place(writer)));
            }
        }
        let mut base = self.shared.begin(writer)?;
        let mut work = Work {
            catalog: &mut base.catalog,
            store: writer.as_mut(),
            config,
            limits: config.limits.clone(),
            in_place: false,
        };
        let result = work.run_statement(session, stmt, params)?;
        Ok((result, self.shared.end(writer, base)?))
    }

    /// Starts an explicit transaction on the current database and schema.
    /// Dropping it without calling [`Transaction::commit`] rolls it back.
    pub fn begin_transaction(&self) -> Result<Transaction<'_>> {
        let session = self.default_session().clone();
        self.begin_in_session(&session)
    }

    fn begin_in_session(&self, session: &SessionState) -> Result<Transaction<'_>> {
        let mut writer = self.shared.writer();
        let base = self.shared.begin(&mut writer)?;
        let (database, schema) = (session.database.clone(), session.schema.clone());
        base.catalog.database(&database)?.schema(&schema)?;
        Ok(Transaction { shared: &self.shared, writer, base, journal: Journal::default(), database, schema })
    }

    /// Writes a snapshot and empties the WAL. No-op for in-memory instances.
    /// Reads and writes go on meanwhile. It also happens on its own, in the
    /// background, as the WAL grows.
    pub fn checkpoint(&self) -> Result<()> {
        self.shared.checkpoint()
    }

    /// The database that statements currently run against.
    pub fn current_database(&self) -> String {
        self.default_session().database.clone()
    }

    /// The schema that statements currently run against.
    pub fn current_schema(&self) -> String {
        self.default_session().schema.clone()
    }

    /// What happened during recovery when the instance was opened.
    pub fn recovery_info(&self) -> Option<RecoveryInfo> {
        self.shared.recovery.clone()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // Best effort: a failed checkpoint loses nothing, the WAL is still there.
        self.shared.finish_background();
        let _ = self.shared.checkpoint();
    }
}

fn empty_result() -> QueryResult {
    QueryResult::default()
}

impl Work<'_> {
    fn run_statement(&mut self, session: &mut SessionState, stmt: &Statement, params: &Params) -> Result<QueryResult> {
        match stmt {
            Statement::Admin(cmd) => self.run_admin(session, cmd),
            Statement::Query(q) => {
                let (db, schema) = (session.database.clone(), session.schema.clone());
                // a copy is dropped if this fails
                let mut journal = if self.in_place { Journal::default() } else { Journal::without_undo() };
                match self.execute_in(&db, &schema, q, params, &mut journal) {
                    Ok(r) => {
                        self.persist(&db, &schema, journal)?;
                        Ok(r.into())
                    }
                    Err(e) => {
                        if self.in_place {
                            self.rollback_to(&db, &schema, &mut journal, 0)?;
                        }
                        Err(e)
                    }
                }
            }
            Statement::Begin | Statement::Commit | Statement::Rollback => Err(MyGraphError::Transaction(
                "use Database::begin_transaction() and Transaction::commit()/rollback() in embedded mode".into(),
            )),
        }
    }

    fn execute_in(
        &mut self,
        db: &str,
        schema: &str,
        q: &Query,
        params: &Params,
        journal: &mut Journal,
    ) -> Result<ExecResult> {
        let mark = journal.mark();
        let (graph, ids) = self.catalog.database_mut(db)?.write_parts(schema)?;
        graph.set_path_cache_capacity(self.config.path_cache_entries);
        let mut ctx = WriteContext::new(graph, ids, journal);
        let result = mygraph_cypher::execute(q, &mut ctx, params, &self.config.tuning, &self.limits)?;
        // Constraints are checked once the whole statement has run; the caller
        // rolls the statement back if this fails.
        graph.check_constraints(&journal.changes()[mark..])?;
        Ok(result)
    }

    fn rollback_to(&mut self, db: &str, schema: &str, journal: &mut Journal, mark: usize) -> Result<()> {
        let (graph, _) = self.catalog.database_mut(db)?.write_parts(schema)?;
        journal.rollback_to(graph, mark)
    }

    /// Records a journal in the WAL. If that fails, the changes are undone so
    /// memory never runs ahead of disk.
    fn persist(&mut self, db: &str, schema: &str, journal: Journal) -> Result<()> {
        if journal.is_empty() {
            return Ok(());
        }
        let Some(store) = self.store.as_mut() else { return Ok(()) };
        // The redo log moves into the WAL record; only the undo log is kept,
        // in case the write fails.
        let (redo, undo) = journal.into_parts();
        let ops =
            redo.into_iter().map(|change| Op::Graph { database: db.into(), schema: schema.into(), change }).collect();
        let recorded = if self.in_place { store.commit(ops) } else { store.append(ops) };
        if let Err(e) = recorded {
            let (graph, _) = self.catalog.database_mut(db)?.write_parts(schema)?;
            for change in undo.iter().rev() {
                graph.apply(change)?;
            }
            return Err(e);
        }
        Ok(())
    }

    /// Validates, logs, then applies a catalog operation.
    fn apply_logged(&mut self, op: Op) -> Result<()> {
        self.catalog.validate(&op)?;
        if let Some(store) = self.store.as_mut() {
            store.append(vec![op.clone()])?;
        }
        self.catalog.apply(&op)
    }

    /// Applies one schema-level change (index DDL) in its own transaction.
    fn apply_schema_change(&mut self, db: &str, schema: &str, change: Change) -> Result<()> {
        self.apply_schema_changes(db, schema, vec![change])
    }

    /// Applies schema-level changes as one transaction: all of them or none.
    fn apply_schema_changes(&mut self, db: &str, schema: &str, changes: Vec<Change>) -> Result<()> {
        let mut journal = Journal::default();
        let (graph, ids) = self.catalog.database_mut(db)?.write_parts(schema)?;
        let mut ctx = WriteContext::new(graph, ids, &mut journal);
        if let Err(e) = changes.into_iter().try_for_each(|c| ctx.apply(c).map(drop)) {
            self.rollback_to(db, schema, &mut journal, 0)?;
            return Err(e);
        }
        self.persist(db, schema, journal)
    }

    fn run_admin(&mut self, session: &mut SessionState, cmd: &AdminCommand) -> Result<QueryResult> {
        let current_db = session.database.clone();
        match cmd {
            AdminCommand::CreateIndex { name, label, key, if_not_exists } => {
                let name = name.clone().unwrap_or_else(|| format!("index_{label}_{key}"));
                let graph = &self.catalog.database(&current_db)?.schema(&session.schema)?.graph;
                let exists = graph.has_index(label, key) || graph.index_by_name(&name).is_some();
                if !(*if_not_exists && exists) {
                    let change = Change::CreateIndex { name, label: label.clone(), key: key.clone() };
                    self.apply_schema_change(&current_db, &session.schema.clone(), change)?;
                }
            }
            AdminCommand::DropIndex { target, if_exists } => {
                let graph = &self.catalog.database(&current_db)?.schema(&session.schema)?.graph;
                let found = match target {
                    IndexTarget::Name(n) => graph.index_by_name(n),
                    IndexTarget::On { label, key } => graph.has_index(label, key).then(|| (label.clone(), key.clone())),
                };
                match found {
                    Some((label, key)) => self.apply_schema_change(
                        &current_db,
                        &session.schema.clone(),
                        Change::DropIndex { label, key },
                    )?,
                    None if *if_exists => {}
                    None => {
                        return Err(MyGraphError::NotFound(match target {
                            IndexTarget::Name(n) => format!("index `{n}`"),
                            IndexTarget::On { label, key } => format!("index on :{label}({key})"),
                        }))
                    }
                }
            }
            AdminCommand::ShowIndexes => {
                let graph = &self.catalog.database(&current_db)?.schema(&session.schema)?.graph;
                return Ok(QueryResult {
                    columns: vec!["name".into(), "label".into(), "property".into(), "entries".into()],
                    rows: graph
                        .indexes()
                        .into_iter()
                        .map(|i| {
                            vec![
                                Value::from(i.name),
                                Value::from(i.label),
                                Value::from(i.key),
                                Value::Integer(i.entries as i64),
                            ]
                        })
                        .collect(),
                    stats: QueryStats::default(),
                });
            }
            AdminCommand::CreateConstraint { name, label, key, kind, if_not_exists } => {
                let suffix = match kind {
                    ConstraintKind::Unique => "unique",
                    ConstraintKind::NotNull => "not_null",
                };
                let name = name.clone().unwrap_or_else(|| format!("constraint_{label}_{key}_{suffix}"));
                let graph = &self.catalog.database(&current_db)?.schema(&session.schema)?.graph;
                let exists = graph.constraint(&name).is_some() || graph.constraint_on(label, key, *kind).is_some();
                if !(*if_not_exists && exists) {
                    // A unique constraint is checked through an index; create
                    // one with the constraint's name when there is none.
                    let owns_index = *kind == ConstraintKind::Unique && !graph.has_index(label, key);
                    let mut changes = Vec::new();
                    if owns_index {
                        changes.push(Change::CreateIndex {
                            name: name.clone(),
                            label: label.clone(),
                            key: key.clone(),
                        });
                    }
                    changes.push(Change::CreateConstraint {
                        name,
                        label: label.clone(),
                        key: key.clone(),
                        kind: *kind,
                        owns_index,
                    });
                    self.apply_schema_changes(&current_db, &session.schema.clone(), changes)?;
                }
            }
            AdminCommand::DropConstraint { name, if_exists } => {
                let graph = &self.catalog.database(&current_db)?.schema(&session.schema)?.graph;
                match graph.constraint(name) {
                    Some(c) => {
                        let mut changes = vec![Change::DropConstraint { name: name.clone() }];
                        if c.owns_index {
                            changes.push(Change::DropIndex { label: c.label.clone(), key: c.key.clone() });
                        }
                        self.apply_schema_changes(&current_db, &session.schema.clone(), changes)?;
                    }
                    None if *if_exists => {}
                    None => return Err(MyGraphError::NotFound(format!("constraint `{name}`"))),
                }
            }
            AdminCommand::ShowConstraints => {
                let graph = &self.catalog.database(&current_db)?.schema(&session.schema)?.graph;
                return Ok(QueryResult {
                    columns: vec!["name".into(), "type".into(), "label".into(), "property".into()],
                    rows: graph
                        .constraints()
                        .into_iter()
                        .map(|c| {
                            vec![
                                Value::from(c.name),
                                Value::from(c.kind.as_str()),
                                Value::from(c.label),
                                Value::from(c.key),
                            ]
                        })
                        .collect(),
                    stats: QueryStats::default(),
                });
            }
            AdminCommand::CreateDatabase { name, if_not_exists } => {
                if !(*if_not_exists && self.catalog.database(name).is_ok()) {
                    self.apply_logged(Op::CreateDatabase { name: name.clone() })?;
                }
            }
            AdminCommand::DropDatabase { name, if_exists } => {
                if !(*if_exists && self.catalog.database(name).is_err()) {
                    self.apply_logged(Op::DropDatabase { name: name.clone() })?;
                    if *name == current_db {
                        *session = SessionState::default();
                    }
                }
            }
            AdminCommand::UseDatabase(name) => {
                let db = self.catalog.database(name)?;
                let schema = if db.schema(DEFAULT_SCHEMA).is_ok() {
                    DEFAULT_SCHEMA.to_string()
                } else {
                    db.schemas().next().map_or_else(|| DEFAULT_SCHEMA.to_string(), |s| s.name.clone())
                };
                *session = SessionState { database: name.clone(), schema };
            }
            AdminCommand::CreateSchema { name, if_not_exists } => {
                let exists = self.catalog.database(&current_db)?.schema(name).is_ok();
                if !(*if_not_exists && exists) {
                    self.apply_logged(Op::CreateSchema { database: current_db, name: name.clone() })?;
                }
            }
            AdminCommand::DropSchema { name, if_exists } => {
                let exists = self.catalog.database(&current_db)?.schema(name).is_ok();
                if !(*if_exists && !exists) {
                    self.apply_logged(Op::DropSchema { database: current_db, name: name.clone() })?;
                }
            }
            AdminCommand::UseSchema(name) => {
                self.catalog.database(&current_db)?.schema(name)?;
                session.schema = name.clone();
            }
            AdminCommand::ShowDatabases => {
                return Ok(QueryResult {
                    columns: vec!["name".into(), "schemas".into(), "current".into()],
                    rows: self
                        .catalog
                        .databases()
                        .map(|db| {
                            vec![
                                Value::from(db.name.as_str()),
                                Value::Integer(db.schemas().count() as i64),
                                Value::Boolean(db.name == current_db),
                            ]
                        })
                        .collect(),
                    stats: QueryStats::default(),
                });
            }
            AdminCommand::ShowSchemas => {
                let db = self.catalog.database(&current_db)?;
                return Ok(QueryResult {
                    columns: vec!["name".into(), "nodes".into(), "relationships".into(), "current".into()],
                    rows: db
                        .schemas()
                        .map(|s| {
                            vec![
                                Value::from(s.name.as_str()),
                                Value::Integer(s.graph.node_count() as i64),
                                Value::Integer(s.graph.relationship_count() as i64),
                                Value::Boolean(s.name == session.schema),
                            ]
                        })
                        .collect(),
                    stats: QueryStats::default(),
                });
            }
        }
        Ok(empty_result())
    }
}

/// An independent session on a [`Database`], with its own current database
/// and schema. Created with [`Database::session`].
pub struct Session<'db> {
    db: &'db Database,
    state: SessionState,
}

impl<'db> Session<'db> {
    /// Executes a script in this session. Same semantics as [`Database::execute`].
    pub fn execute(&mut self, query: &str, params: Params) -> Result<QueryResult> {
        self.db.execute_in_session(&mut self.state, query, &params)
    }

    /// Starts an explicit transaction on this session's database and schema.
    pub fn begin_transaction(&self) -> Result<Transaction<'db>> {
        self.db.begin_in_session(&self.state)
    }

    pub fn current_database(&self) -> &str {
        &self.state.database
    }

    pub fn current_schema(&self) -> &str {
        &self.state.schema
    }
}

/// An explicit read/write transaction bound to one database and schema.
///
/// Each statement inside the transaction is atomic: a failing statement is
/// undone, earlier statements are kept. `commit` makes everything durable;
/// `rollback` (or dropping the transaction) undoes everything.
pub struct Transaction<'db> {
    shared: &'db Arc<Shared>,
    writer: Writer<'db>,
    /// The copy it works on. Dropping it is all a rollback needs.
    base: Base,
    journal: Journal,
    database: String,
    schema: String,
}

impl Transaction<'_> {
    fn work(&mut self) -> (Work<'_>, &mut Journal) {
        let config = &self.shared.config;
        let (catalog, store) = (&mut self.base.catalog, self.writer.as_mut());
        (Work { catalog, store, config, limits: config.limits.clone(), in_place: false }, &mut self.journal)
    }

    pub fn execute(&mut self, query: &str, params: Params) -> Result<QueryResult> {
        let statements = mygraph_cypher::parse(query)?;
        if statements.iter().any(|s| !matches!(s, Statement::Query(_))) {
            return Err(MyGraphError::Transaction(
                "administrative and transaction-control statements are not allowed inside a transaction".into(),
            ));
        }
        let mut result = QueryResult::default();
        for stmt in &statements {
            let Statement::Query(q) = stmt else { unreachable!() };
            let (db, schema) = (self.database.clone(), self.schema.clone());
            let (mut work, journal) = self.work();
            let mark = journal.mark();
            match work.execute_in(&db, &schema, q, &params, journal) {
                Ok(r) => {
                    let stats = std::mem::take(&mut result.stats);
                    result = r.into();
                    result.stats += &stats;
                }
                Err(e) => {
                    work.rollback_to(&db, &schema, journal, mark)?;
                    return Err(e);
                }
            }
        }
        Ok(result)
    }

    /// Returns once the changes are on disk. If it fails, none is kept.
    pub fn commit(mut self) -> Result<()> {
        let journal = std::mem::take(&mut self.journal);
        let (db, schema) = (self.database.clone(), self.schema.clone());
        self.work().0.persist(&db, &schema, journal)?;
        let Transaction { shared, writer, base, .. } = self;
        let commit = shared.end(&writer, base)?;
        drop(writer); // others can write while this waits for the disk
        shared.wait(commit)
    }

    /// Discards the changes, like dropping the transaction.
    pub fn rollback(self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    fn count(db: &Database) -> i64 {
        match db.execute("MATCH (n:N) RETURN count(n)", params! {}).unwrap().rows[0][0] {
            Value::Integer(n) => n,
            _ => unreachable!(),
        }
    }

    /// Runs `f` in another thread and fails if it takes too long.
    fn without_waiting<T: Send>(what: &str, f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| {
            let (tx, rx) = mpsc::channel();
            s.spawn(move || tx.send(f()).unwrap());
            rx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("{what} must not wait"))
        })
    }

    /// Too many changes to make in place: it uses a copy, which has no undo.
    #[test]
    fn a_large_write_is_all_or_nothing() {
        let db = Database::in_memory().unwrap();
        let run = |query: &str| db.execute(query, params! {});
        run("CREATE INDEX FOR (n:N) ON (n.i)").unwrap();
        run("UNWIND range(1, 60000) AS i CREATE (:N {i: i})").unwrap();
        run("MATCH (a:N), (b:N) WHERE a.i % 2 = 0 AND b.i = a.i - 1 CREATE (a)-[:R]->(b), (a)-[:R]->(a)").unwrap();
        // the last node still has relationships, or the last value is not valid
        assert!(run("MATCH (n:N) WHERE n.i < 60000 DETACH DELETE n WITH n MATCH (m:N) DELETE m, 1").is_err());
        run("MATCH (n:N {i: 60000}) CREATE (n)-[:R]->(:M)").unwrap();
        assert!(run("MATCH (n:N) OPTIONAL MATCH (n)-[r:R]->(:N) DELETE r, n").is_err());
        assert!(run("MATCH (n:N) SET n.i = CASE n.i WHEN 60000 THEN [n] ELSE 0 END").is_err());
        assert_eq!(count(&db), 60_000);
        let found = run("MATCH (a:N {i: 59999})<-[r:R]-(b) RETURN b.i").unwrap();
        assert_eq!(found.rows, vec![vec![Value::Integer(60_000)]]);

        let deleted = run("MATCH (n:N) DETACH DELETE n").unwrap().stats;
        assert_eq!((deleted.nodes_deleted, deleted.relationships_deleted), (60_000, 60_001));
        assert_eq!(count(&db), 0);
        assert!(run("MATCH (n:N {i: 1}) RETURN n").unwrap().rows.is_empty());
        assert_eq!(run("MATCH ()-[r]->() RETURN count(r)").unwrap().rows, vec![vec![Value::Integer(0)]]);
        run("CREATE (:N {i: 1})").unwrap();
        assert_eq!(count(&db), 1);
    }

    #[test]
    fn reads_and_writes_do_not_wait_for_each_other() {
        let db = Database::in_memory().unwrap();
        db.execute("CREATE (:N {i: 1})", params! {}).unwrap();
        let held = db.shared.snapshot(); // as if a long read-only query were running
        without_waiting("a write", || db.execute("CREATE (:N {i: 2})", params! {}).unwrap());
        assert_eq!(count(&db), 2);
        let graph = &held.database("default").unwrap().schema("public").unwrap().graph;
        assert_eq!(graph.node_count(), 1, "the long query does not see it");

        let mut tx = db.begin_transaction().unwrap();
        tx.execute("CREATE (:N {i: 3})", params! {}).unwrap();
        assert_eq!(without_waiting("a read", || count(&db)), 2, "not committed yet");
        tx.commit().unwrap();
        assert_eq!(count(&db), 3);
        let mut tx = db.begin_transaction().unwrap();
        tx.execute("MATCH (n:N) DELETE n", params! {}).unwrap();
        drop(tx);
        assert_eq!(count(&db), 3);
    }

    /// A write that is not brief starts again on a copy, with the same result.
    #[test]
    fn long_writes_start_again_on_a_copy() {
        let db = Database::in_memory().unwrap();
        db.execute("CREATE (:N {i: -1})", params! {}).unwrap();
        let before = Arc::as_ptr(&db.shared.snapshot());
        db.execute("MATCH (n:N) SET n.v = 1", params! {}).unwrap();
        assert_eq!(Arc::as_ptr(&db.shared.snapshot()), before, "a brief one changes it in place");
        let r = db.execute("UNWIND range(0, 49999) AS i CREATE (n:N {i: i}) RETURN max(id(n))", params! {}).unwrap();
        assert_ne!(Arc::as_ptr(&db.shared.snapshot()), before);
        assert_eq!((r.stats.nodes_created, count(&db)), (50_000, 50_001));
        assert_eq!(r.rows[0][0], Value::from(50_000), "no id is skipped");
        // the user's own limits still apply, and everything is undone
        let config = Config::default().query_max_rows(100);
        let db = Database::open(config).unwrap();
        let e = db.execute("UNWIND range(0, 4999) AS i CREATE (:N {i: i})", params! {}).unwrap_err();
        assert!(matches!(e, MyGraphError::LimitExceeded(_)) && count(&db) == 0);
    }

    #[test]
    fn commits_share_a_sync_and_survive() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let syncs = || db.shared.syncs.load(Ordering::SeqCst);
        // several statements of one script need one
        db.execute("CREATE (:N); CREATE (:N); CREATE (:N)", params! {}).unwrap();
        count(&db);
        db.execute("CREATE (:N); CREATE (:N); CREATE (:N)", params! {}).unwrap();
        assert_eq!((count(&db), syncs()), (6, 1));
        let threads = 8;
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    for _ in 0..50 {
                        let before = count(&db);
                        db.execute("CREATE (:N)", params! {}).unwrap();
                        assert!(count(&db) > before, "a commit is visible once it returns");
                    }
                });
            }
        });
        assert_eq!(count(&db), 6 + threads * 50);
        assert!(syncs() <= 1 + threads as usize * 50);
        let copy = crash(&db, &dir);
        assert_eq!(count(&Database::open(copy.path()).unwrap()), 6 + threads * 50);
    }

    /// The files as a crash now would leave them.
    fn crash(db: &Database, dir: &tempfile::TempDir) -> tempfile::TempDir {
        db.shared.finish_background();
        let to = tempfile::tempdir().unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap()) {
            if entry.file_name() != "LOCK" {
                std::fs::copy(entry.path(), to.path().join(entry.file_name())).unwrap();
            }
        }
        to
    }

    #[test]
    fn a_failed_sync_goes_back_to_what_is_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        db.execute("CREATE (:N {i: 1})", params! {}).unwrap();
        let fail = |n| {
            count(&db); // after a read, writes use a copy
            db.shared.fail_syncs.store(n, Ordering::SeqCst);
        };

        fail(1);
        assert!(matches!(db.execute("CREATE (:N {i: 2})", params! {}), Err(MyGraphError::Storage(_))));
        assert_eq!(count(&db), 1);
        db.execute("CREATE (:N {i: 3})", params! {}).unwrap();
        fail(1);
        let mut tx = db.begin_transaction().unwrap();
        tx.execute("CREATE (:N {i: 4})", params! {}).unwrap();
        assert!(tx.commit().is_err());
        assert_eq!(count(&db), 2);

        // a transaction that began from a commit that is then lost
        let commit = {
            let mut writer = db.shared.writer();
            let session = &mut SessionState::default();
            let stmt = &mygraph_cypher::parse("CREATE (:N {i: 5})").unwrap()[0];
            db.write_statement(&mut writer, session, stmt, &params! {}).unwrap().1
        };
        assert_eq!(count(&db), 2, "not on disk, so nobody sees it");
        let mut tx = db.begin_transaction().unwrap();
        let r = tx.execute("MATCH (n:N) RETURN count(n)", params! {}).unwrap();
        assert_eq!(r.rows[0][0], Value::from(3), "but the next write starts from it");
        tx.execute("CREATE (:N {i: 6})", params! {}).unwrap();
        fail(1);
        assert!(db.shared.wait(commit).is_err());
        assert!(tx.commit().is_err());
        assert_eq!(count(&db), 2);

        // many threads: those that succeed are on disk, and only those
        fail(5);
        let kept = std::sync::atomic::AtomicI64::new(2);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..20 {
                        if db.execute("CREATE (:N {i: 7})", params! {}).is_ok() {
                            kept.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        let kept = kept.into_inner();
        assert!(kept < 162 && count(&db) == kept, "{kept}");
        assert_eq!(count(&Database::open(crash(&db, &dir).path()).unwrap()), kept);
        db.checkpoint().unwrap();
        drop(db);
        assert_eq!(count(&Database::open(dir.path()).unwrap()), kept);
    }

    /// Commits, transactions and checkpoints at the same time, with and
    /// without an fsync per commit. A crash at any moment keeps every commit
    /// that had returned.
    #[test]
    fn checkpoints_run_next_to_everything_else() {
        for sync in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let config = || Config::default().sync_on_commit(sync).checkpoint_wal_bytes(2_000);
            let db = Database::open(config().storage_path(dir.path())).unwrap();
            std::thread::scope(|s| {
                let writers: Vec<_> = (0..4)
                    .map(|t| {
                        let db = &db;
                        s.spawn(move || {
                            for i in 0..100 {
                                if i % 10 == 0 {
                                    let mut tx = db.begin_transaction().unwrap();
                                    tx.execute("CREATE (:N {t: $t})", params! { "t" => t }).unwrap();
                                    tx.commit().unwrap();
                                } else {
                                    db.execute("CREATE (:N {t: $t})", params! { "t" => t }).unwrap();
                                }
                            }
                        })
                    })
                    .collect();
                while writers.iter().any(|w| !w.is_finished()) {
                    let _ = db.checkpoint();
                    count(&db);
                }
            });
            assert_eq!(count(&db), 400);
            assert_eq!(count(&Database::open(config().storage_path(crash(&db, &dir).path())).unwrap()), 400);
            drop(db);
            assert!(!dir.path().join("wal.prev.log").exists());
            assert_eq!(count(&Database::open(dir.path()).unwrap()), 400);
        }
    }
}
