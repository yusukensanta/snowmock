# bulk

Many small answers in one go: functions, operators, casts, formats and aggregates over
a column of each type. The answers, and the test that runs them again, are in
`crates/service/tests/recorded_bulk/`.

Everything runs in the account, so any client will do. In a schema of your own, with
any X-Small warehouse:

1. the statements of `crates/service/tests/recorded_bulk/setup.sql`, which make the table `b`;
2. `procedures.sql`, which makes the procedure `ANSWER`;
3. `calls.sql`, which fills the table `calls` and says how many there are of each group;
4. `CALL ANSWER(1, 500)`, and so on. A call takes about 0.1 seconds. Several ranges can
   run at once, from a block with `ASYNC (CALL ANSWER(...))` and `AWAIT ALL`: the 18,000
   took six minutes and about 0.1 credits that way. A call whose client gave up can be
   sent again, since answered lines are skipped;
5. the lines: `call || ' => ' || answer` of `calls` and `answers` by `n`. Cut the place
   of an error (`error line 1 at position 7` becomes `error line`) and the last `[...]` of a
   type. `LISTAGG`, `COMPRESS` and `BASE64_ENCODE` bring them through a client that
   limits its output.

Only functions named in `calls.sql` are called, none with a `$` in its name: many of those
change the account. The statements of `ddl.txt` were put together and run in the same way
(a block that runs each and keeps `SQLCODE`, `SQLSTATE` and `SQLERRM`); they are in that file.
