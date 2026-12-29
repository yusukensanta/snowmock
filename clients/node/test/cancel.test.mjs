import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { connect, destroy, query } from "./helpers.mjs";

// `statement.cancel()` on a running statement (#1068).
describe("cancel", () => {
  let conn;
  beforeAll(async () => {
    conn = await connect();
  });
  afterAll(async () => {
    await destroy(conn);
  });

  it("stops the statement with Snowflake's error", async () => {
    // A join of a million rows with a million: it does not end by itself.
    const rows = "(select seq8() s from table(generator(rowcount => 1000000)))";
    let statement;
    let ended = false;
    const run = new Promise((ok) => {
      statement = conn.execute({
        sqlText: `select sum(x.s + y.s) from ${rows} x cross join ${rows} y`,
        complete: (err) => {
          ended = true;
          ok(err);
        },
      });
    });
    // The server may not have the statement yet when the first cancel arrives.
    while (!ended) {
      await new Promise((ok) => statement.cancel(ok));
    }
    const err = await run;
    expect([err.code, err.sqlState]).toEqual(["000604", "57014"]);
    const { rows: after } = await query(conn, "select 1 as one");
    expect(after).toEqual([{ ONE: 1 }]);
  });

  // With `asyncExec` the request is answered before the statement ends (#1201).
  const sent = (sqlText) =>
    new Promise((ok, fail) => {
      conn.execute({
        sqlText,
        asyncExec: true,
        complete: (err, stmt) => (err ? fail(err) : ok(stmt.getQueryId())),
      });
    });

  it("gives the result of an asynchronous statement by its id", async () => {
    const id = await sent("select 2 as two");
    const statement = await conn.getResultsFromQueryId({ queryId: id });
    const rows = await new Promise((ok, fail) => {
      const found = [];
      statement
        .streamRows()
        .on("data", (row) => found.push(row))
        .on("error", fail)
        .on("end", () => ok(found));
    });
    expect(rows).toEqual([{ TWO: 2 }]);
  });

  it("finds an asynchronous statement running", async () => {
    const rows = "(select seq8() s from table(generator(rowcount => 1000000)))";
    const id = await sent(`select sum(x.s + y.s) from ${rows} x cross join ${rows} y`);
    expect(conn.isStillRunning(await conn.getQueryStatus(id))).toBe(true);
    const other = await connect();
    await query(other, `select system$cancel_query('${id}')`);
    await destroy(other);
    let status;
    do {
      status = await conn.getQueryStatus(id);
    } while (conn.isStillRunning(status));
    expect(status).toBe("FAILED_WITH_ERROR");
  });
});
