# Snowflake Scripting (fidelity L2)

The design is [ADR 0015](../adr/0015-snowflake-scripting.md), which lands in steps (#660). So far: `EXECUTE IMMEDIATE`, blocks, and procedures written in SQL. The answers behind every rule here were recorded on Snowflake on 2026-12-26; most run again in `crates/service/tests/it/recorded_scripting.rs`.

## How Snowflake does it

### `EXECUTE IMMEDIATE`

**It runs a text as if it had been sent.** The answer has the rows, columns and error of the inner statement, and an error's place is one in the inner text. The history gets one entry, not two, also when the text is another `EXECUTE IMMEDIATE`. What the statement changes in the session (`SET`, `USE`, `BEGIN`) stays.

**The text is a string, a session variable or a bind, and no expression.** `'select ' || '1'`, a function's result or a number is a syntax error (`001003`), whose place is always line 1, position 0. Outside a script that leaves these forms:

- `'…'` and `$$…$$`, also in brackets;
- `$name`. A variable that is NULL is said not to exist (`002211`);
- `(SELECT …)`: the query itself, not a text that it computes. `(SELECT 'select 8')` gives the text `select 8`.

**In a block** the text is any expression, `USING (a, b)` gives the values of variables for each `?`, and NULL or an empty text is `092238`. The values arrive as texts: `SELECT ?` with an `INT` is a `VARCHAR`. Outside a block, names after `USING` are `002041`, and constants and session variables a syntax error.

**Binds** are those of the request, in every text: `?` is number 1 again in the inner one.

An empty text, or one of comments or `;` only, is `000900`. A variable that runs itself is `001796`.

**No empty statement stands before another one** in a text that `EXECUTE IMMEDIATE` runs: `'; rollback'` is a syntax error (`001003`) at the word behind the `;`, and an empty link of the pipe operator, as in `'select 1 ->> ; rollback'`, one at its `;` (recorded 2027-01-01). The place counts the comments that the text begins with, except in a block's own `EXECUTE IMMEDIATE`, which counts from behind them. Empty statements behind the last one are taken. Up to v0.25.0 such a text ran, and got past what a block may not do with its caller's transaction ([#1618](https://github.com/yusukensanta/snowmock/issues/1618)).

### `EXECUTE IMMEDIATE FROM`

**It runs the statements of a staged file** in the session, one after another, and answers with the result of the last one. Recorded on 2026-12-26:

- All of the file is parsed first: with a syntax error no statement runs.
- `SET`, `USE` and temporary tables of the file stay in the session. A statement that fails ends the file, and those before it stay done.
- An error keeps its code and SQLSTATE and reads `Uncaught exception of type 'STATEMENT_ERROR' in file @S/dir/a.sql on line 2 at position 0: ` and then the message, where `S` is the stage's name. A syntax error and an empty file (`000900`) have no line.
- A file that isn't staged is `001501` (`02000`), a relative path at the top level `001503` (`42601`), a stage that doesn't exist `002003`.

Missing, `SNOWMOCK-0001`: `USING` and `DRY_RUN` (Snowflake renders such a file as a Jinja template), a block in the file, a file that runs another file, a user's or a table's stage, and a describe-only request. A syntax error has snowmock's wording, as for the statement sent by itself.

### Blocks

`[DECLARE …] BEGIN … END` gives one row with one column, `anonymous block`. A `SELECT` in it returns nothing to the client. Without a `RETURN` the value is a `VARCHAR` NULL.

- **Checked before anything runs**: the syntax of all of it (`001003`), names in expressions and after a colon (`000904`), session variables in expressions (`002211`), a name declared twice in one scope (`092210`), and the number of variables after `INTO` (`092216`). Tables, columns and values aren't. The branches of an `IF` or `CASE` have scopes of their own.
- **Types.** An assignment converts to the variable's type: `'7'` to `7` for an `INT`, `1.26` to `1.3` for a `NUMBER(3,1)`. A text that is too long is `100078`, not cut.
- **`LET x := …` without a type** takes it from the value: a whole number is a `NUMBER(38,0)`, one with decimals a `FLOAT`, and a text a `VARCHAR` without a limit. A query, NULL and a `VARIANT` tell no type (`092228`). `RETURN x` gives the first value with its own type though: `1.55` is a `NUMBER(3,2)`.
- **Names.** In an expression of the block a bare name is a variable. In a statement, and in a query within an expression, a variable is `:x`, and a bare name a column.
- **A condition is true if its value is written `true` or `1`.** `2`, `'yes'`, `'t'`, a date and NULL are false, without an error.
- **Loops.** `FOR i IN [REVERSE] a TO b` computes both bounds once. It starts at `a`, rounded, and runs while the number isn't above `b`; bounds that are no numbers are `092235`, which no handler takes. `i` is a `NUMBER(9,0)` of the loop alone, can't be assigned to (`092237`), and `RETURN i` gives a text. `WHILE (…)`, `REPEAT … UNTIL (…)` and `LOOP` are as elsewhere. `DO … END FOR` can be `LOOP … END LOOP`. `BREAK` (`EXIT`) and `CONTINUE` (`ITERATE`) take the label behind the end of a loop around them; without a loop they are `092208`, with an unknown label `092209`.
- **`RESULTSET`s** hold the answer of a statement, which runs when it is assigned: `r := (SELECT …)`, or DML, DDL, `SHOW` and `EXECUTE IMMEDIATE`. `RETURN TABLE(r)` gives its rows and columns to the client; `RETURN r` is `092227`, and one without a value `092212`.
- **`FOR v IN <array or object>`** takes any expression but a cursor or `RESULTSET` by its name: a variable, `[1,2]`, a call, a query in brackets. It is computed once, before the first round, and reads `v` as NULL. `v` is a `VARIANT` of the loop alone that can be assigned to. There is no `REVERSE`. Each element is read like this (recorded 2026-12-27):
  - A string, and a date, time, timestamp or binary value, is parsed as JSON: `'1'` is the number 1 and `'"a"'` is `a`. One that is no JSON, such as `a`, is `100069` when an expression reads `v`, so `x := v` in a loop over `SPLIT('a,b', ',')` fails. A blank one is NULL.
  - `RETURN v` and `OPEN c USING (v)` with nothing around the `v` pass such a value on as the text it is, also one that is no JSON.
  - SQL NULL and JSON `null` are SQL NULL; the string `'null'` is a JSON `null`.
  - Over an object there is one round for each key, and `v` is NULL in all of them.
  - `v` or `:v` works in an expression, in `OPEN c USING (v)` and as a target of `INTO`, but it isn't set for a statement: `SELECT :v INTO …`, a `RESULTSET`'s query, `CALL p(:v)` and `EXECUTE IMMEDIATE … USING (v)` are `002049`, and `CALL IDENTIFIER(:v)()` is `002129`. `LET w := v;` has no type (`092228`).
  - What is no array or object is `092234`: a NULL or a `VARIANT` that holds something else when the loop starts, and a number or a text before the block runs.
- **Cursors** run their query at `OPEN`, with the variables after `USING` as texts for each `?`; a variable in the query itself has no value there (`002049`). `FETCH` gives the next row, and NULLs after the last. One that isn't open is `092201`, one that is open already `092215`.
- **Each has one place for its rows.** `FOR r IN c` goes on from it, opens a cursor that is closed, and leaves it open behind the last row, so a second loop over the same `RESULTSET` finds nothing. A cursor for a `RESULTSET` shares its place. `r.a` is a value of the row that the cursor is at, in expressions only: `:r.a` is a syntax error. An unknown column is `100183`, when it is read.
- **`SELECT … INTO`** takes one row; more are `092219`, and none makes the variables NULL.
- **`SQLROWCOUNT`, `SQLFOUND`, `SQLNOTFOUND`** tell what the last `INSERT`, `UPDATE`, `DELETE`, `MERGE` or `COPY INTO` did. Any other statement makes them NULL; an assignment doesn't. They are texts: `LET x := SQLROWCOUNT` is a `VARCHAR`.
- **Errors** say where they were, and keep code and SQLSTATE: `Uncaught exception of type 'STATEMENT_ERROR' on line 1 at position 6 : Division by zero`. One in an expression, or in the conversion to a variable, is an `EXPRESSION_ERROR`.
- **Exceptions.** `e EXCEPTION (-20001, 'text')` declares one, with a number from -20998 to -20001 (else `092207`) and the SQLSTATE `P0001`; without the brackets it is -20000 and has no text. It is another one than an `e` of a block around it. `RAISE e` raises it, and `RAISE;` in a handler the error that the handler has, with its first place.
- **Handlers** are tried in order; `OTHER` has to be the last (`092203`). An error that none takes, one in the `DECLARE` part, and one in a handler go to the block around. In a handler `SQLCODE`, `SQLERRM` and `SQLSTATE` tell about the error; outside one `SQLCODE` is NULL and the others are unknown.
- **`WHEN … CONTINUE THEN`** goes on after the innermost statement that failed, also if that is in a block inside, and after the whole `IF`, `CASE` or loop if a condition of it failed.
- **A handler can't read a variable that a `LET` made** in its block: Snowflake fails with an internal error (`000603`).
- **Transactions.** With autocommit the statements before a failure stay. A transaction has to end in the block that opened it: else it is rolled back, and `090232` replaces any other error. Only `BEGIN TRANSACTION` and `START TRANSACTION` open one in a block. A block that runs in the transaction of another writes in it, and can't end it (`090232`).

### Procedures

`CALL p(…)` runs the body, a block, with the arguments as its first variables, and gives what it returns in one column named after the procedure.

- **The name** of a `CALL` can be `db..p`, which is `db.PUBLIC.p`, or `IDENTIFIER(…)` with a text, a `?`, a session variable or, in a block, `:x` (recorded 2026-12-27). A variable that is NULL is `002139` with the variable's name as the function's, one that holds a number `000002`, an empty one `000904`.
- **`WITH <name> AS PROCEDURE …, … CALL`** makes procedures for one statement, in a block too (recorded 2026-12-27). Only they can be called by it, by their names alone; of two with one name the first is taken. They have the caller's rights, so `EXECUTE AS OWNER` is `090274`, and column names behind the name are `090275`. Their defaults aren't used: an argument that is left out is `000938`, one too many `000939`. Queries in the same `WITH` can be read by the arguments of the `CALL`, not by the bodies.
- **Arguments are cast** to the declared types, unlike those of a [function in SQL](sql-functions.md): `1.6` is `2` for an `INT`. A text keeps its length, whatever is declared. In a block they are SQL, where a variable needs its colon. Overloads, defaults and names work as for functions; names and places together in one call are `000943`. With `STRICT`, a NULL argument is `100072`.
- **What it returns** is converted to the declared type too. `RETURNS TABLE (…)` gives the declared names and types to columns of the same number and families (`092230` for others), `RETURNS TABLE ()` those of the statement. Returning a value instead of a table, or the other way round, is `092225`, and a table procedure without a `RETURN` `092222`. `CALL … INTO :x` takes the value; at the top level it is `001138`.
- **`SELECT … FROM TABLE(p(…))`** works for one with declared columns.
- **With its owner's rights**, which is the default, a procedure's names are looked for in its own schema, and what it calls has these rights too. `USE`, `SET` and `ALTER SESSION` are `090236` there, and reading a session variable is `090244`. **With its caller's rights** (`EXECUTE AS CALLER`) it has the caller's schema and variables, and can change them.
- **An error** in it is an error of the `CALL` in the block around it, with one more `Uncaught exception of type …` for each level.
- **Procedures and blocks can be 17 deep in each other**; one more is `090235`.
- `CREATE PROCEDURE` checks the syntax of the body, not its names.

### Functions

`CREATE FUNCTION … AS 'BEGIN … END'` makes a function whose body is a block. A query can call it anywhere, and it runs for each row.

- **Arguments and result are cast** to the declared types, as those of a procedure; one in SQL is a macro and casts nothing.
- **It has less of the language**: no statement of SQL (`602000`), no query and no call of the user's own functions in an expression (`602003`), no cursor or `RESULTSET`, and it can't return a table, `VARIANT`, `ARRAY` or `OBJECT` (`602001`). `CREATE FUNCTION` checks that; an aggregate only fails when it is called.
- **Another function in SQL can't call it** (`000002`), a view can.
- An unknown name in the block fails the statement that calls it, also one without rows.
- With `STRICT`, a NULL argument gives NULL.
- A date, time or binary in a `VARIANT` argument is a string there, with the digits that a client sees: a timestamp has three after its point.

References: [CALL](https://docs.snowflake.com/en/sql-reference/sql/call), [Stored procedures in SQL](https://docs.snowflake.com/en/developer-guide/stored-procedure/stored-procedures-snowflake-scripting), [EXECUTE IMMEDIATE](https://docs.snowflake.com/en/sql-reference/sql/execute-immediate), [Snowflake Scripting](https://docs.snowflake.com/en/developer-guide/snowflake-scripting/index).

## How snowmock does it

1. **A text takes the place of its statement** in `Service::run_in`, before anything else looks at it (`service/src/immediate.rs`; the forms are read by `sql/src/execute_immediate.rs`). So the length that decides about a [turn for large statements](statement-limits.md), `IDENTIFIER(?)`, the kind of the statement and the query id are those of the inner statement.
2. **The block is read into a tree** (`sql/src/script.rs`) from its tokens. A statement or expression in it stays a text, with a `?` and blanks for each variable, so that places stay right. Each is parsed once to check its syntax.
3. **The tree is checked, then walked** (`service/src/scripting.rs`). A statement goes through `Service::run_in`, as one of the client does, so it has its own query id and place in the history. An expression is run as a `SELECT` that isn't kept. One of variables, whole numbers, strings, comparisons, `AND`, `OR`, `NOT`, `IS NULL`, `+`, `-`, `*` and `||` is computed in place if its variables have types that this knows (`scripting/simple.rs`); a test compares that with the engine.
4. **An error is raised** as a value with its kind, place, code and text, and becomes a client's error only when no handler took it.
5. **Variables are binds with a type** (`Bind::typed`): the value is put into the parsed statement as a literal with a cast. DDL and `SHOW` take no binds, so there the value is written into the text, quoted.

6. **A `CALL`** (`service/src/scripting/procedure.rs`) computes its arguments with one `SELECT`, picks the overload as for a function, and runs the body. For the time of a call with owner's rights the session has the procedure's database and schema. For `TABLE(p(…))` the procedure runs first, and its answer is read like that of a `RESULT_SCAN`.

7. **A call of a function whose body is a block** (`service/src/scripting/function.rs`) becomes a call of an engine function that has the whole function as a text, with the settings of the session. The engine hands the arguments of a batch of rows back to the service, and the block runs for each row, in a small service of its own: the engine of the statement is waiting meanwhile.

## Differences

- **A `WITH` that declares a procedure in front of a `SELECT`** runs on Snowflake, which ignores the procedure; here it is a syntax error.
- **Not recorded for `FOR` over an array or object**: a sparse array, what an assignment to a `v` that couldn't be read does (it can be read afterwards here), a `TIMESTAMP` element with another output format than the default, and `:v` in a statement that has no place for binds, such as `CREATE` (`002049` here).
- **In a function**, wrong names fail when it is called, also a parameter that `DECLARE` has again; Snowflake refuses that one when it is created. A session variable in its block is `SNOWMOCK-0001`, and so are the functions that read the session's roles or its transaction (`CURRENT_AVAILABLE_ROLES`, `CURRENT_TRANSACTION`). The texts of `602000` and `602003` show the statement or expression as it is written. An expression that needs the engine costs milliseconds for each row. A value in a `VARIANT` argument is written in the session's output format; what Snowflake does with another than the default isn't recorded. A call with `RANDOM()` in its block, or another function of that kind, is `SNOWMOCK-0001` where it would be computed twice.
- **Missing, `SNOWMOCK-0001` before anything runs**: a row as a value (`x || r`), `ASYNC`, `AWAIT`, and `EXECUTE IMMEDIATE FROM` inside a block.
- **Procedures in Python, Java, JavaScript and Scala**, and Snowflake's own (`CALL SYSTEM$…`), are `SNOWMOCK-0001` or a syntax error. So is `TABLE(p(…))` with a `?` as an argument. A variable of a block there, in a statement, is `001155`, as on Snowflake (recorded 2026-12-27); in a query inside an expression it is `SNOWMOCK-0001`, and a procedure named by `IDENTIFIER(:n)` or `IDENTIFIER($n)` isn't checked (neither recorded). in a `RESULTSET`'s query the position in that error can be one less than Snowflake's. A session variable works here.
- **`CREATE PROCEDURE` checks only the shape of the body**: its blocks, branches and loops. Snowflake checks its statements and expressions too. Here a statement that snowmock can't read may be one that Snowflake can, so the call fails instead.
- **What only the call refuses**, with `SNOWMOCK-0001`: `EXECUTE AS RESTRICTED CALLER`, a return type that snowmock doesn't have (`GEOGRAPHY`, `VECTOR`, `ARRAY(INT)`), a procedure declared in a block.
- `CALL IDENTIFIER('a b')()` and `IDENTIFIER('')` are `001003` here and `000904` on Snowflake. A bare name in the brackets is a syntax error on both, at another place.
- **Not recorded**: what `CALL db..p()` answers for a procedure that exists. That the name is `db.PUBLIC.p` is from the error for one that doesn't.
- **A procedure that an earlier version stored** runs with the rights of its owner, whatever it was created with: that version didn't keep `EXECUTE AS`. Create it again.
- A procedure that returns a `VARCHAR` gives a text; on Snowflake `RETURN SQLROWCOUNT` and `RETURN (SELECT COUNT(*) …)` keep the type of a number.
- Privileges aren't checked, as nowhere else ([grants](grants.md)).
- **No handler takes a `SNOWMOCK-…` error**, not even `OTHER`: the block would otherwise go on as if Snowflake had failed.
- Reading a `LET` variable in a handler of its block is `SNOWMOCK-0001`, before the block runs.
- A statement in a block that snowmock doesn't have fails the block before it runs, also in a branch that wouldn't be taken.
- **A transaction inside another one's block** (`BEGIN TRANSACTION` in a block that runs in an open transaction) is independent on Snowflake and `SNOWMOCK-0001` here.
- **Unknown functions in an expression** fail when it runs, not before.
- `SQLROWCOUNT` after an `INSERT OVERWRITE` is `SNOWMOCK-0001`; Snowflake counts the rows that were replaced too.
- `USING` with a timestamp with a time zone, and in DDL a variable of the types `BINARY`, `TIMESTAMP_LTZ` and `TIMESTAMP_TZ`, or any date or time outside a query, are `SNOWMOCK-0001`.
- **A variable as the `DEFAULT` of a column** is `SNOWMOCK-0001`. Snowflake makes the table with the text `:d` as its default: an `INSERT` that leaves the column out fails (`002049`), and one into a column that isn't text fails even with a value (`100038`, recorded 2026-12-27).
- `CURRENT_DATE` and `CURRENT_TIMESTAMP` without brackets work in an expression; on Snowflake they are taken for variables (`000904`).
- `FROM TABLE(:name)` with a variable that holds no name fails as on Snowflake in a statement (`002003`, `000002` for a whole number, `000904` for an empty text; recorded 2026-12-27). In a query inside an expression it is `SNOWMOCK-0001`.
- The value of a `VARIANT` variable is its JSON, so a date in it is a string.
- **`PUT` and `GET` in a text** are `SNOWMOCK-0001`. A driver transfers the files itself when it sees such a statement, and it doesn't see this one. What Snowflake answers outside a block isn't recorded; in one it is `090236`, as here.
- `CONTINUE` in a `REPEAT` whose condition isn't met is an internal error on Snowflake (`000603`) and works here.
- **A variable without a type that starts with a row's value**: `LET y := r.a + 1` is a `NUMBER(38,0)` whatever `r.a` is, and `COALESCE(r.a, 0)` too, as on Snowflake: the other values give the type, and with none (`COALESCE(r.a, r.b)`) it is `092228`. With a date in `r.a`, `r.a + 1` is a date here; on Snowflake it can only be returned, and fails elsewhere (`100038`).
- `RESULTSET`s and cursors that a `LET` made can't be read in a handler of their block either.
- **`BREAK` or `CONTINUE` in a handler with `CONTINUE`** that leaves a loop around the handler is an internal error on Snowflake (`000603`) and `SNOWMOCK-0001` here, before the block runs.
- `FOR … IN REVERSE` with a bound that isn't whole is `SNOWMOCK-0001`; it isn't recorded.
- **Limits**: a block stops after 1,000,000 steps with `SNOWMOCK-0001`, where Snowflake has only a time (`STATEMENT_TIMEOUT_IN_SECONDS`, two days if nothing is set, which snowmock [applies too](cancel.md)); texts inside each other end after 100 with Snowflake's `001796`; blocks and branches written in each other after 100, with `SNOWMOCK-0001`. Snowflake's limits aren't recorded.
- Syntax errors name one place, where Snowflake can name several, and those of a statement in a block are snowmock's own, as everywhere.
- **Not recorded**, because the SQL API doesn't show it: the `statementTypeId` of a text that is one statement (snowmock sends that statement's) and of a `CALL` (a `SELECT`'s; a block in `EXECUTE IMMEDIATE` has `0x9000`, recorded with a driver, and one without it is sent the same, which isn't recorded), `describe` (the inner statement's columns; one `VARCHAR` for a block), a driver's bind that is NULL as a text (snowmock: `092238`), and a driver's binds for a block (`092240` here, as for a `?` that has none).

## Try it

```sql
create procedure add_up(n int) returns int language sql as
  'begin let s int := 0; for i in 1 to n do s := s + i; end for; return s; end';
call add_up(4);

create table t (a int);
begin
  let n int := 2;
  insert into t values (:n), (:n + 1);
  if (sqlrowcount = 2) then
    select sum(a) into :n from t;
  end if;
  return n * 10;
exception
  when statement_error then
    return 'failed: ' || sqlerrm;
end;
```
