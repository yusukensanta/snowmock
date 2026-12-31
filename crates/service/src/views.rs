//! Views in a query: reading their definitions and putting them in.
//!
//! `CREATE VIEW` stores the view's text as a generic object. When a query
//! names something that is not a table, the service looks for a view of that
//! name, and replaces the reference by the view's query
//! (`snowmock_sql::SqlQuery::with_views`). The names inside a view resolve
//! against the view's own database and schema, not the session's, so every
//! table of a definition gets its full name before the definition is put in.
//! A view may read other views; one that reads itself, directly or through
//! others, is an error.
//!
//! Nothing here touches the session: the trees are built on a thread with a
//! stack of its own, because a definition can be deeper than the statement
//! that reads it.

use std::collections::BTreeMap;

use snowmock_catalog::information_schema::SCHEMA;
use snowmock_catalog::{CatalogObject, MetadataStore, ObjectKey};
use snowmock_core::stack::on_stack;
use snowmock_core::{SfError, SfResult};
use snowmock_sql::{
    BindLiteral, ContextFunction, ObjName, SqlQuery, Stars, VariableRef, ViewDefinition,
    recursive_view_definition, view_definition,
};

use crate::info_schema::missing;
use crate::temporary::is_temporary;
use crate::variables::Variables;

/// The most views one statement reads. Each query that [`Views::expand`]
/// works through (the statement, then every definition) counts one for each
/// view it names, however often it names it; a view that several definitions
/// name is read, and counted, for each of them.
const MOST: usize = 1000;

/// A full name: database, schema, object.
pub(crate) type Full = [String; 3];

/// The key of the view of a name.
pub(crate) fn key([database, schema, view]: &Full) -> ObjectKey {
    ObjectKey {
        kind: "VIEW".to_string(),
        database: Some(database.clone()),
        schema: Some(schema.clone()),
        name: view.clone(),
        signature: String::new(),
    }
}

/// Fails for a name of a query that no table or view has and a stream does:
/// its definition is kept, and not the changes that it gives (#1562).
pub(crate) fn check_no_stream(store: &dyn MetadataStore, name: &Full) -> SfResult<()> {
    let [database, schema, stream] = name;
    let key = ObjectKey {
        kind: "STREAM".to_string(),
        database: Some(database.clone()),
        schema: Some(schema.clone()),
        name: stream.clone(),
        signature: String::new(),
    };
    if store.object(&key)?.is_none() {
        return Ok(());
    }
    Err(SfError::new(
        "SNOWMOCK-0001",
        "0A000",
        format!(
            "snowmock keeps the definition of stream {} and can't read it",
            name.join(".")
        ),
    ))
}

/// The stored view of a name, if there is one.
pub(crate) fn object(store: &dyn MetadataStore, name: &Full) -> SfResult<Option<CatalogObject>> {
    store.object(&key(name))
}

/// Snowflake's error for a view whose query can't be compiled: the view's
/// name, then what failed (recorded 2026-12-26). What only snowmock can't do
/// keeps its code.
fn in_view(view: &Full, cause: SfError) -> SfError {
    if cause.code.starts_with("SNOWMOCK-") {
        return SfError::new(
            cause.code,
            cause.sqlstate,
            format!("In view '{}': {}", view[2], cause.message),
        );
    }
    SfError::new(
        "002037",
        "42601",
        format!(
            "SQL compilation error:\nFailure during expansion of view '{}': {}",
            view[2], cause.message
        ),
    )
}

/// A query that views were put into. Its trees can be deeper than the stack
/// of the thread that has it, so they are walked, and dropped, on one of
/// `depth` bytes.
pub(crate) struct Expanded {
    /// `None` only while it is dropped.
    query: Option<SqlQuery>,
    depth: usize,
}

impl Expanded {
    pub(crate) fn new(query: SqlQuery, depth: usize) -> Self {
        Self {
            query: Some(query),
            depth,
        }
    }

    pub(crate) fn query(&self) -> Option<&SqlQuery> {
        self.query.as_ref()
    }
}

impl Drop for Expanded {
    fn drop(&mut self) {
        let query = self.query.take();
        // Without a thread, the job and the query in it are dropped here.
        let _ = on_stack(self.depth, move || drop(query));
    }
}

/// Views whose query has a `*`, by their names.
pub(crate) type Starred = Vec<(Full, CatalogObject, Stars)>;

/// Puts views into queries.
pub(crate) struct Views<'a> {
    pub store: &'a dyn MetadataStore,
    /// The table that the statement changes. It is loaded already, so it stays
    /// a table also when it has another name in the catalog by now.
    pub target: Option<&'a Full>,
    /// How many views were read so far: one for each view a query names,
    /// for each query worked through.
    pub count: usize,
    /// The session's variables, which `$name` in a view reads.
    pub variables: &'a Variables,
    /// How many functions' bodies the query is in.
    pub depth: usize,
    /// The views read whose query has a `*`, each after those that it reads.
    pub starred: Starred,
}

/// `query`, the text of an object in this schema, with the object's own answers to
/// `CURRENT_DATABASE` and `CURRENT_SCHEMA`, and with `path` to `CURRENT_SCHEMAS`. The
/// other context functions are answered for the session that reads the object
/// (recorded 2026-12-26).
pub(crate) fn at_home(
    store: &dyn MetadataStore,
    query: SqlQuery,
    [database, schema]: [&str; 2],
    path: bool,
) -> SfResult<SqlQuery> {
    let Some(calls) = query.session_calls() else {
        return Ok(query);
    };
    let text = |value: String| BindLiteral::Cast {
        text: Some(value),
        ty: "VARCHAR(134217728)".to_string(),
    };
    let mut own = vec![
        (ContextFunction::Database, text(database.to_string())),
        (ContextFunction::Schema, text(schema.to_string())),
    ];
    // Only when asked: some names have no search path to write.
    if path && calls.functions.contains(&ContextFunction::Schemas) {
        let home = crate::SessionContext {
            user: String::new(),
            role: String::new(),
            secondary_roles: snowmock_sql::SecondaryRoles::None,
            warehouse: None,
            database: Some(database.to_string()),
            schema: Some(schema.to_string()),
        };
        let path = crate::context::search_path(&home, store)?;
        own.push((ContextFunction::Schemas, text(path)));
    }
    query.with_session(&own, None)
}

/// The full name that `written` has inside a view or a function of this database
/// and schema.
pub(crate) fn within([database, schema]: [&str; 2], written: &ObjName) -> Full {
    match written.0.as_slice() {
        [d, s, t] => [d.clone(), s.clone(), t.clone()],
        [s, t] => [database.to_string(), s.clone(), t.clone()],
        other => [
            database.to_string(),
            schema.to_string(),
            other.last().cloned().unwrap_or_default(),
        ],
    }
}

impl Views<'_> {
    /// `query` with a full name for every table (`full` gives it, or `None` for
    /// a name that is none of the catalog's and stays) and every view replaced
    /// by its query. `open` are the views being read: `query` is
    /// the definition of the last one.
    ///
    /// # Errors
    /// `002037` / `42601` for a view whose definition is wrong or names what is
    /// neither a table nor a view; `SNOWMOCK-0001` for a view that reads
    /// itself, a recursive view and too many views.
    pub(crate) fn expand(
        &mut self,
        query: &SqlQuery,
        full: &dyn Fn(&ObjName) -> Option<Full>,
        open: &mut Vec<Full>,
    ) -> SfResult<SqlQuery> {
        let mut found: Vec<(Full, ViewDefinition)> = Vec::new();
        for written in query.tables() {
            let Some(name) = full(&written) else {
                continue;
            };
            let [database, schema, table] = &name;
            // Whether it is one of the schema's views is found out when the
            // statement's tables are loaded.
            if schema == SCHEMA {
                continue;
            }
            // A table and a view can have one name here; the table is read.
            if self.target == Some(&name) || self.store.table(database, schema, table)?.is_some() {
                continue;
            }
            let Some(view) = object(self.store, &name)? else {
                check_no_stream(self.store, &name)?;
                return Err(missing(&ObjName(name.to_vec())));
            };
            // A temporary view that was made over a view of its name can
            // read that name, and reads itself then (recorded).
            if open.last() == Some(&name) && is_temporary("VIEW", &view.properties) {
                let itself = SfError::new(
                    "002094",
                    "42601",
                    format!(
                        "SQL compilation error: \nView definition refers to view being defined: {table}"
                    ),
                );
                return Err(in_view(&name, itself));
            }
            if open.contains(&name) {
                return Err(SfError::not_supported(format!(
                    "view '{}' that reads itself",
                    name.join(".")
                )));
            }
            self.count += 1;
            if self.count > MOST {
                return Err(SfError::not_supported(format!(
                    "a statement that reads more than {MOST} views"
                )));
            }
            open.push(name.clone());
            let definition = self.definition(&view, open);
            open.pop();
            let definition = definition.map_err(|e| in_view(&name, e))?;
            let stars = definition.query.stars();
            if stars != Stars::None {
                // A column list, or a name per column, is not a lone `*`.
                let stars = if definition.columns.is_empty() {
                    stars
                } else {
                    Stars::Some
                };
                self.starred.push((name.clone(), view, stars));
            }
            found.push((name.clone(), definition));
        }
        let qualified = query.qualified(&|written| {
            full(written).map_or_else(|| written.clone(), |name| ObjName(name.to_vec()))
        });
        if found.is_empty() {
            return Ok(qualified);
        }
        let lookup = |name: &ObjName| {
            let mut views = found.iter();
            views
                .find(|(view, _)| view.as_slice() == name.0.as_slice())
                .map(|(_, definition)| definition)
        };
        qualified.with_views(&lookup)
    }

    /// A view's definition with its own views put in. Its names resolve in
    /// the view's database and schema.
    pub(crate) fn definition(
        &mut self,
        view: &CatalogObject,
        open: &mut Vec<Full>,
    ) -> SfResult<ViewDefinition> {
        let (database, schema) = match (&view.key.database, &view.key.schema) {
            (Some(database), Some(schema)) => (database.clone(), schema.clone()),
            _ => return Err(SfError::internal("view without a schema")),
        };
        let full = |written: &ObjName| Some(within([&database, &schema], written));
        let mut definition = parse(
            &view.key.name,
            &view.properties,
            view.definition.as_deref().unwrap_or_default(),
        )?;
        let variables = self.variables;
        definition.query = definition
            .query
            .with_variables(&|reference, at| match reference {
                VariableRef::GetComputed(_) => Err(SfError::not_supported(
                    "GETVARIABLE of an expression in a view",
                )),
                other => crate::variables::reference(variables, other, at),
            })?;
        let query = definition.query.with_function_names(&full, self.depth);
        // The search path is the view's too, unlike that of a function.
        let query = self.expand(&query, &full, open)?;
        let query = at_home(self.store, query, [&database, &schema], true)?;
        Ok(ViewDefinition {
            query,
            ..definition
        })
    }
}

/// The stored definition of the view `name`, as its statement is read.
pub(crate) fn parse(
    name: &str,
    properties: &BTreeMap<String, String>,
    definition: &str,
) -> SfResult<ViewDefinition> {
    let recursive = properties
        .get("MODIFIERS")
        .is_some_and(|m| m.split(' ').any(|word| word == "RECURSIVE"));
    if recursive {
        recursive_view_definition(name, definition)
    } else {
        view_definition(definition)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use snowmock_core::{SfError, Timestamp, Value, VirtualClock};

    use crate::{Credentials, QueryOutcome, RequestedContext, Service, StatementKind};

    /// A service and a session in `SHOP.PUBLIC`, with two tables.
    fn shop() -> (Service, String) {
        let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
            0,
        ))));
        let credentials = Credentials {
            account: None,
            user: Some("tester".into()),
        };
        let token = svc
            .login(&credentials, &RequestedContext::default())
            .unwrap()
            .session_token;
        for sql in [
            "create database shop",
            "create table orders (id int not null, customer varchar(10), amount number(10,2) default 0, note string)",
            "insert into orders (id, customer, amount) values (1, 'ann', 12.50), (2, 'bob', 7), (3, 'ann', 1.25)",
            "create table customers (name varchar(10), city varchar(20))",
            "insert into customers values ('ann', 'Oslo'), ('bob', 'Rome')",
        ] {
            run(&svc, &token, sql);
        }
        (svc, token)
    }

    fn run(svc: &Service, token: &str, sql: &str) -> QueryOutcome {
        svc.execute(token, sql)
            .unwrap_or_else(|e| panic!("{sql}: {}", e.error))
    }

    fn fails(svc: &Service, token: &str, sql: &str) -> SfError {
        match svc.execute(token, sql) {
            Ok(_) => panic!("{sql}: works"),
            Err(e) => e.error,
        }
    }

    fn cell(value: &Value) -> String {
        match value {
            Value::Null => "NULL".to_string(),
            Value::Text(text) => text.clone(),
            Value::Boolean(b) => b.to_string(),
            Value::Number { unscaled, scale: 0 } => unscaled.to_string(),
            Value::Number { unscaled, scale } => {
                let digits = format!(
                    "{:0>width$}",
                    unscaled.abs(),
                    width = usize::from(*scale) + 1
                );
                let (int, frac) = digits.split_at(digits.len() - usize::from(*scale));
                format!("{}{int}.{frac}", if *unscaled < 0 { "-" } else { "" })
            }
            other => format!("{other:?}"),
        }
    }

    /// The rows of a query, each as its values joined by `|`.
    fn rows(svc: &Service, token: &str, sql: &str) -> Vec<String> {
        run(svc, token, sql)
            .rows
            .iter()
            .map(|row| row.iter().map(cell).collect::<Vec<_>>().join("|"))
            .collect()
    }

    /// Each column of a query as `NAME TYPE`, with `NOT NULL` where it is.
    fn columns(out: &QueryOutcome) -> Vec<String> {
        out.columns
            .iter()
            .map(|c| {
                let null = if c.nullable { "" } else { " NOT NULL" };
                format!("{} {}{null}", c.name, c.ty)
            })
            .collect()
    }

    fn status(svc: &Service, token: &str, sql: &str) -> String {
        rows(svc, token, sql).remove(0)
    }

    /// Snowflake refuses these when the view is created (recorded 2026-12-28).
    #[test]
    fn a_text_that_is_no_query_in_any_grammar_is_refused() {
        let (svc, token) = shop();
        for sql in [
            "create view v as selec 1",
            "create view v as select 1 from (select 2",
            "create view v as select 1)",
            "create view v as insert into orders (id) values (1)",
            "create view v as",
        ] {
            assert_eq!(fails(&svc, &token, sql).code, "001003", "{sql}");
        }
        run(
            &svc,
            &token,
            "create view v as ((select 1 as a) union (select 2)) order by 1",
        );
        assert_eq!(rows(&svc, &token, "select * from v order by 1"), ["1", "2"]);
        // What may be grammar that snowmock doesn't know shows when it is read.
        run(&svc, &token, "create or replace view v as select a from");
        assert_eq!(fails(&svc, &token, "select * from v").code, "002037");
    }

    #[test]
    fn a_view_is_read_like_its_query() {
        let (svc, token) = shop();
        let created = run(
            &svc,
            &token,
            "create view big as select id, customer, amount * 2 as doubled from orders where amount > 5",
        );
        assert_eq!(created.kind, StatementKind::CreateView);
        let out = run(&svc, &token, "select * from big order by id");
        assert_eq!(out.kind, StatementKind::Select);
        assert_eq!(
            columns(&out),
            [
                "ID NUMBER(38,0) NOT NULL",
                "CUSTOMER VARCHAR(10)",
                "DOUBLED NUMBER(11,2)"
            ]
        );
        assert_eq!(
            rows(&svc, &token, "select * from big order by id"),
            ["1|ann|25.00", "2|bob|14.00"]
        );
        // The view reads the table as it is now.
        run(
            &svc,
            &token,
            "insert into orders (id, customer, amount) values (4, 'cy', 50)",
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "select big.id, b.doubled from big, big b where big.id = b.id and b.id > 1 order by 1"
            ),
            ["2|14.00", "4|100.00"]
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "select count(*), max(doubled) from shop.public.big"
            ),
            ["3|100.00"]
        );
        // A describe-only request plans it too.
        let described = svc
            .describe(
                &token,
                "select doubled from big",
                &std::collections::BTreeMap::new(),
            )
            .unwrap();
        assert_eq!(columns(&described), ["DOUBLED NUMBER(11,2)"]);
    }

    #[test]
    fn a_view_is_read_in_joins_subqueries_ctes_and_other_views() {
        let (svc, token) = shop();
        for sql in [
            "create view totals (who, total) as select customer, sum(amount) from orders group by customer",
            "create view located as select t.who, t.total, c.city from totals t join customers c on c.name = t.who",
            "create or replace view top_city as with best as (select max(total) m from located) select city from located, best where total = m",
        ] {
            run(&svc, &token, sql);
        }
        assert_eq!(
            rows(&svc, &token, "select who, total from totals order by who"),
            ["ann|13.75", "bob|7.00"]
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "select c.city, t.total from customers c join totals t on t.who = c.name order by 1"
            ),
            ["Oslo|13.75", "Rome|7.00"]
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "select name from customers where name in (select who from totals where total > 10)"
            ),
            ["ann"]
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "with t as (select * from located where city = 'Rome') select who, (select count(*) from totals) from t"
            ),
            ["bob|2"]
        );
        assert_eq!(rows(&svc, &token, "select * from top_city"), ["Oslo"]);
        assert_eq!(
            rows(
                &svc,
                &token,
                "select who from totals union all select city from top_city order by 1"
            ),
            ["Oslo", "ann", "bob"]
        );
        // A table next to a view keeps its own name for a wildcard.
        assert_eq!(
            rows(
                &svc,
                &token,
                "select customers.*, totals.* from customers join totals on who = name where who = 'bob'"
            ),
            ["bob|Rome|bob|7.00"]
        );
        // INSERT ... SELECT reads a view as well.
        run(
            &svc,
            &token,
            "create table copy (who varchar, total number(12,2))",
        );
        assert_eq!(
            rows(&svc, &token, "insert into copy select * from totals"),
            ["2"]
        );
    }

    #[test]
    fn names_inside_a_view_resolve_where_the_view_is() {
        let (svc, token) = shop();
        for sql in [
            "create schema shop.other",
            "create table shop.other.orders (id int)",
            "insert into shop.other.orders values (10), (20)",
            // In OTHER now: `orders` is OTHER.ORDERS, `public.customers` is in SHOP.
            "create view shop.other.v as select o.id, (select count(*) from public.customers) n from orders o",
            "create view shop.other.w as select id + n as s from v",
            "create database elsewhere",
        ] {
            run(&svc, &token, sql);
        }
        // The session is in ELSEWHERE.PUBLIC, which has neither table.
        assert_eq!(
            rows(&svc, &token, "select * from shop.other.v order by id"),
            ["10|2", "20|2"]
        );
        assert_eq!(
            rows(&svc, &token, "select s from shop.other.w order by 1"),
            ["12", "22"]
        );
        run(&svc, &token, "use schema shop.public");
        assert_eq!(
            rows(
                &svc,
                &token,
                "select count(*) from other.v join orders using (id)"
            ),
            ["0"]
        );
    }

    #[test]
    fn what_a_view_cannot_read_is_an_error_when_it_is_read() {
        let (svc, token) = shop();
        let missing = fails(&svc, &token, "select * from nothing");
        assert_eq!(
            (missing.code.as_str(), missing.sqlstate.as_str()),
            ("002003", "42S02")
        );
        // What it read can go after it is created.
        assert_eq!(
            fails(&svc, &token, "create view broken as select * from nowhere").code,
            "002003"
        );
        run(&svc, &token, "create table nowhere (x int)");
        run(&svc, &token, "create view broken as select * from nowhere");
        run(&svc, &token, "drop table nowhere");
        let err = fails(&svc, &token, "select * from broken");
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("002037", "42601")
        );
        assert_eq!(
            err.message,
            "SQL compilation error:\nFailure during expansion of view 'BROKEN': SQL compilation error:\nObject 'SHOP.PUBLIC.NOWHERE' does not exist or not authorized."
        );
        // A view that reads itself through another.
        run(&svc, &token, "create view a as select 1 x");
        run(&svc, &token, "create view b as select x from a");
        run(&svc, &token, "create or replace view a as select x from b");
        assert_eq!(fails(&svc, &token, "select * from a").code, "SNOWMOCK-0001");
        run(
            &svc,
            &token,
            "create recursive view r (n) as select 1 union all select n + 1 from r where n < 3",
        );
        assert_eq!(rows(&svc, &token, "select count(*) from r"), ["3"]);
        // Dropped, it is gone.
        run(&svc, &token, "create view gone as select 1 x");
        assert_eq!(rows(&svc, &token, "select x from gone"), ["1"]);
        run(&svc, &token, "drop view gone");
        assert_eq!(fails(&svc, &token, "select x from gone").code, "002003");
    }

    #[test]
    fn a_view_cannot_be_written_to() {
        let (svc, token) = shop();
        run(&svc, &token, "create view v as select id from orders");
        for sql in [
            "insert into v values (9)",
            "insert into v select id from orders",
        ] {
            let err = fails(&svc, &token, sql);
            assert_eq!(
                (err.code.as_str(), err.sqlstate.as_str()),
                ("001759", "42601"),
                "{sql}"
            );
        }
        assert_eq!(rows(&svc, &token, "select count(*) from orders"), ["3"]);
        assert_eq!(rows(&svc, &token, "select count(*) from v"), ["3"]);
    }

    #[test]
    fn show_describe_and_drop_view_still_work() {
        let (svc, token) = shop();
        run(
            &svc,
            &token,
            "create view v comment = 'c' as select id from orders",
        );
        let shown = run(&svc, &token, "show views like 'v'");
        assert_eq!(shown.rows.len(), 1);
        let described = run(&svc, &token, "describe view v");
        assert_eq!(described.columns[0].name, "name");
        assert_eq!(cell(&described.rows[0][0]), "ID");
        assert_eq!(
            status(&svc, &token, "drop view v"),
            "V successfully dropped."
        );
        assert_eq!(run(&svc, &token, "show views like 'v'").rows.len(), 0);
    }

    #[test]
    fn create_table_as_select_takes_columns_types_and_rows_from_the_query() {
        let (svc, token) = shop();
        let out = run(
            &svc,
            &token,
            "create table summary as select customer, count(*) as n, sum(amount) as total, max(id) > 2 as late, 'x' as tag from orders group by customer",
        );
        assert_eq!(out.kind, StatementKind::CreateTable);
        assert_eq!(
            rows(&svc, &token, "select 1 from summary where false").len(),
            0
        );
        assert_eq!(
            status(
                &svc,
                &token,
                "create table if not exists s2 as select 1 as a"
            ),
            "Table S2 successfully created."
        );
        let read = run(&svc, &token, "select * from summary order by customer");
        let selected = run(
            &svc,
            &token,
            "select customer, count(*) as n, sum(amount) as total, max(id) > 2 as late, 'x' as tag from orders group by customer order by customer",
        );
        let nullable: Vec<String> = columns(&selected)
            .iter()
            .map(|c| c.replace(" NOT NULL", ""))
            .collect();
        assert_eq!(columns(&read), nullable);
        assert_eq!(read.rows, selected.rows);
        assert_eq!(
            rows(&svc, &token, "select * from summary order by customer"),
            ["ann|2|13.75|true|x", "bob|1|7.00|false|x"]
        );
        // Plain columns keep their declared types, but not NOT NULL.
        run(
            &svc,
            &token,
            "create transient table copy as select * from orders where id < 3",
        );
        let copy = run(&svc, &token, "select * from copy order by id");
        assert_eq!(
            columns(&copy),
            [
                "ID NUMBER(38,0)",
                "CUSTOMER VARCHAR(10)",
                "AMOUNT NUMBER(10,2)",
                "NOTE VARCHAR(16777216)"
            ]
        );
        assert_eq!(copy.rows.len(), 2);
        // The table is a table like any other.
        run(
            &svc,
            &token,
            "insert into copy (id, customer) values (7, 'di')",
        );
        assert_eq!(
            rows(&svc, &token, "select id, amount from copy where id = 7"),
            ["7|NULL"]
        );
        let shown = run(&svc, &token, "show tables like 'copy'");
        let kind = shown.columns.iter().position(|c| c.name == "kind").unwrap();
        let count = shown.columns.iter().position(|c| c.name == "rows").unwrap();
        assert_eq!(cell(&shown.rows[0][kind]), "TRANSIENT");
        assert_eq!(cell(&shown.rows[0][count]), "3");
    }

    #[test]
    fn create_table_as_select_with_names_modes_and_views() {
        let (svc, token) = shop();
        run(
            &svc,
            &token,
            "create table t (a, \"b\") as select id, customer from orders where id = 1",
        );
        assert_eq!(rows(&svc, &token, "select a, \"b\" from t"), ["1|ann"]);
        // It exists now.
        let exists = fails(&svc, &token, "create table t as select 1 as a");
        assert_eq!(
            (exists.code.as_str(), exists.sqlstate.as_str()),
            ("002002", "42710")
        );
        assert_eq!(
            status(
                &svc,
                &token,
                "create table if not exists t as select 1 as z"
            ),
            "T already exists, statement succeeded."
        );
        assert_eq!(rows(&svc, &token, "select a from t"), ["1"]);
        // Replacing a table by a query that reads it.
        assert_eq!(
            status(
                &svc,
                &token,
                "create or replace table t as select a + 1 as a, 'x' as c from t"
            ),
            "Table T successfully created."
        );
        assert_eq!(rows(&svc, &token, "select * from t"), ["2|x"]);
        // From a view, with a bind.
        run(
            &svc,
            &token,
            "create view v as select id, amount from orders",
        );
        let bind = crate::Bind::new("FIXED", Some("1"));
        svc.execute_with_binds(
            &token,
            "create table from_view as select id, amount from v where id > ?",
            &std::collections::BTreeMap::from([(1, bind)]),
        )
        .unwrap();
        assert_eq!(
            rows(&svc, &token, "select * from from_view order by id"),
            ["2|7.00", "3|1.25"]
        );
        // No rows is a table too.
        run(
            &svc,
            &token,
            "create table none as select * from orders where false",
        );
        assert_eq!(rows(&svc, &token, "select count(*) from none"), ["0"]);
    }

    #[test]
    fn a_create_table_as_select_that_fails_leaves_nothing() {
        let (svc, token) = shop();
        for (sql, code) in [
            ("create table bad as select * from nowhere", "002003"),
            ("create table bad as select id, id from orders", "002025"),
            (
                "create table bad (a) as select id, customer from orders",
                "002026",
            ),
            ("create table bad as select id + 1 from orders", "002022"),
            (
                "create table bad as select customer::int as n from orders",
                "100038",
            ),
            ("create table nowhere.bad as select 1 as a", "002003"),
        ] {
            let err = fails(&svc, &token, sql);
            assert_eq!(err.code, code, "{sql}: {err}");
        }
        assert_eq!(fails(&svc, &token, "select * from bad").code, "002003");
        // A table that was to be replaced is still there.
        run(&svc, &token, "create table keep as select 1 as a");
        fails(
            &svc,
            &token,
            "create or replace table keep as select customer::int as n from orders",
        );
        assert_eq!(rows(&svc, &token, "select a from keep"), ["1"]);
    }

    #[test]
    fn create_table_like_copies_the_columns_and_no_rows() {
        let (svc, token) = shop();
        assert_eq!(
            status(&svc, &token, "create table empty like orders"),
            "Table EMPTY successfully created."
        );
        assert_eq!(rows(&svc, &token, "select count(*) from empty"), ["0"]);
        assert_eq!(
            run(&svc, &token, "describe table empty").rows,
            run(&svc, &token, "describe table orders").rows
        );
        // Defaults and NOT NULL work in the copy.
        run(&svc, &token, "insert into empty (id) values (5)");
        assert_eq!(
            rows(&svc, &token, "select id, amount from empty"),
            ["5|0.00"]
        );
        assert_eq!(
            fails(&svc, &token, "insert into empty (customer) values ('x')").code,
            "100072"
        );
        assert_eq!(rows(&svc, &token, "select count(*) from orders"), ["3"]);
        // Modes and errors as for any CREATE TABLE.
        assert_eq!(
            fails(&svc, &token, "create table empty like orders").code,
            "002002"
        );
        assert_eq!(
            status(
                &svc,
                &token,
                "create table if not exists empty like customers"
            ),
            "EMPTY already exists, statement succeeded."
        );
        run(
            &svc,
            &token,
            "create or replace table empty like shop.public.customers",
        );
        assert_eq!(run(&svc, &token, "select * from empty").columns.len(), 2);
        let err = fails(&svc, &token, "create table other like nowhere");
        assert_eq!(
            (err.code.as_str(), err.sqlstate.as_str()),
            ("002003", "42S02")
        );
    }

    #[test]
    fn a_view_is_named_by_its_name_or_an_alias() {
        let (svc, token) = shop();
        run(&svc, &token, "create view v as select * from orders");
        assert_eq!(
            rows(
                &svc,
                &token,
                "select v.id, public.v.id, shop.public.v.id from v where v.id = 2"
            ),
            ["2|2|2"]
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "select x.id, y.customer from v x join v as y using (id) order by 1"
            ),
            ["1|ann", "2|bob", "3|ann"]
        );
        assert_eq!(
            fails(&svc, &token, "create view dup as select id, id from orders").code,
            "002025"
        );
        // What a subquery in FROM can't have, a view can't have either.
        let sql = "select * from v at (offset => -10)";
        assert_eq!(fails(&svc, &token, sql).code, "SNOWMOCK-0001", "{sql}");
    }

    /// A view's query is stored as it was written: a string literal means
    /// in the view what it means in a plain SELECT.
    #[test]
    fn a_view_keeps_its_string_literals_as_written() {
        let (svc, token) = shop();
        run(
            &svc,
            &token,
            r"insert into orders (id, customer, note) values (8, 'di', 'room 12, floor 3'), (9, 'ed', 'a\\b')",
        );
        run(&svc, &token, "create view quote as select 'it''s' as a");
        assert_eq!(rows(&svc, &token, "select * from quote"), ["it's"]);
        for (view, query) in [
            (
                "digits",
                r"select regexp_replace(note, '\\d+', '') as n from orders where note is not null order by id",
            ),
            (
                "slashes",
                r"select replace(note, '\\', '/') as n, 'a\tb' as t, 'x''y\'z' as q from orders where id = 9",
            ),
            (
                "dollars",
                "select $$it's \\d$$ as a, 'two\nlines' as b, '--' as c /* 'x */ from customers where name = 'ann' -- 'end",
            ),
        ] {
            run(&svc, &token, &format!("create view {view} as {query}"));
            let plain = run(&svc, &token, query);
            let read = run(&svc, &token, &format!("select * from {view}"));
            assert_eq!(read.rows, plain.rows, "{view}");
            assert_eq!(columns(&read), columns(&plain), "{view}");
        }
        // The pattern is `\d+` in the view as in the SELECT, not `d+`.
        assert_eq!(
            rows(&svc, &token, "select * from digits where n like 'room%'"),
            rows(
                &svc,
                &token,
                r"select regexp_replace('room 12, floor 3', '\\d+', '')"
            )
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "select count(*) from digits where n like '%12%'"
            ),
            ["0"]
        );
        assert_eq!(rows(&svc, &token, "select n from slashes"), ["a/b"]);
        // What is inside a literal never becomes SQL.
        run(
            &svc,
            &token,
            "create view lit as select 'a'' , note from orders --' as x from customers",
        );
        let read = run(&svc, &token, "select * from lit");
        assert_eq!(columns(&read), ["X VARCHAR(24) NOT NULL"]);
        assert_eq!(
            rows(&svc, &token, "select * from lit"),
            ["a' , note from orders --"; 2]
        );
        // SHOW VIEWS has the text, as written.
        let described = run(&svc, &token, "show views like 'quote'");
        assert!(
            described.rows.iter().any(|row| row
                .iter()
                .any(|value| cell(value).ends_with("as select 'it''s' as a"))),
            "{:?}",
            described.rows
        );
    }

    /// The list of names of a CTAS is only the one right after the table's
    /// name: parentheses in the query are the query's.
    #[test]
    fn create_table_as_select_with_parentheses_in_the_query() {
        let (svc, token) = shop();
        for (sql, table, expected) in [
            (
                "create table t1 as select max(id) as m from orders",
                "t1",
                "3",
            ),
            (
                "create table t2 as select upper(customer) as c from orders where id = 2",
                "t2",
                "BOB",
            ),
            (
                "create table t3 as select (id) as b from orders where id = 1",
                "t3",
                "1",
            ),
            (
                "create table t4 as with c (x) as (select 1) select x + 1 as y from c",
                "t4",
                "2",
            ),
            (
                "create table t5 (n) comment = 'five' as select count(*) from orders",
                "t5",
                "3",
            ),
        ] {
            run(&svc, &token, sql);
            assert_eq!(
                rows(&svc, &token, &format!("select * from {table}")),
                [expected],
                "{sql}"
            );
        }
        // The clustering key is checked against the new columns.
        for sql in [
            "create or replace table t6 cluster by (a) as select 1 a",
            "create or replace table t6 (a) cluster by (a) as select 1",
        ] {
            run(&svc, &token, sql);
        }
    }

    #[test]
    fn create_table_as_select_keeps_its_string_literals_as_written() {
        let (svc, token) = shop();
        run(
            &svc,
            &token,
            r"insert into orders (id, customer, note) values (9, 'ed', 'a\\b')",
        );
        run(&svc, &token, "create table q (a) as select 'it''s'");
        assert_eq!(rows(&svc, &token, "select a from q"), ["it's"]);
        run(
            &svc,
            &token,
            r"create table p (p, t) as select replace(note, '\\', '/'), 'x\'y\\d' from orders where id = 9",
        );
        let plain = run(
            &svc,
            &token,
            r"select replace(note, '\\', '/'), 'x\'y\\d' from orders where id = 9",
        );
        assert_eq!(run(&svc, &token, "select * from p").rows, plain.rows);
        assert_eq!(rows(&svc, &token, "select * from p"), [r"a/b|x'y\d"]);
        // The names are blanked where they stood: an error is where it was.
        let listed = fails(&svc, &token, "create table bad (a,\n b) as select 1,\n 2 +");
        let blank = fails(&svc, &token, "create table bad    \n    as select 1,\n 2 +");
        assert_eq!(listed.code, "001003");
        assert_eq!(listed, blank);
    }

    /// A view's `WITH` names are its own: they may be those of the statement
    /// that reads it, or of another view.
    #[test]
    fn a_view_with_a_cte_named_like_one_where_it_is_read() {
        let (svc, token) = shop();
        for sql in [
            "create view totals (who, total) as select customer, sum(amount) from orders group by customer",
            "create view high as with best as (select max(total) m from totals) select who, best.m from totals, best where total = m",
            "create view low as with best as (select min(total) m from totals) select who from totals, best where total = best.m",
            "create view both as with best as (select who from high) select best.who as t, low.who as l from best, low",
        ] {
            run(&svc, &token, sql);
        }
        assert_eq!(
            rows(
                &svc,
                &token,
                "with best as (select 1 x) select who, m, x from high, best"
            ),
            ["ann|13.75|1"]
        );
        assert_eq!(
            rows(&svc, &token, "select a.who, b.who from high a, high b"),
            ["ann|ann"]
        );
        assert_eq!(
            rows(&svc, &token, "select high.who, low.who from high, low"),
            ["ann|bob"]
        );
        assert_eq!(rows(&svc, &token, "select * from both"), ["ann|bob"]);
        assert_eq!(
            rows(
                &svc,
                &token,
                "with best as (select t from both) select best.t, (select who from low) from best"
            ),
            ["ann|bob"]
        );
    }

    /// A definition is only text until it is read. One that is too deep fails
    /// then, like a statement that deep, and the server goes on.
    #[test]
    fn a_view_that_is_too_deep_fails_when_it_is_read() {
        let (svc, token) = shop();
        let sum = vec!["1"; 20_000].join(" + ");
        let nested = format!("{}1{}", "(".repeat(5000), ")".repeat(5000));
        run(
            &svc,
            &token,
            &format!("create view long as select {sum} as a"),
        );
        run(
            &svc,
            &token,
            &format!("create view deep as select {nested} as a"),
        );
        let joins = 3000;
        let joined = format!(
            "select 1 as a from orders{}{}",
            " join orders".repeat(joins),
            " on true".repeat(joins)
        );
        run(&svc, &token, &format!("create view joined as {joined}"));
        // A definition longer than the statement that reads it, but fine.
        let items: Vec<String> = (0..300).map(|i| format!("id + {i} as c{i}")).collect();
        let wide = format!(
            "create view wide as select {} from orders",
            items.join(", ")
        );
        run(&svc, &token, &wide);
        for view in ["joined", "long", "deep"] {
            for sql in ["select * from", "describe view", "describe table"] {
                let err = fails(&svc, &token, &format!("{sql} {view}"));
                assert_eq!(err.code, "SNOWMOCK-0001", "{sql} {view}: {err}");
                let named = format!("In view '{}': ", view.to_uppercase());
                assert!(err.message.starts_with(&named), "{sql} {view}: {err}");
            }
            assert_eq!(
                rows(&svc, &token, "select c299 from wide order by 1"),
                ["300", "301", "302"]
            );
        }
    }

    /// The features that a view, a CTAS and a LIKE meet: each statement goes
    /// through the paths that a statement over tables has.
    #[test]
    fn views_feed_every_statement_that_reads() {
        let (svc, token) = shop();
        for sql in [
            "create view small as select id, amount from orders where amount < 10",
            "create table t (id int, amount number(10,2))",
            "insert into t values (2, 0), (9, 0)",
            "merge into t using small s on t.id = s.id \
             when matched then update set amount = s.amount \
             when not matched then insert (id, amount) values (s.id, s.amount)",
        ] {
            run(&svc, &token, sql);
        }
        assert_eq!(
            rows(&svc, &token, "select * from t order by id"),
            ["2|7.00", "3|1.25", "9|0.00"]
        );
        // A view of the table that the statement changes.
        run(
            &svc,
            &token,
            "create view top as select max(id) as id from t",
        );
        run(
            &svc,
            &token,
            "delete from t where id = (select id from top)",
        );
        assert_eq!(rows(&svc, &token, "select max(id) from t"), ["3"]);
        run(
            &svc,
            &token,
            "update t set amount = top.id from top where t.id = top.id",
        );
        assert_eq!(
            rows(&svc, &token, "select amount from t where id = 3"),
            ["3.00"]
        );
        run(
            &svc,
            &token,
            "insert overwrite into t select id + 100, 0 from top",
        );
        assert_eq!(rows(&svc, &token, "select id from t"), ["103"]);
        run(&svc, &token, "set most = (select id from top)");
        assert_eq!(rows(&svc, &token, "select $most"), ["103"]);
        // A view over INFORMATION_SCHEMA, read from another database.
        run(
            &svc,
            &token,
            "create view names as select table_name from information_schema.tables \
             where table_schema = 'PUBLIC'",
        );
        run(&svc, &token, "create database elsewhere");
        assert_eq!(
            rows(
                &svc,
                &token,
                "select count(*) from shop.public.names where table_name in ('T', 'SMALL', 'TOP')"
            ),
            ["3"]
        );
        // A name of the statement that is nowhere is reported as it is written.
        let err = fails(&svc, &token, "select * from shop.public.top, nowhere");
        assert_eq!(
            (err.code.as_str(), err.message.as_str()),
            (
                "002003",
                "SQL compilation error:\nObject 'NOWHERE' does not exist or not authorized."
            )
        );
    }

    #[test]
    fn a_view_is_joined_with_staged_files() {
        let (svc, token) = shop();
        run(&svc, &token, "create stage s");
        run(
            &svc,
            &token,
            "create view v as select id, customer from orders",
        );
        run(
            &svc,
            &token,
            "copy into @s/ids.csv from (select id from v where id > 1) single = true file_format = (type = csv compression = none)",
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "select v.customer from @s/ids.csv f join v on v.id = f.$1::int order by 1"
            ),
            ["ann", "bob"]
        );
        // Snowflake runs it; until then it must not be read as something else.
        run(&svc, &token, "create view files as select $1 as a from @s");
        assert_eq!(
            fails(&svc, &token, "select * from files").code,
            "SNOWMOCK-0001"
        );
    }

    #[test]
    fn new_tables_have_an_owner_and_none_of_the_old_grants() {
        let (svc, token) = shop();
        for sql in [
            "create role maker",
            "create role reader",
            "use role maker",
            "create table t as select 1 a",
            "create table u like t",
            "create view v as select a from t",
            "grant select on table t to role reader",
            "grant select on table u to role reader",
        ] {
            run(&svc, &token, sql);
        }
        let grants = |name: &str| -> Vec<String> {
            let out = run(&svc, &token, &format!("show grants on {name}"));
            let at = |column: &str| out.columns.iter().position(|c| c.name == column).unwrap();
            let (privilege, grantee) = (at("privilege"), at("grantee_name"));
            out.rows
                .iter()
                .map(|row| format!("{} {}", cell(&row[privilege]), cell(&row[grantee])))
                .collect()
        };
        assert_eq!(grants("table t"), ["OWNERSHIP MAKER", "SELECT READER"]);
        assert_eq!(grants("view v"), ["OWNERSHIP MAKER"]);
        run(&svc, &token, "create or replace table t as select 2 a");
        run(&svc, &token, "create or replace table u like t");
        assert_eq!(grants("table t"), ["OWNERSHIP MAKER"]);
        assert_eq!(grants("table u"), ["OWNERSHIP MAKER"]);
        run(&svc, &token, "grant select on table t to role reader");
        for sql in [
            "create or replace table t copy grants as select 3 a",
            "create or replace table u like t copy grants",
        ] {
            run(&svc, &token, sql);
        }
        assert_eq!(grants("table t"), ["OWNERSHIP MAKER", "SELECT READER"]);
        assert_eq!(grants("table u"), ["OWNERSHIP MAKER", "SELECT READER"]);
    }

    #[test]
    fn like_copies_the_keys() {
        let (svc, token) = shop();
        for sql in [
            "create table parent (id int, constraint own primary key (id))",
            "create table child (id int unique, p int references parent (id))",
            "create table copied like child",
            "create table copied_parent like parent",
        ] {
            run(&svc, &token, sql);
        }
        let shown = |sql: &str, names: &[&str]| -> Vec<String> {
            let out = run(&svc, &token, sql);
            out.rows
                .iter()
                .map(|row| {
                    let of = |name: &&str| {
                        let at = out.columns.iter().position(|c| c.name == *name).unwrap();
                        cell(&row[at])
                    };
                    names.iter().map(of).collect::<Vec<_>>().join("|")
                })
                .collect()
        };
        assert_eq!(
            shown(
                "show primary keys in table copied_parent",
                &["table_name", "column_name", "constraint_name"]
            ),
            ["COPIED_PARENT|ID|OWN"]
        );
        assert_eq!(
            shown(
                "show imported keys in table copied",
                &["pk_table_name", "fk_table_name", "fk_column_name"]
            ),
            ["PARENT|COPIED|P"]
        );
        // The system names a key of its own for the copy.
        let unique = |table: &str| {
            shown(
                &format!("show unique keys in table {table}"),
                &["constraint_name"],
            )
        };
        assert_eq!((unique("child").len(), unique("copied").len()), (1, 1));
        assert_ne!(unique("child"), unique("copied"));
    }

    #[test]
    fn a_table_as_select_keeps_values_and_starts_without_loads() {
        let (svc, token) = shop();
        for sql in [
            "create stage s",
            "copy into @s/ids.csv from (select id from orders) single = true file_format = (type = csv compression = none)",
            "create table t (id int)",
            "copy into t from @s/ids.csv",
            "create or replace table t as select id from t where id = 1",
        ] {
            run(&svc, &token, sql);
        }
        // The replaced table's load history went with it.
        run(&svc, &token, "copy into t from @s/ids.csv");
        assert_eq!(rows(&svc, &token, "select count(*) from t"), ["4"]);
        run(
            &svc,
            &token,
            "create table typed as select parse_json('{\"a\": [1, 2]}') as v, \
             '00FF'::binary as b, '2024-02-29 12:34:56.789'::timestamp_ntz(3) as ts, \
             '12:00:00'::time as at_noon, array_construct(1, 'x') as a from customers limit 1",
        );
        assert_eq!(
            rows(
                &svc,
                &token,
                "select v:a[1]::int, b = '00FF'::binary, ts::varchar, at_noon::varchar, a[1]::varchar from typed"
            ),
            ["2|true|2024-02-29 12:34:56.789|12:00:00|x"]
        );
    }

    /// A computed column that is named like a table's column is not that
    /// column: its values can be longer.
    #[test]
    fn a_table_as_select_holds_what_its_query_computes() {
        let (svc, token) = shop();
        for sql in [
            "create table t (v varchar(3), n number(5, 2), at timestamp_ntz(0))",
            "insert into t values ('abc', 1.5, '2024-01-01 10:00:00')",
            "create table longest as select max(repeat(v, 3)) as v, max(v) as m from t",
            "create table packed as select to_json(object_construct('a', v)) as v from t",
            "create table later as select '2024-01-01 10:00:00.123'::timestamp_ntz as at from t",
            "create table empty as select null as a, iff(true, null, null) as b, '' as c from t",
            "insert into empty values ('any text', 'at all', 'x')",
        ] {
            run(&svc, &token, sql);
        }
        assert_eq!(
            rows(&svc, &token, "select v, m from longest"),
            ["abcabcabc|abc"]
        );
        assert_eq!(
            rows(&svc, &token, "select v from packed"),
            [r#"{"a":"abc"}"#]
        );
        assert_eq!(
            rows(&svc, &token, "select at::varchar from later"),
            ["2024-01-01 10:00:00.123"]
        );
        assert_eq!(
            columns(&run(&svc, &token, "select * from empty")),
            ["A VARCHAR(16777216)", "B VARCHAR(16777216)", "C VARCHAR(1)"]
        );
    }

    /// The view `RAW.ORDERS` with the ids 1 and 2 beside the table
    /// `MART.ORDERS` with 2 and 9, and two views `ITEMS`.
    fn two_schemas() -> (Service, String) {
        let (svc, token) = shop();
        for sql in [
            "create schema shop.raw",
            "create table src (id int, n int)",
            "insert into src values (1, 10), (2, 20)",
            "create view orders as select id, n from src",
            "create schema shop.mart",
            "create table orders (id int, n int)",
            "insert into orders values (2, 0), (9, 0)",
            "create view items as select 5 as id",
            "create view raw.items as select 6 as id",
        ] {
            run(&svc, &token, sql);
        }
        (svc, token)
    }

    /// A view and another relation can have one name in two schemas: a longer
    /// name means only the one that it names.
    #[test]
    fn a_view_is_told_from_a_relation_of_its_name_in_another_schema() {
        let (svc, token) = two_schemas();
        let read = |sql: &str| rows(&svc, &token, sql);
        for (sql, expected) in [
            (
                "select id from mart.orders where not exists \
                 (select 1 from raw.orders where raw.orders.id = mart.orders.id)",
                &["9"][..],
            ),
            // The nearest FROM decides for a short name.
            (
                "select orders.id from raw.orders where exists \
                 (select 1 from mart.orders where orders.id = 9) order by orders.id",
                &["1", "2"],
            ),
            (
                "select id from raw.orders where id >= (select max(orders.id) - 7 from mart.orders)",
                &["2"],
            ),
            (
                "with orders as (select * from raw.orders) select orders.id from orders order by 1",
                &["1", "2"],
            ),
            (
                "select raw.orders.* from raw.orders order by raw.orders.id desc limit 1",
                &["2|20"],
            ),
            (
                "(select raw.orders.id from raw.orders) order by raw.orders.id",
                &["1", "2"],
            ),
            (
                "select raw.items.id from raw.items union all select mart.items.id from mart.items \
                 order by 1",
                &["5", "6"],
            ),
        ] {
            assert_eq!(read(sql), expected, "{sql}");
        }
        // A name of a relation that isn't there means nothing.
        for sql in [
            "select raw.items.id from mart.items",
            "select mart.orders.id from raw.orders",
        ] {
            assert_eq!(fails(&svc, &token, sql).code, "000904", "{sql}");
        }
        // Snowflake counts the rows without a NULL; the engine counts all.
        assert_eq!(
            fails(&svc, &token, "select count(orders.*) from raw.orders").code,
            "SNOWMOCK-0001"
        );
        // Two sources of one FROM can't have one name (recorded 2026-12-26).
        for sql in [
            "select raw.orders.id, mart.orders.id from raw.orders, mart.orders",
            "select raw.orders.id from raw.orders left join mart.orders \
             on raw.orders.id = mart.orders.id",
            "select mart.items.id, raw.items.id from mart.items, raw.items",
        ] {
            assert_eq!(fails(&svc, &token, sql).code, "002027", "{sql}");
        }
    }

    #[test]
    fn a_table_is_changed_beside_a_view_of_its_name() {
        let (svc, token) = two_schemas();
        let read = |sql: &str| rows(&svc, &token, sql);
        run(
            &svc,
            &token,
            "insert into mart.orders select raw.orders.id, raw.orders.n from raw.orders \
             left join mart.orders m on raw.orders.id = m.id where m.id is null",
        );
        assert_eq!(
            read("select id from mart.orders order by 1"),
            ["1", "2", "9"]
        );
        run(
            &svc,
            &token,
            "delete from mart.orders where exists \
             (select 1 from raw.orders where raw.orders.id = mart.orders.id)",
        );
        assert_eq!(read("select id from mart.orders"), ["9"]);
        run(
            &svc,
            &token,
            "merge into mart.orders using raw.orders r on mart.orders.id = r.id \
             when not matched then insert values (r.id, r.n)",
        );
        assert_eq!(
            read("select id, n from mart.orders order by 1"),
            ["1|10", "2|20", "9|0"]
        );
    }

    /// A temporary table hides a permanent one of its name. Each form of
    /// CREATE TABLE makes the one that it says, with the rows in it.
    #[test]
    fn temporary_and_permanent_tables_are_filled_apart() {
        let (svc, token) = shop();
        for sql in [
            "create table t as select 1 as a",
            "create view v as select a from t",
            "create temporary table t as select 2 as a",
            "create or replace table t as select 3 as a union all select 4",
        ] {
            run(&svc, &token, sql);
        }
        assert_eq!(rows(&svc, &token, "select a from t"), ["2"]);
        assert_eq!(rows(&svc, &token, "select a from v"), ["2"]);
        run(&svc, &token, "create or replace temporary table t like t");
        assert_eq!(rows(&svc, &token, "select count(*) from t"), ["0"]);
        assert_eq!(
            fails(&svc, &token, "create table t as select 5 as a").code,
            "002002"
        );
        run(&svc, &token, "drop table t");
        assert_eq!(rows(&svc, &token, "select a from t order by a"), ["3", "4"]);
        assert_eq!(rows(&svc, &token, "select count(*) from v"), ["2"]);
        // A temporary table hides a view too.
        run(&svc, &token, "create temporary table v as select 9 as a");
        assert_eq!(rows(&svc, &token, "select a from v"), ["9"]);
        run(&svc, &token, "drop table v");
        assert_eq!(rows(&svc, &token, "select count(*) from v"), ["2"]);
    }
}
