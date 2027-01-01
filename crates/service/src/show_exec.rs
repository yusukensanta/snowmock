//! `SHOW OBJECTS`, `SHOW COLUMNS` and `SHOW TERSE ...`: what tools read first
//! about a schema (dbt asks for the objects, JDBC for the columns).

use snowmock_catalog::information_schema;
use snowmock_catalog::show::{self, SHOW_TERSE, ShowFilter};
use snowmock_catalog::{ObjectKey, Table, model::does_not_exist, typed};
use snowmock_core::{SfError, SfResult, SfType, Value};
use snowmock_sql::{Compiled, ObjName, ShowColumnsIn, ShowScope};

use crate::catalog_exec::{CatalogExec, Output};
use crate::views;

impl CatalogExec<'_> {
    /// `DESCRIBE DATABASE` and `DESCRIBE SCHEMA`: when each of the schemas of
    /// a database, or of the tables and views of a schema, was created, its
    /// name and what it is (recorded 2026-12-26).
    pub(crate) fn describe_container(&mut self, schema: bool, name: ObjName) -> SfResult<Output> {
        let filter = ShowFilter::default();
        let mut shown = if schema {
            self.show_relations(ShowScope::Schema(name), &filter)?
        } else {
            self.run(Compiled::ShowSchemas {
                scope: ShowScope::Database(name),
                filter,
            })?
        };
        let places = ["created_on", "name", "kind"].map(|column| {
            let at = shown.columns.iter().position(|c| c.name == column);
            (column, at)
        });
        let rows = shown
            .rows
            .iter()
            .map(|row| {
                places
                    .iter()
                    .map(|(column, at)| match (*column, at) {
                        ("kind", None) => Value::text("SCHEMA"),
                        ("kind", Some(at)) if row[*at] != Value::text("VIEW") => {
                            Value::text("TABLE")
                        }
                        (_, at) => at.map_or(Value::Null, |at| row[at].clone()),
                    })
                    .collect()
            })
            .collect();
        let columns = places.map(|(name, at)| {
            at.map_or_else(
                || crate::Column {
                    name: name.into(),
                    ty: SfType::TEXT,
                    nullable: true,
                },
                |at| shown.columns[at].clone(),
            )
        });
        shown.columns = columns.into();
        shown.rows = rows;
        Ok(shown)
    }

    pub(crate) fn show_relations(&self, scope: ShowScope, filter: &ShowFilter) -> SfResult<Output> {
        let (database, schema) = self.show_location(scope, "SHOW OBJECTS")?;
        Ok(Output::show(show::show_relations(
            self.store,
            database.as_deref(),
            schema.as_deref(),
            filter,
        )?))
    }

    /// `SHOW TERSE`: five columns of what `shown` returns. `kind` is what the
    /// full statement says, except that every table is a `TABLE` in `SHOW TERSE
    /// TABLES` and every view a `VIEW`, and a schema has none (recorded
    /// 2026-12-25).
    pub(crate) fn show_terse(&mut self, shown: Compiled) -> SfResult<Output> {
        let kind = match &shown {
            Compiled::ShowTables { .. } => Some("TABLE"),
            Compiled::ShowObjects { ty, .. } if ty.name == "VIEW" => Some("VIEW"),
            _ => None,
        };
        if let Compiled::ShowObjects { ty, scope, filter } = &shown
            && ty.name == "STREAM"
        {
            let streams = self.listed_streams(scope.clone(), filter)?;
            return Ok(Output::show(self.terse_streams(&streams)?));
        }
        let full = self.run(shown)?;
        let places = SHOW_TERSE.map(|c| full.columns.iter().position(|f| f.name == c.name));
        let rows = full
            .rows
            .into_iter()
            .map(|row| {
                SHOW_TERSE
                    .iter()
                    .zip(places)
                    .map(|(column, place)| match (kind, column.name) {
                        (Some(kind), "kind") => Value::text(kind),
                        _ => place.map_or(Value::Null, |at| row[at].clone()),
                    })
                    .collect()
            })
            .collect();
        Ok(Output::show(show::ShowResult {
            columns: &SHOW_TERSE,
            rows,
        }))
    }

    pub(crate) fn show_columns(
        &self,
        within: ShowColumnsIn,
        filter: &ShowFilter,
    ) -> SfResult<Output> {
        let own = match &within {
            ShowColumnsIn::Relation(name) => {
                let (database, schema, view) = self.resolve_table(name, "SHOW COLUMNS")?;
                if schema == information_schema::SCHEMA && information_schema::is_planned(&view) {
                    return Err(SfError::not_supported(format!("The view {schema}.{view}")));
                }
                self.own_view(name, "SHOW COLUMNS")?
                    .map(|view| (database, vec![view]))
            }
            ShowColumnsIn::Scope(scope) => {
                match self.scope_within(scope.clone(), "SHOW COLUMNS")? {
                    (Some(database), Some(schema)) if schema == information_schema::SCHEMA => {
                        let mut views: Vec<_> = information_schema::VIEWS.iter().collect();
                        views.sort_by_key(|view| view.name);
                        Some((database, views))
                    }
                    _ => None,
                }
            }
        };
        if let Some((database, views)) = own {
            return Ok(Output::show(show::show_own_columns(
                &database, &views, filter,
            )));
        }
        // The views whose columns were kept are listed with the tables.
        let views = match &within {
            ShowColumnsIn::Scope(scope) => {
                let (database, schema) = self.scope_within(scope.clone(), "SHOW COLUMNS")?;
                self.store
                    .objects("VIEW", database.as_deref(), schema.as_deref())?
            }
            ShowColumnsIn::Relation(name) => {
                let (database, schema, table) = self.resolve_table(name, "SHOW COLUMNS")?;
                match self.store.table(&database, &schema, &table)? {
                    Some(_) => Vec::new(),
                    None => views::object(self.store, &[database, schema, table])?
                        .into_iter()
                        .collect(),
                }
            }
        };
        let (mut tables, other) = self.tables_within(within, "SHOW COLUMNS")?;
        let views = typed::views_as_tables(views, &tables)?;
        if let Some(kind) = other
            && views.is_empty()
        {
            return Err(SfError::not_supported(format!("SHOW COLUMNS of a {kind}")));
        }
        tables.extend(views);
        tables.sort_by(|a, b| {
            (&a.database, &a.schema, &a.name).cmp(&(&b.database, &b.schema, &b.name))
        });
        Ok(Output::show(show::show_columns(
            self.store, &tables, filter,
        )?))
    }

    /// The database and schema that `SHOW COLUMNS` and `SHOW ... KEYS` look in.
    /// Without an `IN` it is the current schema, not the whole database as for
    /// `SHOW TABLES` (recorded 2026-12-25).
    fn scope_within(
        &self,
        scope: ShowScope,
        action: &str,
    ) -> SfResult<(Option<String>, Option<String>)> {
        let scope = match scope {
            ShowScope::Default if self.context.schema.is_some() => ShowScope::CurrentSchema,
            other => other,
        };
        self.show_location(scope, action)
    }

    /// The tables that `within` means. A name of something that has columns
    /// and is no table here gives none, and its type.
    ///
    /// # Errors
    /// `002003` when there is nothing of the name.
    pub(crate) fn tables_within(
        &self,
        within: ShowColumnsIn,
        action: &str,
    ) -> SfResult<(Vec<Table>, Option<&'static str>)> {
        let name = match within {
            ShowColumnsIn::Scope(scope) => {
                let (database, schema) = self.scope_within(scope, action)?;
                let tables = self.store.tables(database.as_deref(), schema.as_deref())?;
                return Ok((tables, None));
            }
            ShowColumnsIn::Relation(name) => name,
        };
        let (database, schema, table) = self.resolve_table(&name, action)?;
        if self.store.database(&database)?.is_none() {
            return Err(does_not_exist("Database", &database));
        }
        if let Some(found) = self.store.table(&database, &schema, &table)? {
            return Ok((vec![found], None));
        }
        for kind in OTHER_RELATIONS {
            let key = ObjectKey {
                kind: (*kind).to_string(),
                database: Some(database.clone()),
                schema: Some(schema.clone()),
                name: table.clone(),
                signature: String::new(),
            };
            if self.store.object(&key)?.is_some() {
                return Ok((Vec::new(), Some(*kind)));
            }
        }
        if self.own_view(&name, action)?.is_some() {
            return Ok((Vec::new(), Some("VIEW")));
        }
        let missing = does_not_exist("Table", &format!("{database}.{schema}.{table}"));
        Err(SfError::new(&missing.code, "42S02", missing.message))
    }
}

/// The generic object types that are read like tables.
const OTHER_RELATIONS: &[&str] = &[
    "VIEW",
    "MATERIALIZED VIEW",
    "DYNAMIC TABLE",
    "EVENT TABLE",
    "EXTERNAL TABLE",
    "HYBRID TABLE",
    "ICEBERG TABLE",
];

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_core::{Timestamp, Value, VirtualClock};

    use crate::{Credentials, RequestedContext, Service};

    struct Session(Service, String);

    impl Session {
        fn new() -> Self {
            let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
                0,
            ))));
            let who = Credentials {
                account: None,
                user: Some("alice".into()),
            };
            let token = svc
                .login(&who, &RequestedContext::default())
                .unwrap()
                .session_token;
            let session = Self(svc, token);
            for sql in [
                "create database d",
                "create schema s",
                "create sequence ids",
                "create table a (id int not null default ids.nextval, n varchar(5) default 'x' comment 'c')",
                "create transient table b (x int identity(5, 2)) comment = 'cb'",
                "insert into b values (1)",
                "create temporary table tm (y timestamp_ntz)",
                "create view v comment = 'cv' as select x from b",
                "create table public.other (x float)",
            ] {
                session.0.execute(&session.1, sql).unwrap();
            }
            session.0.execute(&session.1, "use schema s").unwrap();
            session
        }

        /// The columns `names` of what `sql` returns, separated by `|`.
        fn show(&self, sql: &str, names: &str) -> Vec<String> {
            let out = self
                .0
                .execute(&self.1, sql)
                .unwrap_or_else(|e| panic!("{sql}: {}", e.error));
            let at: Vec<usize> = names
                .split(' ')
                .map(|n| out.columns.iter().position(|c| c.name == n).unwrap())
                .collect();
            let text = |v: &Value| match v {
                Value::Null => "-".to_string(),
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
            self.0
                .execute(&self.1, sql)
                .map(|_| ())
                .unwrap_err()
                .error
                .code
        }
    }

    #[test]
    fn objects_are_tables_and_views() {
        // Recorded on 2026-12-25: a transient table is a TABLE here.
        let s = Session::new();
        assert_eq!(
            s.show(
                "show objects in schema d.s",
                "name schema_name kind comment rows retention_time owner_role_type is_dynamic"
            ),
            [
                "A|S|TABLE||0|1|ROLE|N",
                "B|S|TABLE|cb|1|1|ROLE|N",
                "TM|S|TEMPORARY||0|1|ROLE|N",
                "V|S|VIEW|cv|0|1|ROLE|N",
            ]
        );
        assert_eq!(s.show("show objects like 'V' in s", "name bytes"), ["V|0"]);
        assert_eq!(s.show("show objects in schema s limit 1", "name"), ["A"]);
        assert_eq!(s.code("show objects in schema nowhere"), "002003");
        // Pages: names after the one given, by their characters.
        for (sql, names) in [
            ("show objects in schema s limit 2 from 'A'", vec!["B", "TM"]),
            (
                "show terse objects in schema s limit 9 from 'TM'",
                vec!["V"],
            ),
            ("show tables in schema s limit 9 from 'AA'", vec!["B", "TM"]),
            ("show tables in schema s limit 9 from 'a'", vec![]),
        ] {
            assert_eq!(s.show(sql, "name"), names, "{sql}");
        }
        assert_eq!(s.code("show tables limit 0"), "090037");
        assert_eq!(s.code("show objects limit 10001"), "090154");
    }

    #[test]
    fn terse_has_five_columns() {
        let s = Session::new();
        let five = "name kind database_name schema_name";
        for (sql, rows) in [
            (
                "show terse objects in s",
                vec![
                    "A|TABLE|D|S",
                    "B|TABLE|D|S",
                    "TM|TEMPORARY|D|S",
                    "V|VIEW|D|S",
                ],
            ),
            (
                "show terse tables in schema s",
                vec!["A|TABLE|D|S", "B|TABLE|D|S", "TM|TABLE|D|S"],
            ),
            ("show terse views in schema s", vec!["V|VIEW|D|S"]),
            ("show terse schemas like 's' in database d", vec!["S|-|D|-"]),
            ("show terse databases", vec!["D|STANDARD|-|-"]),
        ] {
            assert_eq!(s.show(sql, five), rows, "{sql}");
            let out = s.0.execute(&s.1, sql).unwrap();
            assert_eq!(out.columns.len(), 5, "{sql}");
        }
    }

    #[test]
    fn columns_of_a_table_and_of_a_schema() {
        let s = Session::new();
        // Recorded on 2026-12-25: the form of every cell.
        assert_eq!(
            s.show(
                "show columns in table a",
                "table_name column_name data_type null? default kind comment autoincrement write_default"
            ),
            [
                r#"A|ID|{"type":"FIXED","precision":38,"scale":0,"nullable":false}|NOT_NULL||COLUMN||D.S.IDS.NEXTVAL|-"#,
                r#"A|N|{"type":"TEXT","length":5,"byteLength":20,"nullable":true,"fixed":false}|true|'x'|COLUMN|c||-"#,
            ]
        );
        assert_eq!(
            s.show("show columns in b", "autoincrement"),
            ["IDENTITY START 5 INCREMENT 2 NOORDER"]
        );
        assert_eq!(
            s.show("show columns in view d.s.tm", "data_type"),
            [r#"{"type":"TIMESTAMP_NTZ","precision":0,"scale":9,"nullable":true}"#]
        );
        // Without a name it is the current schema.
        assert_eq!(
            s.show("show columns", "table_name column_name"),
            ["A|ID", "A|N", "B|X", "TM|Y", "V|X"]
        );
        assert_eq!(
            s.show(
                "show columns like 'x' in database d",
                "schema_name table_name"
            ),
            ["PUBLIC|OTHER", "S|B", "S|V"]
        );
        assert_eq!(
            s.show(
                "show columns like 'catalog_name' in view information_schema.schemata limit 1",
                "column_name kind null?"
            ),
            ["CATALOG_NAME|VIEW_COLUMN|NOT_NULL"]
        );
        assert_eq!(s.code("show columns in table nosuch"), "002003");
        assert_eq!(
            s.code("show columns in table nodb.information_schema.tables"),
            "002003"
        );
        assert_eq!(
            s.code("show columns in information_schema.pipes"),
            "SNOWMOCK-0001"
        );
        // LIMIT is accepted and ignored, and TABLE alone is the account.
        assert_eq!(
            s.show("show columns in schema s limit 1", "column_name")
                .len(),
            5
        );
        assert_eq!(s.show("show columns in table", "column_name").len(), 6);
        // A view's columns are those it was created with.
        assert_eq!(s.show("show columns in view v", "column_name"), ["X"]);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod container_tests {
    use crate::stage_exec::tests::Fixture;

    #[test]
    fn a_database_and_a_schema_are_described_by_what_they_hold() {
        let f = Fixture::new();
        f.run("create database dd");
        f.run("create schema dd.s");
        f.run("create transient table dd.s.t (x int)");
        f.run("create view dd.s.a as select 1 x");
        f.run("create stage dd.s.st");
        let shown = |sql: &str| -> Vec<String> {
            f.texts(sql).iter().map(|row| row[1..].join("|")).collect()
        };
        assert_eq!(shown("desc schema dd.s"), ["A|VIEW", "T|TABLE"]);
        assert_eq!(
            shown("describe database dd"),
            ["INFORMATION_SCHEMA|SCHEMA", "PUBLIC|SCHEMA", "S|SCHEMA"]
        );
        assert_eq!(f.error("desc schema dd.nope").code, "002003");
        assert_eq!(f.error("desc database nope").code, "002003");
    }
}
