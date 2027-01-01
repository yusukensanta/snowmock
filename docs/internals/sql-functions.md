# Functions written in SQL (fidelity L2)

Calls of the scalar and table functions that `CREATE FUNCTION … AS '<expression or query>'` made. The statements behind every rule here were recorded on Snowflake on 2026-12-26 (#659); most of them run again in `crates/service/tests/it/recorded_functions.rs`.

## How Snowflake does it

**A call is replaced by the body, almost as text.** Snowflake compiles the statement with the body in place of the call. What looks like a call with typed arguments and a typed result is closer to a macro:

- **The result has the type that the body has at that place**, not the declared one, and isn't rounded or cut to it. For `f(a INT) RETURNS INT AS 'a / 2'`, `f(3)` is `1.500000`, a `NUMBER(7,6)`.
- **An argument of the parameter's own type stays as it is**, also if its precision or length is larger: `f(1.6)` for `f(a INT) … AS 'a + 1'` is `2.6`, and a `VARCHAR(3)` parameter takes and keeps `'abcdef'`. Only a `NUMBER` with fewer digits after the point than the parameter gets that scale (`1` is `1.0` for a `NUMBER(4,1)`). A time or timestamp gets the parameter's scale.
- **An argument of another type is cast**, if an implicit conversion exists: `'2.7'` becomes `3` for an `INT`, `1.6::FLOAT` becomes `2`. Fewer exist than for casts: no `BOOLEAN` or `DATE` for a number, no `VARCHAR` for a `BINARY` or a `VARIANT` (`001044`). A `TIME` for a timestamp is `001010`.
- **`STRICT` (`RETURNS NULL ON NULL INPUT`) and `NOT NULL` change nothing** for a body in SQL: `f(NULL, 1)` runs the body.
- **An aggregate or window function in the body belongs to the query around the call.** `f() … AS 'count(*)'` counts the rows of that query.
- An argument that has another value each time (`UUID_STRING()`, `RANDOM()`) has one value per row in the whole body, however often the body reads it. Inside a query of the body it has a new one for each of that query's rows.

**Names.**

- A parameter wins over a column of the same name wherever the name stands alone, also in `GROUP BY`. `t.a` is the column, and so is the name in a join's `USING (a)`.
- The body finds a parameter by its name in upper case, also when it was declared as `"a"`. A named argument is matched by the name as declared.
- Tables and functions in the body are looked for in the function's own schema. They are looked up at each call: a replaced function or table counts from then on.
- In the body `CURRENT_DATABASE()` and `CURRENT_SCHEMA()` are the function's, and `CURRENT_SCHEMAS()` is the caller's (recorded 2026-12-26). For a call in a view that is the view's search path on Snowflake, and the session's here.
- One of Snowflake's own functions wins over an unqualified name: `abs(-1)` is always Snowflake's, `my_schema.abs(-1)` can be another.
- A parameter can't be the name of a date part, as in `DATEADD(p, 1, d)` (`002150`).
- `$name` in the body is the session variable at the time of the call. A bind variable is `002210`.

**Constants.** `GROUP BY f(1)` with a body that is the constant alone groups by a constant. In the body, a constant argument as a key of an `ORDER BY` or `GROUP BY` is the place of an item, and an error where there is none (`002024`, `000979`).

**Overloads.** Functions of one name differ by the types of their parameters, without lengths and scales. For one argument the parameter types have a fixed order for each argument type, recorded with every pair of types, for example for a `VARCHAR`: `VARCHAR`, `BOOLEAN`, `DATE`, `FLOAT`, `TIMESTAMP_LTZ`, `_NTZ`, `_TZ`, `NUMBER`, `TIME`. The whole table is `taken_for` in `function_calls.rs`. An overload that some call would fit as well as another can't be created (`000949`): two functions clash when, for some number of arguments that both take, the types are the same.

**When the function is created** the body is compiled with the declared types. It fails for a syntax error (`090203`), an unknown name (`000904`), table (`002003`) or function (`002139`), a call of itself, also through others (`090206`), and when its type isn't of the declared family (`090207`): `NUMBER(5,2)` takes any `NUMBER` and no `FLOAT`; for times and timestamps the scale counts too. So does a parameter without a default after one with (`000946`), a default with a query (`000947`) and a name that two parameters have (`090200`).

**A column's `DEFAULT`** gets the body when the table is created: `DEFAULT f(1)` is stored as `1 + 1`, and replacing the function changes nothing. `ALTER TABLE … ADD COLUMN` takes no such default (`002263`).

**Table functions** (`RETURNS TABLE (…)`), called as `TABLE(f(…))` or `LATERAL f(…)`, follow stricter rules:

- **The body's columns are cast to the declared types**, so `SELECT a / 3` in a `NUMBER(5,1)` column is `0.3`, and text that is too long for its column fails (`100078`). They have the declared names; the function's name is the alias when there is none.
- **An argument isn't converted at all.** It has to be of the parameter's type family and scale: `1` for a `NUMBER(4,1)`, `1.6` for an `INT`, `'2'` for a number and an untyped `NULL` are all `001044`. Names and defaults work as for scalar functions, but not named and positional arguments in one call (`000943`).
- An argument can read the tables before the call in the `FROM`. `JOIN TABLE(f(t.a))` needs no `ON`.
- The body has to be a query (`090209`) with as many columns as declared (`090212`), each of the declared family (`090210`). A name can't be declared twice (`090211`).
- A scalar and a table function can share a name with other argument types. An unknown one is `002142`, or `002143` with a schema in its name; a scalar function in `TABLE(…)` and a table function in an expression are unknown too.

**Wrong calls**: `001044` for argument types that no overload takes and for too few arguments, `000939` for too many, `000944` for names that no overload has, `000942` for a name given twice, `000953` for an argument without a name after one with.

References: [Tabular SQL UDFs](https://docs.snowflake.com/en/developer-guide/udf/sql/udf-sql-tabular-functions), [CREATE FUNCTION](https://docs.snowflake.com/en/sql-reference/sql/create-function), [Scalar SQL UDFs](https://docs.snowflake.com/en/developer-guide/udf/sql/udf-sql-scalar-functions), [Overloading](https://docs.snowflake.com/en/developer-guide/udf-stored-procedure-naming-conventions).

## How snowmock does it

1. **Create** (`generic.rs`, `catalog::routine`). The function is a [generic object](generic-objects.md). Beside what `SHOW` and `INFORMATION_SCHEMA` need, it keeps each parameter's name, full type and default (`snowmock.parameters`). `CatalogExec::check_function` then plans a call of it with NULLs of the declared types. It fails for the errors above only. Any other error can be snowmock's own, so the function is created and its call fails. So it is for a function that the registry lists as Snowflake's.
2. **Mark** (`snowmock-sql`, `calls.rs`). When a query is normalised, each call of a function that Snowflake doesn't have, and each one with a schema in its name, is marked. Marks that no function of the catalog answers to become `002139` again before the engine sees them.
3. **Replace** (`snowmock-service`, `function_calls.rs`), from the inside out, until no call is left:
   - The overloads that fit the number and names of the arguments are found, and defaults filled in.
   - The calls are taken part by part: those in CTEs and subqueries of a `FROM` first, then the SELECT list, then `HAVING`, `QUALIFY` and `ORDER BY`, which can name an item of the list. A column that a call computes has its real type by the time that another call reads it.
   - The statement is planned with a stand-in for each call (`snowmock_probe`, `exec/probe.rs`), and the types of the arguments are read off the plan. Nothing runs.
   - The overload is picked, the arguments get their casts, and the body takes the place of the call.
   This happens after [views](views-and-ctas.md) were put in, which name functions in their own schema, and before the tables are loaded, so a body's tables are found like the statement's.
4. **Keep names apart** (`Apart` in `calls.rs`). A body is an expression over its parameters, so without a query it has no other names. In a body with a query, every name gets a suffix, and each table is read through a subquery that renames its columns. So `f(a)` over a table with a column `a` can't be taken for the column `a` of a table in the body, nor can a name of the body be found in the statement around it.
5. **Table functions** become a subquery in the `FROM`, with the casts in its SELECT list, or around the body where that has a grouping, an order or the like. It is `LATERAL` if an argument has a column. The engine plans such a one only if the outer columns are in its `WHERE`; for a body without a table, `variant/lateral.rs` computes it on the row beside it.
6. **Defaults of columns** are replaced in the text of the default (`expand_default`), when the table is created.

A lambda (`FILTER`, `TRANSFORM`, `REDUCE`) can be in a body. An argument is never read as the lambda's variable, also where both have one name; a variable named like a *parameter* is read as the parameter (`filter(x, v -> v > 1)` in `f(x array, v int)` compares the argument), as Snowflake does (recorded 2026-12-28, #827). An argument with a new value each time (`UUID_STRING()`) that a lambda reads is `SNOWMOCK-0001`; Snowflake refuses it too.

## Differences

- **What `CREATE FUNCTION` and `CREATE PROCEDURE` take** (`routine_words.rs`, #1716, recorded 2027-01-01). Before `AS`, in this order: `COPY GRANTS`, `RETURNS`, `[NOT] NULL`, `LANGUAGE`, the handling of `NULL` arguments, volatility, `MEMOIZABLE`, properties (a comma only between two), `EXECUTE AS`. Anything else is `001003`, a property that the routine doesn't have `001420`, a table's parameter `001009`, an unknown language `002072`, `EXECUTE AS` of a function `090243`. Up to v0.26.0 all of these ran. Still run, and fail on Snowflake: a Python function without `RUNTIME_VERSION` (`001480`), `MEMOIZABLE` on a procedure (`391866`), and a property of one code language written for another. `RETURNS INTERVAL DAY(9) TO SECOND(3)`, with precisions, is refused (`090203`) where Snowflake creates it.

- `CREATE TEMPORARY FUNCTION | PROCEDURE … LANGUAGE PYTHON`, which Snowpark's `udf.register` and `sproc.register` send, is `SNOWMOCK-0001`: it could only be called, which snowmock can't do. Permanent ones are stored as before.

- **Only SQL.** A call of a function in Python, Java, JavaScript or Scala is `SNOWMOCK-0001`. They can be created.
- **No privileges.** Nothing is checked in snowmock ([grants](grants.md)), so a call needs no `USAGE`. What Snowflake answers without it isn't recorded.
- **Several arguments and several overloads.** Where one overload takes one argument better and another overload another argument, Snowflake adds up costs that aren't known. Such a call is `SNOWMOCK-0001`; a cast of the arguments helps.
- **An argument with a new value each time that the body reads twice** (`f(UUID_STRING())` with `a || a`) is `SNOWMOCK-0001`: the engine would compute two values.
- **A body that is a block of Snowflake Scripting** (`BEGIN RETURN a + 1; END`) has [rules of its own](scripting.md).
- **A query in a body** can't have one of Snowflake's table functions other than `FLATTEN` and `SPLIT_TO_TABLE`, `SAMPLE`, `DUAL`, `DIRECTORY(@stage)`, a wildcard with options or as an argument, or a view of `INFORMATION_SCHEMA` (`SNOWMOCK-0001` when it is called). Sequences and staged files aren't supported in any body, nor is a constant argument as the place of an item in an `ORDER BY`.
- **A `SELECT DISTINCT` in a subquery of a body** is `SNOWMOCK-0001` when an argument is a column: the engine would give rows twice.
- **A scalar function whose body reads a table, called with a column** (`f(x)`, or `f($1)`, which names a column of the statement around the call, #1476) is refused: `002031` for a body without an aggregate, `SNOWMOCK-0001` for one with. Snowflake runs it for each row (recorded 2026-12-30). A table function takes such an argument.
- **`$n` in an argument, in a statement with a source whose columns snowmock doesn't know before the functions are put in** (a table function, an `INFORMATION_SCHEMA` view, `RESULT_SCAN`), is refused where the function's body would read it in a query whose own `FROM` may have an n-th column (also over staged files): `002031`, or `SNOWMOCK-0001` for a body with an aggregate. Snowflake answers (#1476). Up to v0.23.0 the body's table gave the value.
- **A correlated query** that Snowflake refuses (`002031`) can work here, and one that the engine can't plan fails with `SNOWMOCK-0001`.
- **A column's `DEFAULT`** takes functions with constants as arguments and an expression without calls of other functions as their body. The default is shown as the body is written, where Snowflake adds brackets (`1 + (10 * 2)`).
- A function that a version up to v0.14.13 stored has no types of its parameters: its call is `SNOWMOCK-0001` until it is created again.
- `090207` names a query with several columns `ROW` without their types. The place in an error's text is often not Snowflake's.
- A call inside more than 50 others, a statement with more than 1000 calls, and one that the bodies make larger by more than 20,000 expressions are `SNOWMOCK-0001`. Snowflake's limits aren't recorded.
- **A table function with columns of other tables as arguments** works if its body is one SELECT that uses them in its `WHERE` or its `SELECT` list, or has no table. With them next to a subquery in the `WHERE`, with `GROUP BY`, aggregates, `DISTINCT`, `ORDER BY`, `UNION` or `WITH`, it is `SNOWMOCK-0001`, as it is inside a subquery of an expression. With constants as arguments all of these work.
- `LEFT JOIN TABLE(f(t.a)) ON TRUE` works here and is `002031` on Snowflake. Two calls of one function without an alias are `SNOWMOCK-0001` instead of `002027`.
- A table function that calls itself can be created, and its call fails.
- `CREATE FUNCTION`, `CREATE PROCEDURE` and `CREATE EXTERNAL FUNCTION` with a `COLLATE` on an argument are `001003`, as on Snowflake (recorded 2026-12-30, #1328); only the first line of its message is given, and for the procedure of a `WITH … CALL` its position is that in the `CREATE` that snowmock makes of it. One behind a `DEFAULT` is taken, as on Snowflake. Up to v0.22.0 they were taken, and calling such a routine failed with `002040`. One that is stored stays: it fails the same way, `DROP` takes its signature as before, and its `GET_DDL` text is refused when run again.

## Try it

```sql
create table prices (item varchar, net number(10,2));
insert into prices values ('pen', 1.50), ('ink', 7);
create function gross(net number(10,2), rate number(4,3) default 0.081) returns number(12,2)
  as 'round(net * (1 + rate), 2)';
select item, gross(net), gross(net, rate => 0.026) from prices;
create function dearest() returns varchar as 'select max_by(item, net) from prices';
select gross(1.5), dearest();
```
