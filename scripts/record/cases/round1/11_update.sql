-- UPDATE: counts, NULL in WHERE, assignments that need a cast, and joins.

-- case: update.result_shape
-- An UPDATE answers with two counts. The second one counts joined rows that
-- hit a target row more than once, so it is 0 without FROM.
CREATE OR REPLACE TABLE u1 (id INT, v VARCHAR, n NUMBER(10,2));
INSERT INTO u1 VALUES (1, 'a', 1.5), (2, 'b', 2.5), (3, NULL, NULL);
UPDATE u1 SET v = 'z' WHERE id = 1;
UPDATE u1 SET v = 'z' WHERE id = 1;
UPDATE u1 SET v = v;
UPDATE u1 SET v = 'q' WHERE id = 999;
UPDATE u1 SET n = n + 1, v = UPPER(v);
SELECT * FROM u1 ORDER BY id;
UPDATE u1 SET v = NULL, n = NULL WHERE id = 2;
SELECT * FROM u1 ORDER BY id;

-- case: update.null_in_where
-- Rows for which the condition is NULL are not updated.
CREATE OR REPLACE TABLE u2 (id INT, v VARCHAR, n INT);
INSERT INTO u2 VALUES (1, 'a', 10), (2, NULL, 20), (3, 'c', NULL), (4, NULL, NULL);
UPDATE u2 SET n = -1 WHERE v <> 'a';
SELECT * FROM u2 ORDER BY id;
UPDATE u2 SET n = -2 WHERE NOT (v = 'a');
UPDATE u2 SET n = -3 WHERE v NOT IN ('a', NULL);
UPDATE u2 SET n = -4 WHERE v = NULL;
UPDATE u2 SET n = -5 WHERE n > 0 OR NULL;
SELECT * FROM u2 ORDER BY id;
UPDATE u2 SET n = -6 WHERE v IS NULL;
UPDATE u2 SET v = 'filled' WHERE v IS DISTINCT FROM 'a' AND n IS NOT DISTINCT FROM -6;
SELECT * FROM u2 ORDER BY id;

-- case: update.set_sees_old_values
-- Every right-hand side reads the row as it was before the statement, so two
-- columns can be swapped, and a column assigned twice is an error.
CREATE OR REPLACE TABLE u3 (a INT, b INT, c INT);
INSERT INTO u3 VALUES (1, 2, 3);
UPDATE u3 SET a = b, b = a;
SELECT * FROM u3;
UPDATE u3 SET a = a + 10, c = a;
SELECT * FROM u3;
UPDATE u3 SET a = 1, a = 2;
UPDATE u3 SET u3.a = 5;
UPDATE u3 t SET t.a = 6;
UPDATE u3 AS t SET a = t.b + 100;
SELECT * FROM u3;
UPDATE u3 SET (a, b) = (7, 8);
UPDATE u3 SET a = DEFAULT;
SELECT * FROM u3;

-- case: update.cast_on_assign
-- The assigned value is converted to the column's type: strings to numbers and
-- dates, numbers to strings, rounding to the column's scale, booleans.
CREATE OR REPLACE TABLE u4 (id INT, n NUMBER(5,2), i INT, s VARCHAR(5), d DATE, b BOOLEAN, f FLOAT, ts TIMESTAMP_NTZ);
INSERT INTO u4 (id) VALUES (1);
UPDATE u4 SET n = '12.345';
UPDATE u4 SET n = 1.005;
UPDATE u4 SET n = 1.015::FLOAT;
SELECT n FROM u4;
UPDATE u4 SET i = 2.5;
SELECT i FROM u4;
UPDATE u4 SET i = -2.5;
SELECT i FROM u4;
UPDATE u4 SET i = '7';
UPDATE u4 SET i = ' 8 ';
UPDATE u4 SET i = TRUE;
SELECT i FROM u4;
UPDATE u4 SET s = 123;
UPDATE u4 SET s = 1.50;
SELECT s FROM u4;
UPDATE u4 SET s = TRUE;
SELECT s FROM u4;
UPDATE u4 SET s = DATE '2024-02-29';
UPDATE u4 SET d = '2024-02-29';
UPDATE u4 SET d = '2024-02-29 13:14:15';
UPDATE u4 SET d = TIMESTAMP '2024-03-01 23:59:59';
SELECT d FROM u4;
UPDATE u4 SET d = 19000;
UPDATE u4 SET b = 'yes';
UPDATE u4 SET b = 0;
UPDATE u4 SET b = 2;
SELECT b FROM u4;
UPDATE u4 SET b = 'maybe';
UPDATE u4 SET f = '1e3';
UPDATE u4 SET f = 'inf';
SELECT f FROM u4;
UPDATE u4 SET ts = '2024-01-02';
UPDATE u4 SET ts = DATE '2024-01-03';
SELECT ts FROM u4;
UPDATE u4 SET ts = 1700000000;
SELECT ts FROM u4;
SELECT * FROM u4;

-- case: update.overflow
-- Values that don't fit: too many digits, a string longer than the column,
-- text that isn't a number or a date. The statement fails as a whole and
-- changes nothing, also when only one of several rows is bad.
CREATE OR REPLACE TABLE u5 (id INT, n NUMBER(5,2), s VARCHAR(3), t TINYINT, d DATE);
INSERT INTO u5 VALUES (1, 1, 'a', 1, '2024-01-01'), (2, 2, 'b', 2, '2024-01-02');
UPDATE u5 SET n = 1000;
UPDATE u5 SET n = 999.995;
UPDATE u5 SET n = 999.994;
UPDATE u5 SET n = -999.999;
UPDATE u5 SET n = n * 1000 WHERE id = 2;
UPDATE u5 SET s = 'abcd';
UPDATE u5 SET s = 'abc ';
UPDATE u5 SET s = 12345;
UPDATE u5 SET s = IFF(id = 2, 'toolong', 'ok');
UPDATE u5 SET t = 300;
UPDATE u5 SET t = 99999999999;
UPDATE u5 SET n = 'abc';
UPDATE u5 SET n = '';
UPDATE u5 SET d = 'not a date';
UPDATE u5 SET d = '2024-02-30';
UPDATE u5 SET n = 1 / 0;
UPDATE u5 SET n = 1 / (id - 2);
SELECT * FROM u5 ORDER BY id;

-- case: update.not_null
-- NULL into a NOT NULL column, directly, from an expression and for one row
-- of many; a NOT NULL column with a default.
CREATE OR REPLACE TABLE u6 (id INT NOT NULL, v VARCHAR NOT NULL, w VARCHAR NOT NULL DEFAULT 'dflt', x INT);
INSERT INTO u6 (id, v) VALUES (1, 'a'), (2, 'b');
UPDATE u6 SET v = NULL;
UPDATE u6 SET v = NULL WHERE id = 999;
UPDATE u6 SET v = NULLIF(v, 'b');
UPDATE u6 SET v = x::VARCHAR;
UPDATE u6 SET w = NULL WHERE id = 1;
UPDATE u6 SET w = DEFAULT WHERE id = 1;
UPDATE u6 SET id = NULL WHERE FALSE;
UPDATE u6 SET v = (SELECT NULL);
UPDATE u6 SET v = (SELECT 'x' WHERE FALSE);
SELECT * FROM u6 ORDER BY id;

-- case: update.from_single_match
-- UPDATE ... FROM with exactly one source row per target row, with a subquery
-- as the source, and with target rows that find no partner (left unchanged).
CREATE OR REPLACE TABLE u7 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE u7_src (id INT, v VARCHAR);
INSERT INTO u7 VALUES (1, 'a'), (2, 'b'), (3, 'c'), (NULL, 'n');
INSERT INTO u7_src VALUES (1, 'A'), (2, 'B'), (9, 'X'), (NULL, 'N');
UPDATE u7 SET v = u7_src.v FROM u7_src WHERE u7.id = u7_src.id;
SELECT * FROM u7 ORDER BY id;
UPDATE u7 t SET v = s.v || '!' FROM (SELECT id, v FROM u7_src WHERE id < 2) s WHERE t.id = s.id;
SELECT * FROM u7 ORDER BY id;
UPDATE u7 SET v = 'all' FROM u7_src WHERE u7_src.id = 9;
SELECT * FROM u7 ORDER BY id;
UPDATE u7 SET v = v FROM u7_src WHERE u7.id = u7_src.id;
UPDATE u7 SET v = u7_src.v FROM u7_src;

-- case: update.from_multiple_matches
-- Several source rows for one target row. By default one of them wins and the
-- second count reports the extra matches; with the session parameter on, the
-- statement fails instead. The winning value is not fixed, so only counts and
-- same-valued duplicates are read back.
CREATE OR REPLACE TABLE u8 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE u8_src (id INT, v VARCHAR);
INSERT INTO u8 VALUES (1, 'a'), (2, 'b'), (3, 'c');
INSERT INTO u8_src VALUES (1, 'X'), (1, 'X'), (1, 'X'), (2, 'Y'), (2, 'Y');
SHOW PARAMETERS LIKE 'ERROR_ON_NONDETERMINISTIC_UPDATE' IN SESSION;
UPDATE u8 SET v = u8_src.v FROM u8_src WHERE u8.id = u8_src.id;
SELECT * FROM u8 ORDER BY id;
INSERT INTO u8_src VALUES (3, 'P'), (3, 'Q');
--@ volatile
UPDATE u8 SET v = u8_src.v FROM u8_src WHERE u8.id = u8_src.id AND u8.id = 3;
SELECT COUNT(*) FROM u8 WHERE id = 3 AND v IN ('P', 'Q');
ALTER SESSION SET ERROR_ON_NONDETERMINISTIC_UPDATE = TRUE;
UPDATE u8 SET v = u8_src.v FROM u8_src WHERE u8.id = u8_src.id AND u8.id = 3;
UPDATE u8 SET v = u8_src.v FROM u8_src WHERE u8.id = u8_src.id AND u8.id = 1;
UPDATE u8 SET v = 'k' FROM u8_src WHERE u8.id = u8_src.id AND u8.id = 3;
ALTER SESSION SET ERROR_ON_NONDETERMINISTIC_UPDATE = FALSE;
UPDATE u8 SET v = 'k' FROM u8_src WHERE u8.id = u8_src.id;
SELECT * FROM u8 ORDER BY id;
ALTER SESSION UNSET ERROR_ON_NONDETERMINISTIC_UPDATE;

-- case: update.from_two_tables
-- Two tables in FROM, and the target named again in FROM under an alias.
CREATE OR REPLACE TABLE u9 (id INT, total INT);
CREATE OR REPLACE TABLE u9_a (id INT, x INT);
CREATE OR REPLACE TABLE u9_b (id INT, y INT);
INSERT INTO u9 VALUES (1, 0), (2, 0), (3, 0);
INSERT INTO u9_a VALUES (1, 10), (2, 20);
INSERT INTO u9_b VALUES (1, 1), (3, 3);
UPDATE u9 SET total = a.x + b.y FROM u9_a a, u9_b b WHERE u9.id = a.id AND a.id = b.id;
SELECT * FROM u9 ORDER BY id;
UPDATE u9 SET total = prev.total + 1 FROM u9 prev WHERE u9.id = prev.id + 1;
SELECT * FROM u9 ORDER BY id;
UPDATE u9 SET total = x FROM u9_a JOIN u9_b ON u9_a.id = u9_b.id WHERE u9.id = u9_a.id;
SELECT * FROM u9 ORDER BY id;

-- case: update.subquery_values
-- Scalar subqueries on the right: correlated, empty (gives NULL) and one that
-- returns more than one row.
CREATE OR REPLACE TABLE u10 (id INT, v INT);
CREATE OR REPLACE TABLE u10_src (id INT, v INT);
INSERT INTO u10 VALUES (1, 0), (2, 0), (3, 0);
INSERT INTO u10_src VALUES (1, 10), (2, 20), (2, 21);
UPDATE u10 SET v = (SELECT MAX(v) FROM u10_src s WHERE s.id = u10.id);
SELECT * FROM u10 ORDER BY id;
UPDATE u10 SET v = (SELECT v FROM u10_src s WHERE s.id = u10.id) WHERE id = 1;
UPDATE u10 SET v = (SELECT v FROM u10_src s WHERE s.id = u10.id) WHERE id = 2;
UPDATE u10 SET v = (SELECT COUNT(*) FROM u10);
SELECT * FROM u10 ORDER BY id;
UPDATE u10 SET v = v + 1 WHERE id IN (SELECT id FROM u10_src);
SELECT * FROM u10 ORDER BY id;

-- case: update.errors
-- Missing table or column, an aggregate or window function in SET, a wrong
-- type in WHERE, and syntax slips.
CREATE OR REPLACE TABLE u11 (id INT, v VARCHAR);
INSERT INTO u11 VALUES (1, 'a');
UPDATE no_such_table_u SET v = 1;
UPDATE u11 SET nope = 1;
UPDATE u11 SET v = nope;
UPDATE u11 SET v = 'x' WHERE nope = 1;
UPDATE u11 SET id = COUNT(*);
UPDATE u11 SET id = ROW_NUMBER() OVER (ORDER BY id);
UPDATE u11 SET v = 'x' WHERE 'abc';
UPDATE u11 SET;
UPDATE u11 SET v;
UPDATE u11 v = 'x';
UPDATE u11 SET v = 'x' LIMIT 1;
UPDATE u11 SET v = 'x' ORDER BY id;
UPDATE u11 SET id = 'abc';
UPDATE u11 SET v = 'x' FROM no_such_table_u WHERE TRUE;
SELECT * FROM u11;
