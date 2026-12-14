import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { connect, destroy, query } from "./helpers.mjs";

// The Terraform provider reads objects back with SHOW ... LIKE and DESCRIBE
// and compares columns by name; these tests read back the same way (#50).
describe("warehouses, roles and users read back like Snowflake", () => {
  let conn;
  beforeAll(async () => {
    conn = await connect();
  });
  afterAll(async () => {
    for (const sql of ["drop user if exists tf_user", "drop role if exists tf_role", "drop warehouse if exists tf_wh"]) {
      await query(conn, sql);
    }
    await destroy(conn);
  });

  const showOne = async (sql) => {
    const { rows } = await query(conn, sql);
    expect(rows).toHaveLength(1);
    return rows[0];
  };

  it("warehouse: create, alter, show, describe", async () => {
    await query(conn, "create warehouse tf_wh warehouse_size = 'x-small' auto_suspend = 60 initially_suspended = true comment = 'tf'");
    let wh = await showOne("show warehouses like 'TF_WH'");
    expect(wh).toMatchObject({
      name: "TF_WH",
      state: "SUSPENDED",
      type: "STANDARD",
      size: "X-Small",
      auto_suspend: 60,
      auto_resume: "true",
      min_cluster_count: 1,
      max_cluster_count: 1,
      scaling_policy: "STANDARD",
      enable_query_acceleration: "false",
      query_acceleration_max_scale_factor: 8,
      generation: "1",
      comment: "tf",
      owner_role_type: "ROLE",
    });
    expect(wh.created_on).toBeInstanceOf(Date);

    await query(conn, "alter warehouse tf_wh set warehouse_size = 'MEDIUM'");
    await query(conn, "alter warehouse tf_wh resume if suspended");
    wh = await showOne("show warehouses like 'TF_WH'");
    expect(wh).toMatchObject({ size: "Medium", state: "STARTED" });

    const desc = await query(conn, "describe warehouse tf_wh");
    expect(desc.rows.map((r) => [r.name, r.kind])).toEqual([["TF_WH", "WAREHOUSE"]]);

    const err = await query(conn, "alter warehouse tf_wh set warehouse_size = 'HUGE'").catch((e) => e);
    expect(err.code).toBe("001421"); // recorded (#118)
  });

  it("role: create, show", async () => {
    await query(conn, "create role tf_role comment = 'readers'");
    const role = await showOne("show roles like 'TF_ROLE'");
    expect(role).toMatchObject({ name: "TF_ROLE", comment: "readers", is_current: "N", assigned_to_users: 0 });
  });

  it("user: create, alter, show, describe", async () => {
    await query(conn, "create user tf_user password = 'not-a-real-password' default_role = tf_role email = 'tf@example.com'");
    await query(conn, "alter user tf_user set disabled = true display_name = 'TF User'");
    const user = await showOne("show users like 'TF_USER'");
    expect(user).toMatchObject({
      name: "TF_USER",
      login_name: "TF_USER",
      display_name: "TF User",
      email: "tf@example.com",
      default_role: "TF_ROLE",
      disabled: "true",
      has_password: "true",
      default_secondary_roles: '["ALL"]',
    });
    const desc = await query(conn, "describe user tf_user");
    const props = Object.fromEntries(desc.rows.map((r) => [r.property, r.value]));
    expect(props).toMatchObject({ NAME: "TF_USER", PASSWORD: "********", DISABLED: "true", FIRST_NAME: "null" });
  });
});
