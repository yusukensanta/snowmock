// The body of the procedure that records conformance cases (ADR 0021).
// `conformance.py ask` puts it into the statement to send. README.md in this
// directory says what it does on the account, and the refusals below are tested
// by conformance_test.js.
//
// IN_DATABASE: where the schema is made. NAME: of the schema. CASES: the text of the cases.

// What a case may say. Only these forms are taken, one statement at a time:
//   SELECT and WITH … SELECT; SET and UNSET of a variable; BEGIN, COMMIT, ROLLBACK;
//   INSERT INTO ~t, INSERT ALL/FIRST … INTO ~t, UPDATE ~t, DELETE FROM ~t, MERGE INTO ~t, TRUNCATE ~t;
//   CREATE, ALTER, DROP and UNDROP of TABLE, VIEW and SEQUENCE ~x; COMMENT ON one of them or its column;
//   DESCRIBE TABLE or VIEW ~x; SHOW of what is in the schema or in ~t;
//   ALTER SESSION SET or UNSET of one of PARAMETERS.
// Code in a string (EXECUTE IMMEDIATE, the body of a routine) can't be checked by reading it,
// so it is refused. `refusal` gives the reason, or null.
const VIEWS = ['TABLES', 'COLUMNS', 'VIEWS', 'SCHEMATA', 'SEQUENCES', 'TABLE_CONSTRAINTS'];
const KINDS = ['TABLE', 'VIEW', 'SEQUENCE'];
const MODIFIERS = ['OR', 'REPLACE', 'TEMP', 'TEMPORARY', 'TRANSIENT', 'SECURE', 'RECURSIVE', 'LOCAL', 'GLOBAL', 'VOLATILE'];
const PARAMETERS = ['TIMEZONE', 'WEEK_START', 'WEEK_OF_YEAR_POLICY', 'TIMESTAMP_TYPE_MAPPING', 'BINARY_INPUT_FORMAT', 'BINARY_OUTPUT_FORMAT',
  ...['DATE', 'TIME', 'TIMESTAMP', 'TIMESTAMP_NTZ', 'TIMESTAMP_LTZ', 'TIMESTAMP_TZ'].map((x) => `${x}_OUTPUT_FORMAT`),
  ...['DATE', 'TIME', 'TIMESTAMP'].map((x) => `${x}_INPUT_FORMAT`),
  'ERROR_ON_NONDETERMINISTIC_MERGE', 'ERROR_ON_NONDETERMINISTIC_UPDATE', 'NO_SUCH_PARAMETER'];
// Words that no query has, unless as a quoted name.
const NOT_IN_A_QUERY = ['CREATE', 'DROP', 'ALTER', 'UNDROP', 'UPDATE', 'DELETE', 'MERGE', 'COPY', 'PUT', 'REMOVE', 'GRANT', 'REVOKE', 'USE', 'CALL',
  'EXECUTE', 'PROCEDURE', 'FUNCTION'];
// The functions that TABLE(…) may hold.
const TABLE_FUNCTIONS = ['FLATTEN', 'GENERATOR', 'SPLIT_TO_TABLE', 'STRTOK_SPLIT_TO_TABLE', 'RESULT_SCAN'];
// Functions that tell about the account or the session, or that cost credits of their own.
const TELLS = /^(SYSTEM\$(?!TYPEOF$).*|CURRENT_(?!(DATE|TIME|TIMESTAMP|VERSION)$).*|ALL_USER_NAMES|INVOKER_.*|IS_.*(ROLE|SESSION|GROUP).*|.*_HISTORY.*|GETVARIABLE|IDENTIFIER_.*|SYS_CONTEXT|AI_.*)$/;

// Strings, quoted names, words, numbers and single characters, without the comments.
const tokens = (sql) => {
  const out = [];
  const re = /\/\*[\s\S]*?\*\/|--[^\n]*|\/\/[^\n]*|'(?:[^'\\]|\\[\s\S]|'')*'|"(?:[^"]|"")*"|[A-Za-z_][\w$]*|\d+(?:\.\d+)?(?:[eE][+-]?\d+)?|[ \t\r\n]+|[\s\S]/g;
  for (let m = re.exec(sql); m; m = re.exec(sql)) {
    if (!/^([ \t\r\n]|\/\*|--|\/\/)/.test(m[0])) out.push(/^[A-Za-z_]/.test(m[0]) ? m[0].toUpperCase() : m[0]);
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
  const column = (i) => t[i] === '~' && name(t[i + 1]) && t[i + 2] === '.' && name(t[i + 3]) && t[i + 4] !== '.';
  const skip = (i, words) => { while (words.includes(t[i])) i += 1; return i; };
  const exists = (i) => skip(i, ['IF', 'NOT', 'EXISTS']);

  if (/rec_(db|schema)/i.test(sql.replace(/REC_(DB|SCHEMA)/g, ''))) return 'REC_DB or REC_SCHEMA in another spelling';
  for (let i = 0; i < t.length; i += 1) {
    const [x, after] = [t[i], t[i + 1]];
    if (x === "'" || x === '"') return 'a string or a name without an end';
    if (x === '/' && after === '*') return 'a comment without an end';
    if (x === ';' || (x === '-' && after === '>' && t[i + 2] === '>')) return 'more than one statement';
    if (x === '@' || x.startsWith("'@")) return 'a stage';
    if (/^[^\x00-\x7f]/.test(x)) return 'a character that isn\'t ASCII outside a string';
    if (x === 'GRANTS') return 'GRANTS';
    if (['FROM', 'JOIN'].includes(x) && after && after[0] === "'" && after.includes('\\')) return 'a source in a string with a backslash';
    if (x === 'GET_DDL' && !(after === '(' && /^'(TABLE|VIEW|SEQUENCE)'$/i.test(t[i + 2]) && t[i + 3] === ',' && /^'~[A-Za-z_]\w*'$/.test(t[i + 4]))) return 'GET_DDL of something else than a name with ~';
    if (x === '.' && after === '.') return 'a name with two dots';
    if (word(x) && TELLS.test(x)) return `${x}, which tells about the account or the session`;
    if (x[0] === '"' && after === '(' && !['~', 'AS', 'WITH', 'RECURSIVE'].includes(t[i - 1])) return 'a function with a quoted name';
    if (x === 'IDENTIFIER' && after === '(' && !/^'~[A-Za-z_]\w*'$/.test(t[i + 2])) return 'IDENTIFIER of something else than a string with ~';
    if (x === 'TABLE' && after === '(' && !TABLE_FUNCTIONS.includes(t[i + 2]) && !/^'~[A-Za-z_]\w*'$/.test(t[i + 2])) return 'TABLE(…) of something that isn\'t known';
    if (['INTO', 'CLONE', 'REFERENCES'].includes(x) && !mine(i + 1)) return `${x} without a name that starts with ~`;
    // The database is empty, so PUBLIC and INFORMATION_SCHEMA are all that a name could reach in it.
    if (/^"?INFORMATION_SCHEMA"?$/.test(x) && (x[0] === '"' || t.slice(i - 2, i).join('') !== 'REC_DB.' || t[i - 3] === '.' || after !== '.' || !VIEWS.includes(t[i + 2]) || t[i + 3] === '(')) return 'INFORMATION_SCHEMA for something else than its usual views';
    if (/^"?PUBLIC"?$/.test(x) && after === '.') return 'the schema PUBLIC';
    if (x === 'REC_DB' && !(after === '.' && ['REC_SCHEMA', 'INFORMATION_SCHEMA'].includes(t[i + 2]))) return 'another schema of the database';
    // Three parts are a name with its database, but for a path into a VARIANT (v:a.b.c). The
    // value of a key in {'a': x.y.z} isn't such a path, and neither is a call or a NEXTVAL.
    let end = i;
    while (t[end + 1] === '.' && name(t[end + 2])) end += 2;
    const into = t[i - 1] === ':' && name(t[i - 2]) && t[end + 1] !== '(' && t[end] !== 'NEXTVAL';
    if (name(x) && x !== 'REC_DB' && !['.', '~'].includes(t[i - 1]) && !into && after === '.' && name(t[i + 2]) && t[i + 3] === '.' && name(t[i + 4])) return `a name in another database (${t.slice(i, i + 5).join('')})`;
  }

  const i = t[0] === '(' ? t.findIndex((x) => x !== '(') : 0;
  const query = () => {
    const bad = t.find((x) => NOT_IN_A_QUERY.includes(x));
    return bad ? `a query with ${bad}` : null;
  };
  switch (t[i]) {
    case 'SELECT': return query();
    case 'WITH': return t.includes('SELECT') ? query() : 'a WITH without SELECT';
    case 'SET': return query();
    case 'UNSET': return t.length === 2 && word(t[1]) ? null : 'an UNSET of more than one variable';
    case 'COMMIT': case 'ROLLBACK': return t.length === 1 ? null : `a ${t[i]} with more words`;
    case 'BEGIN': return t.length === 1 || (t.length === 2 && t[1] === 'TRANSACTION') ? null : 'a block';
    case 'INSERT': {
      const at = skip(1, ['OVERWRITE']);
      if (!['INTO', 'ALL', 'FIRST'].includes(t[at]) || !t.includes('INTO')) return 'an INSERT without INTO';
      return query(); // Each INTO is checked above.
    }
    case 'MERGE': return t[1] === 'INTO' ? null : 'a MERGE without INTO';
    case 'UPDATE': return mine(1) ? null : 'an UPDATE of a name that doesn\'t start with ~';
    case 'DELETE': return t[1] === 'FROM' && mine(2) ? null : 'a DELETE from a name that doesn\'t start with ~';
    case 'TRUNCATE': return mine(exists(skip(1, ['TABLE']))) ? null : 'a TRUNCATE of a name that doesn\'t start with ~';
    case 'COMMENT': {
      const at = exists(1);
      if (t[at] !== 'ON' || ![...KINDS, 'COLUMN'].includes(t[at + 1])) return 'a COMMENT on something else than a table, a view, a sequence or a column';
      return (t[at + 1] === 'COLUMN' ? column : mine)(exists(at + 2)) ? null : 'a COMMENT on a name that doesn\'t start with ~';
    }
    case 'DESCRIBE': case 'DESC':
      return ['TABLE', 'VIEW'].includes(t[1]) && mine(2) ? null : 'a DESCRIBE of something else than a table or a view with ~';
    case 'SHOW': {
      const at = t.lastIndexOf('IN');
      if (!['TABLES', 'VIEWS', 'COLUMNS', 'SEQUENCES', 'OBJECTS'].includes(t[1]) || at < 0) return 'a SHOW of something else than what is in the schema';
      const where = t.slice(at + 1).join('');
      return where === 'SCHEMAREC_DB.REC_SCHEMA' || (['TABLE', 'VIEW'].includes(t[at + 1]) && mine(at + 2) && /^(TABLE|VIEW)(~|REC_DB\.REC_SCHEMA\.)("[^"]*"|\w+)$/.test(where)) ? null : 'a SHOW in another place';
    }
    case 'ALTER':
      if (t[1] === 'SESSION') {
        const set = t[2] === 'SET' && t[4] === '=' && (t.length === 6 || (t.length === 7 && t[5] === '-'));
        return PARAMETERS.includes(t[3]) && (set || (t[2] === 'UNSET' && t.length === 4)) ? null : 'an ALTER SESSION of something else than one known parameter';
      }
      // falls through
    case 'CREATE': case 'DROP': case 'UNDROP': {
      const kind = skip(1, MODIFIERS);
      if (!KINDS.includes(t[kind])) return `${t[0]} of something else than a table, a view or a sequence`;
      if (!mine(exists(kind + 1))) return `${t[0]} of a name that doesn't start with ~`;
      const end = exists(kind + 1) + (t[exists(kind + 1)] === '~' ? 2 : 5);
      if (t[end] === 'LIKE' && !mine(end + 1)) return 'LIKE without a name that starts with ~';
      for (let j = kind; j < t.length; j += 1) {
        if ((t[j] === 'RENAME' && t[j + 1] === 'TO' && !mine(j + 2)) || (t[j] === 'SWAP' && !mine(j + 2))) return 'a new name that doesn\'t start with ~';
      }
      return null;
    }
    default: return `a statement that starts with ${t[i]}`;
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

  // The role has to be a small one, and the only one. Secondary roles would add all others that
  // the user has. What isn't the answer for none counts as some.
  const [[role, secondary]] = list('SELECT CURRENT_ROLE() R, CURRENT_SECONDARY_ROLES() S', 'R', 'S');
  // A name of its own kind: the everyday role of whoever calls isn't the one made for this.
  if (!/^SNOWMOCK_/.test(role)) throw new Error(`The role ${role} isn't one for this: its name has to start with SNOWMOCK_`);
  let none = false;
  try { none = JSON.parse(secondary).roles === ''; } catch (e) { /* not the answer for none */ }
  if (!none) throw new Error(`Secondary roles are on, or can't be read: ${secondary}`);

  // The database has to be empty, so that there is nothing in it to lose.
  const others = list(`SHOW SCHEMAS IN DATABASE ${IN_DATABASE}`, 'name').map(([n]) => n).filter((n) => !['PUBLIC', 'INFORMATION_SCHEMA'].includes(n));
  if (others.includes(NAME)) throw new Error(`The schema ${NAME} exists already`);
  if (others.length > 0) throw new Error(`${IN_DATABASE} isn't empty: it has other schemas`);
  for (const kind of ['OBJECTS', 'SEQUENCES', 'STAGES', 'USER FUNCTIONS', 'USER PROCEDURES']) {
    if (list(`SHOW ${kind} IN DATABASE ${IN_DATABASE}`, 'name').length > 0) throw new Error(`${IN_DATABASE} isn't empty: it has ${kind}`);
  }

  // Each case has a schema of its own. Only one that this run made is dropped:
  // CREATE SCHEMA fails when there is one of the name.
  let made = false;
  const make = () => {
    run(`CREATE SCHEMA ${SCHEMA}`);
    made = true;
    // A name without its database or schema has to mean one in here, and not in the place
    // where the session was before. `refusal` counts on it.
    const [[database, schema]] = list('SELECT CURRENT_DATABASE() D, CURRENT_SCHEMA() S', 'D', 'S');
    if (database !== IN_DATABASE || schema !== NAME) throw new Error(`The session isn't in the new schema, but in ${database}.${schema}`);
  };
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
