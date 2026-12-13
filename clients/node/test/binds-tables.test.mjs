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

  it("binds inline above the driver's stage threshold", async () => {
    // Above CLIENT_STAGE_ARRAY_BINDING_THRESHOLD cells (the driver's own
    // default is 100000) the driver uploads binds to a stage instead, unless
    // the server reports a higher threshold (#86).
    const driverDefault = 100000;
    await query(conn, "create table bulk (id int, name varchar)");
    const rows = Array.from({ length: driverDefault / 2 + 1 }, (_, i) => [i, `n${i}`]);
    const res = await query(conn, "insert into bulk (id, name) values (?, ?)", rows);
    expect(res.rows).toEqual([{ "number of rows inserted": rows.length }]);
    // The stage path creates this before uploading (and falls back to inline
    // binds when the upload fails), so its absence shows binds went inline.
    const { rows: stages } = await query(conn, "show stages like 'SYSTEM$BIND'");
    expect(stages).toEqual([]);
    const { rows: counted } = await query(conn, "select count(*) n, max(id) m from bulk");
    expect(counted).toEqual([{ N: rows.length, M: rows.length - 1 }]);
  });

  it("reports a missing bind", async () => {
    const err = await query(conn, "select * from people where id = ? and name = ?", [1]).catch((e) => e);
    expect(err.code).toBe("002049");
  });
});
