import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { connect, destroy, query } from "./helpers.mjs";

// Generic objects (L1): stored with their properties; SHOW, DESCRIBE, ALTER,
// DROP and UNDROP work. Each test uses its own names, as the server is shared.
describe("generic objects", () => {
  let conn;
  beforeAll(async () => {
    conn = await connect();
    await query(conn, "create or replace database e2e_objects");
  });
  afterAll(async () => {
    await query(conn, "drop database if exists e2e_objects");
    await query(conn, "drop warehouse if exists e2e_wh");
    await destroy(conn);
  });

  const status = async (sql) => (await query(conn, sql)).rows[0].status;

  it("creates, reads back and alters an account-level object", async () => {
    expect(await status("create warehouse e2e_wh warehouse_size = 'XSMALL' auto_suspend = 60 comment = 'e2e'")).toBe(
      "Warehouse E2E_WH successfully created.",
    );
    const show = await query(conn, "show warehouses like 'E2E_%'");
    expect(show.rows.map((r) => [r.name, r.comment, r.owner])).toEqual([["E2E_WH", "e2e", "PUBLIC"]]);

    await query(conn, "alter warehouse e2e_wh set warehouse_size = 'SMALL'");
    await query(conn, "alter warehouse e2e_wh suspend");
    // Warehouses have their own SHOW columns (L2, see terraform-readback.test.mjs).
    const after = await query(conn, "show warehouses like 'E2E_WH'");
    expect(after.rows.map((r) => [r.size, r.state])).toEqual([["Small", "SUSPENDED"]]);
  });

  it("resolves schema-level objects against the current schema", async () => {
    expect(await status("create stage landing url = 's3://bucket/path/'")).toBe("Stage area LANDING successfully created.");
    const stages = await query(conn, "show stages in schema e2e_objects.public");
    expect(stages.rows.map((r) => [r.name, r.database_name, r.schema_name])).toEqual([
      ["LANDING", "E2E_OBJECTS", "PUBLIC"],
    ]);
  });

  it("restores a dropped object with UNDROP", async () => {
    await query(conn, "create tag cost_center comment = 'finance'");
    expect(await status("drop tag cost_center")).toBe("COST_CENTER successfully dropped.");
    const gone = await query(conn, "show tags like 'COST%'");
    expect(gone.rows).toEqual([]);
    expect(await status("undrop tag cost_center")).toBe("Tag COST_CENTER successfully restored.");
    const back = await query(conn, "show tags like 'COST%'");
    expect(back.rows.map((r) => r.comment)).toEqual(["finance"]);
  });

  it("never stores secrets", async () => {
    await query(conn, "create user e2e_user password = 'not-a-real-password' default_role = public");
    const desc = await query(conn, "describe user e2e_user");
    const props = Object.fromEntries(desc.rows.map((r) => [r.property, r.value]));
    expect(props.PASSWORD).toBe("********");
    await query(conn, "drop user e2e_user");
  });

  it("reports missing objects with the type in the message", async () => {
    const err = await query(conn, "describe stage nope").catch((e) => e);
    expect(err.code).toBe("002003");
    expect(err.message).toMatch(/^SQL compilation error:\nStage '.*NOPE' does not exist or not authorized\.$/);
  });
});
