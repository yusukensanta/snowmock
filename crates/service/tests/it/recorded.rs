//! DML and queries as Snowflake answered them: every statement of `tests/recorded/*.txt`
//! runs again here, and the answer has to be the recorded one.
//!
//! A file is a script. `> ` starts a statement (its other lines are indented
//! by two spaces), and what follows is Snowflake's answer: the rows as JSON,
//! `ok` for a `CREATE`, a line for each column of a `DESCRIBE`, or `ERR <code> <SQLSTATE> <message>`. `~` stands for
//! the schema the script ran in, and `#` for `number of ` in a column's name.
//! Where snowmock answers something else, `snowmock: ` and its answer follow:
//! these are the known differences, described in `docs/internals/merge.md`,
//! `micro-partitions.md`, `joins.md`, `casts.md`, `arithmetic.md` and
//! `views-and-ctas.md`.
//!
//! Recorded on 2026-12-25 and 2026-12-26 against Snowflake 10.44, each file in one session.
//! `SNOWMOCK_RECORDED=print` prints every difference instead of failing.

#![allow(clippy::unwrap_used)]

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use snowmock_core::{Timestamp, Value, VirtualClock};
use snowmock_service::{Credentials, QueryOutcome, RequestedContext, Service};

/// The schema the scripts ran in. Its length counts in the positions of errors.
const SCHEMA: &str = "SNOWMOCK_CLAUDE_DB.VERIFY_MERGE.";

/// One statement of a script and its answers.
pub(crate) struct Step {
    pub(crate) sql: String,
    pub(crate) recorded: String,
    /// What snowmock answers, where that is something else.
    pub(crate) differs: Option<String>,
}

pub(crate) fn steps(script: &str) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    let mut in_sql = false;
    for line in script.lines() {
        if let Some(sql) = line.strip_prefix("> ") {
            steps.push(Step {
                sql: sql.to_string(),
                recorded: String::new(),
                differs: None,
            });
            in_sql = true;
            continue;
        }
        let Some(step) = steps.last_mut() else {
            continue;
        };
        if in_sql && let Some(more) = line.strip_prefix("  ") {
            write!(step.sql, "\n{more}").unwrap();
        } else if let Some(answer) = line.strip_prefix("snowmock: ") {
            step.differs = Some(answer.to_string());
        } else if !line.is_empty() {
            in_sql = false;
            let answer = step.differs.as_mut().unwrap_or(&mut step.recorded);
            write!(
                answer,
                "{}{line}",
                if answer.is_empty() { "" } else { "\n" }
            )
            .unwrap();
        }
    }
    steps
}

fn json_text(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn json(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Number { unscaled, scale } => {
            let digits = unscaled.unsigned_abs().to_string();
            let scale = usize::from(*scale);
            let padded = format!("{digits:0>width$}", width = scale + 1);
            let (whole, fraction) = padded.split_at(padded.len() - scale);
            let fraction = fraction.trim_end_matches('0');
            let sign = if *unscaled < 0 { "-" } else { "" };
            let point = if fraction.is_empty() { "" } else { "." };
            format!("{sign}{whole}{point}{fraction}")
        }
        Value::Text(text) => json_text(text),
        Value::Float(f) => {
            let text = format!("{f:.15e}");
            let (mantissa, exponent) = text.split_once('e').unwrap();
            format!("{mantissa}e{:+03}", exponent.parse::<i32>().unwrap())
        }
        Value::Date(days) => json_text(&date(i64::from(*days))),
        // When an object was made is not a time that a run can repeat.
        Value::TimestampLtz(_) => json_text("<time>"),
        Value::TimestampNtz(nanos) => {
            let day = 86_400_000_000_000;
            let (days, rest) = (nanos.div_euclid(day), nanos.rem_euclid(day) / 1_000_000);
            json_text(&format!(
                "{} {:02}:{:02}:{:02}.{:03}",
                date(i64::try_from(days).unwrap()),
                rest / 3_600_000,
                rest / 60_000 % 60,
                rest / 1000 % 60,
                rest % 1000
            ))
        }
        other => format!("{other:?}"),
    }
}

/// `YYYY-MM-DD` of a day after 1970-01-01.
fn date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{:02}", doy - (153 * mp + 2) / 5 + 1)
}

/// What `DESCRIBE TABLE` says of each column, on a line of its own.
fn described(out: &QueryOutcome) -> String {
    let cell = |row: &[Value], column: &str| -> String {
        let at = out.columns.iter().position(|c| c.name == column).unwrap();
        match &row[at] {
            Value::Null => String::new(),
            Value::Text(text) => text.clone(),
            other => json(other),
        }
    };
    let line = |row: &Vec<Value>| {
        let mut line = format!("{} {}", cell(row, "name"), cell(row, "type"));
        line += if cell(row, "null?") == "Y" {
            " null"
        } else {
            " not null"
        };
        for (column, shown) in [("default", " default "), ("comment", " comment ")] {
            let value = cell(row, column);
            if !value.is_empty() {
                write!(line, "{shown}{value}").unwrap();
            }
        }
        for key in ["primary key", "unique key"] {
            if cell(row, key) == "Y" {
                write!(line, " {}", key.replace("unique key", "unique")).unwrap();
            }
        }
        line.replace(SCHEMA, "~")
    };
    out.rows.iter().map(line).collect::<Vec<_>>().join("\n")
}

pub(crate) fn answer(sql: &str, out: &QueryOutcome) -> String {
    if sql.to_ascii_uppercase().starts_with("CREATE") {
        return "ok".into();
    }
    if sql.to_ascii_uppercase().starts_with("DESCRIBE TABLE")
        || sql.to_ascii_uppercase().starts_with("DESCRIBE VIEW")
    {
        return described(out);
    }
    let rows: Vec<String> = out
        .rows
        .iter()
        .map(|row| {
            let mut cells: Vec<String> = out
                .columns
                .iter()
                .zip(row)
                .map(|(c, v)| {
                    let name = c.name.replace("number of ", "#").replace(SCHEMA, "~");
                    // Snowflake's own value, of which only the form is the same.
                    if name == "METADATA$ROW_ID" && is_row_id(v) {
                        return format!("{}:\"<row id>\"", json_text(&name));
                    }
                    format!("{}:{}", json_text(&name), json(v))
                })
                .collect();
            cells.sort();
            format!("{{{}}}", cells.join(","))
        })
        .collect();
    format!("[{}]", rows.join(","))
}

/// Whether a value looks like a `METADATA$ROW_ID`.
fn is_row_id(value: &Value) -> bool {
    let digit = |c: char| matches!(c, '0'..='9' | 'a'..='f');
    matches!(value, Value::Text(text) if text.len() == 40 && text.chars().all(digit))
}

/// An answer without the parts of a message that snowmock has nowhere yet:
/// the position of an unknown name, of a `CONNECT BY` or of a subquery, the hint about the role's privileges, and
/// what the parser says about a statement it can't read.
fn comparable(answer: &str) -> String {
    let answer = answer
        .split(" Your primary role")
        .next()
        .unwrap_or_default()
        // A message can end in a line break (`003320`), which a script can't.
        .trim_end();
    if let Some(rest) = answer.strip_prefix("ERR 904 42000 ")
        && let Some((_, name)) = rest.split_once('\n')
    {
        return format!("ERR 904 42000 {name}");
    }
    if answer.starts_with("ERR 2031 ")
        && let Some((text, _)) = answer.split_once(" at line ")
    {
        return text.into();
    }
    if let Some(rest) = answer.strip_prefix("ERR 1104 42601 ")
        && let Some((_, column)) = rest.split_once('\n')
    {
        return format!("ERR 1104 42601 {column}");
    }
    if let Some(rest) = answer.strip_prefix("ERR 1109 42601 ")
        && let Some((_, text)) = rest.split_once('\n')
    {
        return format!("ERR 1109 42601 {text}");
    }
    // Where a parser stops, and what it says: sqlparser, or one of our own.
    if answer.starts_with("ERR 1003 ") && answer.contains("\nsyntax error: ") {
        return "ERR 1003".into();
    }
    // What the engine says about a query it can't run.
    if answer.starts_with("ERR SNOWMOCK-0001") {
        return "ERR SNOWMOCK-0001".into();
    }
    answer.to_string()
}

/// Whether `got` is the answer `expected`.
pub(crate) fn same(got: &str, expected: &str) -> bool {
    let (got, expected) = (comparable(got), comparable(expected));
    got == expected || (got == "ERR 1003" && expected.starts_with("ERR 1003 "))
}

fn replay(name: &str) {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("recorded".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    for sql in [
        "create database SNOWMOCK_CLAUDE_DB",
        "create schema SNOWMOCK_CLAUDE_DB.VERIFY_MERGE",
    ] {
        svc.execute(&token, sql).unwrap();
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/recorded/{name}.txt"));
    let mut wrong = String::new();
    for step in steps(&std::fs::read_to_string(path).unwrap()) {
        let got = match svc.execute(&token, &step.sql.replace('~', SCHEMA)) {
            Ok(out) => answer(&step.sql, &out),
            Err(e) => {
                let e = e.error;
                let code = e.code.trim_start_matches('0');
                format!("ERR {code} {} {}", e.sqlstate, e.message).replace(SCHEMA, "~")
            }
        };
        let expected = step.differs.as_ref().unwrap_or(&step.recorded);
        if !same(&got, expected) {
            writeln!(wrong, "> {}\n{expected}\nsnowmock: {got}\n", step.sql).unwrap();
        } else if step.differs.is_some() && same(&got, &step.recorded) {
            writeln!(wrong, "> {}\nis no difference any more\n", step.sql).unwrap();
        }
    }
    if std::env::var("SNOWMOCK_RECORDED").is_ok_and(|v| v == "print") {
        println!("===== {name}\n{wrong}");
        return;
    }
    assert!(wrong.is_empty(), "{name}:\n{wrong}");
}

macro_rules! recorded {
    ($($name:ident)*) => { $(
        #[test]
        fn $name() {
            replay(stringify!($name));
        }
    )* };
}

recorded! {
    lateral_correlated_from
    joined_positions
    row_count_bounds
    quoted_positions
    aggregate_names
    alias_column_list_wildcard
    cte_column_list_wildcard
    default_kinds
    mixed_conditionals
    lag_lead_mixed_defaults
    mixed_types_in_conditionals
    timestamp_tz_nullif
    whole_types
    refused_forms
    counting_types trim_syntax variant_path_lengths window_sums variant_windows frame_intervals get_path_columns variant_set_comparisons negated_any all_correlated
    any_value_variant
    append_only_stream_changes
    append_only_stream_consumed
    append_only_stream_create_table_as
    append_only_stream_reads
    append_only_stream_transactions
    append_only_streams
    array_compact
    binary
    binary_functions
    binary_mixes
    binary_variant
    comments
    computed_once
    connect_by
    count_distinct_columns
    count_distinct_star
    create_table_as_and_like
    ctes
    ctas_typed
    default_text
    defaults_and_conditions
    delete
    describe_views
    delete_using
    dml_errors
    dml_own_names
    fetch
    full_name_past_alias
    group_keys
    identity
    insert_by_name
    insert_multi
    insert_overwrite_and_truncate
    insert_values
    json_null
    lateral_further_in
    lateral_having
    like_any
    like_escape
    limits
    merge_by_name
    merge_clauses
    merge_duplicates
    merge_errors
    lower_lengths
    merge_results
    merge_sources_and_casts
    minus
    order_by_all
    recursive_names
    recursive_types
    numbers
    object_construct_star
    default_last_query_id
    positional_columns
    repeated_names
    qualified_in_subquery
    rename_column
    select_aliases
    select_star
    set_all
    set_operation_lengths
    set_operation_names
    sums
    syntax_refused
    system_typeof
    timestamp_tz_casts
    count_arithmetic
    ntile_counts
    greatest_digits
    nullif_numbers
    literal_columns
    recursive_literals
    try_cast_temporal
    conditional_lengths
    timestamp_tz_columns
    scalar_subqueries
    star_arguments
    subquery_in_branch
    subquery_joins
    not_in_nulls
    variant_tuple_in
    top
    ungrouped_columns
    union_by_name
    using_key_types
    using_shared_columns
    using_shadowed_names
    values_one_row_subquery
    values_types
    view_forms
    unique_keys
    update
    update_casts
    update_from
    view_aliases
    temporary_views
    view_sequences
    views
    windows_subqueries_and_joins
}

/// The same holds for a `FETCH`, at the end of the CTE or in a branch.
#[test]
fn a_fetch_in_a_recursive_term_is_refused() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("recorded".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    for term in [
        "select n + 1 from r where n < 5 fetch 2",
        "(select n + 1 from r where n < 5 fetch 1)",
    ] {
        let sql = format!("with recursive r(n) as (select 1 union all {term}) select * from r");
        let error = svc.execute(&token, &sql).unwrap_err().error;
        assert_eq!(error.code, "SNOWMOCK-0001", "{error}");
    }
}

/// Two tables of one name, of two schemas, in one `FROM` (recorded 2026-12-26).
#[test]
fn two_tables_of_one_name_in_a_subquery() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("recorded".into()),
    };
    let session = svc.login(&credentials, &RequestedContext::default());
    let token = session.unwrap().session_token;
    let run = |sql: &str| svc.execute(&token, sql).map_err(|e| e.error.message);
    for sql in [
        "create database d",
        "create schema d.one",
        "create schema d.oth",
        "create table d.one.g1 (id int, x int)",
        "create table d.one.g2 (id int, y int)",
        "create table d.oth.g1 (id int, x int)",
        "insert into d.one.g1 values (1, 10), (2, 20), (2, 30), (7, 70)",
        "insert into d.one.g2 values (1, 1), (1, 2), (2, 3), (9, 9)",
        "insert into d.oth.g1 values (1, 1000), (2, 2000)",
    ] {
        run(sql).unwrap();
    }
    let error = run(
        "select d.one.g1.x, (select count(*) from d.one.g1 join d.oth.g1 using (id) \
                   where d.one.g1.id = d.one.g2.id) n \
                   from d.one.g1 join d.one.g2 using (id) order by 1",
    )
    .unwrap_err();
    // Recorded on 2026-12-26.
    assert_eq!(error, "SQL compilation error:\nduplicate alias 'G1'");
}

/// Snowflake has no `LIMIT` in a recursive term, so a `TOP` there limits nothing:
/// it is refused.
#[test]
fn a_top_in_a_recursive_term_is_refused() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        0,
    ))));
    let credentials = Credentials {
        account: None,
        user: Some("recorded".into()),
    };
    let login = svc.login(&credentials, &RequestedContext::default());
    let token = login.unwrap().session_token;
    let sql = "with recursive r(n) as (select 1 union all select top 1 n + 1 from r where n < 4) \
               select * from r";
    let error = svc.execute(&token, sql).unwrap_err().error;
    assert_eq!(error.code, "SNOWMOCK-0001", "{error}");
}

/// A branch that no row takes doesn't fail, and `NULLIF` evaluates a number once
/// (#942).
#[test]
fn conditionals_of_numbers_and_booleans_evaluate_only_what_they_need() {
    let svc = Service::new(Arc::new(VirtualClock::starting_at(Timestamp::from_micros(
        1_798_200_000_000_000,
    ))));
    let token = svc
        .login(
            &Credentials {
                account: None,
                user: Some("recorded".into()),
            },
            &RequestedContext::default(),
        )
        .unwrap()
        .session_token;
    let run = |sql: &str| match svc.execute(&token, sql) {
        Ok(out) => answer(sql, &out),
        Err(e) => format!("ERR {} {}", e.error.code, e.error.message),
    };
    run("create database d");
    run("create table d.public.t (b boolean, tm time)");
    run("insert into d.public.t select true, '01:02:03'");
    for sql in [
        "select coalesce(b, 'abc', false) a from d.public.t",
        "select coalesce(b, null, 'abc') a from d.public.t",
    ] {
        assert_eq!(run(sql), r#"[{"A":true}]"#, "{sql}");
    }
    for sql in [
        "select iff(false, 'abc', tm)::varchar a from d.public.t",
        "select coalesce(tm, 'abc')::varchar a from d.public.t",
    ] {
        assert_eq!(run(sql), r#"[{"A":"01:02:03"}]"#, "{sql}");
    }
    // 1 is TRUE, so the only results are 0 and NULL.
    let sql = "select count_if(x = 1) a from (select nullif(uniform(0, 1, random()), true) x \
               from table(generator(rowcount => 200)))";
    assert_eq!(run(sql), r#"[{"A":0}]"#);
    let sql = "select nullif(nullif(nullif(5::number(10,2), false), false), false)::varchar a, \
               nullif(0, false) b, nullif(1, null::boolean) c";
    assert_eq!(run(sql), r#"[{"A":"5.00","B":null,"C":1}]"#);
}
