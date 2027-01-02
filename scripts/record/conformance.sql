-- Records conformance cases (docs/adr/0021-conformance-cases.md). README.md in
-- this directory says how. Create it in the schema that the cases run in.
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
  if (/^(NUMBER|VARCHAR|BINARY)\(|^(FLOAT|BOOLEAN)$/.test(type)) return `${c}::VARCHAR`;
  return null;
};
run("ALTER SESSION SET TIMEZONE = 'UTC'");
const cases = [];
let step = null;
for (const line of CASES.split('\n')) {
  if (line.startsWith('@session')) throw new Error('A procedure has one session: ' + line);
  if (line.startsWith('== ')) { cases.push({id: line.slice(3), steps: []}); step = null; }
  else if (/^[>+] /.test(line)) { step = {kind: line[0], sql: line.slice(2)}; cases[cases.length - 1].steps.push(step); }
  else if (line.startsWith('  ') && step) step.sql += '\n' + line.slice(2);
  else step = null;
}
const out = [];
for (const c of cases) {
  const made = [];
  const answers = [];
  for (const s of c.steps) {
    const m = /^CREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMPORARY\s+|TEMP\s+|TRANSIENT\s+)?(TABLE|VIEW|SEQUENCE)\s+(?:IF\s+NOT\s+EXISTS\s+)?(~\w+)/i.exec(s.sql);
    if (m) made.push(`DROP ${m[1]} IF EXISTS ${m[2].replace('~', PREFIX)}`);
    let st;
    try {
      [st] = run(s.sql.split('~').join(PREFIX));
    } catch (e) {
      answers.push({error: [String(e.code), e.state, clean(e.message)]});
      continue;
    }
    if (s.kind === '+') { answers.push(null); continue; }
    // DESCRIBE RESULT has the types. It renames the second of two equal names and
    // says that every column can be NULL, so these come from the statement.
    const id = st.getQueryId();
    const columns = [];
    const [, d] = run(`DESCRIBE RESULT '${id}'`);
    while (d.next()) {
      const i = columns.length + 1;
      columns.push([clean(st.getColumnName(i)), d.getColumnValue('type'), st.isColumnNullable(i)]);
    }
    const cells = columns.map((k, i) => shown(i + 1, k[1]));
    if (cells.includes(null)) throw new Error(`${c.id}: no form for a type of ${JSON.stringify(columns)}`);
    const [, r] = run(`SELECT ${cells.join(', ')} FROM TABLE(RESULT_SCAN('${id}'))`);
    const rows = [];
    while (r.next()) rows.push(columns.map((_, i) => clean(r.getColumnValue(i + 1))));
    answers.push({columns, rows});
  }
  for (const d of made.reverse()) { try { run(d); } catch (e) { /* gone already, or of another kind */ } }
  out.push([c.id, answers]);
}
return JSON.stringify(out);
$$;
