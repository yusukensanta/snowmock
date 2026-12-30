import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { gunzipSync } from 'node:zlib';
import { afterAll, beforeAll, expect, test } from 'vitest';
import { connect, destroy, query } from './helpers.mjs';

// PUT and GET: the driver transfers the files itself, as the answer tells it.
let connection;
let dir;

beforeAll(async () => {
  connection = await connect();
  dir = await mkdtemp(join(tmpdir(), 'snowmock-node-'));
  await query(connection, 'create or replace database node_files');
  await query(connection, 'create stage s');
  await query(connection, 'create table t (id int, n varchar)');
});

afterAll(async () => {
  await query(connection, 'drop database node_files');
  await destroy(connection);
  await rm(dir, { recursive: true });
});

test('PUT, COPY and GET of several files', async () => {
  await writeFile(join(dir, 'part_0.csv'), '0,x\n');
  await writeFile(join(dir, 'part_1 a.csv'), '1,y\n');
  const put = await query(connection, `PUT 'file://${dir}/part_*.csv' @s/in`);
  expect(put.rows.map((r) => r.status)).toEqual(['UPLOADED', 'UPLOADED']);
  const again = await query(connection, `PUT 'file://${dir}/part_0.csv' @s/in`);
  expect(again.rows.map((r) => r.status)).toEqual(['SKIPPED']);
  await query(connection, 'COPY INTO t FROM @s');
  const loaded = await query(connection, 'select id, n from t order by id');
  expect(loaded.rows).toEqual([{ ID: 0, N: 'x' }, { ID: 1, N: 'y' }]);

  const out = join(dir, 'out');
  await mkdir(out);
  const got = await query(connection, `GET @s 'file://${out}'`);
  expect(got.rows.map((r) => r.status)).toEqual(['DOWNLOADED', 'DOWNLOADED']);
  // Each file has its own content, so the URLs are in the files' order.
  expect(gunzipSync(await readFile(join(out, 'part_0.csv.gz'))).toString()).toBe('0,x\n');
  expect(gunzipSync(await readFile(join(out, 'part_1 a.csv.gz'))).toString()).toBe('1,y\n');
});

test('GET of no file', async () => {
  const got = await query(connection, `GET @s/nothing 'file://${dir}'`);
  expect(got.rows).toEqual([]);
  // The driver takes this one for a query, by its first word, and fails on
  // the answer, as it does when such a GET finds files.
  const commented = query(connection, `/* none */ GET @s/nothing 'file://${dir}'`);
  await expect(commented).rejects.toThrow('RESULT_SCAN');
});
