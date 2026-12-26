import { afterAll, beforeAll, describe, expect, it } from "vitest";
import { connect, destroy, query } from "./helpers.mjs";

// Table data (#61): INSERT writes micro-partitions; SELECT reads them through
// the engine. Values must come back with the types the driver expects.
describe("INSERT and SELECT on tables", () => {
  let conn;
  beforeAll(async () => {
    conn = await connect();
    await query(conn, "create or replace database e2e_data");
    await query(
      conn,
      `create table orders (
         id int not null,
         price number(10,2),
         ratio float,
         note varchar(20),
         paid boolean,
         day date,
         placed_at timestamp_ntz,
         status string default 'new')`,
    );
  });
  afterAll(async () => {
    await query(conn, "drop database if exists e2e_data");
    await destroy(conn);
  });

  it("inserts rows and reports how many", async () => {
    const res = await query(
      conn,
      `insert into orders (id, price, ratio, note, paid, day, placed_at) values
         (1, 12.50, 0.25, 'first', true, '2024-02-29', '2024-02-29 13:45:01.123'),
         (2, null, null, null, null, null, null),
         (3, 7, 1.5, 'third', false, '2024-01-01', '2024-01-01 00:00:00')`,
    );
    expect(res.rows).toEqual([{ "number of rows inserted": 3 }]);
  });

  it("reads fractions of a second before 1970", async () => {
    const { rows } = await query(
      conn,
      `select '1968-12-31 23:59:59.999'::timestamp_ntz n,
              '1968-12-31 23:59:59.999 +0000'::timestamp_ltz l,
              '1969-12-31 23:59:59.5 +0000'::timestamp_tz z`,
    );
    const read = (value) => new Date(value).toISOString();
    expect(read(rows[0].N)).toBe("1968-12-31T23:59:59.999Z");
    expect(read(rows[0].L)).toBe("1968-12-31T23:59:59.999Z");
    expect(read(rows[0].Z)).toBe("1969-12-31T23:59:59.500Z");
  });

  it("reads rows back with the driver's types", async () => {
    const { rows, statement } = await query(conn, "select * from orders order by id");
    expect(rows.map((r) => r.ID)).toEqual([1, 2, 3]);
    const [first, second] = rows;
    expect(first).toMatchObject({ PRICE: 12.5, RATIO: 0.25, NOTE: "first", PAID: true, STATUS: "new" });
    expect(second).toMatchObject({ PRICE: null, RATIO: null, NOTE: null, PAID: null, DAY: null, PLACED_AT: null });
    expect(new Date(first.DAY).toISOString().slice(0, 10)).toBe("2024-02-29");
    expect(new Date(first.PLACED_AT).toISOString()).toBe("2024-02-29T13:45:01.123Z");
    const types = Object.fromEntries(statement.getColumns().map((c) => [c.getName(), c.getType()]));
    expect(types).toMatchObject({
      ID: "fixed",
      PRICE: "fixed",
      RATIO: "real",
      NOTE: "text",
      PAID: "boolean",
      DAY: "date",
      PLACED_AT: "timestamp_ntz",
    });
  });

  it("filters, aggregates and copies with INSERT ... SELECT", async () => {
    const { rows } = await query(conn, "select count(*) n, sum(price) total from orders where paid is not null");
    expect(rows).toEqual([{ N: 2, TOTAL: 19.5 }]);
    await query(conn, "create table archive (id int, note varchar(20))");
    const copied = await query(conn, "insert into archive select id, note from orders where id > 1");
    expect(copied.rows).toEqual([{ "number of rows inserted": 2 }]);
    const back = await query(conn, "select id, note from archive order by id");
    expect(back.rows).toEqual([
      { ID: 2, NOTE: null },
      { ID: 3, NOTE: "third" },
    ]);
  });

  it("reports Snowflake's errors for bad data", async () => {
    const notNull = await query(conn, "insert into orders (price) values (1)").catch((e) => e);
    expect(notNull.code).toBe("100072");
    const tooLong = await query(conn, "insert into orders (id, note) values (9, 'this note is far too long')").catch((e) => e);
    expect(tooLong.code).toBe("100078");
    const badNumber = await query(conn, "insert into orders (id) values ('abc')").catch((e) => e);
    expect(badNumber.code).toBe("100038");
    const noTable = await query(conn, "select * from nope").catch((e) => e);
    expect(noTable.code).toBe("002003");
    const noColumn = await query(conn, "select nope from orders").catch((e) => e);
    expect(noColumn.code).toBe("000904");
  });
});
