# Sessions and context functions

## How Snowflake does it

A client logs in once and gets two tokens: a short-lived session token sent with every request (`Authorization: Snowflake Token="…"`), and a longer-lived master token used to renew it. The session holds the current role, warehouse, database and schema; the client can request them at login and change them later with `USE`. Context functions such as `CURRENT_ROLE()` read those values. Logging in, heartbeats and context functions are handled by the cloud services layer: none of them needs a running warehouse.

References: [Context functions](https://docs.snowflake.com/en/sql-reference/functions-context), [Session policies and idle timeout](https://docs.snowflake.com/en/user-guide/session-policies).

## How snowmock does it

- `snowmock-server` decompresses the gzip request body, parses it with the `snowmock-protocol` types and calls `snowmock-service`.
- `Service::login` checks that a user name is present (any password is accepted), upper-cases unquoted names with `Ident::normalize`, defaults the role to `PUBLIC`, and stores a `Session` under a random session token.
- `Service::execute` compiles the SQL with `snowmock-sql`. A `SELECT` with no `FROM` whose items are literals or context functions is evaluated directly from the session, without an engine, mirroring how cloud services answers these on Snowflake.
- Every statement gets a query id, also returned with errors.
- `Service::close` removes the session; later requests with that token fail with `390111`.

## Differences

- Any password is accepted, and only the default (password) authenticator is supported.
- Session and master tokens do not expire yet, and `/session/token-request` (renewal) is not implemented.
- `CURRENT_VERSION()` returns snowmock's version, not a Snowflake release number.
- A requested database or schema that does not exist is ignored, as on Snowflake; with only a database requested, the schema defaults to `PUBLIC` when it exists (see [catalog.md](catalog.md)).
- Column names and types for literals are derived from the driver source and still need checking against recorded traffic (#36).

## Try it

```sql
SELECT CURRENT_USER(), CURRENT_ROLE(), CURRENT_DATABASE(), CURRENT_SESSION();
```
