import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { connect, destroy, query } from "./helpers.mjs";

// The server is shared by every test file, so this file uses its own database.
describe("catalog: databases, schemas and tables", () => {
  let conn;
  beforeAll(async () => {
    conn = await connect();
    await query(conn, "create or replace database e2e_catalog");
  });
  afterAll(async () => {
    await query(conn, "drop database if exists e2e_catalog");
    await destroy(conn);
  });

  const status = async (sql) => (await query(conn, sql)).rows[0].status;

  it("returns Snowflake's status messages and switches the context", async () => {
    expect(await status("create schema sales")).toBe("Schema SALES successfully created.");
    expect(await status("create schema if not exists sales")).toBe("SALES already exists, statement succeeded.");
    const { rows } = await query(conn, "select current_database() d, current_schema() s");
    expect(rows).toEqual([{ D: "E2E_CATALOG", S: "SALES" }]);
  });

  it("creates, describes, alters and drops a table", async () => {
    expect(
      await status(
        "create table orders (id int primary key, customer varchar(100) not null, amount number(12,2), note string comment 'free text', placed_at timestamp_ntz)",
      ),
    ).toBe("Table ORDERS successfully created.");

    const desc = await query(conn, "describe table orders");
    expect(desc.rows.map((r) => [r.name, r.type, r["null?"], r["primary key"]])).toEqual([
      ["ID", "NUMBER(38,0)", "N", "Y"],
      ["CUSTOMER", "VARCHAR(100)", "N", "N"],
      ["AMOUNT", "NUMBER(12,2)", "Y", "N"],
      ["NOTE", "VARCHAR(16777216)", "Y", "N"],
      ["PLACED_AT", "TIMESTAMP_NTZ(9)", "Y", "N"],
    ]);
    expect(desc.rows[3].comment).toBe("free text");

    expect(await status("alter table orders add column status string")).toBe("Statement executed successfully.");
    expect(await status("alter table orders drop column note")).toBe("Statement executed successfully.");
    const after = await query(conn, "desc table orders");
    expect(after.rows.map((r) => r.name)).toEqual(["ID", "CUSTOMER", "AMOUNT", "PLACED_AT", "STATUS"]);

    expect(await status("drop table orders")).toBe("ORDERS successfully dropped.");
    expect(await status("drop table if exists orders")).toBe("Drop statement executed successfully (ORDERS already dropped).");
  });

  it("lists objects with SHOW, decoding created_on as a timestamp", async () => {
    await query(conn, "create table if not exists e2e_catalog.sales.items (sku string)");
    const dbs = await query(conn, "show databases like 'E2E_%'");
    expect(dbs.rows.map((r) => r.name)).toEqual(["E2E_CATALOG"]);
    expect(dbs.rows[0].is_current).toBe("Y");
    const createdOn = dbs.statement.getColumns().find((c) => c.getName() === "created_on");
    expect(createdOn.getType()).toBe("timestamp_ltz");

    const schemas = await query(conn, "show schemas in database e2e_catalog");
    expect(schemas.rows.map((r) => r.name)).toEqual(["INFORMATION_SCHEMA", "PUBLIC", "SALES"]);

    const tables = await query(conn, "show tables in schema e2e_catalog.sales");
    expect(tables.rows.map((r) => [r.name, r.kind, r.database_name, r.schema_name])).toEqual([
      ["ITEMS", "TABLE", "E2E_CATALOG", "SALES"],
    ]);
  });

  it("reports missing objects with Snowflake's error code", async () => {
    const err = await query(conn, "describe table nope").catch((e) => e);
    expect(err.code).toBe("002003");
    expect(err.sqlState).toBe("02000");
    const dup = await query(conn, "create database e2e_catalog").catch((e) => e);
    expect(dup.code).toBe("002002");
  });
});
