// Tests the recorder of the conformance cases: node scripts/record/conformance_test.js
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const body = fs.readFileSync(path.join(__dirname, 'conformance.js'), 'utf8');
const NAME = 'SNOWMOCK_RECORD_0123ABCD';
const DB = 'SNOWMOCK_TRIAL';
const SCHEMA = `${DB}.${NAME}`;
const NAMES = {U: 'THE_USER', R: 'THE_ROLE', W: 'THE_WAREHOUSE', A: 'THE_ACCOUNT', N: 'THE_ACCOUNT_NAME', O: 'THE_ORGANIZATION'};

// A stand-in for the account. It keeps what it is sent and knows which schemas exist.
// `results`: statement => {columns: [[name, type, nullable]], rows}. `fail`: statement => whether it fails.
const account = ({schemas = ['PUBLIC', 'INFORMATION_SCHEMA'], objects = {}, parameters = [], results = {}, fail = () => false, role = 'SNOWMOCK_RECORDER', place = () => ({D: DB, S: NAME}), secondary = '{"roles":"","value":""}', scanned = (rows) => rows} = {}) => {
  const a = {sent: [], schemas: [...schemas], variables: [], ids: []};
  const answer = (sql) => {
    a.sent.push(sql);
    if (fail(sql, a)) throw Object.assign(new Error(`no: ${sql}`), {code: 1003, state: '42000'});
    let m;
    if ((m = /^CREATE SCHEMA \w+\.(\w+)$/.exec(sql))) { a.schemas.push(m[1]); return []; }
    if ((m = /^DROP SCHEMA \w+\.(\w+)$/.exec(sql))) { a.schemas.splice(a.schemas.indexOf(m[1]), 1); return []; }
    if (sql.startsWith('SHOW SCHEMAS')) return a.schemas.map((name) => ({name}));
    if ((m = /^SHOW (.*) IN DATABASE \w+$/.exec(sql))) return (objects[m[1]] || []).map((name) => ({name}));
    if (sql === 'SHOW VARIABLES') return a.variables.map((name) => ({name}));
    if (sql.startsWith('SHOW PARAMETERS')) return parameters;
    if (sql.startsWith('SELECT CURRENT_USER()')) return [NAMES];
    if (sql.startsWith('SELECT CURRENT_DATABASE()')) return [place()];
    if (sql.startsWith('SELECT CURRENT_ROLE()')) return [{R: role, S: secondary}];
    if ((m = /^DESCRIBE RESULT '(\d+)'$/.exec(sql))) return results[a.ids[m[1]]].columns.map(([, type]) => ({type}));
    if ((m = /RESULT_SCAN\('(\d+)'\)\)$/.exec(sql))) return scanned(results[a.ids[m[1]]].rows).map((r) => [...r, ...r]);
    return results[sql] ? results[sql].rows : [];
  };
  a.snowflake = {createStatement: ({sqlText}) => ({
    execute() {
      const rows = answer(sqlText);
      this.id = a.ids.push(sqlText) - 1;
      let at = -1;
      const get = (n) => (typeof n === 'number' ? rows[at][n - 1] : rows[at][n]);
      return {next: () => ++at < rows.length, getColumnValue: get, getColumnValueAsString: get};
    },
    getQueryId() { return String(this.id); },
    getColumnName: (i) => results[sqlText].columns[i - 1][0],
    isColumnNullable: (i) => results[sqlText].columns[i - 1][2],
  })};
  a.record = (cases, name = NAME, db = DB) => JSON.parse(new Function('snowflake', 'IN_DATABASE', 'NAME', 'CASES', body)(a.snowflake, db, name, cases));
  a.changes = () => a.sent.filter((s) => !/^(SHOW|SELECT|DESCRIBE)/.test(s));
  return a;
};
const setup = (sql) => `== a.b\n+ ${sql.replace(/\n/g, '\n  ')}`;

// What a case may not say. Nothing is sent before the refusal.
const REFUSED = [
  'GRANT SELECT ON TABLE ~t TO ROLE R', 'revoke all on table ~t from role r', 'USE ROLE R', 'use other', 'USE SECONDARY ROLES ALL',
  'CREATE ROLE R', 'create or replace user u', 'ALTER ACCOUNT SET X = 1', 'DROP WAREHOUSE W', 'CREATE TRANSIENT DATABASE D2', 'DROP SCHEMA REC_DB.REC_SCHEMA',
  'UNDROP SCHEMA S', 'CREATE SECURITY INTEGRATION I', 'CREATE RESOURCE MONITOR M', 'CREATE /* x */ ROLE R', 'CREATE -- x\nROLE R', 'DROP DATABASE IF EXISTS D2',
  // Other kinds of objects, which a schema can hold.
  ...['MASKING POLICY', 'ROW ACCESS POLICY', 'TAG', 'SECRET', 'ALERT', 'STREAMLIT', 'NOTEBOOK', 'MODEL', 'SERVICE', 'GIT REPOSITORY', 'NETWORK RULE', 'STAGE', 'TASK', 'STREAM', 'PIPE', 'DYNAMIC TABLE', 'EXTERNAL TABLE']
    .flatMap((kind) => [`DROP ${kind} OTHER.X`, `CREATE OR REPLACE ${kind} ~x`]),
  // Names of another schema, or of none.
  'DROP TABLE OTHER_DB.S.T', 'DROP TABLE OTHER.T', 'DROP TABLE T', 'DROP TABLE OTHER_DB..T', 'DROP TABLE OTHER . T', 'DROP TABLE "Other"."T"', 'DROP TABLE IF EXISTS OTHER.T',
  'TRUNCATE OTHER.T', 'TRUNCATE TABLE T', 'TRUNCATE TABLE IF EXISTS S.T', 'DELETE FROM OTHER_DB..T', 'DELETE FROM T', 'UPDATE OTHER.T SET A = 1', 'update t set a = 1',
  'INSERT INTO "Other"."T" VALUES (1)', 'INSERT INTO T VALUES (1)', 'INSERT ALL INTO ~t INTO OTHER.T SELECT 1', 'MERGE INTO OTHER.T USING ~s ON 1 = 1 WHEN MATCHED THEN DELETE',
  'ALTER TABLE ~t RENAME TO OTHER.T', 'ALTER TABLE ~t SWAP WITH OTHER.T', 'CREATE TABLE ~t CLONE S.T', 'CREATE TABLE ~t LIKE S.T', 'CREATE TABLE ~t AS SELECT * FROM D2.S.T',
  'CREATE TABLE ~t.x (a INT)', 'DROP TABLE REC_DB.OTHER.T', 'SELECT * FROM REC_DB.OTHER_SCHEMA.T', 'CALL OTHER.P()', 'CALL P()', 'CREATE TABLE ~t (a INT REFERENCES OTHER.T (a))',
  'DROP TABLE IDENTIFIER(\'OTHER.T\')', "SELECT * FROM IDENTIFIER('D2.S.T')", "SELECT * FROM TABLE('OTHER.T')", 'SELECT * FROM IDENTIFIER($v)',
  'COMMENT ON DATABASE REC_DB IS \'x\'', "COMMENT ON SCHEMA PUBLIC IS 'x'", "COMMENT ON ROLE R IS 'x'", "COMMENT ON TABLE T IS 'x'",
  'REMOVE @OTHER.STG/a', 'COPY INTO @OTHER.STG/a FROM ~t OVERWRITE=TRUE', 'PUT file:///x @~s', 'SELECT $1 FROM @~s',
  // More than one statement, and comments and strings that could hide one.
  'SELECT 1; DROP TABLE OTHER.T', "SELECT 'http://x'; DROP TABLE OTHER.T", "SELECT 'a--b'; DROP SCHEMA PUBLIC", "SELECT 'a\\'; DROP TABLE OTHER.T", "SELECT 'open",
  'BEGIN DROP TABLE OTHER.T; END', "EXECUTE IMMEDIATE 'DROP DATABASE D2'", "EXECUTE IMMEDIATE 'BEGIN SELECT ''http://x''; DROP TABLE OTHER.T; END'",
  "EXECUTE IMMEDIATE 'BEGIN USE OTHER; END'", "EXECUTE IMMEDIATE 'GRANT ROLE A TO USER B'", "EXECUTE IMMEDIATE $v", "EXECUTE IMMEDIATE 'SELECT * FROM D2.S.T'",
  "EXECUTE IMMEDIATE 'BEGIN EXECUTE IMMEDIATE ''DROP TABLE T''; END'", "CREATE PROCEDURE ~p() RETURNS INT LANGUAGE SQL AS 'BEGIN DROP TABLE OTHER.T; END'",
  "CREATE PROCEDURE ~p() RETURNS INT LANGUAGE JAVASCRIPT AS 'return 1;'", "CREATE FUNCTION ~f() RETURNS INT LANGUAGE PYTHON AS 'x'",
  // Names that hide behind a colon, a quote or a number, AI functions and stages in strings.
  "SELECT {'a':OTHER.S.X}", "SELECT {'a':OTHER.S.SEQ.NEXTVAL}", "SELECT {'a':OTHER.S.F()}", "SELECT {'a':SNOWFLAKE.CORTEX.COMPLETE('m','p')}", 'SELECT v:a.b.c() FROM ~t', 'SELECT v:a.b.NEXTVAL FROM ~t',
  'SELECT * FROM "INFORMATION_SCHEMA".DATABASES', 'SELECT * FROM REC_DB."INFORMATION_SCHEMA".DATABASES', "SELECT SYS_CONTEXT('SNOWFLAKE$ENVIRONMENT','REGION')",
  "SELECT GET_DDL('WAREHOUSE','X')", "SELECT GET_DDL('TABLE','OTHER.T')", "SELECT AI_COMPLETE('m','p')", "SELECT $1 FROM '@OTHER.S.STG/f'", "SELECT $1 FROM '@\\x7e/f'", "SELECT $1 FROM '\\x40~/f'",
  'CREATE TABLE ~t (a INT DEFAULT 1REFERENCES a.b(c))', 'CREATE TABLE ~t COPY GRANTS LIKE a.b', 'ALTER TABLE ~t RENAME\u200bTO a.b', 'SELECT\u00a01',
  'SELECT 1; SELECT 2', 'SELECT * FROM OTHER..T', "WITH p AS PROCEDURE () RETURNS INT LANGUAGE SQL AS 'x' SELECT 1",
  'SELECT 1 ->> DROP DATABASE D2', 'COMMIT ->> USE ROLE R', 'CREATE TABLE ~t (a INT) ->> DROP TABLE PUBLIC.T', 'SELECT 1 - /* x */ > > SELECT 2',
  "WITH p AS PROCEDURE () RETURNS VARCHAR LANGUAGE JAVASCRIPT AS 'x' CALL p()", "WITH p AS PROCEDURE () RETURNS VARCHAR LANGUAGE SQL AS 'BEGIN SELECT 1; END' CALL p()",
  'WITH a AS (SELECT 1) DELETE FROM T', "SELECT 1 /* open", 'COMMIT WORK AND CHAIN', 'UNSET (a, b)', 'BEGIN SELECT 1',
  // Code in a string, whatever it says.
  "EXECUTE IMMEDIATE 'BEGIN -- x\\nDROP DATABASE D2; END'", "EXECUTE IMMEDIATE '\\x44ROP DATABASE D2'", "EXECUTE IMMEDIATE 'SELECT 1'", "EXECUTE IMMEDIATE 'SHOW USERS'",
  "CREATE PROCEDURE ~p() RETURNS INT LANGUAGE SQL AS 'BEGIN RETURN 1; END'", "CREATE FUNCTION ~f() RETURNS INT AS '1'", 'CALL ~p(1)', 'SELECT * FROM TABLE(~f(1))', 'DROP FUNCTION ~f(INT)',
  // Another spelling of the placeholders, which would reach the account as it is.
  'DROP TABLE rec_db.rec_schema.t', 'DROP TABLE REC_DB.rec_schema.t', 'SELECT * FROM Rec_Db.INFORMATION_SCHEMA.TABLES', 'DROP TABLE "REC_DB"."REC_SCHEMA"."T"',
  // The session.
  'ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 1', 'ALTER SESSION SET ROWS_PER_RESULTSET = 1', 'ALTER SESSION SET WEEK_START = 1 AUTOCOMMIT = FALSE', 'ALTER SESSION SET "AUTOCOMMIT" = FALSE',
  'ALTER SESSION UNSET WEEK_START, AUTOCOMMIT', 'ALTER SESSION ABORT ALL QUERIES',
  // Names in PUBLIC and functions that tell about the account.
  'SELECT * FROM PUBLIC.T', 'SELECT * FROM ~t, INFORMATION_SCHEMA.DATABASES', 'SELECT * FROM (INFORMATION_SCHEMA.APPLICABLE_ROLES)', 'SELECT * FROM TABLE(INFORMATION_SCHEMA.QUERY_HISTORY())',
  'SELECT * FROM TABLE(PUBLIC.P())', 'SELECT ALL_USER_NAMES()', 'SELECT "SYSTEM$ABORT_SESSION"(1)', "SELECT IS_ROLE_IN_SESSION('X')", "SELECT GETVARIABLE('X')", 'SELECT INVOKER_ROLE()',
  // What tells about the account.
  'SHOW USERS', 'SHOW DATABASES', 'SHOW TABLES', 'SHOW TABLES IN ACCOUNT', 'SHOW TABLES IN SCHEMA OTHER.S', 'DESC USER X', 'SELECT CURRENT_USER()', 'SELECT CURRENT_SCHEMA()',
  'SELECT * FROM TABLE(REC_DB.INFORMATION_SCHEMA.QUERY_HISTORY())', 'SELECT * FROM REC_DB.INFORMATION_SCHEMA.APPLICABLE_ROLES', 'SELECT * FROM SNOWFLAKE.ACCOUNT_USAGE.USERS',
  'SELECT SYSTEM$CANCEL_ALL_QUERIES(1)', 'ALTER SESSION SET AUTOCOMMIT = FALSE', 'ALTER USER U SET X = 1',
];
for (const sql of REFUSED) {
  const a = account();
  assert.throws(() => a.record(`== a.z\n+ SELECT 1\n\n${setup(sql)}`), /^Error: a\.b is refused, for/, sql);
  assert.deepStrictEqual(a.sent, [], sql);
}

// What it may say. All it changes outside the schema is the session.
const TAKEN = [
  'SELECT a.x, v:a.b.c FROM ~t a JOIN ~u b ON a.x = b.x', "SELECT TO_DATE('07.05.2024', 'DD.MM.YYYY'), 'it''s -- no comment'", 'SELECT 1 FROM ~t a WHERE a.x IS DISTINCT FROM a.y',
  'SELECT * FROM REC_DB.INFORMATION_SCHEMA.TABLES', 'SHOW TABLES IN SCHEMA REC_DB.REC_SCHEMA', 'SELECT ~s.NEXTVAL', "SELECT * FROM IDENTIFIER('~t')", "SELECT * FROM TABLE('~t')",
  'UPDATE ~t SET v = s.v FROM ~u s WHERE ~t.id = s.id', 'DROP TABLE REC_DB.REC_SCHEMA.T', 'ALTER TABLE ~t RENAME TO ~u', "COMMENT ON COLUMN ~t.a IS 'x'", 'CREATE OR REPLACE TEMPORARY TABLE ~t CLONE ~u',
  "SELECT GET_DDL('VIEW', '~v'), EXTRACT(year FROM '2024-01-01'::DATE), {'k': 1, 'm': [1, 2]}, 1e-3, .5, 'é'",
  'BEGIN TRANSACTION', 'ROLLBACK', "ALTER SESSION SET TIMEZONE = 'Asia/Tokyo'", 'ALTER SESSION UNSET WEEK_START', 'WITH RECURSIVE r (n) AS (SELECT 1) SELECT n FROM r', 'SELECT 1 - 2 > 3, INSERT(\'abc\', 1, 1, \'x\')',
  "SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1]'))) f", 'INSERT ALL WHEN x > 1 THEN INTO ~t ELSE INTO ~u SELECT 1 AS x', 'MERGE INTO ~t t USING ~u u ON t.a = u.a WHEN MATCHED THEN UPDATE SET a = 1 WHEN NOT MATCHED THEN INSERT VALUES (1)',
  "SELECT comment FROM REC_DB.INFORMATION_SCHEMA.TABLES WHERE table_schema = 'REC_SCHEMA'", 'SELECT * FROM (VALUES (1)) AS "V" ("a b")',
];
for (const sql of TAKEN) {
  const a = account();
  a.record(setup(sql));
  assert.deepStrictEqual(a.schemas, ['PUBLIC', 'INFORMATION_SCHEMA'], 'the schema is gone');
  assert(!a.sent.some((s) => s.includes('REC_DB') || s.includes('REC_SCHEMA') || s.includes('~')), sql);
  assert.deepStrictEqual(a.changes().filter((s) => /^(CREATE|DROP) SCHEMA/.test(s)), [`CREATE SCHEMA ${SCHEMA}`, `DROP SCHEMA ${SCHEMA}`]);
}

// It starts only in an empty database, with a name made for it.
const untouched = (a, why, ...args) => {
  assert.throws(() => a.record(setup('SELECT 1'), ...args), why);
  assert.deepStrictEqual(a.changes().filter((s) => !/^(ROLLBACK|ALTER SESSION|UNSET)/.test(s)), [], String(why));
};
untouched(account({schemas: ['PUBLIC', NAME]}), /exists already/);
untouched(account({schemas: ['PUBLIC', 'OTHER']}), /isn't empty: it has other schemas/);
for (const kind of ['OBJECTS', 'SEQUENCES', 'STAGES', 'USER FUNCTIONS', 'USER PROCEDURES']) {
  for (const role of ['ACCOUNTADMIN', 'SYSADMIN', 'EVERYDAY_ROLE', 'MY_SNOWMOCK_ROLE', null]) untouched(account({role}), /isn't one for this/, NAME);
for (const secondary of ['{"roles":"A,B","value":"ALL"}', null, '', 'ALL', '{}']) untouched(account({secondary}), /Secondary roles are on, or can't be read/, NAME);
untouched(account({objects: {[kind]: ['X']}}), new RegExp(`isn't empty: it has ${kind}`));
}
for (const name of ['PUBLIC', 'SNOWMOCK_RECORD_', `${NAME}; DROP SCHEMA X`]) untouched(account(), /is no name/, name);
for (const db of ['MY_DB', 'SNOWMOCK_A$$B', 'snowmock_x', 'SNOWMOCK_X; DROP']) untouched(account(), /has to start with SNOWMOCK_/, NAME, db);
untouched(account({parameters: [{key: 'WEEK_START', value: '7', default: '0', level: 'ACCOUNT'}]}), /WEEK_START isn't Snowflake's default/);
untouched(account({parameters: [{key: 'ROWS_PER_RESULTSET', value: '7', default: '0', level: 'USER'}]}), /ROWS_PER_RESULTSET/);

// A schema that this run didn't make is never dropped, and one that it made always.
let a = account({fail: (sql) => sql.startsWith('CREATE SCHEMA')});
assert.throws(() => a.record(setup('SELECT 1')), /no: CREATE SCHEMA/);
assert(!a.sent.some((s) => s.startsWith('DROP')));
const ONE = {columns: [['A', 'NUMBER(1,0)', false]], rows: [['1']]};
for (const [broken, why] of [['DESCRIBE RESULT', /no: DESCRIBE RESULT/], ['ROLLBACK', /no: ROLLBACK/]]) {
  a = account({results: {'SELECT 1': ONE}, fail: (sql) => sql.startsWith(broken)});
  assert.throws(() => a.record('== a.b\n> SELECT 1'), why);
  assert.deepStrictEqual(a.schemas, ['PUBLIC', 'INFORMATION_SCHEMA'], broken);
}
// The first error is the one that is told, also when the clean-up fails as well.
a = account({results: {'SELECT 1': ONE}, fail: (sql) => /^(DESCRIBE RESULT|ROLLBACK)/.test(sql)});
assert.throws(() => a.record('== a.b\n> SELECT 1'), /no: DESCRIBE RESULT/);
assert(!a.schemas.includes(NAME));
a = account({results: {'SELECT 1': ONE}, fail: (sql) => sql.startsWith('DROP SCHEMA')});
assert.throws(() => a.record('== a.b\n> SELECT 1'), new RegExp(`The schema ${SCHEMA} is left, drop it`));

// Answers: names, types, values, errors; the placeholders stand for the names.
const results = {
  [`SELECT * FROM ${SCHEMA}.t`]: {columns: [['A', 'NUMBER(1,0)', false], ['A', 'DATE', true]], rows: [['1', `in ${SCHEMA}.T of ${DB}`], ['2', null]]},
};
a = account({results, fail: (sql) => sql === 'SELECT nope'});
assert.deepStrictEqual(a.record('== a.b\n+ SET x = 1\n> SELECT * FROM ~t\n> SELECT nope\n'), [['a.b', [
  ['SET x = 1', null],
  ['SELECT * FROM ~t', {columns: [['A', 'NUMBER(1,0)', false], ['A', 'DATE', true]], rows: [['1', 'in ~T of REC_DB'], ['2', null]]}],
  ['SELECT nope', {error: ['1003', '42000', 'no: SELECT nope']}],
]]]);
// An answer with a name of the account, in another order or of an unknown type is none.
for (const [name, why] of [['the_user', /user/], ['THE_ROLE', /role/], ['THE_WAREHOUSE', /warehouse/], ['a THE_ACCOUNT b', /account/], ['THE_ACCOUNT_NAME', /account/], ['x the_organization y', /organization/]]) {
  a = account({results: {'SELECT 1': {...ONE, rows: [[name]]}}});
  assert.throws(() => a.record('== a.b\n> SELECT 1'), why);
  assert(!a.schemas.includes(NAME));
}
a = account({results: {'SELECT 1': {...ONE, rows: [['1'], ['2']]}}, scanned: (rows) => [...rows].reverse()});
assert.throws(() => a.record('== a.b\n> SELECT 1'), /another order/);
a = account({results: {'SELECT 1': {...ONE, rows: [['1'], ['2']]}}, scanned: (rows) => rows.slice(0, 1)});
assert.throws(() => a.record('== a.b\n> SELECT 1'), /rows are missing/);
a = account({results: {'SELECT 1': {...ONE, columns: [['A', 'GEOGRAPHY', true]]}}});
assert.throws(() => a.record('== a.b\n> SELECT 1'), /no form for a type/);

// A case that changes its session is read before the next statement, another one at its end.
const order = (cases) => {
  const b = account({results: {'SELECT 1': ONE, 'SELECT 2': ONE}});
  b.record(cases);
  return b.sent.filter((s) => /^(SELECT \d|DESCRIBE RESULT|ALTER SESSION SET WEEK)/.test(s)).map((s) => s.split(' ')[0] + (s.match(/^SELECT (\d)$/) || ['', ''])[1]);
};
assert.deepStrictEqual(order('== a.b\n> SELECT 1\n> SELECT 2').slice(0, 3), ['SELECT1', 'SELECT2', 'DESCRIBE']);
assert.deepStrictEqual(order('== a.b\n> SELECT 1\n+ ALTER SESSION SET WEEK_START = 1').slice(0, 2), ['SELECT1', 'DESCRIBE']);
assert.throws(() => account().record('== a.b\n+ ALTER SESSION SET WEEK_START = 1\n> SELECT LAST_QUERY_ID()'), /looks for its last query/);

// What the session has is unset before each case, but for AUTOCOMMIT.
a = account({parameters: ['WEEK_START', 'AUTOCOMMIT'].map((key) => ({key, value: '1', default: '1', level: 'SESSION'}))});
a.variables.push('OLD');
a.record(setup('SELECT 1'));
assert(a.sent.indexOf('UNSET "OLD"') < a.sent.indexOf('SELECT 1') && a.sent.includes('ALTER SESSION UNSET WEEK_START'));
assert(!a.sent.some((s) => s.includes('AUTOCOMMIT')));
assert.throws(() => account().record('== a.b\n@session two\n+ SELECT 1'), /one session/);
// When the session isn't in the new schema, no case runs, and the schema is dropped.
for (const place of [{D: 'USERS_OWN', S: 'PUBLIC'}, {D: DB, S: 'PUBLIC'}, {D: 'USERS_OWN', S: NAME}, {D: null, S: null}]) {
  a = account({results: {'SELECT 1': ONE}, place: () => place});
  assert.throws(() => a.record('== a.b\n> SELECT 1'), /The session isn't in the new schema/);
  assert(!a.sent.includes('SELECT 1') && !a.schemas.includes(NAME));
}
// Each case has its own schema, and the first one that fails ends the run.
a = account({results: {'SELECT 1': ONE, 'SELECT 2': ONE}});
assert.deepStrictEqual(a.record('== a.b\n> SELECT 1\n\n== a.c\n> SELECT 2').map(([id]) => id), ['a.b', 'a.c']);
assert.deepStrictEqual(a.changes(), [`ALTER SESSION SET TIMEZONE = 'UTC'`, `CREATE SCHEMA ${SCHEMA}`, 'ROLLBACK', `DROP SCHEMA ${SCHEMA}`, `ALTER SESSION SET TIMEZONE = 'UTC'`,
  `CREATE SCHEMA ${SCHEMA}`, 'ROLLBACK', `DROP SCHEMA ${SCHEMA}`, `ALTER SESSION SET TIMEZONE = 'UTC'`]);
a = account({results: {'SELECT 1': {...ONE, columns: [['A', 'GEOGRAPHY', true]]}, 'SELECT 2': ONE}});
assert.throws(() => a.record('== a.b\n> SELECT 1\n\n== a.c\n> SELECT 2'), /a\.b: no form/);
assert(!a.sent.includes('SELECT 2') && !a.schemas.includes(NAME));
// The sentence about the role is cut from an error.
a = account({fail: (sql) => { if (sql === 'SELECT x') throw Object.assign(new Error('no x. Your primary role THE_ROLE must\nhave it'), {code: 2003, state: '42S02'}); return false; }});
assert.deepStrictEqual(a.record('== a.b\n> SELECT x')[0][1][0][1], {error: ['2003', '42S02', 'no x.']});
console.log(`ok: ${REFUSED.length} statements refused, ${TAKEN.length} taken`);
