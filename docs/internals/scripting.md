# Snowflake Scripting (fidelity L2 for `EXECUTE IMMEDIATE`)

The design is [ADR 0015](../adr/0015-snowflake-scripting.md), which lands in steps (#660). So far: `EXECUTE IMMEDIATE` of one statement. The answers behind every rule here were recorded on Snowflake on 2026-12-26; most run again in `crates/service/tests/recorded_scripting.rs`.

## How Snowflake does it

**`EXECUTE IMMEDIATE` runs a text as if it had been sent.** The answer has the rows, columns and error of the inner statement, and an error's place is one in the inner text. The history gets one entry, not two, also when the text is another `EXECUTE IMMEDIATE`. What the statement changes in the session (`SET`, `USE`, `BEGIN`) stays.

**The text is a string, a session variable or a bind, and no expression.** `'select ' || '1'`, a function's result or a number is a syntax error (`001003`), whose place is always line 1, position 0. Outside a script that leaves these forms:

- `'…'` and `$$…$$`, also in brackets;
- `$name`. A variable that is NULL is said not to exist (`002211`);
- `(SELECT …)`: the query itself, not a text that it computes. `(SELECT 'select 8')` gives the text `select 8`.

**Binds** are those of the request, in every text: `?` is number 1 again in the inner one.

**`USING` belongs to scripts.** Outside one, names after it are `002041`, and constants and session variables a syntax error.

An empty text, or one of comments only, is `000900`. A variable that runs itself is `001796`.

Reference: [EXECUTE IMMEDIATE](https://docs.snowflake.com/en/sql-reference/sql/execute-immediate).

## How snowmock does it

`Service::run` replaces the statement by its text before anything else looks at it (`service/src/immediate.rs`; the forms are read by `sql/src/execute_immediate.rs`). So the length that decides about a [turn for large statements](statement-limits.md), `IDENTIFIER(?)`, the kind of the statement and the query id are those of the inner statement, and no other code knows of `EXECUTE IMMEDIATE`.

## Differences

- **Blocks, `CALL`, `USING` in a script and `EXECUTE IMMEDIATE FROM` are `SNOWMOCK-0001`** (#660).
- **`PUT` and `GET` in the text** are `SNOWMOCK-0001`. A driver transfers the files itself when it sees such a statement, and it doesn't see this one. What Snowflake answers outside a script isn't recorded; inside one it is `090236`.
- **Texts inside each other** end after 100 with Snowflake's `001796`. Its own limit isn't recorded.
- The syntax errors of the inner statement are snowmock's own, as everywhere.
- Not recorded, because the SQL API doesn't show it: the `statementTypeId` (snowmock sends the inner statement's), `describe` (the inner statement's columns), and what a driver's bind that is NULL gives (snowmock: `092238`, as in a script).

## Try it

```sql
execute immediate 'create table t (a int)';
set q = 'select count(*) from t';
execute immediate $q;
```
