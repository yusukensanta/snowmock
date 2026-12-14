import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { connect, destroy, query } from "./helpers.mjs";

describe("connection lifecycle", () => {
  it("connects, runs SELECT 1 and closes", async () => {
    const conn = await connect();
    expect(conn.isUp()).toBe(true);
    const { rows, statement } = await query(conn, "SELECT 1");
    expect(rows).toEqual([{ 1: 1 }]);
    expect(statement.getQueryId()).toMatch(/^[0-9a-f-]{36}$/);
    await destroy(conn);
    expect(conn.isUp()).toBe(false);
  });

  it("applies the context requested at login", async () => {
    // Snowflake ignores a requested database or schema that does not exist,
    // so create them first (in another session).
    const setup = await connect();
    await query(setup, "create database if not exists analytics");
    await query(setup, "create schema if not exists analytics.raw");
    await destroy(setup);

    const conn = await connect({ username: "alice", role: "sysadmin", database: "analytics", schema: "raw" });
    const { rows } = await query(
      conn,
      "select current_user() u, current_role() r, current_database() d, current_schema() s, current_warehouse() w",
    );
    expect(rows).toEqual([{ U: "ALICE", R: "SYSADMIN", D: "ANALYTICS", S: "RAW", W: null }]);
    await destroy(conn);
  });
});

describe("literal values", () => {
  let conn;
  beforeAll(async () => {
    conn = await connect();
  });
  afterAll(() => destroy(conn));

  it("decodes each type the way Snowflake sends it", async () => {
    const { rows, statement } = await query(
      conn,
      "select 42 as i, 12.50 as d, -0.005 as n, 1e3 as f, true as t, false as ff, 'héllo' as s, null as z",
    );
    expect(rows).toEqual([{ I: 42, D: 12.5, N: -0.005, F: 1000, T: true, FF: false, S: "héllo", Z: null }]);
    const types = Object.fromEntries(statement.getColumns().map((c) => [c.getName(), c.getType()]));
    // A numeric literal is typed by its value: 12.50 is NUMBER(2,1), 1e3 is NUMBER(4,0).
    expect(types).toMatchObject({ I: "fixed", D: "fixed", F: "fixed", T: "boolean", S: "text" });
    const scales = Object.fromEntries(statement.getColumns().map((c) => [c.getName(), c.getScale()]));
    expect(scales).toMatchObject({ I: 0, D: 1, N: 3, F: 0 });
  });

  it("names unaliased columns after the upper-cased expression", async () => {
    const { rows } = await query(conn, "select 'abc', current_version()");
    expect(Object.keys(rows[0])).toEqual(["'ABC'", "CURRENT_VERSION()"]);
  });

  it("substitutes bind variables", async () => {
    const { rows } = await query(conn, "select ? as a, ? as b", [42, "x"]);
    expect(rows).toEqual([{ A: 42, B: "x" }]);
  });

  it("types binds by the driver's bind type", async () => {
    const { rows, statement } = await query(conn, "select ? i, ? r, ? t, ? n, :1 again", [7, 2.5, true, null]);
    expect(rows).toEqual([{ I: 7, R: 2.5, T: true, N: null, AGAIN: 7 }]);
    const types = Object.fromEntries(statement.getColumns().map((c) => [c.getName(), c.getType()]));
    expect(types).toMatchObject({ I: "fixed", R: "real", T: "boolean", N: "text" });
  });

  it("reports a missing bind", async () => {
    const err = await query(conn, "select ?, ?", [1]).catch((e) => e);
    expect(err.code).toBe("002049");
    expect(err.message).toMatch(/Bind variable \? not set/);
  });
});

describe("errors", () => {
  let conn;
  beforeAll(async () => {
    conn = await connect();
  });
  afterAll(() => destroy(conn));

  it("reports syntax errors with Snowflake's code and SQLSTATE", async () => {
    const err = await query(conn, "select 1 +").catch((e) => e);
    expect(err.code).toBe("001003");
    expect(err.sqlState).toBe("42000");
    expect(err.message).toMatch(/^SQL compilation error/);
  });

  it("reports unsupported statements clearly, with a query id", async () => {
    const err = await query(conn, "grant usage on database d to role r").catch((e) => e);
    expect(err.code).toBe("SNOWMOCK-0001");
    expect(err.sqlState).toBe("0A000");
    expect(err.data.queryId).toMatch(/^[0-9a-f-]{36}$/);
  });

  it("ignores a requested database that does not exist", async () => {
    const other = await connect({ database: "no_such_db" });
    const { rows } = await query(other, "select current_database() d");
    expect(rows).toEqual([{ D: null }]);
    await destroy(other);
  });

  it("rejects queries on a closed session", async () => {
    const other = await connect();
    await destroy(other);
    const err = await query(other, "select 1").catch((e) => e);
    expect(err).toBeInstanceOf(Error);
  });
});
