// Usage (inside a tool image): node /opt/snowmock/smoke/smoke.mjs [host] [port]
import snowflake from "snowflake-sdk";

const [host = "localhost", port = "8080"] = process.argv.slice(2);
const connection = snowflake.createConnection({
  account: "snowmock",
  username: "snowmock",
  password: "snowmock",
  host,
  port: Number(port),
  protocol: "http",
});

connection.connect((err) => {
  if (err) {
    console.error("connect failed:", err.message);
    process.exit(1);
  }
  connection.execute({
    sqlText: "SELECT 1 AS ONE",
    complete: (e, _stmt, rows) => {
      if (e) {
        console.error("query failed:", e.message);
        process.exit(1);
      }
      console.log(JSON.stringify(rows));
      connection.destroy(() => process.exit(0));
    },
  });
});
