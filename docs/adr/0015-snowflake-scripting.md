# ADR 0015: Snowflake Scripting is an interpreter in the service

Status: accepted (2026-12-26)

## Context

`EXECUTE IMMEDIATE`, `BEGIN … END` and `CALL` fail with `SNOWMOCK-0001`, and procedures can only be created (#660). Migration tools, macros and tests of data pipelines send them.

A block isn't a statement for the engine. It is a small program: variables, conditions, loops, cursors, handlers for errors, and SQL statements in between, of which each has its own query id and its own effect on the session and on an open transaction. All of those statements work in snowmock already when a client sends them one at a time.

What Snowflake does was recorded on 2026-12-26. The parts that shape the design:

- **The result.** A block gives one row with one column named `anonymous block`, a `CALL` one named after the procedure. Without a `RETURN` it is a `VARCHAR` NULL: a `SELECT` in a block returns nothing to the client. `RETURN TABLE(rs)` gives the rows and columns of the result set.
- **Two kinds of names.** In an expression of the script (`x + 1`, `IF (x > 1)`, `RETURN x`) a bare name is a variable. In a SQL statement a variable is `:x`, and a bare name that is a column stays the column.
- **Types.** An assignment converts to the variable's type (`'7'` into an `INT`; `1.26` into a `NUMBER(3,1)` is `1.3`). `LET n := 1` takes the type of the value's family: `1.55` assigned to it later is `2`.
- **Arguments of a procedure are cast** to the declared types (`1.6` is `2` for an `INT`), and so is what it returns. This is unlike a [function in SQL](../internals/sql-functions.md), which is a macro.
- **When what is checked.** The syntax of the whole block is checked before anything runs, also by `CREATE PROCEDURE`. A name is not: a procedure that returns an unknown variable is created, and its call is `000904`.
- **Errors.** A failed statement raises `STATEMENT_ERROR`, a failed expression `EXPRESSION_ERROR`. Uncaught, the error keeps the code and SQLSTATE of its cause and says where it was: `Uncaught exception of type 'STATEMENT_ERROR' on line 1 at position 6 : Division by zero`.
- **Transactions.** A block opens none: with autocommit, the statements before a failure stay. A transaction that a block or a procedure opens has to end in it (`090232`, and it is rolled back).

## Decision

### 1. The parser goes into `snowmock-sql`, the interpreter into `snowmock-service`

`snowmock-sql` gets a module `scripting` that turns text into a tree. It knows no catalog, like the rest of that crate. The interpreter needs what only the service has: the session, its transaction and variables, the results that were kept, and the path every statement takes. `exec` learns nothing of scripts.

No new crate: the tree is of use to the service alone, and an interpreter outside the service would need the service's insides behind a trait with one implementation.

### 2. A parser of our own for the blocks, sqlparser for what is in them

sqlparser 0.64 reads part of the language: `BEGIN … EXCEPTION … END`, Snowflake's `DECLARE`, `IF`, `CASE`, `WHILE`, `RAISE`, `RETURN` and `CALL`. It has no `LET`, assignment with `:=`, `FOR`, `LOOP`, `REPEAT`, `BREAK`, `CONTINUE`, `OPEN`, `FETCH` and `CLOSE`, and it throws away the text of the statements in a block. snowmock needs that text: `compile` takes stages, generic DDL, `GRANT`, `SHOW` and `COPY` from it, and the names of result columns.

So the block is read from sqlparser's *tokens*, as the generic DDL is. The parser knows the keywords that shape a block and cuts the rest into two sorts of leaves:

- a **statement**, kept as its text with its line and position. It ends at the `;` outside brackets, and in a `CASE … END` expression no keyword counts;
- an **expression**, parsed by sqlparser.

At the start of a statement `BEGIN` followed by `;`, `TRANSACTION`, `WORK` or `NAME`, or by nothing, is the transaction's. Any other `BEGIN`, `DECLARE`, `EXECUTE IMMEDIATE`, `CALL` and `WITH … AS PROCEDURE` are scripts. `compile` gives a new `Compiled::Script`. Leaves are checked for syntax when the block is read, so that a syntax error in the last line stops the first, as on Snowflake (`001003`).

Waiting for sqlparser to have the rest, or adding it there first, was the alternative. It would still drop the texts, and the parts that exist would have to be used with care for what they accept beyond Snowflake.

### 3. Every statement of a script takes the ordinary path

The interpreter hands each statement's text to the function that runs a client's statement (`Service::statement`), with the session that is locked already. The statement gets its own query id and goes into the history, so `LAST_QUERY_ID()` and `RESULT_SCAN` work, and transactions, temporary tables, views and functions need nothing new.

A large statement takes a turn in the lane for those (`gate.rs`). A script takes none for itself, whatever its length: its statements each take their own. Otherwise a script would wait for the turn that it holds.

### 4. Variables are typed values, and reach SQL as binds

- A scope is a map from a canonical name to a type and a `Value`. Scopes nest with the blocks; an inner one hides, and a name declared twice in one is `092210`.
- In a statement, `:x` is a bind by name. `bind` puts literals into the tree today, so a value can't change the structure of a statement. The literal gets a cast to the variable's type, since `1` would be a `NUMBER(1,0)`.
- `IDENTIFIER(:x)` and `EXECUTE IMMEDIATE :q USING (a, b)` use what exists for binds from drivers. `USING` takes variables only, and their values reach the statement as text (`SELECT ?` with an `INT` is a `VARCHAR`), both as recorded.
- `INTO :a, :b` is taken off a `SELECT` before it is compiled. No row makes the variables NULL, more than one is `092219`.
- In an expression, a bare name is replaced by the value if it is a variable; else it is `000904`. A subquery in an expression is SQL again, where a variable needs its colon.
- An expression is evaluated by the engine as `SELECT <expression>`, as `SET` does. That costs a plan each time, so comparisons, `AND`, `OR`, `NOT`, `||` of texts, and `+`, `-` and `*` of whole numbers are computed in the interpreter when all operands are variables or constants of these types. Everything else takes the engine, so that there is one place for Snowflake's rules. A test runs both ways over the same expressions and compares value and type.

### 5. A result set is rows in memory, a cursor a result set with a place

`RESULTSET` holds the result of a statement that ran when it was assigned, as `RESULT_SCAN` keeps results now. A cursor runs its query at `OPEN`, with the values that the variables have then. `FETCH` moves on, and gives NULLs after the last row. `FOR r IN c` opens, walks and closes; `r.a` is a value of the row. `RETURN TABLE(rs)` hands the result over with its columns.

An `ASYNC` job, `AWAIT` and `CANCEL` are `SNOWMOCK-0001`. Running them one after the other would hide the mistakes that they invite.

### 6. Control flow is a walk over the tree

Running a node gives `Next`, `Break(label)`, `Continue(label)` or `Return(value)`, or an error. Nothing is compiled.

An exception is an error with the name of its kind, its number, SQLSTATE and message. `EXCEPTION` handlers match by name, then `OTHER`, and what no handler takes goes to the block around it. `WHEN … CONTINUE THEN` goes on with the statement after the one that failed. `SQLCODE`, `SQLERRM` and `SQLSTATE` are variables in the handler; `RAISE;` goes on with the same error. An error of snowmock itself (`SNOWMOCK-…`) is **not** caught, not even by `WHEN OTHER`: a script would otherwise take the way that it has for a failure on Snowflake, and end well with a wrong result. The same holds for a session that is gone.

### 7. `CALL` binds arguments, makes a scope, and runs the body

- Overloads, defaults and named arguments are those of functions (`function_calls.rs`), with casts to the declared types.
- The body is parsed at each call. `CREATE PROCEDURE … LANGUAGE SQL` parses it too and stores nothing for a syntax error.
- Unqualified names are looked for in the procedure's schema. In a procedure with owner's rights, `USE` and `SET` are `090236` and a session variable is `090244`; one with caller's rights sees and changes the session.
- `RETURNS TABLE (…)` gives the declared names and types, `RETURNS TABLE ()` those of the result set. `SELECT … FROM TABLE(p())` works for both.
- Procedures in Python, Java, JavaScript and Scala stay `SNOWMOCK-0001`.
- Privileges aren't checked, as nowhere else ([grants](../internals/grants.md)), so owner's and caller's rights differ only in what is above.

### 8. Transactions

The recorder of [ADR 0013](0013-transactions-undo-without-isolation.md) sits below the statements, so a block needs no code for its own. The interpreter notes whether a transaction was open when a block of the client or a procedure started. One that was opened inside and is still open at the end is rolled back, and the script fails with `090232`. A procedure called inside an open transaction writes in it: a `ROLLBACK` after the call takes its rows back. A `COMMIT` in such a procedure fails with `090232` too, and nothing is committed (both recorded).

### 9. Limits

- Calls of procedures inside each other end with `090235`. Recorded from inside another procedure: one that calls itself 15 times works, and 16 times doesn't. Whether the outermost counts has to be recorded before step 6.
- A script stops after 1,000,000 steps with `SNOWMOCK-0001`. Snowflake has a timeout instead (`STATEMENT_TIMEOUT_IN_SECONDS`), which would make a test with an endless loop hang for two days here.
- Blocks nest 100 deep, and the interpreter runs on a stack of its own.

### 10. What the drivers see

- One result per script, with the query id of the script. The statements in it aren't results of their own, so nothing changes in the protocol.
- `describe` (a prepared script) runs nothing. It gives one `VARCHAR` column. What Snowflake sends isn't recorded.
- The `statementTypeId` of a block and of a `CALL` isn't recorded, since the SQL API doesn't show it (a driver recording of 2026-12-30 has `0x9000` for a block). A fixture of a driver's traffic is needed before step 2 is done: drivers choose by it what `execute` returns.
- The Python connector's `execute_string`, SnowSQL and the Snowflake CLI cut a text at each `;` themselves, which is why people wrap blocks in `$$`. Both forms arrive as one statement.

## Steps

Each is a PR of its own that leaves nothing half done: what a step doesn't have is `SNOWMOCK-0001` when the block is read, before any statement of it runs.

1. **`EXECUTE IMMEDIATE` of one statement**: a string, `$session_variable`, a bind. The text takes the statement's place before anything else reads it, so the answer, its query id and its kind are those of the inner statement: one entry in the history, as recorded. No interpreter. `USING` belongs to step 2, since only a script can have it (`002041` elsewhere, also with session variables).
2. **Blocks**: the parser for the whole language; `DECLARE`, `LET`, assignment, `RETURN`, `IF`, `CASE`, statements with `:x`, `SELECT … INTO`, `SQLROWCOUNT`, `SQLFOUND`, `SQLNOTFOUND`, the shape of the result, the rule for open transactions.
3. **Exceptions**: declared ones, the built-in kinds, `RAISE`, uncaught errors with their place.
4. **Loops**: `FOR` over numbers, `WHILE`, `REPEAT`, `LOOP`, labels, the limit on steps, the short way for simple expressions.
5. **`RESULTSET` and cursors**, `FOR` over both, `RETURN TABLE(…)`.
6. **`CALL`** of procedures in SQL: arguments, casts, scopes, `INTO`, owner's and caller's rights, recursion, `TABLE(p())`.

7. **Functions whose body is a block** (`CREATE FUNCTION … AS 'BEGIN … END'`). They take a value for each row and have casts, as a `CALL` has, so they are no macro. Until then such a function can be created and its call is refused.

A step that can go wrong without an error is 3: until it is there, a block with `EXCEPTION` is refused as a whole.

## Consequences

- Statements in a script behave exactly as they do alone, with all known differences of snowmock and no new ones.
- A script is slow compared with Snowflake only where it plans thousands of expressions. A loop of 10,000 `INSERT`s takes as long as a client that sends them.
- The session stays locked while a script runs, as for any statement.
- `SNOWMOCK-…` errors that can't be caught are a difference on purpose: a script that would go on in Snowflake stops here and says why.
- When sqlparser reads more of the language, only the parser in `scripting` changes.

## Not recorded yet

`statementTypeId`s and `describe`; whether `WHEN … CONTINUE THEN` works for every kind of statement; what `SHOW` in a block sets; binds that a driver sends with a block; the texts of errors that go through several procedures; `SQLID`; `GET_DDL` of a procedure; the exact text of `000904` in a block with several lines.
