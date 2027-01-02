-- Records conformance cases (docs/adr/0021-conformance-cases.md). README.md in
-- this directory says how, and what this does on the account.
--
-- Create it in a schema made for the recording alone: it drops everything in that
-- schema after a case, so it stops when it finds anything there at the start.
CREATE OR REPLACE PROCEDURE RECORD_CASES(IN_SCHEMA VARCHAR, CASES VARCHAR)
RETURNS VARCHAR
LANGUAGE JAVASCRIPT
EXECUTE AS CALLER
AS
$$
const PREFIX = IN_SCHEMA + '.';
const run = (sqlText) => { const s = snowflake.createStatement({sqlText}); return [s, s.execute()]; };
const clean = (t) => t === null ? null
  : String(t).split(PREFIX).join('~').replace(/ Your primary role [\s\S]*$/, '');
const shown = (i, type) => {
  const c = '$' + i;
  if (/^(VARIANT|OBJECT|ARRAY)$/.test(type)) return `TO_JSON(${c}::VARIANT)`;
  if (/^TIMESTAMP_(TZ|LTZ)\(/.test(type)) return `TO_VARCHAR(${c}, 'YYYY-MM-DD HH24:MI:SS.FF9 TZHTZM')`;
  if (/^TIMESTAMP_NTZ\(/.test(type)) return `TO_VARCHAR(${c}, 'YYYY-MM-DD HH24:MI:SS.FF9')`;
  if (/^TIME\(/.test(type)) return `TO_VARCHAR(${c}, 'HH24:MI:SS.FF9')`;
  if (type === 'DATE') return `TO_VARCHAR(${c}, 'YYYY-MM-DD')`;
  if (/^BINARY\(/.test(type)) return `TO_VARCHAR(${c}, 'HEX')`;
  if (/^(NUMBER|VARCHAR)\(|^(FLOAT|BOOLEAN)$/.test(type)) return `${c}::VARCHAR`;
  return null;
};
const list = (sqlText, ...names) => {
  const [, r] = run(sqlText);
  const rows = [];
  while (r.next()) rows.push(names.map((n) => r.getColumnValue(n)));
  return rows;
};
// A session as a new one is: a case sees nothing of the one before it.
const reset = () => {
  run('ROLLBACK');
  for (const [name] of list('SHOW VARIABLES', 'name')) run(`UNSET "${name}"`);
  for (const [key, value, usual, level] of list('SHOW PARAMETERS IN SESSION', 'key', 'value', 'default', 'level')) {
    if (key === 'AUTOCOMMIT') continue; // A procedure can't change it.
    if (level === 'SESSION') run(`ALTER SESSION UNSET ${key}`);
    else if (value !== usual && /_FORMAT$|^WEEK_|^TIMESTAMP_|_MAPPING$|^ERROR_ON_|^QUOTED_IDENT/.test(key)) {
      throw new Error(`${key} isn't Snowflake's default at the level ${level}`);
    }
  }
  run("ALTER SESSION SET TIMEZONE = 'UTC'");
};
// The DROP of everything in the schema but this procedure.
const found = () => {
  const quoted = (name) => PREFIX + '"' + name.replace(/"/g, '""') + '"';
  const drops = [];
  for (const [name, kind] of list(`SHOW OBJECTS IN SCHEMA ${IN_SCHEMA}`, 'name', 'kind')) drops.push(`DROP ${kind} IF EXISTS ${quoted(name)}`);
  for (const [name] of list(`SHOW SEQUENCES IN SCHEMA ${IN_SCHEMA}`, 'name')) drops.push(`DROP SEQUENCE ${quoted(name)}`);
  for (const kind of ['FUNCTION', 'PROCEDURE']) {
    for (const [name, args] of list(`SHOW USER ${kind}S IN SCHEMA ${IN_SCHEMA}`, 'name', 'arguments')) {
      if (name === 'RECORD_CASES') continue;
      const types = args.slice(args.indexOf('('), args.lastIndexOf(') RETURN') + 1);
      drops.push(`DROP ${kind} ${quoted(name)}${types}`);
    }
  }
  return drops;
};
if (found().length > 0) throw new Error(`${IN_SCHEMA} isn't empty, and this would drop what is in it`);
const cases = [];
let step = null;
for (const line of CASES.split('\n')) {
  if (line.startsWith('@session')) throw new Error('A procedure has one session: ' + line);
  if (line.startsWith('== ')) { cases.push({id: line.slice(3), steps: []}); step = null; }
  else if (/^[>+] /.test(line)) { step = {kind: line[0], sql: line.slice(2)}; cases[cases.length - 1].steps.push(step); }
  else if (line.startsWith('  ') && step) step.sql += '\n' + line.slice(2);
  else step = null;
}
// Nothing outside the schema is made, changed or granted.
const OUTSIDE = /^\s*((GRANT|REVOKE)\b|(CREATE|ALTER|DROP|UNDROP)\s+(OR\s+(REPLACE|ALTER)\s+)?(\w+\s+){0,3}?(ACCOUNT|ORGANIZATION|DATABASE|ROLE|USER|WAREHOUSE|INTEGRATION|SHARE|LISTING|MONITOR|APPLICATION|CONNECTION|(REPLICATION|FAILOVER)\s+GROUP|COMPUTE\s+POOL|NETWORK\s+POLICY|EXTERNAL\s+VOLUME)\b)/i;
for (const c of cases) for (const s of c.steps) {
  if (OUTSIDE.test(s.sql)) throw new Error(`${c.id} reaches outside its schema: ${s.sql}`);
}
const out = [];
for (const c of cases) {
  reset();
  // All statements first, so that LAST_QUERY_ID() is a statement of the case.
  const done = c.steps.map((s) => {
    try {
      const [st, r] = run(s.sql.split('~').join(PREFIX));
      return {s, st, r};
    } catch (e) {
      return {s, error: [String(e.code), e.state, clean(e.message)]};
    }
  });
  // From here on an error is one of this procedure, and no answer.
  const answers = done.map(({s, st, r, error}) => {
    if (error) return [s.sql, {error}];
    if (s.kind === '+') return [s.sql, null];
    // DESCRIBE RESULT has the types. It renames the second of two equal names and
    // says that every column can be NULL, so these come from the statement.
    const id = st.getQueryId();
    const columns = list(`DESCRIBE RESULT '${id}'`, 'type')
      .map(([type], i) => [clean(st.getColumnName(i + 1)), type, st.isColumnNullable(i + 1)]);
    const cells = columns.map((k, i) => shown(i + 1, k[1]));
    if (cells.includes(null)) throw new Error(`${c.id}: no form for a type of ${JSON.stringify(columns)}`);
    // RESULT_SCAN promises no order, so each row is compared with the statement's own.
    const raw = columns.map((_, i) => '$' + (i + 1));
    const [, scan] = run(`SELECT ${cells.concat(raw).join(', ')} FROM TABLE(RESULT_SCAN('${id}'))`);
    const rows = [];
    while (scan.next()) {
      const moved = !r.next() || columns.some((_, i) =>
        r.getColumnValueAsString(i + 1) !== scan.getColumnValueAsString(columns.length + i + 1));
      if (moved) throw new Error(`${c.id}: the rows came back in another order: ${s.sql}`);
      rows.push(columns.map((_, i) => clean(scan.getColumnValue(i + 1))));
    }
    if (r.next()) throw new Error(`${c.id}: rows are missing: ${s.sql}`);
    return [s.sql, {columns, rows}];
  });
  reset();
  if (c.steps.some((s) => /\b(CREATE|RENAME|UNDROP|SWAP)\b/i.test(s.sql))) found().forEach(run);
  out.push([c.id, answers]);
}
// No answer may hold a name of the account.
const text = JSON.stringify(out);
const [names] = list('SELECT CURRENT_USER() U, CURRENT_ROLE() R, CURRENT_WAREHOUSE() W, CURRENT_ACCOUNT() A, CURRENT_ACCOUNT_NAME() N, CURRENT_ORGANIZATION_NAME() O', 'U', 'R', 'W', 'A', 'N', 'O');
['user', 'role', 'warehouse', 'account', 'account', 'organization'].forEach((what, i) => {
  if (names[i] && text.toUpperCase().includes(names[i].toUpperCase())) throw new Error(`An answer holds the name of the ${what}`);
});
return text;
$$;
