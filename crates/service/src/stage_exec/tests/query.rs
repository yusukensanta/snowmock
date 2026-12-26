//! Queries over staged files. The results are those recorded on Snowflake on
//! 2026-12-25 for the same files and statements.

use super::*;

/// The stages, files, formats and table that the statements were recorded with.
fn recorded() -> Fixture {
    let f = Fixture::new();
    for sql in [
        "create stage c",
        "create stage j file_format = (type = json)",
        "create file format fj type = json",
        "create file format fc type = csv skip_header = 1",
        "create file format fz type = csv compression = gzip",
        "create file format fq type = csv field_optionally_enclosed_by = '\"'",
        "insert into t values (1, 'tone'), (2, 'ttwo')",
    ] {
        f.run(sql);
    }
    f.put("PUT file:///a.csv @c", "a.csv", "1,one,x\n2,two,y\n");
    f.put("PUT file:///b.csv @c", "b.csv", "3,three\n4,four\n");
    let records = "{\"a\":1,\"b\":[1,2]}\n{\"a\":2,\"b\":[1,2]}\n";
    f.put("PUT file:///x.json @j", "x.json", records);
    f
}

/// The rows of `sql`, sorted unless it has an order, values joined by `|`.
fn rows(f: &Fixture, sql: &str) -> String {
    let mut rows: Vec<String> = f.texts(sql).iter().map(|row| row.join("|")).collect();
    if !sql.to_lowercase().contains("order by") {
        rows.sort();
    }
    rows.join(" ")
}

fn names(f: &Fixture, sql: &str) -> Vec<String> {
    f.run(sql).columns.into_iter().map(|c| c.name).collect()
}

fn check(f: &Fixture, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(rows(f, sql), *expected, "{sql}");
    }
}

fn check_errors(f: &Fixture, cases: &[(&str, &str, &str, &str)]) {
    for (sql, code, state, message) in cases {
        let e = f.error(sql);
        assert_eq!(
            (e.code.as_str(), e.sqlstate.as_str()),
            (*code, *state),
            "{sql}: {}",
            e.message
        );
        assert!(e.message.contains(message), "{sql}: {}", e.message);
    }
}

#[test]
fn the_fields_of_staged_records_are_columns() {
    let f = recorded();
    check(
        &f,
        &[
            ("select $1, $2 from @c/a.csv", "1|one 2|two"),
            ("select $1, $9 from @c/a.csv", "1|NULL 2|NULL"),
            ("select 1 from @c", "1 1 1 1"),
            ("select count(*) from @c", "4"),
            ("select max($2), min(upper($2)) || '!' from @c", "two|FOUR!"),
            ("select $1 from @c/nothing", ""),
            ("select count(*) from @c/nothing", "0"),
            ("select $1 from @~/nothing", ""),
            ("select $1 from @%t", ""),
            ("select $1 from @c//a.csv", ""),
            ("select $1 from @c/a.csv--comment", ""),
            ("select $1 from @c/a.csv;", "1 2"),
            ("select $1 from (@c/a.csv)", "1 2"),
            ("select $01, \"$2\" from @db.public.c/a.csv", "1|one 2|two"),
            ("select $1 from '@db.public.c/a.csv'", "1 2"),
            ("select x.$1 from @c/a.csv x where x.$2 = 'two'", "2"),
            ("select $1 from @c/a.csv as \"q\" where \"q\".$1 = 1", "1"),
            ("select stage.$1 from @c/a.csv", "1 2"),
            ("select $1::int + 1 from @c/a.csv", "2 3"),
            ("select $1 from @c/a.csv order by $2 desc", "2 1"),
            (
                "select $1, count(*) n from @c group by $1 order by $1",
                "1|1 2|1 3|1 4|1",
            ),
            (
                "select $1 from @c group by 1 having $1 > 2 order by 1",
                "3 4",
            ),
            (
                "select row_number() over (order by $1 desc) r, $1 from @c/a.csv order by r",
                "1|2 2|1",
            ),
            (
                "select '$1', $1 || '@c' /* $2 */ from @c/a.csv -- $3",
                "$1|1@c $1|2@c",
            ),
            (
                "select $1 from @c/a.csv union all select $2 from @c/b.csv",
                "1 2 four three",
            ),
        ],
    );
    let sql = "select $1, t.$2, $1::int, trim($1), $1||$2, $01 from @c/a.csv t";
    assert_eq!(
        names(&f, sql),
        ["$1", "$2", "$1::INT", "TRIM($1)", "$1||$2", "$01"]
    );
    assert_eq!(names(&f, "select $1, $1 from @c"), ["$1", "$1"]);
    let sql = "select (select count(*) from @c), exists(select 1 from @c/a.csv t) from t";
    let written = [
        "(SELECT COUNT(*) FROM @C)",
        "EXISTS(SELECT 1 FROM @C/A.CSV T)",
    ];
    assert_eq!(names(&f, sql), written);
    check(&f, &[("select $4096 from @c/a.csv", "NULL NULL")]);
    f.run("set v = 'one'");
    check(
        &f,
        &[("select $1, $v from @c/a.csv where $2 = $v", "1|one")],
    );
    let out = f
        .run_bound("select $1 from @c where $2 = ?", &["four"])
        .unwrap();
    assert_eq!(out.rows, vec![vec![Value::text("4")]]);
    f.run("set n = (select count(*) from @c)");
    check(&f, &[("select $n", "4")]);
}

#[test]
fn formats_and_patterns_select_what_is_read() {
    let f = recorded();
    f.run("create stage h file_format = (type = csv skip_header = 1)");
    f.put("PUT file:///a.csv @h", "a.csv", "id\n7\n");
    check(
        &f,
        &[
            ("select $1 from @h", "7"),
            ("select $1 from @c/a.csv (file_format => 'fc')", "2"),
            (
                "select $1 from @c/a.csv(FILE_FORMAT => db.public.fc) x",
                "2",
            ),
            ("select $1 from @c/ (pattern => '.*b[.]csv')", "3 4"),
            (
                "select $1 from @c (pattern => '.*b[.]csv', file_format => 'fc')",
                "4",
            ),
            ("select $1 from @c ()", "1 2 3 4"),
            ("select $1:a, $1:b[0]::int from @j", "1|1 2|1"),
            (
                "select a.$1:a, b.$2 from @j a, @c/a.csv b where a.$1:a = b.$1",
                "1|one 2|two",
            ),
            ("select 1 from @j", "1 1"),
        ],
    );
    assert_eq!(f.run("select $1 from @j").columns[0].ty, SfType::Variant);
    assert_eq!(f.run("select $1 from @c").columns[0].ty, SfType::TEXT);
}

#[test]
fn metadata_columns_tell_where_a_record_is_from() {
    let f = recorded();
    check(
        &f,
        &[
            (
                "select metadata$filename, x.METADATA$FILE_ROW_NUMBER, $1 from @c x",
                "a.csv|1|1 a.csv|2|2 b.csv|1|3 b.csv|2|4",
            ),
            (
                "select $1 from @c where metadata$filename = 'b.csv' and metadata$file_row_number = 2",
                "4",
            ),
            ("select metadata$filename from @j", "x.json x.json"),
        ],
    );
    let listed = f.texts("list @c/a.csv")[0][2].clone();
    let sql = "select distinct metadata$file_content_key from @c/a.csv";
    assert_eq!(f.texts(sql), [[listed]]);
    let out = f.run("select metadata$file_last_modified, metadata$start_scan_time from @c/a.csv");
    let nanos = i128::from(START) * 1000;
    assert_eq!(
        out.rows[0],
        [Value::TimestampNtz(nanos), Value::TimestampLtz(nanos)]
    );
    assert_eq!(out.columns[0].ty, SfType::TimestampNtz { scale: 3 });
    assert_eq!(out.columns[1].ty, SfType::TimestampLtz { scale: 9 });
}

#[test]
fn staged_files_are_a_source_like_any_other() {
    let f = recorded();
    check(
        &f,
        &[
            // A field by its name first, and else by its place.
            ("select $2 from (select $2, $1 from @c/a.csv)", "one two"),
            ("select $1 from (select $2 from @c/a.csv)", "one two"),
            ("select $1 from (select $2 as x from @c/a.csv)", "one two"),
            (
                "select q.\"$2\" from (select $2, $1 from @c/a.csv) q",
                "one two",
            ),
            (
                "with w as (select $2, $1 from @c/a.csv) select $1 from w",
                "1 2",
            ),
            (
                "with w as (select $2, $1 from @c/a.csv) select * from w",
                "one|1 two|2",
            ),
            (
                "select * from (select $1, $2 as n from @c/a.csv) order by n desc",
                "2|two 1|one",
            ),
            (
                "select id from t where $1 = 1 and id in (select $1 from @c)",
                "1",
            ),
            (
                "select t.name, s.$2 from t join @c/a.csv s on s.$1 = t.id",
                "tone|one ttwo|two",
            ),
            (
                "select t.$2, s.$2 z from t join @c/a.csv s on s.$1 = t.id",
                "tone|one ttwo|two",
            ),
            (
                "select a.$1, b.$1 from @c/a.csv a, @c/b.csv b",
                "1|3 1|4 2|3 2|4",
            ),
            ("select $2 from @c/a.csv, (select 1 as x)", "one two"),
            ("select 1 from @c/a.csv, @c/b.csv b", "1 1 1 1"),
            (
                "select (select max(name) from t where id = s.$1) from @c/a.csv s",
                "tone ttwo",
            ),
            (
                "select name from t where exists (select 1 from @c/a.csv where $1 = t.id and $2 = 'one')",
                "tone",
            ),
            (
                "select name from t where id in (select $1 from @c/a.csv where $2 = 'one')",
                "tone",
            ),
            // A field by its place is the outer one, whatever the inner source has.
            (
                "select x from (select $1::int + 100 as x, $2 as y, $1::int as id from @c/a.csv) \
                 where exists (select 1 from t where $3 = id and name = 'tone')",
                "101",
            ),
            (
                "select x, (select max(name) from t where $3 = id) from \
                 (select $1::int + 100 as x, $2 as y, $1::int as id from @c/a.csv)",
                "101|tone 102|ttwo",
            ),
            (
                "select id from t where '3' in \
                 (select $1 from @c union all select $2 from @c order by $1 limit 3)",
                "1 2",
            ),
            (
                "select * from t, (select $1 k from @c/a.csv) where k = id",
                "1|tone|1 2|ttwo|2",
            ),
            ("select * from (select 1 as x), @c/a.csv", "1 1"),
            // The name as it is written comes before the number.
            ("select $01 from (select $2, $01 from @c/a.csv)", "1 2"),
            ("select $1 from (select $2, $01 from @c/a.csv)", "one two"),
            ("select $0 from (select 5 as \"$0\"), @c/a.csv", "5 5"),
            (
                "select t.id, q.n from t, lateral (select n from \
                 (select max(x.name) n from t x where x.id = t.id)) q \
                 where t.id in (select $1 from @c)",
                "1|tone 2|ttwo",
            ),
            // Wildcards don't show staged files.
            (
                "select * from t, @c/a.csv s where s.$1 = t.id",
                "1|tone 2|ttwo",
            ),
            (
                "select * from @c/a.csv s join t x on s.$1 = x.id",
                "1|tone 2|ttwo",
            ),
            (
                "select t.*, 1 from t, @c/a.csv s where s.$1 = t.id",
                "1|tone|1 2|ttwo|1",
            ),
            ("select *, $1 from @c/a.csv", "1 2"),
        ],
    );
}

#[test]
fn flatten_reads_staged_records() {
    let f = recorded();
    check(
        &f,
        &[
            (
                "select f.value::int from @j, lateral flatten(input => $1:b) f",
                "1 1 2 2",
            ),
            (
                "select j.$1:a::int, f.value::int from @j j, lateral flatten(input => j.$1:b) f",
                "1|1 1|2 2|1 2|2",
            ),
        ],
    );
    check(
        &f,
        &[
            (
                "select g.v::int from @j j, lateral flatten(input => j.$1:b) g(a, b, c, d, v)",
                "1 1 2 2",
            ),
            (
                "select j.$1:a::int, f.value::int from @j j \
                 left join lateral flatten(input => j.$1:b) f",
                "1|1 1|2 2|1 2|2",
            ),
            (
                "select x.$1, f.index from @c/a.csv x, \
                 table(flatten(input => array_construct(x.$1, x.$2))) f",
                "1|0 1|1 2|0 2|1",
            ),
        ],
    );
    let sql = "select f.value::int from @j j, lateral flatten(input => j.$1:b) f \
               where j.$1:a::int = ? and f.index = ?";
    let out = f.run_bound(sql, &["2", "1"]).unwrap();
    assert_eq!(
        out.rows,
        vec![vec![Value::Number {
            unscaled: 2,
            scale: 0
        }]]
    );
    // A path into a record makes it a column of the wildcard.
    let columns = ["$1", "SEQ", "KEY", "PATH", "INDEX", "VALUE", "THIS"];
    let sql = "select * from @j j, lateral flatten(input => j.$1:b) f";
    assert_eq!(names(&f, sql), columns);
    assert_eq!(
        names(&f, "select * from @j, lateral flatten(input => $1:b)f"),
        columns
    );
    let sql = "select * from @c c, lateral flatten(input => array_construct(c.$1)) f";
    assert_eq!(names(&f, sql), columns[1..]);
}

#[test]
fn staged_files_feed_statements_that_write() {
    let f = recorded();
    f.run("insert into t select $1, $2 from @c/b.csv");
    check(&f, &[("select * from t", "1|tone 2|ttwo 3|three 4|four")]);
    f.run("insert into t (name) select $1::int + 1 from @c/a.csv");
    check(&f, &[("select name from t where id is null", "2 3")]);
    f.run("insert overwrite into t select $1, metadata$filename from @c");
    check(
        &f,
        &[("select * from t", "1|a.csv 2|a.csv 3|b.csv 4|b.csv")],
    );
    f.run("delete from t where id in (select $1 from @c/b.csv)");
    check(&f, &[("select id from t", "1 2")]);
    f.run(
        "merge into t using (select $1 as a, $2 as b from @c) s on t.id = s.a \
         when matched then update set name = s.b when not matched then insert values (s.a, s.b)",
    );
    check(&f, &[("select * from t", "1|one 2|two 3|three 4|four")]);
}

/// The files and the table that the statements which change it were recorded with.
fn changed() -> Fixture {
    let f = recorded();
    f.run("create table u (id number, name varchar)");
    f.put("PUT file:///u.csv @c/u", "u.csv", "1,one\n2,two\n5,five\n");
    f.put(
        "PUT file:///u.json @j/u",
        "u.json",
        "{\"id\":1,\"n\":\"jone\"}",
    );
    f
}

/// Runs each statement on the same rows: its counts and the table after it.
fn check_changes(f: &Fixture, cases: &[(&str, &str, &str)]) {
    for (sql, counts, expected) in cases {
        f.run("truncate table u");
        f.run("insert into u values (1, 'a'), (2, 'b'), (3, 'c')");
        assert_eq!(rows(f, sql), *counts, "{sql}");
        assert_eq!(rows(f, "select * from u"), *expected, "{sql}");
    }
}

/// Recorded on 2026-12-26.
#[test]
fn a_merge_takes_its_rows_from_a_location() {
    let on = |source: &str, then: &str| {
        format!("merge into u t using {source} x on t.id = x.$1 when {then}")
    };
    let cases = [
        (
            on(
                "@c/u",
                "matched then update set name = x.$2 \
                 when not matched then insert (id, name) values (x.$1, x.$2)",
            ),
            "1|2",
            "1|one 2|two 3|c 5|five",
        ),
        (
            on("@c/u (file_format => fc)", "matched then delete"),
            "1",
            "1|a 3|c",
        ),
        (
            on("@c/u", "matched then update set name = metadata$filename"),
            "2",
            "1|u/u.csv 2|u/u.csv 3|c",
        ),
        (
            on(
                "@c/u",
                "matched and x.$2 = 'two' then update set t.name = x.$2 || x.metadata$file_row_number",
            ),
            "1",
            "1|a 2|two2 3|c",
        ),
        (
            on("(@c/u)", "matched then update set name = x.$2"),
            "2",
            "1|one 2|two 3|c",
        ),
        (
            on("@c/u", "not matched then insert values (x.$1, x.$2)"),
            "1",
            "1|a 2|b 3|c 5|five",
        ),
        (on("@c/nofile", "matched then delete"), "0", "1|a 2|b 3|c"),
    ];
    let mut cases: Vec<_> = cases.iter().map(|(s, c, e)| (s.as_str(), *c, *e)).collect();
    cases.extend([
        (
            "merge into u t using @c/u on t.id = stage.$1 \
             when matched then update set name = stage.$2",
            "2",
            "1|one 2|two 3|c",
        ),
        (
            "merge into u t using @j/u x on t.id = x.$1:id::int \
             when matched then update set name = x.$1:n",
            "1",
            "1|jone 2|b 3|c",
        ),
        (
            "merge into u using @c/u x on u.id = x.$1 \
             when matched then update set name = u.$2 || x.$2",
            "2",
            "1|aone 2|btwo 3|c",
        ),
    ]);
    check_changes(&changed(), &cases);
}

/// A `MERGE` finds the same rows as the `DELETE` with its condition, wherever a
/// name without a source stands.
#[test]
fn a_merge_reads_a_location_as_a_delete_does() {
    let f = changed();
    f.put("PUT file:///w.csv @c/w", "w.csv", "1,one,10\n2,two,20\n");
    f.run("create table one (n number)");
    f.run("insert into one values (1)");
    f.run("create table r (id number, r varchar)");
    f.run("insert into r values (1, 'r1')");
    f.run("create table o (id number)");
    let run = |table: &str, sql: &str| {
        f.run(&format!("truncate table {table}"));
        f.run(&format!("insert into {table} (id) values (1), (2)"));
        if table == "u" {
            f.run("update u set name = 'b'");
        }
        let done = f.svc.execute(&f.token, sql).map_err(|e| e.error.code);
        done.map(|_| rows(&f, &format!("select id from {table}")))
    };
    let both = |table: &str, source: &str, condition: &str| {
        let condition = format!("t.id = {source} and {condition}");
        let from = if source.contains(':') { "@j/u" } else { "@c/w" };
        let merged = run(
            table,
            &format!("merge into {table} t using {from} x on {condition} when matched then delete"),
        );
        let deleted = run(
            table,
            &format!("delete from {table} t using {from} x where {condition}"),
        );
        assert_eq!(merged, deleted, "{table}: {condition}");
        merged
    };
    let left = |rows: &str| Ok(rows.to_string());
    let some = "x.$3 > 0 and";
    for (condition, expected) in [
        ("exists (select 1 from one where $2 = '20')", "1 2"),
        ("exists (select 1 from one where $2 = 'two')", "1"),
        ("exists (select 1 from one where $3 is null)", "1 2"),
        (
            "exists (select 1 from one where metadata$filename = 'w/w.csv')",
            "",
        ),
        ("exists (select 1 from @c/u/u.csv where $2 = 'one')", ""),
        // A subquery beside a location doesn't see that one.
        (
            "exists (select 1 from @c/u y, (select n from one where $2 = '20') z)",
            "1 2",
        ),
        (
            "exists (select 1 from @c/u y join (select n from one where $2 = 'two') z on true)",
            "1",
        ),
        (
            "exists (with q as (select n from one where $2 = 'two') select 1 from @c/u y, q)",
            "1",
        ),
    ] {
        assert_eq!(
            both("o", "x.$1", &format!("{some} {condition}")),
            left(expected)
        );
    }
    let error = |code: &str| Err(code.to_string());
    // The target has a second column too.
    let second = "exists (select 1 from one where $2 = 'b')";
    assert_eq!(both("u", "x.$1", second), error("002028"));
    let beside = "exists (select 1 from @c/u y, (select n from one where $2 = 'b') z)";
    assert_eq!(both("u", "x.$1", beside), error("002028"));
    // A column of the table in the subquery, and no field of the file.
    let own = "t.id in (select id from r where $2 = 'r1')";
    assert_eq!(both("u", "x.$1:id", own), left("2"));
    let field = "x.$2 is null";
    assert_eq!(both("u", "x.$1:id", field), error("002019"));
    // In a clause too.
    let clause =
        "merge into u t using @c/w x on t.id = x.$1 when matched then update set name = $2";
    assert_eq!(run("u", clause), error("002028"));
    let clause =
        "merge into u t using @c/w x on t.id = x.$1 when matched and $3 = '20' then delete";
    assert_eq!(run("u", clause), left("1"));
    // One that reads no field, and a name that is snowmock's own.
    let clause = "merge into u t using @c/w x on t.id = 1 when matched then delete";
    assert_eq!(run("u", clause), left("2"));
    let clause = "merge into u t using @c/w x on x.\"__SNOWMOCK_FIELDS\" when matched then delete";
    assert_eq!(run("u", clause), error("000904"));
}

/// A `*` over a location beside a `FLATTEN` of its `$1` shows `$1` and then the
/// six columns of the `FLATTEN` (recorded 2026-12-26), so that each `$n` below
/// is one of them and none is a field of the location around the subquery.
#[test]
fn a_star_over_a_location_and_a_flatten_is_listed() {
    let f = beside_a_location();
    f.put(
        "PUT file:///j.json @c/j",
        "j.json",
        "{\"id\":1,\"a\":[1,2]}\n{\"id\":2,\"a\":[3]}\n",
    );
    f.run("create file format jf type = json");
    let flat = "@c/j (file_format => jf) z cross join lateral flatten(input => z.$1:a) f";
    let star = format!("(select * from ({flat})) y");
    let one_first = format!("(select * from (one cross join ({flat}))) y");
    let one_last = format!("(select * from (({flat}) cross join one)) y");
    for (from, condition, left) in [
        // `$7` is THIS, an array: a field of a location would be NULL.
        (&star, "$7 is null", "1 2"),
        (&star, "$7 is not null", ""),
        (&star, "$8 is null", ""),
        (&star, "$1:id = 2", ""),
        (&star, "$1:id = 9", "1 2"),
        // Behind the column of `one`, THIS is `$8`.
        (&one_first, "$8 is null", "1 2"),
        // `$1` is the column of that name, not the one of `one` in the first place.
        (&one_first, "$1:id = 1", ""),
        (&one_last, "$8 = 1", ""),
        (&one_last, "$7 is null", "1 2"),
    ] {
        check_left(&f, &[(&format!("{from} where {condition}"), left)]);
    }
    // Still not told: another location beside it.
    let two = format!("(select * from ({flat}), @c/w k) y where $2 = 1");
    check_left(&f, &[(&two, "SNOWMOCK-0001")]);
}

/// Tables, and a location for statements that read it outside a subquery.
fn beside_a_location() -> Fixture {
    let f = recorded();
    f.put("PUT file:///w.csv @c/w", "w.csv", "1,one,10\n2,two,20\n");
    f.run("create table o (oid number)");
    f.run("create table r (id number, r varchar)");
    f.run("insert into r values (1, 'r1')");
    f.run("create table one (n number)");
    f.run("insert into one values (1)");
    f
}

/// What is left of `o` (1 and 2) after a `DELETE` and a `MERGE` whose subquery
/// has each of these `FROM` clauses, or their error.
fn check_left(f: &Fixture, cases: &[(&str, &str)]) {
    for (from, left) in cases {
        for with in ["", "with q as "] {
            let exists = match (with, from.split_once(')')) {
                ("", _) => format!("exists (select 1 from {from})"),
                // The same subquery as a CTE.
                (_, Some(_)) if from.starts_with("(select * from r) y") => {
                    let condition = &from["(select * from r) y".len()..];
                    format!("exists ({with}(select * from r) select 1 from q{condition})")
                }
                _ => continue,
            };
            let on = format!("t.oid = x.$1 and x.$2 is not null and {exists}");
            for sql in [
                format!("delete from o t using @c/w x where {on}"),
                format!("merge into o t using @c/w x on {on} when matched then delete"),
            ] {
                f.run("truncate table o");
                f.run("insert into o values (1), (2)");
                let got = match f.svc.execute(&f.token, &sql) {
                    Ok(_) => rows(f, "select * from o"),
                    Err(e) => e.error.code,
                };
                assert_eq!(got, *left, "{sql}");
            }
        }
    }
}

/// What is left of `o` (1 and 2) was recorded on 2026-12-26, or the error is
/// snowmock's. An inner source that has the name comes before the location; one
/// that doesn't is passed over, also when it has the location's name.
#[test]
fn a_name_in_a_subquery_is_of_the_nearest_source_that_has_it() {
    let f = beside_a_location();
    let refused = "SNOWMOCK-0001";
    let cases = [
        ("(select * from r) y where $2 = 'two'", "1 2"),
        ("(select * from r) y where $2 = 'r1'", ""),
        ("(select * from r) x where x.$2 = 'two'", "1 2"),
        ("(select * from r) where $2 = 'r1'", ""),
        ("(select * from r) where $2 = 'two'", "1 2"),
        ("(select y.* from r y, one) z where $2 = 'two'", "1 2"),
        (
            "(select * from r union all select * from r) y where $2 = 'r1'",
            "",
        ),
        (
            "(select * from r union all select * from r) y where $2 = 'two'",
            "1 2",
        ),
        ("(select * exclude id from r) y where $1 = 'r1'", ""),
        ("(select * exclude id from r) y where $2 = 'two'", "1"),
        (
            "(select * from (select * from r)) y where $2 = 'two'",
            "1 2",
        ),
        ("(r y join one z on true) where $3 = 1", "1 2"),
        ("r y, one z where $2 = 'r1'", ""),
        ("r y, one z where $2 = 'two'", "1 2"),
        ("one where $3 = '20'", "1"),
        ("one where $2 = 'two'", "1"),
        ("r x where x.$2 = 'r1'", ""),
        ("r x where x.$2 = 'two'", "1 2"),
        ("r y where metadata$filename = 'w/w.csv'", ""),
        ("r y where y.$3 = '20'", "000904"),
        ("r x where x.nope = 1", "000904"),
        ("(r y join one z on true) x where x.$2 = 'r1'", "000989"),
        // Snowflake takes these from the location: 1 and nothing are left.
        ("r x where x.$3 = '20'", refused),
        ("r x where x.metadata$filename = 'w/w.csv'", refused),
        ("(select * from (r y cross join one z)) q where $3 = 1", ""),
        (
            "(select * from (r y cross join one z)) q where $3 = '20'",
            "1 2",
        ),
        (
            "(select * from (r y cross join lateral flatten(input => array_construct(y.r)) f)) q \
             where $6 = 0",
            "",
        ),
        ("(values (1, 'r1')) y(a, b) where y.$2 = 'r1'", ""),
        ("(select id, r from r) y(a, b) where b = 'r1'", ""),
        (
            "(select * from (select * from r) k(a, b)) y where $2 = 'r1'",
            "",
        ),
        // A column list hides `$n`: it is the location's, and 1 is left.
        ("(select id, r from r) y(a, b) where $2 = 'two'", "1"),
        ("(values (1, 'r1')) y(a, b) where $2 = 'two'", "1"),
        // The columns of these aren't listed.
        (
            "(select * rename id as i from r) y where $2 = 'two'",
            refused,
        ),
        (
            "(select * from r y join r z using (id)) y where $2 = 'two'",
            refused,
        ),
    ];
    check_left(&f, &cases);
}

/// Recorded on 2026-12-26: `BY NAME` adds the columns that only the right side has.
#[test]
fn a_name_can_be_a_column_that_by_name_adds() {
    let f = beside_a_location();
    let cases = [
        (
            "(select id from r union all by name select r from r) y where $2 = 'two'",
            "1 2",
        ),
        (
            "(select id from r union all by name select r from r) y where y.$2 = 'r1'",
            "",
        ),
        (
            "(select id from r union by name select r from r) y where $2 = 'r1'",
            "",
        ),
        (
            "(select id from r union all by name select r, id from r) y where $2 = 'r1'",
            "",
        ),
        (
            "(select id from r union all by name select * from r) y where $3 = '20'",
            "1",
        ),
        (
            "(with k as (select id from r union all by name select r from r) \
             select * from k) y where $2 = 'two'",
            "SNOWMOCK-0001",
        ),
    ];
    check_left(&f, &cases);
    // As a CTE, listed by the names alone.
    let by_name = "with q as (select id from r union all by name select r from r)";
    let sql = format!("{by_name} select x.$1, q.$2 from @c/w x, q where $2 = 'two'");
    assert_eq!(f.error(&sql).code, "002028");
    let sql = format!("{by_name} select x.$1, q.$2 from @c/w x, q where q.$2 = 'r1'");
    assert_eq!(rows(&f, &sql), "1|r1 2|r1");
}

/// Recorded on 2026-12-26: a text computed from a location's fields is read as
/// JSON, but not one that comes from a subquery.
#[test]
fn a_variant_column_reads_a_field_as_json() {
    let f = recorded();
    f.put("PUT file:///w.csv @c/w", "w.csv", "1,one,10\n");
    f.put(
        "PUT file:///w.json @j/w",
        "w.json",
        "{\"id\":1,\"n\":\"5\"}",
    );
    f.run("create table v (oid number, v variant)");
    let csv = "from @c/w x where oid = x.$1";
    let merge = "merge into v t using @c/w x on t.oid = x.$1 when";
    let json = "merge into v t using @j/w x on t.oid = x.$1:id when matched then update set v =";
    for (sql, expected) in [
        (format!("update v set v = x.$3 {csv}"), "1|INTEGER|10"),
        (format!("update v set v = $3 {csv}"), "1|INTEGER|10"),
        (format!("update v set v = x.$2 {csv}"), "100069"),
        (format!("update v set v = x.$2 || '1' {csv}"), "100069"),
        (
            format!("update v set v = x.metadata$file_row_number {csv}"),
            "1|INTEGER|1",
        ),
        (
            "update v set v = y.c from (select $1 a, $3 c from @c/w) y where oid = y.a".into(),
            "002023",
        ),
        (
            format!("{merge} matched then update set v = $3"),
            "1|INTEGER|10",
        ),
        (
            format!("{merge} matched then update set v = upper(x.$3)"),
            "1|INTEGER|10",
        ),
        (format!("{json} x.$1"), "1|OBJECT|{\"id\":1,\"n\":\"5\"}"),
        (format!("{json} x.$1:n"), "1|VARCHAR|\"5\""),
        // Not with another column in it.
        (
            format!("update v set v = iff(x.$1 = '1', x.$3, x.$2) {csv}"),
            "1|INTEGER|10",
        ),
        (
            format!("update v set v = coalesce(x.$3, '1') {csv}"),
            "1|INTEGER|10",
        ),
        (
            format!("update v set v = iff(oid = 1, x.$3, x.$2) {csv}"),
            "002023",
        ),
        (
            "update v set v = iff(x.$1 = '1', x.$3, y.t) from @c/w x, (select '77' t) y \
             where oid = x.$1"
                .into(),
            "002023",
        ),
        ("insert into v select $1, $3 from @c/w".into(), "002023"),
    ] {
        f.run("truncate table v");
        f.run("insert into v (oid) values (1)");
        let got = match f.svc.execute(&f.token, &sql) {
            Ok(_) => rows(&f, "select oid, typeof(v), to_json(v) from v"),
            Err(e) => e.error.code,
        };
        assert_eq!(got, expected, "{sql}");
    }
    f.run(&format!("{merge} matched then delete"));
    f.run(&format!(
        "{merge} not matched then insert values (x.$1, $3)"
    ));
    assert_eq!(rows(&f, "select oid, typeof(v) from v"), "1|INTEGER");
}

/// Recorded on 2026-12-26.
#[test]
fn an_update_and_a_delete_join_a_location() {
    let one_two = "1|one 2|two 3|c";
    check_changes(
        &changed(),
        &[
            (
                "update u set name = x.$2 from @c/u x where u.id = x.$1",
                "2|0",
                one_two,
            ),
            (
                "update u t set name = x.$2 from @c/u (file_format => fc) x where t.id = x.$1",
                "1|0",
                "1|a 2|two 3|c",
            ),
            (
                "update u set name = y.b from (select $1 a, $2 b from @c/u) y, @c/u x \
                 where u.id = x.$1 and x.$1 = y.a",
                "2|0",
                one_two,
            ),
            (
                "update u set name = x.$2 from @c/u x, @j/u k \
                 where u.id = x.$1 and k.$1:id = x.$1",
                "1|0",
                "1|one 2|b 3|c",
            ),
            ("delete from u using @c/u x where u.id = x.$1", "2", "3|c"),
            ("delete from u using @c/u where id = stage.$1", "2", "3|c"),
            (
                "delete from u t using @c/u (file_format => fc) x where t.id = x.$1",
                "1",
                "1|a 3|c",
            ),
            (
                "delete from u using @c/u x where u.id = x.$9",
                "0",
                "1|a 2|b 3|c",
            ),
        ],
    );
}

/// Recorded on 2026-12-26.
#[test]
fn a_change_from_a_location_finds_its_names_or_fails() {
    let ambiguous = |name: &str| format!("ambiguous column name '{name}'");
    check_errors(
        &changed(),
        &[
            (
                "merge into u t using @c/u x on t.id = $2 when matched then delete",
                "002028",
                "42601",
                &ambiguous("$2"),
            ),
            (
                "update u set name = $2 from @c/u where id = $1",
                "002028",
                "42601",
                &ambiguous("$2"),
            ),
            (
                "delete from u using @c/u where id = $1",
                "002028",
                "42601",
                &ambiguous("$1"),
            ),
            (
                "merge into u t using @c/u x on t.id = x.nope when matched then delete",
                "000904",
                "42000",
                "invalid identifier 'X.NOPE'",
            ),
            (
                "merge into u t using @c/u t on t.id = t.$1 when matched then delete",
                "002027",
                "42601",
                "duplicate alias 'T'",
            ),
        ],
    );
}

/// Recorded on 2026-12-26: the `*` shows nothing of a location.
#[test]
fn an_object_of_all_columns_has_none_of_a_location() {
    let f = recorded();
    let object = "select to_json(object_construct";
    for (sql, expected) in [
        ("(*)) from @c/a.csv", "{} {}"),
        ("(*)), $1 from @c/a.csv", "{}|1 {}|2"),
        ("(s.*)) from @c/a.csv s", "{} {}"),
        (
            "(*)), s.$2 from t, @c/a.csv s where id = 1",
            r#"{"ID":1,"NAME":"tone"}|one {"ID":1,"NAME":"tone"}|two"#,
        ),
        (
            "(*)) from (select $1, $2 from @c/a.csv)",
            r#"{"$1":"1","$2":"one"} {"$1":"2","$2":"two"}"#,
        ),
    ] {
        assert_eq!(rows(&f, &format!("{object}{sql}")), expected, "{sql}");
    }
    // In statements that change rows, the target's columns are left.
    let f = {
        let f = changed();
        f.run("insert into u values (1, 'a')");
        f
    };
    let matched = "on u.id = s.$1 when matched then update set name = to_json(object_construct";
    for (sql, name) in [
        (
            "update u set name = to_json(object_construct(*)) from @c/u s where id = s.$1".into(),
            r#"{"ID":1,"NAME":"a"}"#,
        ),
        (
            format!("merge into u using @c/u s {matched}(*))"),
            r#"{"ID":1,"NAME":"a"}"#,
        ),
        (format!("merge into u using @c/u s {matched}(s.*))"), "{}"),
    ] {
        f.run("update u set name = 'a'");
        f.run(&sql);
        assert_eq!(rows(&f, "select name from u"), name, "{sql}");
    }
    f.run(
        "merge into u using @c/u s on u.id = s.$1 when not matched then \
         insert values (s.$1, to_json(object_construct(*)))",
    );
    assert_eq!(rows(&f, "select * from u where id > 1"), "2|{} 5|{}");
    let e = f.error("select object_construct(*) from t, t u, @c");
    assert_eq!(e.code, "SNOWMOCK-0001");
    // With options the location's own columns would show.
    let e = f.error("select object_construct(* exclude id) from @c/a.csv s, t");
    assert_eq!(e.code, "SNOWMOCK-0001");
    let e = f.error("copy into t from (select $1, to_json(object_construct(*)) from @c/a.csv)");
    assert_eq!(e.code, "SNOWMOCK-0001");
}

#[test]
fn what_a_staged_location_does_not_have_fails() {
    let f = recorded();
    check_errors(
        &f,
        &[
            (
                "select * from @c",
                "001080",
                "42601",
                "SQL compilation error: error line 1 at position 0\nSELECT with no columns",
            ),
            ("select s.* from @c s", "001080", "42601", "position 0"),
            (
                "select * from (select * from @c)",
                "001080",
                "42601",
                "position 15",
            ),
            ("select * from @c a, @c b", "001080", "42601", "position 0"),
            (
                "select 1 from @c, @c",
                "002027",
                "42601",
                "duplicate alias 'STAGE'",
            ),
            (
                "select $1 from @c a, @c b",
                "002028",
                "42601",
                "ambiguous column name '$1'",
            ),
            (
                "select $1 from t, @c",
                "002028",
                "42601",
                "ambiguous column name '$1'",
            ),
            (
                "select metadata$filename from @c a, @c b",
                "002028",
                "42601",
                "ambiguous column name 'METADATA$FILENAME'",
            ),
            (
                "select $1:a from @j, lateral flatten(input => $1:b) f",
                "002028",
                "42601",
                "ambiguous column name '$1'",
            ),
        ],
    );
}

#[test]
fn names_that_no_source_has_fail() {
    let f = recorded();
    check_errors(
        &f,
        &[
            (
                "select a from @c",
                "000904",
                "42000",
                "line 1 at position 7\ninvalid identifier 'A'",
            ),
            (
                "select x.a from @c x",
                "000904",
                "42000",
                "position 7\ninvalid identifier 'X.A'",
            ),
            (
                "select t.$1 from @c",
                "000904",
                "42000",
                "position 7\ninvalid identifier 'T.$1'",
            ),
            (
                "select a.$1:a from @j a join @j b using (\"$1\")",
                "002004",
                "42601",
                "Invalid identifier $1",
            ),
            (
                "select $4097 from @c",
                "001431",
                "42601",
                "column '$4097' does not exist",
            ),
            (
                "select $99999999999 from @c",
                "000904",
                "42000",
                "invalid identifier '$99999999999'",
            ),
            (
                "select $999999999999999999999 from @c",
                "000904",
                "42000",
                "invalid identifier '$999999999999999999999'",
            ),
            (
                "select $0 from @c",
                "000904",
                "42000",
                "position 7\ninvalid identifier '$0'",
            ),
            (
                "select $3 from (select $1, $2 from @c)",
                "000904",
                "42000",
                "position 7\ninvalid identifier '$3'",
            ),
            (
                "select metadata$nope from @c",
                "000904",
                "42000",
                "position 7\ninvalid identifier 'METADATA$NOPE'",
            ),
        ],
    );
}

#[test]
fn arguments_and_objects_that_do_not_exist_fail() {
    let f = recorded();
    let json_columns = "JSON file format can produce one and only one column";
    check_errors(
        &f,
        &[
            ("select $2 from @j", "002019", "0A000", json_columns),
            (
                "select $1 from @c (foo => 'x')",
                "000002",
                "0A000",
                "Unsupported feature 'TABLE'.",
            ),
            (
                "select $1 from @c (file_format => (type = csv skip_header = 1))",
                "001003",
                "42000",
                "syntax error",
            ),
            (
                "select $1 from @c (file_format => nope)",
                "002003",
                "02000",
                "File format 'nope' does not exist or not authorized.",
            ),
            (
                "select $1 from @c (file_format => 'NOPE')",
                "002003",
                "02000",
                "File format 'NOPE' does not exist or not authorized.",
            ),
            (
                "select $1 from @nope",
                "002003",
                "02000",
                "Stage 'DB.PUBLIC.NOPE' does not exist",
            ),
            (
                "select $1 from @c (pattern => '(')",
                "091003",
                "22000",
                "Failure using stage area. Cause: [Invalid regular expression pattern '('.]",
            ),
        ],
    );
    let e = f.error("select $2::int from @c/a.csv");
    assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100038", "22018"));
    assert_eq!(e.message, "Numeric value 'one' is not recognized");
}

#[test]
fn a_header_is_not_for_queries_and_spaces_are_trimmed() {
    let f = recorded();
    f.run("create file format h type = csv parse_header = true");
    f.run("create file format tq type = csv trim_space = true field_optionally_enclosed_by = '\"'");
    f.run("create file format tb type = csv trim_space = true skip_blank_lines = true");
    let content = "a, b \n 1 , x y \n   \n\" q \",z\n";
    f.put("PUT file:///s.csv @c/s", "s.csv", content);
    let refused = "Invalid file format \"PARSE_HEADER\" is only allowed for CSV INFER_SCHEMA and \
                   MATCH_BY_COLUMN_NAME";
    for select in [
        "select $1 from @c/s",
        "select $1 from @c/nofile",
        "select count(*) from @c/s",
    ] {
        let sql = format!("{select} (file_format => h)");
        check_errors(&f, &[(&sql, "002005", "42601", refused)]);
    }
    check(
        &f,
        &[
            (
                "select $1, $2, metadata$file_row_number n from @c/s (file_format => tq) order by n",
                "a|b|1 1|x y|2 NULL|NULL|3  q |z|4",
            ),
            (
                "select $1, $2, metadata$file_row_number n from @c/s (file_format => tb) order by n",
                "a|b|1 1|x y|2 \" q \"|z|4",
            ),
        ],
    );
}

/// Recorded on 2026-12-26.
#[test]
fn arguments_can_be_binds_and_variables() {
    let f = recorded();
    for sql in [
        "set p = '.*a[.]csv'",
        "set fmt = 'db.public.fc'",
        "set n = 5",
        "set bad = 'not a name'",
        "set tab = 't'",
    ] {
        f.run(sql);
    }
    check(
        &f,
        &[
            ("select $1 from @c (pattern => $p)", "1 2"),
            (
                "select $1 from @c (pattern => $P, file_format => $fmt)",
                "2",
            ),
            // A value that isn't a string is ignored, and the last one counts.
            ("select $1 from @c/a.csv (pattern => $n)", "1 2"),
            ("select $1 from @c/a.csv (file_format => $n)", "1 2"),
            ("select $1 from @c/a.csv (pattern => 5)", "1 2"),
            ("select $1 from @c/a.csv (pattern => null)", "1 2"),
            ("select $1 from @c/a.csv (pattern => -5)", "1 2"),
            ("select $1 from @c/a.csv (pattern => true)", "1 2"),
            ("select $1 from @c/a.csv (file_format => null)", "1 2"),
            ("select $1 from @c/a.csv (file_format => 5)", "1 2"),
            (
                "select $1 from @c/a.csv (pattern => 'x', pattern => '.*')",
                "1 2",
            ),
            (
                "select $1 from @c/a.csv (pattern => '.*', pattern => 'x')",
                "",
            ),
            (
                "select $1 from @c/a.csv (file_format => fj, file_format => fc)",
                "2",
            ),
            (
                "select $1 from @c/a.csv (file_format => identifier($fmt))",
                "2",
            ),
            ("select count(*) from identifier($tab)", "2"),
        ],
    );
    check_errors(
        &f,
        &[
            (
                "select $1 from @c (pattern => $unset)",
                "002211",
                "02000",
                "Session variable '$UNSET' does not exist",
            ),
            (
                "select $1 from @c (file_format => $bad)",
                "002003",
                "02000",
                "File format '\"NOT A NAME\"' does not exist or not authorized",
            ),
            (
                "select * from identifier($n)",
                "000904",
                "42000",
                "position 25\ninvalid identifier '$N'",
            ),
        ],
    );
    let bind = |value: Option<&str>, bind_type: &str| crate::Bind::new(bind_type, value);
    let bound = |sql: &str, values: Vec<crate::Bind>| {
        let binds = (1..).zip(values).collect();
        f.svc.execute_with_binds(&f.token, sql, &binds)
    };
    let sql = "select $1 from @c (file_format => ?, pattern => ?) where $1 = ?";
    let values = ["fc", ".*[.]csv", "2"].map(|v| bind(Some(v), "TEXT"));
    assert_eq!(
        bound(sql, values.to_vec()).unwrap().rows,
        [[Value::Text("2".into())]]
    );
    for value in [bind(None, "TEXT"), bind(Some("5"), "FIXED")] {
        let e = bound("select $1 from @c (pattern => ?)", vec![value]).unwrap_err();
        assert_eq!(e.error.code, "002320");
    }
}

/// Recorded on 2026-12-26.
#[test]
fn a_named_format_can_have_other_options() {
    let f = recorded();
    f.run("create file format bar type = csv field_delimiter = '|'");
    f.run("create file format h type = csv parse_header = true");
    f.run("create table two (a varchar, b varchar)");
    f.put("PUT file:///p.csv @c/p", "p.csv", "h,i\n1|x,y\n");
    let copy =
        |options: &str| format!("copy into two from @c/p file_format = ({options}) force = true");
    f.run(&copy("format_name = bar skip_header = 1"));
    f.run(&copy("format_name = bar type = csv skip_header = 1"));
    f.run(&copy(
        "field_delimiter = ',' skip_header = 1 format_name = bar",
    ));
    check(&f, &[("select a, b from two", "1|x,y 1|x,y 1|x|y")]);
    let of_type = |option: &str, ty: &str| {
        format!("SQL compilation error:\nOption {option} is not valid for file format type {ty}.")
    };
    for (options, code, message) in [
        (
            "type = json format_name = bar skip_header = 1",
            "002135",
            of_type("SKIP_HEADER", "JSON"),
        ),
        (
            "format_name = bar type = json",
            "002135",
            of_type("RECORD_DELIMITER", "JSON"),
        ),
        (
            "format_name = bar strip_outer_array = true",
            "002135",
            of_type("STRIP_OUTER_ARRAY", "CSV"),
        ),
        (
            "format_name = bar nope = true",
            "001006",
            "SQL compilation error:\ninvalid parameter 'NOPE'".into(),
        ),
        (
            "format_name = bar format_name = fc",
            "002308",
            "SQL compilation error: conflicting values file format parameter 'FORMAT_NAME'".into(),
        ),
        (
            "format_name = nope skip_header = 1",
            "002003",
            "SQL compilation error:\nFile format".into(),
        ),
    ] {
        let e = f.error(&copy(options));
        assert_eq!(e.code, code, "{options}: {}", e.message);
        assert!(e.message.starts_with(&message), "{options}: {}", e.message);
    }
    // Also for a stage, and in an unload.
    f.run("create stage c2 file_format = (format_name = bar skip_header = 1)");
    f.put("PUT file:///p.csv @c2", "p.csv", "h,i\n1|x,y\n");
    check(&f, &[("select $1, $2 from @c2", "1|x,y")]);
    f.run(
        "copy into @c/u.csv from (select 1 a, 2 b) \
         file_format = (format_name = bar compression = none) single = true header = true",
    );
    check(&f, &[("select $1 from @c/u.csv", "1|2 A|B")]);
}

/// Recorded on 2026-12-26, with files of these very bytes.
#[test]
fn blank_lines_are_records_but_for_a_lone_one() {
    let f = recorded();
    f.run("create table one (a varchar)");
    f.run("create table two (a varchar, b varchar)");
    let file = |name: &str, content: &str| {
        f.put(&format!("PUT file:///{name} @c/{name}"), name, content);
    };
    let loaded = |table: &str, name: &str, options: &str| {
        let sql = format!("copy into {table} from @c/{name} {options} force = true");
        f.texts(&sql)[0][1..4].join("|")
    };
    for (name, content, records) in [
        ("p1", "\n", 0),
        ("p2", "\n\n", 2),
        ("p3", "\r\n", 1),
        ("p7", "", 0),
    ] {
        file(name, content);
        let expected = format!("LOADED|{records}|{records}");
        assert_eq!(loaded("one", name, ""), expected, "{name}");
        let rows = f.texts(&format!("select $1 from @c/{name}")).len();
        assert_eq!(rows, records, "{name}");
    }
    assert_eq!(loaded("two", "p1", ""), "LOADED|0|0");
    for options in [
        "file_format = (skip_blank_lines = true)",
        "file_format = (skip_header = 1)",
        "file_format = (parse_header = true) match_by_column_name = case_insensitive",
    ] {
        assert_eq!(loaded("two", "p1", options), "LOADED|0|0", "{options}");
    }
    file("p6", "h,i\n\n");
    assert_eq!(
        loaded("one", "p6", "file_format = (skip_header = 1)"),
        "LOADED|1|1"
    );
    // A blank first line has the wrong number of fields, not too few.
    file("p5", "\n1,a\n");
    for name in ["p2", "p5"] {
        let e = f.error(&format!("copy into two from @c/{name}"));
        assert_eq!(e.code, "100080", "{}", e.message);
        let place = "line 2, character 1\n  Row 1 starts at line 1, column \"TWO\"[\"A\":1]";
        assert!(e.message.contains(place), "{}", e.message);
    }
}

#[test]
fn a_file_that_cannot_be_read_names_the_place() {
    let f = recorded();
    f.put("PUT file:///q.csv @c/bad", "q.csv", "\"a\"x,b\nc,d\n");
    f.put("PUT file:///o.csv @c/bad", "o.csv", "a,\"b\n");
    for (sql, code, message) in [
        (
            "select $1, $2 from @c/bad/q.csv (file_format => 'fq')",
            "100065",
            "Found character 'x' instead of field delimiter ','\n  File 'bad/q.csv', line 1, \
             character 4\n  Row 1, column \"TRANSIENT_STAGE_TABLE\"[\"$1\":1]",
        ),
        (
            "select $1 from @c/bad/q.csv (file_format => 'fq')",
            "100066",
            "Found character 'x' instead of record delimiter '\\n'\n  File 'bad/q.csv', line 1, \
             character 4\n  Row 1, column \"TRANSIENT_STAGE_TABLE\"[\"$1\":1]",
        ),
        (
            "select count(*) from @c/bad/o.csv (file_format => 'fq')",
            "100014",
            "matching enclosing character '\"' not found before end of file\n  File 'bad/o.csv', \
             line 1, character 3\n  Row 1, column \"TRANSIENT_STAGE_TABLE\"[2]",
        ),
        (
            "select $1 from @c/a.csv (file_format => 'fz')",
            "100079",
            "Invalid data encountered during decompression for file: 'a.csv',compression type \
             used: 'GZIP', cause: 'data error'",
        ),
        (
            "select $1 from @c/a.csv (file_format => 'fj')",
            "100069",
            "Error parsing JSON: unknown keyword \"one\"\n  File 'a.csv', line 1, character 6\n  \
             Row 1, column $1",
        ),
        (
            "select 1 from @c/bad/q.csv (file_format => 'fj')",
            "100069",
            "Error parsing JSON: unknown keyword \"x\"\n  File 'bad/q.csv', line 1, character 5\n  \
             Row 1, column ",
        ),
    ] {
        let e = f.error(sql);
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            (code, message),
            "{sql}"
        );
    }
}

#[test]
fn describing_a_query_reads_no_file() {
    let f = recorded();
    f.put("PUT file:///o.csv @c/bad", "o.csv", "a,\"b\n");
    let sql = "select $1, metadata$file_row_number from @c/bad (file_format => 'fq')";
    assert_eq!(f.error(sql).code, "100014");
    let out = f.svc.describe(&f.token, sql, &BTreeMap::new()).unwrap();
    let names: Vec<&str> = out.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["$1", "METADATA$FILE_ROW_NUMBER"]);
    assert_eq!(out.rows.len(), 0);
}

#[test]
fn an_order_by_place_never_sorts_by_another_column() {
    let f = recorded();
    // Snowflake sorts by the source's column here (recorded): -1, -2.
    let sql = "select -a as a from (select $1::int as a from @c/a.csv) order by $1";
    let e = f.error(sql);
    assert_eq!(e.code, "SNOWMOCK-0001");
    assert!(!e.message.contains(char::is_control), "{:?}", e.message);
}

#[test]
fn a_changed_table_has_only_its_own_columns() {
    let f = recorded();
    for sql in [
        "delete from t where $3 = 1 and id in (select $1 from @c)",
        "update t set name = 'n' || $3 where id in (select $1 from @c)",
        "merge into t using (select $1 as a, $2 as b from @c) s on t.id = s.a \
         when matched and t.$3 = 1 then update set name = s.b",
    ] {
        let e = f.error(sql);
        assert_eq!(e.code, "000904", "{sql}: {}", e.message);
    }
    check(&f, &[("select * from t", "1|tone 2|ttwo")]);
    f.run("update t set name = $2 || '!' where id in (select $1 from @c where $2 = 'one')");
    check(&f, &[("select * from t", "1|tone! 2|ttwo")]);
}

#[test]
fn staged_files_are_unloaded_by_a_query() {
    let f = recorded();
    let csv = "FILE_FORMAT = (TYPE = CSV COMPRESSION = NONE) SINGLE = TRUE";
    f.run(&format!(
        "COPY INTO @c/out/b.csv FROM (SELECT $2, $1::INT + 1, METADATA$FILENAME FROM @c/a.csv) {csv}"
    ));
    check(
        &f,
        &[(
            "select $1, $2, $3 from @c/out/b.csv",
            "one|2|a.csv two|3|a.csv",
        )],
    );
    f.run(&format!(
        "COPY INTO @c/out/c.csv FROM (SELECT t.$1 FROM @c/a.csv (FILE_FORMAT => 'fc') t \
         WHERE t.$2 = 'two') {csv}"
    ));
    check(&f, &[("select $1 from @c/out/c.csv", "2")]);
    f.run(&format!(
        "COPY INTO @c/out/h.csv FROM (SELECT $1, $2 FROM @c/a.csv) {csv} HEADER = TRUE"
    ));
    check(
        &f,
        &[("select $1, $2 from @c/out/h.csv", "$1|$2 1|one 2|two")],
    );
    let e = f.error(&format!(
        "COPY INTO @c/out/d.csv FROM (SELECT * FROM @c/a.csv) {csv}"
    ));
    assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("001080", "42601"));
}

#[test]
fn a_listed_file_that_is_gone_is_an_error_never_fewer_rows() {
    let f = Fixture::new();
    f.put("PUT file:///x @s/r", "a.csv", "1\n");
    f.put("PUT file:///x @s/r", "b.csv", "2\n");
    let files = f.svc.stages.list("named").unwrap();
    let gone = files
        .iter()
        .find(|file| file.key.contains("a.csv"))
        .unwrap();
    f.svc.stages.remove_bytes(&gone.key).unwrap();
    assert_eq!(f.error("select $1 from @s/r").code, "091016");
    assert_eq!(f.svc.stage_read(&gone.key).unwrap_err().code, "091016");
}

#[test]
fn a_file_removed_after_it_was_listed_is_listed_again() {
    let f = Fixture::new();
    f.put("PUT file:///x @s/r", "a.csv", "1\n");
    f.put("PUT file:///x @s/r", "b.csv", "2\n");
    let selected = |files: Vec<snowmock_storage::stage::StagedFile>| {
        let shown = |file: snowmock_storage::stage::StagedFile| super::super::Selected {
            shown: file.key.clone(),
            file,
        };
        files.into_iter().map(shown).collect::<Vec<_>>()
    };
    let before = f.svc.stages.list("named").unwrap();
    f.svc.stages.remove(&before[0].key).unwrap();
    // The first listing is the one from before the REMOVE.
    let mut listings = vec![before.clone()];
    let read = super::super::read_listed(&f.svc.stages, || {
        let files = listings.pop();
        Ok(selected(match files {
            Some(files) => files,
            None => f.svc.stages.list("named")?,
        }))
    })
    .unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].0.file.key, before[1].key);
}
