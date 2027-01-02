// The body of the procedure that records conformance cases (ADR 0021).
// `conformance.py ask` puts it into the statement to send. README.md in this
// directory says what it does on the account, and the refusals below are tested
// by conformance_test.js.
//
// IN_DATABASE: where the schema is made. NAME: of the schema. CASES: the text of the cases.

// What a case may say. Anything that isn't known to stay inside the schema is refused:
// `refusal` gives the reason, or null. It reads the text, so a statement that a block puts
// together while it runs gets past it. The empty database and the role are the real fence.
const VIEWS = ['TABLES', 'COLUMNS', 'VIEWS', 'SCHEMATA', 'SEQUENCES', 'FUNCTIONS', 'PROCEDURES', 'TABLE_CONSTRAINTS'];
const KINDS = ['TABLE', 'VIEW', 'SEQUENCE', 'FUNCTION', 'PROCEDURE'];
const MODIFIERS = ['OR', 'REPLACE', 'TEMP', 'TEMPORARY', 'TRANSIENT', 'SECURE', 'RECURSIVE', 'LOCAL', 'GLOBAL', 'VOLATILE'];
// Words that change something. A block or the body of a function may hold none of them.
const WRITES = ['CREATE', 'DROP', 'ALTER', 'UNDROP', 'INSERT', 'UPDATE', 'DELETE', 'MERGE', 'TRUNCATE', 'COPY', 'PUT', 'GET', 'REMOVE', 'RM',
  'GRANT', 'REVOKE', 'USE', 'CALL', 'COMMENT', 'EXECUTE'];

// Strings, quoted names, words, numbers and single characters, without the comments.
const tokens = (sql) => {
  const out = [];
  const re = /\/\*[\s\S]*?\*\/|--[^\n]*|\/\/[^\n]*|'(?:[^'\\]|\\[\s\S]|'')*'|"(?:[^"]|"")*"|[A-Za-z_][\w$]*|\d[\w.]*|\s+|[\s\S]/g;
  for (let m = re.exec(sql); m; m = re.exec(sql)) {
    if (!/^(\s|\/\*|--|\/\/)/.test(m[0])) out.push(/^[A-Za-z_]/.test(m[0]) ? m[0].toUpperCase() : m[0]);
  }
  return out;
};

const refusal = (sql) => {
  const t = tokens(sql);
  const word = (x) => x !== undefined && /^[A-Z_]/.test(x);
  const name = (x) => word(x) || (x !== undefined && x[0] === '"');
  // Whether a name of the case's own schema starts at `i`.
  const mine = (i) => (t[i] === '~' && name(t[i + 1]) && t[i + 2] !== '.')
    || (t.slice(i, i + 4).join('') === 'REC_DB.REC_SCHEMA.' && name(t[i + 4]) && t[i + 5] !== '.');
  // `~t.a` is a column where it isn't the target of anything.
  const column = (i) => t[i] === '~' && name(t[i + 1]) && t[i + 2] === '.' && name(t[i + 3]) && t[i + 4] !== '.';
  const skip = (i, words) => { while (words.includes(t[i])) i += 1; return i; };
  const exists = (i) => skip(i, ['IF', 'NOT', 'EXISTS']);

  // In every statement.
  if (t.some((x) => x === "'" || x === '"')) return 'a string or a name without an end';
  for (let i = 0; i < t.length; i += 1) {
    if (t[i] === ';') return 'more than one statement';
    if (t[i] === '@') return 'a stage';
    if (t[i] === '.' && t[i + 1] === '.') return 'a name with two dots';
    if (word(t[i]) && t[i].startsWith('SYSTEM$') && t[i] !== 'SYSTEM$TYPEOF') return t[i];
    if (/^CURRENT_/.test(t[i]) && !/^CURRENT_(DATE|TIME|TIMESTAMP|VERSION)$/.test(t[i])) return `${t[i]}, which differs here or names the account`;
    if ((t[i] === 'IDENTIFIER' || t[i] === 'TABLE') && t[i + 1] === '(' && !/^[A-Z_~]/.test(t[i + 2]) && !/^'~[\w"]+'$/.test(t[i + 2])) return `a name in a string (${t[i + 2]})`;
    if (t[i] === 'IDENTIFIER' && t[i + 1] === '(' && t[i + 2][0] !== "'") return 'a name that is computed';
    // A name with three parts, and one with two where a table is read.
    if (name(t[i]) && !['.', '~', ':'].includes(t[i - 1]) && t[i + 1] === '.' && name(t[i + 2])) {
      const db = t[i] === 'REC_DB';
      const view = db && t[i + 2] === 'INFORMATION_SCHEMA' && t[i + 3] === '.' && VIEWS.includes(t[i + 4]) && t[i + 5] !== '(';
      const own = db && t[i + 2] === 'REC_SCHEMA' && (t[i + 3] !== '.' || mine(i));
      const source = ['FROM', 'JOIN', 'USING', 'LIKE', 'CLONE', 'INTO', 'UPDATE', 'REFERENCES', 'WITH', 'TO', 'IN'].includes(t[i - 1]) && t[i - 2] !== 'DISTINCT';
      if (!view && !own && (db || source || (t[i + 3] === '.' && name(t[i + 4])))) return `a name in another schema (${t.slice(i, i + 5).join('')})`;
    }
    if (['INTO', 'CLONE', 'REFERENCES'].includes(t[i]) && !mine(i + 1)) return `${t[i]} without a name that starts with ~`;
  }

  // A block or a body in a string: its words, without those in its own strings.
  const body = (string) => {
    const inner = string.slice(1, -1).replace(/''/g, "'").replace(/\\([\s\S])/g, '$1');
    const words = tokens(inner);
    const bad = words.find((x) => WRITES.includes(x));
    if (bad) return `${bad} inside a string that runs`;
    // The checks above, statement by statement.
    const parts = words.reduce((all, x) => { if (x === ';') all.push([]); else all[all.length - 1].push(x); return all; }, [[]]);
    for (const part of parts) {
      const why = part.length ? refusal(`SELECT ${part.filter((x) => x !== 'INTO').join(' ')}`) : null;
      if (why) return why;
    }
    return null;
  };

  let i = 0;
  while (t[i] === '(') i += 1;
  const verb = t[i];
  i += 1;
  switch (verb) {
    case 'SELECT': case 'WITH': case 'SET': case 'UNSET': case 'COMMIT': case 'ROLLBACK': return null;
    case 'BEGIN': case 'START': return i === t.length || t[i] === 'TRANSACTION' ? null : 'a block that isn\'t in a string';
    case 'INSERT':
      return t.includes('INTO') ? null : 'an INSERT without INTO'; // Each INTO is checked above.
    case 'MERGE': return t[i] === 'INTO' ? null : 'a MERGE without INTO';
    case 'UPDATE': return mine(i) ? null : 'an UPDATE of a name that doesn\'t start with ~';
    case 'DELETE': return t[i] === 'FROM' && mine(i + 1) ? null : 'a DELETE from a name that doesn\'t start with ~';
    case 'TRUNCATE': return mine(exists(skip(i, ['TABLE']))) ? null : 'a TRUNCATE of a name that doesn\'t start with ~';
    case 'CALL': return mine(i) ? null : 'a CALL of a name that doesn\'t start with ~';
    case 'COMMENT':
      i = exists(i);
      if (t[i] !== 'ON' || ![...KINDS, 'COLUMN'].includes(t[i + 1])) return 'a COMMENT on something else than a table, a view, a column, a sequence or a routine';
      return mine(exists(i + 2)) || (t[i + 1] === 'COLUMN' && column(i + 2)) ? null : 'a COMMENT on a name that doesn\'t start with ~';
    case 'DESCRIBE': case 'DESC':
      return KINDS.includes(t[i]) && mine(i + 1) ? null : 'a DESCRIBE of something else than a name that starts with ~';
    case 'SHOW': {
      const at = t.lastIndexOf('IN');
      if (!['TABLES', 'VIEWS', 'COLUMNS', 'SEQUENCES', 'OBJECTS'].includes(t[i]) || at < 0) return 'a SHOW of something else than what is in the schema';
      return t.slice(at + 1).join('') === 'SCHEMAREC_DB.REC_SCHEMA' || (['TABLE', 'VIEW'].includes(t[at + 1]) && mine(at + 2)) ? null : 'a SHOW in another place';
    }
    case 'EXECUTE':
      return t[i] === 'IMMEDIATE' && t[i + 1] && t[i + 1][0] === "'" && t.length === i + 2 ? body(t[i + 1]) : 'an EXECUTE of something else than one string';
    case 'ALTER':
      if (t[i] === 'SESSION') return ['SET', 'UNSET'].includes(t[i + 1]) && t[i + 2] !== 'AUTOCOMMIT' ? null : 'an ALTER SESSION of another kind';
      // falls through
    case 'CREATE': case 'DROP': case 'UNDROP': {
      const kind = skip(i, MODIFIERS);
      if (!KINDS.includes(t[kind])) return `${verb} of something else than a table, a view, a sequence or a routine`;
      if (!mine(exists(kind + 1))) return `${verb} of a name that doesn't start with ~`;
      for (let j = kind; j < t.length; j += 1) {
        if ((t[j] === 'RENAME' && t[j + 1] === 'TO' && !mine(j + 2)) || (t[j] === 'SWAP' && !mine(j + 2))) return 'a new name that doesn\'t start with ~';
      }
      if (['FUNCTION', 'PROCEDURE'].includes(t[kind]) && verb === 'CREATE') {
        const last = t[t.length - 1];
        if (last[0] !== "'" || t[t.length - 2] !== 'AS') return 'a routine whose body isn\'t one string at the end';
        const language = t.indexOf('LANGUAGE');
        if (language >= 0 && t[language + 1] !== 'SQL') return 'a routine in another language than SQL';
        return body(last);
      }
      return null;
    }
    default: return `a statement that starts with ${verb}`;
  }
};

const record = () => {
  if (!/^SNOWMOCK_RECORD_[0-9A-F]{8}$/.test(NAME)) throw new Error(`${NAME} is no name for a schema of a recording`);
  // A name of its own kind, so that no value holds it by chance.
  if (!/^SNOWMOCK_[A-Z0-9_]{3,}$/.test(IN_DATABASE)) throw new Error('The name of the database has to start with SNOWMOCK_');
  const SCHEMA = `${IN_DATABASE}.${NAME}`;
  const run = (sqlText) => { const s = snowflake.createStatement({sqlText}); return [s, s.execute()]; };
  const list = (sqlText, ...names) => {
    const [, r] = run(sqlText);
    const rows = [];
    while (r.next()) rows.push(names.map((n) => r.getColumnValue(n)));
    return rows;
  };
  // NAME first: the database's name can be the beginning of it.
  const real = (sql) => sql.split('~').join(`${SCHEMA}.`).split('REC_DB').join(IN_DATABASE).split('REC_SCHEMA').join(NAME);
  const clean = (t) => t === null ? null
    : String(t).split(`${SCHEMA}.`).join('~').split(NAME).join('REC_SCHEMA').split(IN_DATABASE).join('REC_DB')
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
  for (const c of cases) {
    for (const s of c.steps) {
      const why = refusal(s.sql);
      if (why) throw new Error(`${c.id} is refused, for ${why}: ${s.sql}`);
    }
    c.changes = c.steps.some((s) => /\bALTER\s+SESSION\b/i.test(s.sql));
    if (c.changes && c.steps.some((s) => /\b(LAST_QUERY_ID|RESULT_SCAN)\b/i.test(s.sql))) {
      throw new Error(`${c.id} is refused: it changes its session and looks for its last query`);
    }
  }

  // The database has to be empty, so that there is nothing in it to lose.
  const others = list(`SHOW SCHEMAS IN DATABASE ${IN_DATABASE}`, 'name').map(([n]) => n).filter((n) => !['PUBLIC', 'INFORMATION_SCHEMA'].includes(n));
  if (others.includes(NAME)) throw new Error(`The schema ${NAME} exists already`);
  if (others.length > 0) throw new Error(`${IN_DATABASE} isn't empty: it has other schemas`);
  if (list(`SHOW OBJECTS IN DATABASE ${IN_DATABASE}`, 'name').length > 0) throw new Error(`${IN_DATABASE} isn't empty: it has tables or views`);

  // Each case has a schema of its own. Only one that this run made is dropped:
  // CREATE SCHEMA fails when there is one of the name.
  let made = false;
  const make = () => { run(`CREATE SCHEMA ${SCHEMA}`); made = true; };
  const unmake = () => {
    // An error here must not keep the schema.
    try { run('ROLLBACK'); } finally {
      if (made) { run(`DROP SCHEMA ${SCHEMA}`); made = false; }
    }
  };
  // A session as a new one is: a case sees nothing of the one before it.
  const settings = () => list('SHOW PARAMETERS IN SESSION', 'key', 'value', 'default', 'level').filter(([key]) => key !== 'AUTOCOMMIT');
  const reset = () => {
    for (const [name] of list('SHOW VARIABLES', 'name')) run(`UNSET "${name}"`);
    for (const [key, , , level] of settings()) if (level === 'SESSION') run(`ALTER SESSION UNSET ${key}`);
    run("ALTER SESSION SET TIMEZONE = 'UTC'");
  };
  // What the account or the user sets to another value than Snowflake would show in the answers.
  const HARMLESS = /^(TIMEZONE|QUERY_TAG|STATEMENT_(QUEUED_)?TIMEOUT_IN_SECONDS|LOCK_TIMEOUT|ABORT_DETACHED_QUERY|LOG_LEVEL|TRACE_LEVEL|METRIC_LEVEL)$/;
  const defaults = () => {
    for (const [key, value, usual, level] of settings()) {
      if (['ACCOUNT', 'USER', 'ROLE', 'ORGANIZATION'].includes(level) && value !== usual && !HARMLESS.test(key)) {
        throw new Error(`${key} isn't Snowflake's default: it is set at the level ${level}`);
      }
    }
  };

  const read = (c, s, st, r) => {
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
    return {columns, rows};
  };
  const answer = (c) => {
    // An error of a statement is an answer; one of `read` is an error of this procedure.
    // A case that changes its session is read at once, as the text of a value depends on the
    // settings. Another one is read at its end, so that LAST_QUERY_ID() is its own.
    const done = c.steps.map((s) => {
      let st;
      let r;
      try {
        [st, r] = run(real(s.sql));
      } catch (e) {
        return () => ({error: [String(e.code), e.state, clean(e.message)]});
      }
      if (s.kind === '+') return () => null;
      if (!c.changes) return () => read(c, s, st, r);
      const now = read(c, s, st, r);
      return () => now;
    });
    return done.map((get, i) => [c.steps[i].sql, get()]);
  };

  const [names] = list('SELECT CURRENT_USER() U, CURRENT_ROLE() R, CURRENT_WAREHOUSE() W, CURRENT_ACCOUNT() A, CURRENT_ACCOUNT_NAME() N, CURRENT_ORGANIZATION_NAME() O', 'U', 'R', 'W', 'A', 'N', 'O');
  // No answer may hold a name of the account.
  const nameless = (c, answers) => {
    const cells = [].concat(...answers.map(([, a]) => a === null ? [] : a.error || [].concat(a.columns.map((k) => k[0]), ...a.rows)));
    ['user', 'role', 'warehouse', 'account', 'account', 'organization'].forEach((what, i) => {
      if (names[i] && cells.some((x) => x !== null && x.toUpperCase().includes(names[i].toUpperCase()))) {
        throw new Error(`${c.id}: an answer holds the name of the ${what}`);
      }
    });
  };

  const out = [];
  let first = null;
  const keep = (step) => { try { step(); } catch (e) { first = first || e; } };
  for (const c of cases) {
    keep(() => {
      reset();
      defaults();
      make();
      const answers = answer(c);
      nameless(c, answers);
      out.push([c.id, answers]);
    });
    keep(unmake);
    if (first) break;
  }
  keep(reset);
  if (made) throw new Error(`The schema ${SCHEMA} is left, drop it: ${first.message}`);
  if (first) throw first;
  return JSON.stringify(out);
};
return record();
