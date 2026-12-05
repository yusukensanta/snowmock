import snowflake from "snowflake-sdk";
import { inject } from "vitest";

snowflake.configure({ logLevel: process.env.SF_LOG ?? "ERROR" });

/** Connects with the official driver; extra options override the defaults. */
export async function connect(options = {}) {
  const connection = snowflake.createConnection({
    account: "snowmock",
    username: "tester",
    // snowmock accepts any credentials; this is not a secret.
    password: process.env.SNOWMOCK_PASSWORD ?? "tester",
    host: "127.0.0.1",
    port: inject("snowmockPort"),
    protocol: "http",
    ...options,
  });
  await connection.connectAsync();
  return connection;
}

/** Runs one statement; resolves with rows, rejects with the driver's error. */
export function query(connection, sqlText, binds) {
  return new Promise((ok, fail) => {
    connection.execute({
      sqlText,
      binds,
      complete: (err, statement, rows) => (err ? fail(err) : ok({ rows, statement })),
    });
  });
}

export function destroy(connection) {
  return new Promise((ok, fail) => connection.destroy((err) => (err ? fail(err) : ok())));
}
