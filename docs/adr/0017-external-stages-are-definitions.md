# ADR 0017: An external stage is a definition, and its secrets are never kept

Status: accepted (2026-12-27)

## Context

Terraform and setup scripts create stages with a `URL`, often with `CREDENTIALS` or `ENCRYPTION`. snowmock stored them as any property. Reads of such a stage were refused, but the statement kept what it was given: `ENCRYPTION = (MASTER_KEY = …)` was in the catalog in clear, `DESCRIBE STAGE` showed it, and the server's debug log had the whole statement.

An emulator that reached cloud storage would need real keys and a network. A local directory that stands for a bucket is possible, but nobody has asked for it.

## Decision

- `CREATE STAGE` and `ALTER STAGE` keep the definition of an external stage and check its `URL` and `STORAGE_INTEGRATION` as recorded on Snowflake. `LIST`, `GET`, `PUT`, `REMOVE`, `COPY`, queries and unloads are `SNOWMOCK-0001`. There is no mapping to local files.
- The values in `CREDENTIALS = (…)` and `ENCRYPTION = (…)`, but for the encryption `TYPE`, are masked in the text of a statement before anything reads it (`snowmock_sql::redact`). So the catalog, the history of loads, errors, `SHOW`, `DESCRIBE` and `GET_DDL` never see them.

## Passwords and keys in the text of a program (added 2026-12-28, #1180)

The text that a task, a pipe, an alert, a procedure or a function keeps is masked in one more place: **a literal after a secret key (`is_secret`) is masked only inside a `CREATE`/`ALTER` `USER`, `SECRET` or `INTEGRATION` statement in kept text; data stays as written.**

- Such a statement stores `********` when it runs, whatever it is given, so what the task or procedure does stays the same. Only the text that shows it changes.
- The same literal anywhere else is data, which masking would turn into another answer: `UPDATE t SET password = 'x'`, `WHERE api_key = 'x'`, a string that a function returns, a `COMMENT`, a comment, a value given as a variable. Of a value put together with `||`, or by a function such as `concat('…', v)`, every string is masked, and the rest stays (#1400).
- In SQL, a string is read as statements only where it runs: the body after `AS`, `EXECUTE IMMEDIATE '…'`, and, in a text with an `EXECUTE IMMEDIATE` of a variable or another expression, a string given to a variable (`SET`, `LET`, `:=`, `DEFAULT`). In such a text every such string is masked, also one that is only returned. A body in another language is not read as code: each of its strings is read on its own, strings that only blanks, `+` and brackets part as one, so that a statement ends where its string does. Where a string begins depends on comments and on patterns, so it is read in several ways and what any of them finds is masked. A value that spans two strings stays. snowmock runs no such body and no task, so only their text changes.
- A value that is none is left: `NULL`, `TRUE`, `FALSE`, a dotted name and `WEBHOOK_SECRET`, which names an object. `x'…'` is masked as a whole.
- This differs from Snowflake, which keeps the text as written: `GET_DDL` of a task, a procedure and a function, `SHOW TASKS`, `DESCRIBE PROCEDURE` and `QUERY_HISTORY` all showed the value (recorded 2026-12-28). Snowflake needs the value to run the statement and guards the text with its access control; snowmock checks no credential, so keeping it would only leave a real secret in a file.

## Passwords and keys among the clauses of any object (added 2026-12-30, #1400)

In a statement about a generic object (`CREATE`, `ALTER`, `DROP`, `DESCRIBE`, `SHOW`), the value of a secret key (`is_secret`) is masked in the text of the statement before anything reads it (`clauses.rs`), like the clauses of a stage. The key can be a property, stand in the list of one (`REST_AUTHENTICATION = (… OAUTH_CLIENT_SECRET = '…')`), in quotes or behind a word that is no clause, and have `=>`, `:=` or nothing for its `=`. All that belongs to the value goes, as in `abc-1` or `'a' || 'b'`.

- The clauses end where a query, a condition or a body begins (`AS`; `WHEN` of a task; `IF (` and `THEN` of an alert; `(SELECT`). What is compared there is data. The names in `TAG (…)`, `SET TAG` and `PARTITION (…)` are no keys.
- The clauses of a policy stand behind its body, which can compare an argument named `token`. A clause begins where a word follows a whole value with no operator between them, which no expression has.
- A type with columns or expressions can have names that look like keys (`INDEX user_token (…)`, `v:token`), so there a bracket or a `:` behind a name is no assignment. Of what a table or a view has in brackets only the list of a property is read: the rest is columns and expressions, as in `CHECK (token = 'x')`. `SECRETS = ('api_key' = my_secret)` names an object and stays.
- In the list of `HEADERS` of an external function and `WEBHOOK_HEADERS` of a notification integration, the names are free. The value of `Authorization` and `Proxy-Authorization` is masked, and that of any name with `token`, `key`, `secret`, `password` or `credential` in it. `'Bearer SNOWFLAKE_WEBHOOK_SECRET'` stays: it only says where the secret goes.
- Masking can make a wrong statement right: a string that doesn't end has an end then, and `PASSWORD = ?` has a value. Such a statement stays refused (`refused_as_written`), with the code of its own error and a text without the value.
- Not masked, since they read as something else: a value without quotes behind a key without `=` (`PASSWORD abc`), what follows a comma (`PASSWORD = 'a', 'b'`), and a key that another mark than those above follows (`PASSWORD -> 'a'`). None is a statement that Snowflake takes.
- What v0.22.0 and earlier stored is masked when the data directory is opened. They wrote a string back with its quotes no longer doubled, so where that shows, a text can be read in more than one way: what either reading finds is masked, up to where a query begins. A policy is read in one way only, and nothing is masked in it when something else than another clause stands behind the value, so that its body stays. The list of a property is read for every type but `USER`: a name such as `(token = 5)` is stored in the same form.

## Where a statement's text is kept, and what happens there

| Place | What happens |
| --- | --- |
| The service, before a statement is compiled (also each statement of a block, a procedure, a task or `EXECUTE IMMEDIATE`) | Masked in `CREATE STAGE`, `ALTER STAGE` and `COPY INTO` |
| Text kept for later: the body of a procedure or a function, the statement of a task, an alert or a pipe, a `SET` or `LET` of such a statement | Masked the same way, and as under *Passwords and keys* above, so `GET_DDL` shows the mask |
| A statement about a generic object: its properties, its definition and the text of a view | The value of a secret key among its clauses is masked, as under *Passwords and keys among the clauses* above |
| The server's debug log of a request | Every `CREDENTIALS` and `ENCRYPTION` list is masked, wherever it stands, and so is the value after a key that is masked before storage (`PASSWORD`, `…SECRET`, `…_TOKEN`, …: `is_secret`) (`redact_for_log`). The libraries `sqlparser` and `datafusion`, whose debug lines repeat the text and the plans of statements, are at `warn` at most unless `--log` names them (`log_filter`) |
| Query history | Keeps results, not statement texts |

## Consequences

- A statement's text is changed only among the clauses of a stage, of `COPY INTO` and of a generic object, and in the text of a program as described above, so that data that looks like such a clause stays as written. A text that reaches a stage's statement another way, such as one put together with `||`, is masked when it runs, but the parts are kept as written.
- Snowflake masks these values in its query history; what it keeps in the body of a procedure isn't recorded.
- v0.5.0 to v0.18.0 masked `CREDENTIALS` of a stage but kept `ENCRYPTION`, its `MASTER_KEY` in clear: in `metadata.sqlite3`, table `objects`, column `properties` of the stage (a dropped or cloned stage too). Statement text was kept too, with any key or credential in it: in the column `definition` (a task, a pipe, a procedure, a function), and in the properties `snowmock.body` (the body of a procedure or a function), `snowmock.text` (a view's statement) and a task's `WHEN`. Query history kept no statement text. From v0.6.0 the server's debug log had every statement.
- Opening such a data directory masks every property and the definition of every object, not those of certain kinds only, and rewrites the file (`VACUUM`), so that no freed page holds them. What happens when that fails is below. Logs, copies and backups made before are beyond reach: if a real key was given to v0.18.0 or an older version, rotate it.
- On purpose, snowmock's own `query` line shows each statement's text with its literals: it records what a client sends. It finds a secret by the key written right before it (`key = value`, also `:=` and `=>`). Logged as written: a key that `is_secret` doesn't name, a secret written as plain data (`INSERT … VALUES`, a positional argument, a JSON `"password": …`), a declaration with its type in between (`password VARCHAR := …`), and all but the first word of a value that is an expression (`||`, a function call).
- A data directory whose objects can't be rewritten is not served: the server fails with `SNOWMOCK-0004` rather than show the values. When only the freed pages can't be cleared (`VACUUM`), no object shows them, so it logs a warning, serves, and tries again at the next start. A row whose properties can't be read has its definition masked and keeps its properties.
- v0.20.0 wrote the definition of a routine or an alert with a body in quotes without doubling the quotes in it. The body of a routine is replaced there as a whole. In an alert whose action begins with `ALTER`, `CREATE`, `EXECUTE`, `BEGIN` or `DECLARE`, `KEY = '…'` of such a statement is masked up to the next quote, also in a string that is only data there (not one joined with `||`); another action holds data and stays. snowmock fires no alert, so only its text changes. In a routine whose text could not be read the same is done to the whole definition.
- v0.20.0 and older versions kept the passwords and keys of such statements in the text of tasks, pipes, alerts, procedures and functions, in `metadata.sqlite3` (column `definition`, property `snowmock.body`). Opening the directory masks them too, dropped objects included. Logs, copies and backups made before keep them: replace a real one. v0.20.0 also logged one written in a `"…"` string of another language.
- A pipe or a task keeps the mask instead of the secret, so it can't use it. snowmock runs neither against cloud storage.
- A procedure that creates a stage keeps the mask in its body, so a `CALL` of it after the upgrade creates the stage with `********` for a key. In a procedure, function, task or pipe every `CREDENTIALS = (key = …)` is masked, also one in a string that is only data; a value that is put together when it runs (`'…' || key || '…'`) stays as written.
- Only what was given as `CREDENTIALS` or `ENCRYPTION` of a stage statement is masked: a key written as plain data (a string in a function's body, a task's `WHEN`, a stage's `COMMENT`) stays.
