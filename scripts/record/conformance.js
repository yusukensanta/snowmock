// The body of the procedure that records conformance cases (ADR 0021).
// `conformance.py ask` puts it into the statement to send. README.md in this
// directory says what it does on the account, and the refusals below are tested
// by conformance_test.js.
//
// IN_DATABASE: where the schema is made. NAME: of the schema. CASES: the text of the cases.

// Everything a case may not do. This reads the text, strings included, so a case can
// hide from it: what really keeps it inside is the role that calls.
const refusal = (sql) => {
  const PART = '(?:"(?:[^"]|"")+"|[A-Za-z_][\\w$]*)';
  const text = sql.replace(/\/\*[\s\S]*?\*\//g, ' ').replace(/(--|\/\/).*$/gm, ' ');
  if (/\b(GRANT|REVOKE)\b/i.test(text)) return 'a grant';
  if (/(^|[;'])\s*USE\b|\bUSE\s+(ROLE|WAREHOUSE|DATABASE|SCHEMA|SECONDARY)\b/i.test(text)) return 'USE';
  if (/\b(CREATE|ALTER|DROP|UNDROP)\s+(OR\s+(REPLACE|ALTER)\s+)?(\w+\s+){0,3}?(ACCOUNT|ORGANIZATION|DATABASE|SCHEMA|ROLE|USER|WAREHOUSE|INTEGRATION|SHARE|LISTING|MONITOR|APPLICATION|CONNECTION|GROUP|POOL|VOLUME|NETWORK\s+POLICY)\b/i.test(text)) return 'an object outside a schema';
  // Of the names with dots, these are fine; DD.MM.YYYY is the format of a date.
  const mine = (name) => /^REC_DB\.(REC_SCHEMA|INFORMATION_SCHEMA)(\.|$)|^(DD|MM|MON|YY|YYYY)(\.(DD|MM|MON|YY|YYYY))+$/.test(name);
  // Three parts are a full name, but for a path into a VARIANT (v:a.b.c).
  for (const [name] of text.matchAll(new RegExp(`(?<![\\w$"~.:])${PART}(?:\\.${PART}){2,}`, 'g'))) {
    if (!mine(name)) return `a name in another schema (${name})`;
  }
  const before = '\\b(?:(?<!DISTINCT\\s)FROM|JOIN|INTO|UPDATE|TABLE|VIEW|SEQUENCE|SCHEMA|DATABASE|FUNCTION|PROCEDURE|STAGE|FORMAT|STREAM|TASK|PIPE|CALL|CLONE|LIKE|USING|EXISTS|REFERENCES|WITH|TO)\\s+';
  for (const [, name] of text.matchAll(new RegExp(`${before}(${PART}\\.${PART})(?![\\w$"])(?!\\s*[=<>!)+*/-])`, 'gi'))) {
    if (!mine(name)) return `a name in another schema (${name})`;
  }
  return null;
};

const record = () => {
  if (!/^SNOWMOCK_RECORD_[0-9A-F]{8}$/.test(NAME)) throw new Error(`${NAME} is no name for a schema of a recording`);
  const SCHEMA = `${IN_DATABASE}.${NAME}`;
  const run = (sqlText) => { const s = snowflake.createStatement({sqlText}); return [s, s.execute()]; };
  const list = (sqlText, ...names) => {
    const [, r] = run(sqlText);
    const rows = [];
    while (r.next()) rows.push(names.map((n) => r.getColumnValue(n)));
    return rows;
  };
  const word = (name) => new RegExp(`(?<![\\w$])${name}(?![\\w$])`, 'g');
  const real = (sql) => sql.split('~').join('REC_DB.REC_SCHEMA.')
    .replace(word('REC_DB'), IN_DATABASE).replace(word('REC_SCHEMA'), NAME);
  const clean = (t) => t === null ? null
    : String(t).split(SCHEMA + '.').join('~').replace(word(IN_DATABASE), 'REC_DB').replace(word(NAME), 'REC_SCHEMA')
      .replace(/ Your primary role [\s\S]*$/, '');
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

  const cases = [];
  let step = null;
  for (const line of CASES.split('\n')) {
    if (line.startsWith('@session')) throw new Error(`A procedure has one session: ${line}`);
    if (line.startsWith('== ')) { cases.push({id: line.slice(3), steps: []}); step = null; }
    else if (/^[>+] /.test(line)) { step = {kind: line[0], sql: line.slice(2)}; cases[cases.length - 1].steps.push(step); }
    else if (line.startsWith('  ') && step) step.sql += '\n' + line.slice(2);
    else step = null;
  }
  for (const c of cases) for (const s of c.steps) {
    const why = refusal(s.sql);
    if (why) throw new Error(`${c.id} is refused, for ${why}: ${s.sql}`);
  }

  // Each case has a schema of its own, made and dropped here. Only one that this run
  // made is ever dropped: CREATE SCHEMA fails when there is one of the name.
  let made = false;
  const make = () => {
    if (list(`SHOW SCHEMAS LIKE '${NAME.replace(/_/g, '\\\\_')}' IN DATABASE ${IN_DATABASE}`, 'name').length > 0) {
      throw new Error(`The schema ${NAME} exists already`);
    }
    run(`CREATE SCHEMA ${SCHEMA}`);
    made = true;
  };
  const unmake = () => {
    run('ROLLBACK');
    if (made) run(`DROP SCHEMA ${SCHEMA}`);
    made = false;
  };
  // A session as a new one is: a case sees nothing of the one before it.
  const reset = () => {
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

  const answer = (c) => {
    // All statements first, so that LAST_QUERY_ID() is a statement of the case.
    const done = c.steps.map((s) => {
      try {
        const [st, r] = run(real(s.sql));
        return {s, st, r};
      } catch (e) {
        return {s, error: [String(e.code), e.state, clean(e.message)]};
      }
    });
    // From here on an error is one of this procedure, and no answer.
    return done.map(({s, st, r, error}) => {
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
  };

  const out = [];
  try {
    for (const c of cases) {
      reset();
      make();
      out.push([c.id, answer(c)]);
      unmake();
    }
  } finally {
    unmake();
    reset();
  }
  // No answer may hold a name of the account.
  const text = JSON.stringify(out);
  const [names] = list('SELECT CURRENT_USER() U, CURRENT_ROLE() R, CURRENT_WAREHOUSE() W, CURRENT_ACCOUNT() A, CURRENT_ACCOUNT_NAME() N, CURRENT_ORGANIZATION_NAME() O', 'U', 'R', 'W', 'A', 'N', 'O');
  ['user', 'role', 'warehouse', 'account', 'account', 'organization'].forEach((what, i) => {
    if (names[i] && text.toUpperCase().includes(names[i].toUpperCase())) throw new Error(`An answer holds the name of the ${what}`);
  });
  return text;
};
return record();
