//! Keys in `CREATE TABLE` and `ALTER TABLE`, and `SHOW ... KEYS`. The rules
//! and codes are recorded (2026-12-25); see `snowmock-catalog`,
//! `constraint.rs`.

use snowmock_catalog::constraint::{self, Constraint, ConstraintKind};
use snowmock_catalog::{Table, model::does_not_exist, show};
use snowmock_core::{SfError, SfResult};
use snowmock_sql::{NewConstraint, NewKey, ShowColumnsIn, ShownKeys};

use crate::catalog_exec::{CatalogExec, Output};

impl CatalogExec<'_> {
    /// Checks the key `new` and gives it to `table`.
    ///
    /// # Errors
    /// `000904` for a column that the table doesn't have, `002003` for a table
    /// that a foreign key refers to and that isn't there, and those of
    /// [`constraint::add`], [`constraint::referred_key`] and
    /// [`constraint::check_types`].
    pub(crate) fn add_constraint(&self, table: &mut Table, new: NewConstraint) -> SfResult<()> {
        let has = |table: &Table, name: &String| table.columns.iter().any(|c| c.name == *name);
        let unknown = |name: &String| {
            SfError::new(
                "000904",
                "42000",
                format!("SQL compilation error:\ninvalid identifier '{name}'"),
            )
        };
        if let Some(name) = new.columns.iter().find(|name| !has(table, name)) {
            return Err(unknown(name));
        }
        let kind = match new.kind {
            NewKey::Primary => ConstraintKind::PrimaryKey,
            NewKey::Unique => ConstraintKind::Unique,
            NewKey::Foreign {
                table: parent,
                columns,
                kept,
            } => {
                let (d, s, t) = self.resolve_table(&parent, "CREATE TABLE")?;
                let own = (&table.database, &table.schema, &table.name) == (&d, &s, &t);
                let parent = if own {
                    table.clone()
                } else {
                    self.store.table(&d, &s, &t)?.ok_or_else(|| {
                        let e = does_not_exist("Table", &format!("{d}.{s}.{t}"));
                        SfError::new(&e.code, "42S02", e.message)
                    })?
                };
                if let Some(name) = columns.iter().find(|name| !has(&parent, name)) {
                    return Err(unknown(name));
                }
                let (key, theirs) = constraint::referred_key(&parent, &columns, new.columns.len())?;
                constraint::check_types(table, &new.columns, &parent, &theirs)?;
                if !kept {
                    // Snowflake says nothing about it either.
                    return Ok(());
                }
                ConstraintKind::ForeignKey {
                    table: [d, s, t],
                    key: key.name.clone(),
                    columns: theirs,
                    made: key.created_on().as_micros(),
                }
            }
        };
        let name = new
            .name
            .unwrap_or_else(|| format!("SYS_CONSTRAINT_{}", crate::new_query_id()));
        constraint::add(table, Constraint::new(name, kind, new.columns, self.now))
    }

    pub(crate) fn show_keys(&self, keys: ShownKeys, within: ShowColumnsIn) -> SfResult<Output> {
        // A view has no keys.
        let (tables, _) = self.tables_within(within, "SHOW KEYS")?;
        let shown = match keys {
            ShownKeys::Primary => show::show_keys(&tables, &ConstraintKind::PrimaryKey),
            ShownKeys::Unique => show::show_keys(&tables, &ConstraintKind::Unique),
            ShownKeys::Imported => show::show_foreign_keys(self.store, &tables, |_, _| true)?,
            ShownKeys::Exported => {
                // Any table can refer to these.
                let all = self.store.tables(None, None)?;
                show::show_foreign_keys(self.store, &all, |parent, made| {
                    let [d, s, t] = parent;
                    let made = snowmock_core::Timestamp::from_micros(made);
                    tables.iter().any(|own| {
                        // The key's time tells a temporary table from the one it hides.
                        (&own.database, &own.schema, &own.name) == (d, s, t)
                            && own.constraints.iter().any(|c| c.created_on() == made)
                    })
                })?
            }
        };
        Ok(Output::show(shown))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_core::{Timestamp, Value, VirtualClock};

    use crate::{Credentials, RequestedContext, Service};

    struct Session {
        svc: Service,
        token: String,
        clock: Arc<VirtualClock>,
    }

    impl Session {
        fn new() -> Self {
            let clock = Arc::new(VirtualClock::starting_at(Timestamp::from_micros(0)));
            let svc = Service::new(clock.clone());
            let who = Credentials {
                account: None,
                user: Some("alice".into()),
            };
            let token = svc
                .login(&who, &RequestedContext::default())
                .unwrap()
                .session_token;
            let session = Self { svc, token, clock };
            session.run("create database d");
            session
        }

        fn run(&self, sql: &str) {
            self.svc
                .execute(&self.token, sql)
                .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
        }

        /// The columns `names` of what `sql` returns, separated by `|`. A name
        /// of the system's is `SYS`.
        fn show(&self, sql: &str, names: &str) -> Vec<String> {
            let out = self
                .svc
                .execute(&self.token, sql)
                .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
            let at: Vec<usize> = names
                .split(' ')
                .map(|n| out.columns.iter().position(|c| c.name == n).unwrap())
                .collect();
            let text = |v: &Value| match v {
                Value::Null => "-".to_string(),
                Value::Text(t) if t.starts_with("SYS_CONSTRAINT_") => "SYS".to_string(),
                Value::Text(t) => t.clone(),
                Value::Number { unscaled, .. } => unscaled.to_string(),
                other => format!("{other:?}"),
            };
            out.rows
                .iter()
                .map(|row| {
                    at.iter()
                        .map(|&i| text(&row[i]))
                        .collect::<Vec<_>>()
                        .join("|")
                })
                .collect()
        }

        fn code(&self, sql: &str) -> String {
            self.svc
                .execute(&self.token, sql)
                .map(|_| ())
                .unwrap_err()
                .error
                .code
        }
    }

    const KEYS: &str = "table_name column_name key_sequence constraint_name rely";
    const FOREIGN: &str = "pk_table_name pk_column_name fk_table_name fk_column_name \
                           key_sequence delete_rule fk_name pk_name";

    #[test]
    fn keys_are_kept_and_shown() {
        let s = Session::new();
        s.run(
            "create table p (id int, a int, b int, constraint pk primary key (b, id), unique (a))",
        );
        s.run("create table f (x int, y int references p (a), constraint fk foreign key (y, x) references p (b, id))");
        assert_eq!(
            s.show("show primary keys in table p", KEYS),
            ["P|B|1|PK|false", "P|ID|2|PK|false"]
        );
        assert_eq!(s.show("show unique keys in p", KEYS), ["P|A|1|SYS|false"]);
        let foreign = [
            "P|A|F|Y|1|NO ACTION|SYS|SYS",
            "P|B|F|Y|1|NO ACTION|FK|PK",
            "P|ID|F|X|2|NO ACTION|FK|PK",
        ];
        assert_eq!(s.show("show imported keys in table f", FOREIGN), foreign);
        assert_eq!(s.show("show exported keys in table p", FOREIGN), foreign);
        assert_eq!(s.show("show imported keys", FOREIGN), foreign);
        assert_eq!(s.show("show primary keys in table f", KEYS).len(), 0);
        s.run("create view v as select 1 a");
        assert_eq!(s.show("show primary keys in table v", KEYS).len(), 0);
        assert_eq!(s.code("show primary keys in table nosuch"), "002003");
        assert_eq!(s.code("show primary keys like 'x'"), "001003");
        assert_eq!(
            s.show("describe table p", "name null?"),
            ["ID|N", "A|Y", "B|N"]
        );

        assert_eq!(
            s.show(
                "select constraint_name, table_name, constraint_type, enforced, initially_deferred \
                 from information_schema.table_constraints order by 2, 3",
                "CONSTRAINT_NAME TABLE_NAME CONSTRAINT_TYPE ENFORCED INITIALLY_DEFERRED"
            ),
            [
                "SYS|F|FOREIGN KEY|NO|YES",
                "FK|F|FOREIGN KEY|NO|YES",
                "PK|P|PRIMARY KEY|NO|YES",
                "SYS|P|UNIQUE|NO|YES",
            ]
        );
        assert_eq!(
            s.show(
                "select constraint_name, unique_constraint_name, match_option, delete_rule \
                 from information_schema.referential_constraints where constraint_name = 'FK'",
                "CONSTRAINT_NAME UNIQUE_CONSTRAINT_NAME MATCH_OPTION DELETE_RULE"
            ),
            ["FK|PK|FULL|NO ACTION"]
        );

        // A foreign key follows the names of the other table and its key.
        s.run("alter table p rename to q");
        s.run("alter table q rename constraint pk to qk");
        let names = "pk_table_name fk_name pk_name";
        assert_eq!(
            s.show("show imported keys in table f", names),
            ["Q|SYS|SYS", "Q|FK|QK", "Q|FK|QK"]
        );
        assert_eq!(s.show("show exported keys in table q", names).len(), 3);
        s.run("alter table q rename to p");

        // A key goes with a column of it, and a foreign key with that key or
        // with the other table, also when another one takes its place.
        s.run("alter table p drop column a");
        assert_eq!(s.show("show unique keys in table p", KEYS).len(), 0);
        assert_eq!(s.show("show imported keys in table f", names).len(), 2);
        let listed = "select 1 n from information_schema.table_constraints where table_name = 'F'";
        assert_eq!(s.show(listed, "N").len(), 1);
        s.clock.advance_micros(1_000_000);
        s.run("create or replace table p (id int, b int, constraint qk primary key (b, id))");
        assert_eq!(s.show("show imported keys in table f", names).len(), 0);
        assert_eq!(s.show(listed, "N").len(), 0);
        s.run("alter table f add foreign key (y, x) references p");
        assert_eq!(s.show("show imported keys in table f", names).len(), 2);
        s.run("drop table p");
        assert_eq!(s.show("show imported keys in table f", names).len(), 0);
    }

    #[test]
    fn alter_table_changes_keys() {
        let s = Session::new();
        s.run("create table t (a int, b int)");
        s.run("alter table t add constraint pk primary key (a)");
        assert_eq!(s.code("alter table t add primary key (b)"), "001451");
        s.run("alter table t add constraint u unique (b)");
        assert_eq!(
            s.code("alter table t add constraint u unique (a)"),
            "001452"
        );
        s.run("alter table t rename constraint u to \"u 2\"");
        let marks = |names| s.show("describe table t", names);
        assert_eq!(marks("name null?"), ["A|Y", "B|Y"]);
        assert_eq!(
            s.show("show unique keys in table t", KEYS),
            ["T|B|1|u 2|false"]
        );
        s.run("alter table t drop constraint \"u 2\"");
        assert_eq!(s.code("alter table t drop constraint nope"), "001450");
        s.run("alter table t drop primary key");
        assert_eq!(s.code("alter table t drop primary key"), "001450");
        assert_eq!(s.code("alter table t rename constraint x to y"), "001450");
        s.run("alter table t add column c int unique");
        assert_eq!(
            s.show("show unique keys in table t", KEYS),
            ["T|C|1|SYS|false"]
        );
        s.run("alter table if exists nosuch rename constraint x to y");
        // The column is there, so its key isn't added either.
        s.run("alter table t add column if not exists a int unique");
        s.run("alter table t add column if not exists d int unique");
        assert_eq!(s.show("show unique keys in table t", KEYS).len(), 2);
    }

    #[test]
    fn a_foreign_key_that_is_gone_leaves_its_name() {
        let s = Session::new();
        s.run("create table p (id int primary key)");
        s.run("create table f (x int, constraint fk foreign key (x) references p (id))");
        s.clock.advance_micros(1);
        s.run("create or replace table p (id int primary key)");
        assert_eq!(s.code("alter table f drop constraint fk"), "001450");
        assert_eq!(s.code("alter table f rename constraint fk to x"), "001450");
        s.run("alter table f add constraint fk foreign key (x) references p (id)");
        assert_eq!(s.show("show imported keys in table f", FOREIGN).len(), 1);
    }

    #[test]
    fn what_snowflake_refuses_fails() {
        let s = Session::new();
        s.run("create table p (id int, a int, b int, primary key (b, id), unique (a, b))");
        for (sql, code) in [
            (
                "create table e (a int primary key, b int primary key)",
                "001451",
            ),
            (
                "create table e (a int primary key, b int, primary key (b))",
                "001451",
            ),
            ("create table e (a int, primary key (nope))", "000904"),
            ("create table e (a int references nosuch (id))", "002003"),
            ("create table e (a int references p (a))", "001456"),
            (
                "create table e (a int, foreign key (a) references p (b, id))",
                "001475",
            ),
            (
                "create table e (a int, b int, foreign key (a, b) references p)",
                "001458",
            ),
            (
                "create table e (a int, constraint c unique (a), constraint c unique (a))",
                "001452",
            ),
            (
                "create table e (a varchar, b int, foreign key (a, b) references p (b, id))",
                "001462",
            ),
        ] {
            assert_eq!(s.code(sql), code, "{sql}");
        }
        // Other rules than the default: accepted, and not kept.
        s.run("create table f (x int, y int, foreign key (x, y) references p (b, id) on delete cascade)");
        assert_eq!(s.show("show imported keys in table f", FOREIGN).len(), 0);
        assert_eq!(
            s.code("create table e (a int, b int, foreign key (a, b) references p (b, b))"),
            "001456"
        );
        // A table can refer to itself, also before its key is written.
        s.run("create table t1 (id int, up int references t1 (id), primary key (id))");
        s.run("create table t2 (up int references t2 (id), id int primary key)");
        for sql in [
            "show imported keys in table t1",
            "show imported keys in table t2",
        ] {
            assert_eq!(s.show(sql, FOREIGN).len(), 1, "{sql}");
        }
        s.run("create table tree (id int primary key, up int references tree (id))");
        assert_eq!(s.show("show imported keys in table tree", FOREIGN).len(), 1);
    }
}
