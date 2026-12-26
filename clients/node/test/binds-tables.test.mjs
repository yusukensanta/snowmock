import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { connect, destroy, query } from "./helpers.mjs";

// Bind variables in statements over tables (#68): how drivers usually write.
describe("binds in INSERT and SELECT", () => {
  let conn;
  beforeAll(async () => {
    conn = await connect();
    await query(conn, "create or replace database e2e_binds");
    await query(conn, "create table people (id int not null, name varchar(60), score number(5,1), active boolean)");
  });
  afterAll(async () => {
    await query(conn, "drop database if exists e2e_binds");
    await destroy(conn);
  });

  it("inserts one row from scalar binds", async () => {
    const res = await query(conn, "insert into people values (?, ?, ?, ?)", [1, "Ada", 9.5, true]);
    expect(res.rows).toEqual([{ "number of rows inserted": 1 }]);
  });

  it("stores text exactly, even when it looks like SQL", async () => {
    const evil = "x'); drop table people; --";
    await query(conn, "insert into people (id, name) values (?, ?)", [2, evil]);
    const { rows } = await query(conn, "select name from people where id = ?", [2]);
    expect(rows).toEqual([{ NAME: evil }]);
  });

  it("bulk-inserts with array binding", async () => {
    // An array of rows makes the driver send one array of values per column.
    const res = await query(conn, "insert into people (id, name, score) values (?, ?, ?)", [
      [3, "Grace", 7.25],
      [4, "Linus", null],
      [5, null, 3],
    ]);
    expect(res.rows).toEqual([{ "number of rows inserted": 3 }]);
    const { rows } = await query(conn, "select id, name, score from people where id >= :1 order by id", [3]);
    expect(rows).toEqual([
      { ID: 3, NAME: "Grace", SCORE: 7.3 },
      { ID: 4, NAME: "Linus", SCORE: null },
      { ID: 5, NAME: null, SCORE: 3 },
    ]);
  });

  it("uploads large array binds to a stage", async () => {
    // From CLIENT_STAGE_ARRAY_BINDING_THRESHOLD cells on, 65280 as the server
    // reports it at login, the driver uploads binds instead of sending them
    // (#91). It falls back to inline binds when the upload fails, so the
    // staged files show which way they went.
    await query(conn, "create table bulk (id int, name varchar)");
    const rows = Array.from({ length: 65280 / 2 + 1 }, (_, i) => [i, i % 3 ? `n${i}, "x"` : null]);
    const res = await query(conn, "insert into bulk (id, name) values (?, ?)", rows);
    expect(res.rows).toEqual([{ "number of rows inserted": rows.length }]);
    const { rows: files } = await query(conn, "list @SYSTEM$BIND");
    expect(files.length).toBeGreaterThan(0);
    const { rows: read } = await query(conn, "select id, name from bulk order by id");
    expect(read.map((r) => [r.ID, r.NAME])).toEqual(rows);
  });

  it("reports a missing bind", async () => {
    const err = await query(conn, "select * from people where id = ? and name = ?", [1]).catch((e) => e);
    expect(err.code).toBe("002049");
  });
});
