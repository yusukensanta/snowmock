// Tests what the recorder refuses: node scripts/record/conformance_test.js
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');

const body = fs.readFileSync(path.join(__dirname, 'conformance.js'), 'utf8');
const load = (snowflake, args) => new Function('snowflake', 'IN_DATABASE', 'NAME', 'CASES', body)(snowflake, ...args);
const NAME = 'SNOWMOCK_RECORD_0123ABCD';

// A stand-in for the account: it keeps what it is sent, and knows which schemas exist.
const account = (schemas = [], fail = () => false) => {
  const sent = [];
  const statement = ({sqlText}) => ({
    execute: () => {
      sent.push(sqlText);
      if (fail(sqlText)) throw Object.assign(new Error('no'), {code: 1, state: '42000'});
      const made = /^CREATE SCHEMA \w+\.(\w+)$/.exec(sqlText);
      const gone = /^DROP SCHEMA \w+\.(\w+)$/.exec(sqlText);
      if (made) schemas.push(made[1]);
      if (gone) schemas.splice(schemas.indexOf(gone[1]), 1);
      const names = ['THE_USER', 'THE_ROLE', 'THE_WAREHOUSE', 'THE_ACCOUNT', 'THE_ACCOUNT_NAME', 'THE_ORGANIZATION'];
      const rows = sqlText.startsWith('SHOW SCHEMAS') ? schemas.map((n) => ({name: n}))
        : sqlText.startsWith('SELECT CURRENT_USER()') ? [Object.fromEntries('URWANO'.split('').map((k, i) => [k, names[i]]))]
        : [];
      let at = -1;
      return {next: () => ++at < rows.length, getColumnValue: (n) => rows[at][n], getColumnValueAsString: (n) => rows[at][n]};
    },
    getQueryId: () => 'id',
  });
  return {sent, schemas, snowflake: {createStatement: statement}};
};

const refused = (sql, why) => {
  const a = account();
  assert.throws(() => load(a.snowflake, ['D', NAME, `== a.b\n+ SELECT 1\n> ${sql.replace(/\n/g, '\n  ')}`]), why, sql);
  assert.deepStrictEqual(a.sent, [], 'nothing was sent before the refusal');
};

for (const sql of ['GRANT SELECT ON TABLE ~t TO ROLE R', 'revoke all on ~t from role r', "EXECUTE IMMEDIATE 'GRANT ROLE A TO USER B'"]) refused(sql, /for a grant/);
for (const sql of ['USE ROLE R', 'use other', 'USE SECONDARY ROLES ALL', "EXECUTE IMMEDIATE 'USE SCHEMA S'"]) refused(sql, /for USE/);
for (const sql of [
  'CREATE ROLE R', 'create or replace user u', 'ALTER ACCOUNT SET X = 1', 'DROP WAREHOUSE W', 'CREATE TRANSIENT DATABASE D2',
  'DROP SCHEMA REC_DB.REC_SCHEMA', 'UNDROP SCHEMA S', 'CREATE SECURITY INTEGRATION I', 'CREATE RESOURCE MONITOR M',
  'CREATE /* x */ ROLE R', 'CREATE -- x\nROLE R', 'DROP DATABASE IF EXISTS D2', "EXECUTE IMMEDIATE 'DROP DATABASE D2'",
]) refused(sql, /for an object outside a schema/);
for (const sql of [
  'DROP TABLE OTHER_DB.S.T', 'DROP TABLE OTHER_SCHEMA.T', 'SELECT * FROM REC_DB.OTHER_SCHEMA.T', 'INSERT INTO "Other"."T" VALUES (1)',
  'ALTER TABLE ~t RENAME TO OTHER_SCHEMA.T', 'TRUNCATE TABLE IF EXISTS S.T', "SELECT * FROM IDENTIFIER('D2.S.T')",
  'CREATE TABLE ~t CLONE S.T', 'CREATE TABLE ~t AS SELECT * FROM D2.S.T',
]) refused(sql, /for a name in another schema/);

const passes = [
  'SELECT a.x, v:a.b.c FROM ~t a JOIN ~u b ON a.x = b.x', "SELECT TO_DATE('07.05.2024', 'DD.MM.YYYY')",
  'SELECT * FROM REC_DB.INFORMATION_SCHEMA.TABLES', 'SHOW TABLES IN SCHEMA REC_DB.REC_SCHEMA', 'SELECT ~s.NEXTVAL',
  'SELECT 1 FROM ~t a WHERE a.x IS DISTINCT FROM a.y', 'UPDATE ~t SET v = s.v FROM ~u s WHERE ~t.id = s.id',
];
for (const sql of passes) {
  // Setup statements alone, so that the stand-in needs no results.
  const a = account();
  load(a.snowflake, ['D', NAME, `== a.b\n+ ${sql}`]);
  assert.deepStrictEqual(a.schemas, [], 'the schema is gone');
  assert(!a.sent.some((s) => s.includes('REC_')), 'the placeholders are replaced');
  assert(a.sent.filter((s) => /^(CREATE|DROP)/.test(s)).every((s) => /^(CREATE|DROP) SCHEMA D\.SNOWMOCK_RECORD_0123ABCD$/.test(s)));
}

// A schema that exists is neither used nor dropped.
let a = account([NAME]);
assert.throws(() => load(a.snowflake, ['D', NAME, '== a.b\n+ SELECT 1']), /exists already/);
assert(!a.sent.some((s) => /^(CREATE|DROP|SELECT 1)/.test(s)));
assert.deepStrictEqual(a.schemas, [NAME]);
// Also when it is made between the look and the CREATE.
a = account([], (sql) => sql.startsWith('CREATE SCHEMA'));
assert.throws(() => load(a.snowflake, ['D', NAME, '== a.b\n+ SELECT 1']));
assert(!a.sent.some((s) => s.startsWith('DROP')));
// An error of the recorder drops the schema.
a = account([], (sql) => sql.startsWith('DESCRIBE RESULT'));
assert.throws(() => load(a.snowflake, ['D', NAME, '== a.b\n> SELECT 1']));
assert.deepStrictEqual(a.schemas, []);
// Only a generated name will do.
for (const name of ['PUBLIC', 'SNOWMOCK_RECORD_', 'SNOWMOCK_RECORD_0123ABCD; DROP SCHEMA X']) {
  a = account();
  assert.throws(() => load(a.snowflake, ['D', name, '== a.b\n+ SELECT 1']), /is no name/);
  assert.deepStrictEqual(a.sent, []);
}
console.log('ok');
