//! Temporary tables: a session's own metadata store.
//!
//! What a table needs from the catalog (its definition, partitions, load
//! history, keys and grants) is what [`MemoryStore`] does for the tables of a
//! service without a data directory. A session has one for its temporary
//! tables, with the schemas that they are in. [`crate::txn::Recording`] asks
//! for the store of a table by its name: this one when it has the table, the
//! shared one otherwise.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, atomic::AtomicU64, atomic::Ordering};

use snowmock_catalog::constraint::Renamed;
use snowmock_catalog::{
    CreateMode, Created, MemoryStore, MetadataStore, Moment, NamedChange, ObjectKey, PartitionMeta,
    Table, TableKind, TableVersion, TransactionEnd, already_exists, does_not_exist,
    grant::{self, Grant, Securable},
};
use snowmock_core::{Clock, SfError, SfResult, Timestamp};
use snowmock_storage::stage::StageStore;

/// A table's database, schema and name.
type Name<'n> = (&'n str, &'n str, &'n str);

fn poisoned() -> SfError {
    SfError::internal("temporary tables poisoned")
}

/// The stores of all sessions, by a number: the engine asks for the values of
/// an `AUTOINCREMENT` column on threads that know no session.
#[derive(Debug, Default)]
pub(crate) struct Sessions {
    next: AtomicU64,
    stores: Mutex<BTreeMap<u64, Arc<MemoryStore>>>,
}

impl Sessions {
    /// The store of the session with the number `id`.
    pub(crate) fn store(&self, id: &str) -> SfResult<Option<Arc<MemoryStore>>> {
        let stores = self.stores.lock().map_err(|_| poisoned())?;
        Ok(id.parse().ok().and_then(|id: u64| stores.get(&id).cloned()))
    }
}

/// The temporary tables of a session.
#[derive(Debug)]
pub(crate) struct Tables {
    id: u64,
    sessions: Arc<Sessions>,
    store: Arc<MemoryStore>,
    /// Where the stages of tables that are gone have their files.
    left: Mutex<Vec<String>>,
}

impl Drop for Tables {
    fn drop(&mut self) {
        if let Ok(mut stores) = self.sessions.stores.lock() {
            stores.remove(&self.id);
        }
    }
}

fn named(table: &Table) -> Name<'_> {
    (&table.database, &table.schema, &table.name)
}

/// The name of the table that `key` is, if it is one.
fn name_of(key: &ObjectKey) -> Option<Name<'_>> {
    let parent = key.database.as_deref().zip(key.schema.as_deref());
    parent
        .filter(|_| key.kind == grant::TABLE)
        .map(|(database, schema)| (database, schema, key.name.as_str()))
}

impl Tables {
    pub(crate) fn new(sessions: &Arc<Sessions>) -> Self {
        let id = sessions.next.fetch_add(1, Ordering::Relaxed);
        let store = Arc::new(MemoryStore::new());
        if let Ok(mut stores) = sessions.stores.lock() {
            stores.insert(id, Arc::clone(&store));
        }
        Self {
            id,
            sessions: Arc::clone(sessions),
            store,
            left: Mutex::default(),
        }
    }

    /// Drops the tables whose schema is gone, or another one by now.
    fn forget(&self, inner: &dyn MetadataStore) -> SfResult<()> {
        for own in self.store.schemas(None)? {
            let now = inner.schema(&own.database, &own.name)?;
            if now.is_none_or(|now| now.created_on != own.created_on) {
                for table in self.store.tables(Some(&own.database), Some(&own.name))? {
                    self.leave(&table)?;
                }
                self.store.drop_schema(&own.database, &own.name)?;
            }
        }
        Ok(())
    }

    /// Remembers the files in the stage of a table that goes.
    fn leave(&self, table: &Table) -> SfResult<()> {
        let root = crate::stage_exec::table_root(named(table), table.created_on);
        self.left.lock().map_err(|_| poisoned())?.push(root);
        Ok(())
    }

    /// The store of the temporary table `name`, if there is one.
    pub(crate) fn of(
        &self,
        inner: &dyn MetadataStore,
        (database, schema, name): Name<'_>,
    ) -> SfResult<Option<&dyn MetadataStore>> {
        // Nearly always.
        if self.store.table(database, schema, name)?.is_none() {
            return Ok(None);
        }
        self.forget(inner)?;
        let found = self.store.table(database, schema, name)?;
        Ok(found.map(|_| self.store.as_ref() as &dyn MetadataStore))
    }

    #[cfg(test)]
    pub(crate) fn past(&self, name: Name<'_>) -> SfResult<Option<snowmock_catalog::TablePast>> {
        self.store.past(name)
    }

    /// Ends a transaction in the log of the temporary tables' changes.
    pub(crate) fn settle_changes(
        &self,
        mark: u32,
        clock: &dyn Clock,
        end: TransactionEnd<'_>,
    ) -> SfResult<Option<Moment>> {
        self.store.settle_changes(mark, clock, end)
    }

    /// What tells these tables from those of other sessions.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The last version of a temporary table. They count apart from the others.
    pub(crate) fn last_moment(&self) -> SfResult<Moment> {
        self.store.last_moment()
    }

    /// What the log of these tables has of a statement.
    pub(crate) fn named_change(&self, statement: &str) -> SfResult<Option<NamedChange>> {
        self.store.named_change(statement)
    }

    /// The store of what `key` is, if that is a temporary table.
    pub(crate) fn of_key(
        &self,
        inner: &dyn MetadataStore,
        key: &ObjectKey,
    ) -> SfResult<Option<&dyn MetadataStore>> {
        name_of(key).map_or(Ok(None), |name| self.of(inner, name))
    }

    /// The store of what a grant is on, if that is a temporary table.
    pub(crate) fn of_grant(
        &self,
        inner: &dyn MetadataStore,
        on: &Securable,
    ) -> SfResult<Option<&dyn MetadataStore>> {
        match on {
            Securable::Object(key) => self.of_key(inner, key),
            _ => Ok(None),
        }
    }

    /// What the engine calls the session of the temporary table `name`.
    /// The statement has looked it up.
    pub(crate) fn session(&self, (d, s, t): Name<'_>) -> SfResult<Option<String>> {
        let found = self.store.table(d, s, t)?;
        Ok(found.map(|_| self.id.to_string()))
    }

    /// Puts the schema of a table here too.
    fn add_schema(&self, inner: &dyn MetadataStore, database: &str, name: &str) -> SfResult<()> {
        self.forget(inner)?;
        let found = inner
            .database(database)?
            .ok_or_else(|| does_not_exist("Database", database))?;
        let schema = inner
            .schema(database, name)?
            .ok_or_else(|| does_not_exist("Schema", &format!("{database}.{name}")))?;
        self.store.create_database(found, CreateMode::IfNotExists)?;
        self.store.create_schema(schema, CreateMode::IfNotExists)?;
        self.refresh_retention(inner, database, name)
    }

    /// The copies of a schema and its database here have the retention time
    /// that those have now: a table without its own goes by it.
    fn refresh_retention(
        &self,
        inner: &dyn MetadataStore,
        database: &str,
        schema: &str,
    ) -> SfResult<()> {
        if let Some(found) = inner.database(database)? {
            self.store
                .set_retention(database, None, found.retention_days)?;
        }
        if let Some(found) = inner.schema(database, schema)? {
            self.store
                .set_retention(database, Some(schema), found.retention_days)?;
        }
        Ok(())
    }

    /// Creates `table` here if it is temporary, or gives it back.
    pub(crate) fn create(
        &self,
        inner: &dyn MetadataStore,
        table: Table,
        mode: CreateMode,
    ) -> SfResult<Result<Created, Table>> {
        if table.kind != TableKind::Temporary {
            return Ok(Err(table));
        }
        let (database, schema, name) = named(&table);
        self.add_schema(inner, database, schema)?;
        let key = grant::table_key(database, schema, name);
        let old = self.store.table(database, schema, name)?;
        let at = table.created_on;
        let created = self.store.create_table(table, mode)?;
        if created == Created::AlreadyExisted {
            return Ok(Ok(created));
        }
        if let Some(old) = old {
            self.leave(&old)?;
        }
        self.store.grant(super::future_grants(inner, &key, at)?)?;
        Ok(Ok(created))
    }

    /// Replaces the temporary table `old`, possibly under a new name, or gives
    /// the new definition back when there is none. It can't get the name of a
    /// permanent table, while such a one can get the name of a temporary one
    /// (recorded 2026-12-26).
    pub(crate) fn update(
        &self,
        inner: &dyn MetadataStore,
        old: Name<'_>,
        table: Table,
    ) -> SfResult<Option<Table>> {
        if self.of(inner, old)?.is_none() {
            return Ok(Some(table));
        }
        let (database, schema, name) = named(&table);
        if named(&table) != old {
            if inner.table(database, schema, name)?.is_some() {
                return Err(already_exists(name));
            }
            self.add_schema(inner, database, schema)?;
        }
        self.store.update_table(old, table)?;
        Ok(None)
    }

    /// Drops the temporary table `name`; false if there is none.
    pub(crate) fn drop(
        &self,
        inner: &dyn MetadataStore,
        name: Name<'_>,
        at: Timestamp,
    ) -> SfResult<bool> {
        if self.of(inner, name)?.is_none() {
            return Ok(false);
        }
        if let Some(table) = self.store.table(name.0, name.1, name.2)? {
            self.leave(&table)?;
        }
        self.refresh_retention(inner, name.0, name.1)?;
        self.store.drop_table(name.0, name.1, name.2, at)
    }

    /// When the temporary table that `UNDROP` would restore was dropped.
    pub(crate) fn dropped_on(
        &self,
        inner: &dyn MetadataStore,
        (database, schema, name): Name<'_>,
    ) -> SfResult<Option<Timestamp>> {
        // Not one of a schema that is gone.
        self.forget(inner)?;
        self.store.dropped_on(database, schema, name)
    }

    pub(crate) fn undrop(&self, (database, schema, name): Name<'_>) -> SfResult<()> {
        self.store.undrop_table(database, schema, name)
    }

    /// The temporary tables beside the permanent ones (`found`), instead of
    /// those that they hide.
    pub(crate) fn among(
        &self,
        inner: &dyn MetadataStore,
        (database, schema): (Option<&str>, Option<&str>),
        mut found: Vec<Table>,
    ) -> SfResult<Vec<Table>> {
        self.forget(inner)?;
        for table in self.store.tables(database, schema)? {
            match found.binary_search_by(|t| named(t).cmp(&named(&table))) {
                Ok(at) => found[at] = table,
                Err(at) => found.insert(at, table),
            }
        }
        Ok(found)
    }

    /// [`Self::among`] for the versions of the tables. Temporary tables that
    /// were dropped are left out.
    pub(crate) fn among_versions(
        &self,
        inner: &dyn MetadataStore,
        (database, schema): (Option<&str>, Option<&str>),
        mut found: Vec<TableVersion>,
    ) -> SfResult<Vec<TableVersion>> {
        self.forget(inner)?;
        let own = self.store.table_versions(database, schema)?;
        for version in own.into_iter().filter(|v| v.dropped_on.is_none()) {
            // Behind the dropped ones of its name, where a live one stands.
            let name = named(&version.table);
            let at = found.partition_point(|v| {
                named(&v.table) < name || (named(&v.table) == name && v.dropped_on.is_some())
            });
            match found.get_mut(at) {
                Some(hidden) if named(&hidden.table) == name => *hidden = version,
                _ => found.insert(at, version),
            }
        }
        Ok(found)
    }

    /// The permanent tables of `database` that temporary ones hide, with
    /// their partitions.
    pub(crate) fn hidden(
        &self,
        inner: &dyn MetadataStore,
        database: &str,
    ) -> SfResult<Vec<(Table, Vec<PartitionMeta>)>> {
        self.forget(inner)?;
        let mut hidden = Vec::new();
        for own in self.store.tables(Some(database), None)? {
            if let Some(table) = inner.listed_table(database, &own.schema, &own.name)? {
                let partitions = inner.partitions(named(&table))?;
                hidden.push((table, partitions));
            }
        }
        Ok(hidden)
    }

    /// The grants on the temporary tables beside the others (`grants`),
    /// instead of those on permanent tables that they hide.
    pub(crate) fn with_grants(
        &self,
        inner: &dyn MetadataStore,
        mut grants: Vec<Grant>,
    ) -> SfResult<Vec<Grant>> {
        self.forget(inner)?;
        for table in self.store.tables(None, None)? {
            let key = grant::table_key(&table.database, &table.schema, &table.name);
            grants.retain(|g| !super::is_on(g, &key));
        }
        grants.append(&mut self.store.grants()?);
        Ok(grants)
    }

    /// The permanent table that the temporary one `name` hides.
    pub(crate) fn hidden_table(
        &self,
        inner: &dyn MetadataStore,
        name: Name<'_>,
    ) -> SfResult<Option<Table>> {
        if self.of(inner, name)?.is_none() {
            return Ok(None);
        }
        inner.listed_table(name.0, name.1, name.2)
    }

    /// Has the foreign keys here follow a renamed table or key.
    pub(crate) fn follow_renamed(&self, renamed: &Renamed) -> SfResult<()> {
        self.store.follow_renamed(renamed)
    }

    /// A sequence has another name.
    pub(crate) fn replace_defaults(&self, old: &str, new: &str) -> SfResult<()> {
        self.store.replace_defaults(old, new)
    }

    /// Everything the role `from` owns gets the owner `to`.
    pub(crate) fn reassign(&self, from: &str, to: &str) -> SfResult<()> {
        self.store.reassign(from, to)
    }

    /// The role or user `key` is gone, or has the name `new` now.
    pub(crate) fn follow(&self, key: &ObjectKey, new: Option<&ObjectKey>) -> SfResult<()> {
        self.store.follow_grantee(key, new)
    }

    /// Removes the files in the stages of the tables: the session ends.
    pub(crate) fn end(&self, stages: &StageStore) -> SfResult<()> {
        for table in self.store.tables(None, None)? {
            self.leave(&table)?;
            let name = (&*table.database, &*table.schema, &*table.name);
            self.store
                .drop_table(name.0, name.1, name.2, table.created_on)?;
        }
        let left = std::mem::take(&mut *self.left.lock().map_err(|_| poisoned())?);
        left.iter()
            .map(|root| super::remove_files(stages, root))
            .fold(Ok(()), Result::and)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use crate::stage_exec::tests::Fixture;

    fn code(f: &Fixture, sql: &str) -> String {
        f.error(sql).code
    }

    /// Recorded 2026-12-26, like all that follows.
    #[test]
    fn a_temporary_table_hides_a_permanent_one() {
        let f = Fixture::new();
        f.then("create table tt (a int)");
        f.then("insert into tt values (1)");
        f.then("create temporary table tt (b int, c int)");
        assert_eq!(f.texts("select * from tt").len(), 0);
        f.then("insert into tt values (7, 8)");
        assert_eq!(f.texts("select * from tt"), [["7", "8"]]);
        f.then("update tt set b = b + 1");
        f.then("alter table tt add column d int");
        assert_eq!(f.texts("select b, d from tt"), [["8", "NULL"]]);
        assert_eq!(f.texts("describe table tt").len(), 3);
        for sql in [
            "create temporary table tt (z int)",
            "create table tt (z int)",
        ] {
            assert_eq!(code(&f, sql), "002002");
        }
        f.then("create table if not exists tt (z int)");
        f.then("create temporary table if not exists tt (z int)");
        // This replaces the permanent one behind it.
        f.then("create or replace table tt (p int)");
        f.then("delete from tt");
        assert_eq!(f.texts("describe table tt").len(), 3);
        f.then("drop table tt");
        assert_eq!(f.texts("describe table tt")[0][0], "P");
        f.then("drop table tt");
        assert_eq!(code(&f, "drop table tt"), "002003");
        // And the other way round.
        f.then("create temporary table tu (a int)");
        f.then("create table if not exists tu (z int)");
        f.then("create or replace temporary table tu (y int)");
        f.then("drop table tu");
        assert_eq!(f.texts("describe table tu")[0][0], "Z");
    }

    #[test]
    fn lists_show_what_the_session_sees() {
        let f = Fixture::new();
        f.then("create table tt (a int primary key)");
        f.then("create temporary table tt (b int, c int)");
        let other = f.other_session();
        let kinds = |f: &Fixture| {
            let rows = f.texts("show terse objects like 'tt'");
            rows.into_iter().map(|r| r[2].clone()).collect::<Vec<_>>()
        };
        assert_eq!(kinds(&f), ["TEMPORARY"]);
        assert_eq!(kinds(&other), ["TABLE"]);
        assert_eq!(f.texts("show terse tables like 'tt'")[0][2], "TABLE");
        let tables = "select table_type, is_transient from information_schema.tables \
                      where table_name = 'TT' order by 1";
        assert_eq!(
            f.texts(tables),
            [["BASE TABLE", "NO"], ["LOCAL TEMPORARY", "NULL"]]
        );
        assert_eq!(other.texts(tables), [["BASE TABLE", "NO"]]);
        let columns = "select column_name from information_schema.columns \
                       where table_name = 'TT' order by 1";
        assert_eq!(f.texts(columns), [["A"], ["B"], ["C"]]);
        assert_eq!(other.texts(columns), [["A"]]);
        let keys = "select count(*) from information_schema.table_constraints";
        assert_eq!(f.texts(keys), [["1"]]);
        f.then("create temporary table own (a int)");
        assert_eq!(code(&other, "select * from own"), "002003");
        assert_eq!(code(&other, "describe table own"), "002003");
        assert_eq!(other.texts("show tables like 'own'").len(), 0);
    }

    #[test]
    fn a_temporary_table_is_renamed_beside_permanent_ones() {
        let f = Fixture::new();
        f.then("create temporary table a (x int)");
        f.then("insert into a values (1)");
        f.put("PUT file:///x @%a", "temporary.csv", "1\n");
        f.then("create table b (x int)");
        f.put("PUT file:///x @%b", "permanent.csv", "1\n");
        assert_eq!(code(&f, "alter table a rename to b"), "002002");
        f.then("alter table b rename to a");
        assert_eq!(f.texts("select x from a"), [["1"]]);
        assert!(f.texts("list @%a")[0][0].contains("temporary"));
        // Into another schema, unlike a stage.
        f.then("create schema sc");
        f.then("use schema public");
        f.then("alter table a rename to sc.a");
        assert_eq!(f.texts("select x from sc.a"), [["1"]]);
        assert!(f.texts("list @%sc.a")[0][0].contains("temporary"));
        assert!(f.texts("list @%a")[0][0].contains("permanent"));
        // It goes with the schema.
        f.then("drop schema sc");
        f.then("create schema sc");
        assert_eq!(code(&f, "select * from sc.a"), "002003");
        f.then("create temporary table sc.b (y int)");
        f.then("drop schema sc");
        f.then("create schema sc");
        f.then("create view sc.b as select 1 a");
        assert_eq!(code(&f, "truncate table sc.b"), "002203");
        f.then("create temporary table sc.a (y int)");
        assert_eq!(f.texts("select * from sc.a").len(), 0);
        assert_eq!(
            code(&f, "create temporary table nodb.s.t (a int)"),
            "002003"
        );
    }

    #[test]
    fn numbers_and_loaded_files_of_two_tables_do_not_mix() {
        let f = Fixture::new();
        let define = "table n (id int autoincrement, x int)";
        f.then(&format!("create {define}"));
        f.then("insert into n (x) values (1), (2)");
        f.then(&format!("create temporary {define}"));
        f.then("insert into n (x) values (3)");
        f.then("insert into n (x) select x + 1 from n");
        assert_eq!(
            f.texts("select id, x from n order by id"),
            [["1", "3"], ["2", "4"]]
        );
        let other = f.other_session();
        other.then(&format!("create temporary {define}"));
        other.then("insert into n (x) values (9)");
        assert_eq!(other.texts("select id, x from n"), [["1", "9"]]);
        f.then("drop table n");
        f.then("insert into n (x) values (5)");
        assert_eq!(f.texts("select max(id) from n"), [["3"]]);

        f.put("PUT file:///x @s", "x.csv", "1,a\n");
        let copy = "copy into t from @s file_format = (type = csv)";
        let loaded = |f: &Fixture| f.texts(copy)[0].len() > 1;
        assert!(loaded(&f));
        f.then("create temporary table t (id number, name varchar)");
        assert!(loaded(&f));
        assert!(!loaded(&f));
        f.then("truncate table t");
        assert!(loaded(&f));
        f.then("drop table t");
        assert!(!loaded(&f));
    }

    #[test]
    fn a_transaction_undoes_what_it_wrote() {
        let f = Fixture::new();
        // DDL commits, for a temporary table too.
        f.then("begin");
        f.then("insert into t values (4, 'kept')");
        f.then("create temporary table tt (a int)");
        f.then("rollback");
        assert_eq!(f.texts("select id from t"), [["4"]]);
        f.then("insert into tt values (1)");
        f.then("begin");
        f.then("insert into tt values (2)");
        f.then("delete from tt where a = 1");
        f.then("insert into t values (5, 'undone')");
        f.then("rollback");
        assert_eq!(f.texts("select a from tt"), [["1"]]);
        assert_eq!(f.texts("select id from t"), [["4"]]);
        f.then("begin");
        f.then("insert into tt values (3)");
        f.then("drop table tt");
        f.then("rollback");
        assert_eq!(code(&f, "select a from tt"), "002003");
        // One that hides a table which the same session changes.
        f.then("create temporary table t (id number, name varchar)");
        f.then("begin");
        f.then("insert into t values (9, 'undone')");
        f.then("rollback");
        assert_eq!(f.texts("select count(*) from t"), [["0"]]);
    }

    /// Queries over views aren't supported, so only the names count.
    #[test]
    fn a_temporary_table_hides_a_view() {
        let f = Fixture::new();
        f.then("create view v as select 1 a");
        f.then("create temporary table v (x int)");
        assert_eq!(f.texts("select * from v").len(), 0);
        f.then("insert into v values (3)");
        assert_eq!(f.texts("select x from v"), [["3"]]);
        f.then("truncate table v");
        assert_eq!(f.texts("show views like 'v'").len(), 1);
        assert_eq!(code(&f, "drop view v"), "002203");
        f.then("drop table v");
        assert_eq!(code(&f, "truncate table v"), "002203");
        assert_eq!(code(&f, "drop table v"), "002203");
        f.then("drop view v");
    }

    #[test]
    fn keys_grants_and_sequences_follow() {
        let f = Fixture::new();
        f.run("create role r");
        f.then("create table p (id int primary key)");
        f.run("grant select on table p to role r");
        let before = f.texts("show grants on table p");
        f.then("create sequence q");
        f.then("create temporary table p (id int default q.nextval primary key)");
        assert_eq!(f.texts("show grants on table p").len(), 1);
        f.run("grant insert on table p to role r");
        f.run("grant ownership on table p to role r copy current grants");
        f.run("alter role r rename to r2");
        let grants = f.texts("show grants on table p");
        assert_eq!(grants.len(), 2);
        assert!(
            grants.iter().all(|row| row.contains(&"R2".to_string())),
            "{grants:?}"
        );
        f.then("alter sequence q rename to q2");
        f.then("insert into p values (default)");
        assert_eq!(f.texts("select id from p"), [["1"]]);
        f.then("create temporary table c (r int references p (id))");
        f.then("alter table p rename to p2");
        assert!(f.texts("show imported keys in table c")[0].contains(&"P2".to_string()));
        assert_eq!(f.texts("show grants on table p").len(), before.len());
    }

    #[test]
    fn foreign_keys_mean_the_table_they_were_made_for() {
        let f = Fixture::new();
        let parents = |sql: &str| {
            let rows = f.texts(sql);
            rows.into_iter().map(|r| r[3].clone()).collect::<Vec<_>>()
        };
        f.then("create table p (id int primary key)");
        f.then("create table c (r int references p (id))");
        f.then("create temporary table tc (r int references p (id))");
        f.then("create temporary table p (id int primary key)");
        f.then("create table c2 (r int references p (id))");
        // Any change of a table takes out its keys that are dead.
        f.then("alter table c add column z int");
        f.then("alter table tc add column z int");
        assert_eq!(parents("show imported keys in table c"), ["P"]);
        assert_eq!(f.texts("show exported keys in table p").len(), 1);
        let count = "select count(*) from information_schema.referential_constraints";
        assert_eq!(f.texts(count), [["3"]]);
        f.then("alter table p rename to p2");
        assert_eq!(parents("show imported keys in table c"), ["P"]);
        assert_eq!(parents("show imported keys in table tc"), ["P"]);
        assert_eq!(parents("show imported keys in table c2"), ["P2"]);
        assert_eq!(f.texts("show exported keys in table p").len(), 2);
        // The permanent one behind a temporary one of its new name.
        f.then("create temporary table hides (x int)");
        f.then("alter table p rename to hides");
        f.then("alter table c add column y int");
        assert_eq!(parents("show imported keys in table c"), ["HIDES"]);
        f.then("drop table hides");
        assert_eq!(f.texts("show exported keys in table hides").len(), 2);
    }

    #[test]
    fn if_not_exists_makes_the_whole_table() {
        let f = Fixture::new();
        f.then("create sequence q");
        let define = "tu (id int primary key, n int default q.nextval)";
        f.then("create temporary table tu (a int)");
        f.then(&format!("create table if not exists {define}"));
        f.then("drop table tu");
        assert_eq!(f.texts("show primary keys in table tu").len(), 1);
        f.then("create temporary table if not exists tu (id int primary key)");
        f.then("alter sequence q rename to q2");
        assert_eq!(f.texts("show primary keys in table tu").len(), 1);
        assert_eq!(f.texts("describe table tu").len(), 1);
        f.then("drop table tu");
        f.then("insert into tu (id) values (1)");
        assert_eq!(f.texts("select n from tu"), [["1"]]);
    }

    /// Statements that wait for the session when it ends don't run: they
    /// would reach the permanent table.
    #[test]
    fn a_closed_session_runs_nothing_more() {
        for _ in 0..20 {
            let f = Fixture::new();
            f.then("insert into t values (1, 'kept')");
            let other = f.other_session();
            other.then("create temporary table t (id number, name varchar)");
            std::thread::scope(|threads| {
                for _ in 0..4 {
                    threads.spawn(|| {
                        for _ in 0..20 {
                            let _ = other.try_run("delete from t");
                        }
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
                other.close();
            });
            assert_eq!(f.texts("select id from t"), [["1"]]);
        }
    }

    #[test]
    fn a_session_that_ends_leaves_no_table() {
        let f = Fixture::new();
        let other = f.other_session();
        other.then("create temporary table gone (a int)");
        other.put("PUT file:///x @%gone", "x.csv", "1\n");
        // It ends while its statement runs.
        std::thread::scope(|threads| {
            let run = threads.spawn(|| {
                for i in 0..200 {
                    let sql = format!("insert into gone values ({i})");
                    if other.try_run(&sql).is_err() {
                        return;
                    }
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(5));
            other.close();
            run.join().unwrap();
        });
        assert_eq!(code(&f, "select * from gone"), "002003");
        assert_eq!(f.stage_files("table"), 0);
        f.then("create table gone (b int)");
        assert_eq!(f.texts("select * from gone").len(), 0);
    }
}
