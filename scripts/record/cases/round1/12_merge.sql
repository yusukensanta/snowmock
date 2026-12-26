-- MERGE: result columns for each mix of clauses, conditions, duplicates in the source.

-- case: merge.result_columns
-- The answer has one count per kind of action that the statement names, so the
-- columns differ between an insert-only, an update-only, a delete-only and a
-- full MERGE.
CREATE OR REPLACE TABLE m1 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE m1_src (id INT, v VARCHAR);
INSERT INTO m1 VALUES (1, 'a'), (2, 'b'), (3, 'c');
INSERT INTO m1_src VALUES (2, 'B'), (3, 'C'), (4, 'D'), (5, 'E');
MERGE INTO m1 USING m1_src s ON m1.id = s.id WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
MERGE INTO m1 USING m1_src s ON m1.id = s.id WHEN MATCHED THEN UPDATE SET v = s.v;
MERGE INTO m1 USING m1_src s ON m1.id = s.id WHEN MATCHED THEN DELETE;
SELECT * FROM m1 ORDER BY id;
MERGE INTO m1 USING m1_src s ON m1.id = s.id
  WHEN MATCHED THEN UPDATE SET v = s.v
  WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
MERGE INTO m1 USING m1_src s ON m1.id = s.id
  WHEN MATCHED THEN DELETE
  WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
MERGE INTO m1 USING m1_src s ON m1.id = s.id
  WHEN MATCHED AND s.id = 2 THEN DELETE
  WHEN MATCHED THEN UPDATE SET v = 'upd'
  WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
SELECT * FROM m1 ORDER BY id;
MERGE INTO m1 USING m1_src s ON m1.id = s.id
  WHEN MATCHED AND s.id = 3 THEN UPDATE SET v = 'three'
  WHEN MATCHED AND s.id = 4 THEN DELETE;
SELECT * FROM m1 ORDER BY id;

-- case: merge.conditions
-- Clauses are tried in order and the first whose condition holds wins. A row
-- for which no condition holds is left alone. A condition that is NULL counts
-- as not holding.
CREATE OR REPLACE TABLE m2 (id INT, v VARCHAR, n INT);
CREATE OR REPLACE TABLE m2_src (id INT, v VARCHAR, n INT);
INSERT INTO m2 VALUES (1, 'a', 1), (2, 'b', 2), (3, 'c', NULL), (4, 'd', 4);
INSERT INTO m2_src VALUES (1, 'A', 10), (2, 'B', NULL), (3, 'C', 30), (5, 'E', 50), (6, 'F', NULL), (7, 'G', 70);
MERGE INTO m2 t USING m2_src s ON t.id = s.id
  WHEN MATCHED AND s.n > 5 THEN UPDATE SET v = s.v, n = s.n
  WHEN MATCHED AND t.n > 100 THEN DELETE
  WHEN NOT MATCHED AND s.n > 60 THEN INSERT (id, v, n) VALUES (s.id, s.v, s.n)
  WHEN NOT MATCHED AND s.n IS NULL THEN INSERT (id, v) VALUES (s.id, 'null n');
SELECT * FROM m2 ORDER BY id;
MERGE INTO m2 t USING m2_src s ON t.id = s.id
  WHEN MATCHED AND t.n = s.n THEN DELETE
  WHEN MATCHED THEN UPDATE SET n = -1;
SELECT * FROM m2 ORDER BY id;

-- case: merge.clause_order_errors
-- A clause without a condition must be the last of its kind; what happens
-- when it is not, and when there is no WHEN clause at all.
CREATE OR REPLACE TABLE m3 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE m3_src (id INT, v VARCHAR);
INSERT INTO m3 VALUES (1, 'a');
INSERT INTO m3_src VALUES (1, 'A'), (2, 'B');
MERGE INTO m3 USING m3_src s ON m3.id = s.id
  WHEN MATCHED THEN UPDATE SET v = s.v
  WHEN MATCHED AND s.id = 1 THEN DELETE;
MERGE INTO m3 USING m3_src s ON m3.id = s.id
  WHEN MATCHED THEN UPDATE SET v = s.v
  WHEN MATCHED THEN DELETE;
MERGE INTO m3 USING m3_src s ON m3.id = s.id
  WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v)
  WHEN NOT MATCHED AND s.id = 2 THEN INSERT (id) VALUES (s.id);
MERGE INTO m3 USING m3_src s ON m3.id = s.id;
MERGE INTO m3 USING m3_src s ON m3.id = s.id WHEN NOT MATCHED THEN UPDATE SET v = s.v;
MERGE INTO m3 USING m3_src s ON m3.id = s.id WHEN MATCHED THEN INSERT (id) VALUES (s.id);
MERGE INTO m3 USING m3_src s ON m3.id = s.id WHEN NOT MATCHED THEN DELETE;
SELECT * FROM m3 ORDER BY id;

-- case: merge.insert_forms
-- INSERT without a column list, with fewer columns (the rest get their
-- default or NULL), with DEFAULT, with the wrong number of values, and a
-- value that reads the target, which has no row there.
CREATE OR REPLACE TABLE m4 (id INT, v VARCHAR DEFAULT 'dflt', n INT NOT NULL DEFAULT 7);
CREATE OR REPLACE TABLE m4_src (id INT, v VARCHAR);
INSERT INTO m4_src VALUES (1, 'A'), (2, 'B'), (3, 'C'), (4, 'D');
MERGE INTO m4 USING m4_src s ON m4.id = s.id WHEN NOT MATCHED AND s.id = 1 THEN INSERT VALUES (s.id, s.v, 1);
MERGE INTO m4 USING m4_src s ON m4.id = s.id WHEN NOT MATCHED AND s.id = 2 THEN INSERT (id) VALUES (s.id);
MERGE INTO m4 USING m4_src s ON m4.id = s.id WHEN NOT MATCHED AND s.id = 3 THEN INSERT (id, v, n) VALUES (s.id, DEFAULT, DEFAULT);
SELECT * FROM m4 ORDER BY id;
MERGE INTO m4 USING m4_src s ON m4.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.v);
MERGE INTO m4 USING m4_src s ON m4.id = s.id WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id);
MERGE INTO m4 USING m4_src s ON m4.id = s.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (s.id, NULL);
MERGE INTO m4 USING m4_src s ON m4.id = s.id WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, m4.v);
MERGE INTO m4 USING m4_src s ON m4.id = s.id WHEN NOT MATCHED THEN INSERT (id, nope) VALUES (s.id, 1);
SELECT * FROM m4 ORDER BY id;

-- case: merge.duplicate_source_default
-- Two source rows for one target row. With the default setting an UPDATE or
-- DELETE of that row is refused; duplicates that only insert are all inserted.
CREATE OR REPLACE TABLE m5 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE m5_src (id INT, v VARCHAR);
INSERT INTO m5 VALUES (1, 'a'), (2, 'b');
INSERT INTO m5_src VALUES (1, 'X'), (1, 'Y'), (3, 'P'), (3, 'Q');
SHOW PARAMETERS LIKE 'ERROR_ON_NONDETERMINISTIC_MERGE' IN SESSION;
MERGE INTO m5 USING m5_src s ON m5.id = s.id WHEN MATCHED THEN UPDATE SET v = s.v;
MERGE INTO m5 USING m5_src s ON m5.id = s.id WHEN MATCHED THEN DELETE;
MERGE INTO m5 USING m5_src s ON m5.id = s.id WHEN MATCHED THEN UPDATE SET v = 'same';
MERGE INTO m5 USING m5_src s ON m5.id = s.id WHEN MATCHED AND s.v = 'X' THEN UPDATE SET v = s.v;
SELECT * FROM m5 ORDER BY id;
MERGE INTO m5 USING m5_src s ON m5.id = s.id
  WHEN MATCHED AND s.v = 'X' THEN UPDATE SET v = 'upd'
  WHEN MATCHED AND s.v = 'Y' THEN DELETE;
SELECT * FROM m5 ORDER BY id;
MERGE INTO m5 USING m5_src s ON m5.id = s.id WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
SELECT * FROM m5 ORDER BY id, v;
MERGE INTO m5 USING (SELECT DISTINCT id FROM m5_src) s ON m5.id = s.id WHEN MATCHED THEN UPDATE SET v = 'dup target';
SELECT * FROM m5 ORDER BY id, v;

-- case: merge.duplicate_source_allowed
-- The same with ERROR_ON_NONDETERMINISTIC_MERGE off: one of the source rows
-- is used. Which one is not fixed, so the values written are the same for
-- every candidate or only counted.
CREATE OR REPLACE TABLE m6 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE m6_src (id INT, v VARCHAR);
INSERT INTO m6 VALUES (1, 'a'), (2, 'b'), (3, 'c');
INSERT INTO m6_src VALUES (1, 'X'), (1, 'Y'), (2, 'Z'), (2, 'Z'), (4, 'P'), (4, 'Q');
ALTER SESSION SET ERROR_ON_NONDETERMINISTIC_MERGE = FALSE;
MERGE INTO m6 USING m6_src s ON m6.id = s.id WHEN MATCHED THEN UPDATE SET v = 'k';
SELECT * FROM m6 ORDER BY id;
MERGE INTO m6 USING m6_src s ON m6.id = s.id WHEN MATCHED AND s.id = 2 THEN UPDATE SET v = s.v;
SELECT * FROM m6 ORDER BY id;
MERGE INTO m6 USING m6_src s ON m6.id = s.id WHEN MATCHED AND s.id = 1 THEN UPDATE SET v = s.v;
SELECT COUNT(*) FROM m6 WHERE id = 1 AND v IN ('X', 'Y');
MERGE INTO m6 USING m6_src s ON m6.id = s.id
  WHEN MATCHED AND s.v = 'X' THEN DELETE
  WHEN MATCHED AND s.v = 'Y' THEN UPDATE SET v = 'kept';
--@ volatile
SELECT * FROM m6 ORDER BY id;
MERGE INTO m6 USING m6_src s ON m6.id = s.id
  WHEN MATCHED THEN DELETE
  WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
SELECT * FROM m6 ORDER BY id, v;
ALTER SESSION UNSET ERROR_ON_NONDETERMINISTIC_MERGE;

-- case: merge.null_keys
-- NULL never equals NULL in ON, so such source rows count as not matched and
-- are inserted again each time; a null-safe ON matches them.
CREATE OR REPLACE TABLE m7 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE m7_src (id INT, v VARCHAR);
INSERT INTO m7 VALUES (NULL, 'target null'), (1, 'a');
INSERT INTO m7_src VALUES (NULL, 'source null'), (1, 'A');
MERGE INTO m7 t USING m7_src s ON t.id = s.id
  WHEN MATCHED THEN UPDATE SET v = s.v
  WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
SELECT * FROM m7 ORDER BY id, v;
MERGE INTO m7 t USING m7_src s ON t.id IS NOT DISTINCT FROM s.id AND t.v = s.v
  WHEN MATCHED THEN DELETE;
SELECT * FROM m7 ORDER BY id, v;

-- case: merge.on_variants
-- ON that is constant, ON without the target, an empty source and a source
-- that is a subquery, VALUES or the target itself.
CREATE OR REPLACE TABLE m8 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE m8_empty (id INT, v VARCHAR);
INSERT INTO m8 VALUES (1, 'a'), (2, 'b');
MERGE INTO m8 USING m8_empty s ON m8.id = s.id
  WHEN MATCHED THEN UPDATE SET v = s.v
  WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
MERGE INTO m8 USING (SELECT 3 AS id, 'c' AS v) s ON FALSE WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
MERGE INTO m8 USING (SELECT 9 AS id) s ON TRUE WHEN MATCHED THEN UPDATE SET v = 'all';
SELECT * FROM m8 ORDER BY id;
MERGE INTO m8 USING (SELECT * FROM (VALUES (1, 'one'), (4, 'four')) AS x (id, v)) s ON m8.id = s.id
  WHEN MATCHED THEN UPDATE SET v = s.v
  WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
SELECT * FROM m8 ORDER BY id;
MERGE INTO m8 USING m8 s ON m8.id = s.id + 1 WHEN MATCHED THEN UPDATE SET v = s.v || '+';
SELECT * FROM m8 ORDER BY id;
MERGE INTO m8 USING m8 s ON m8.id = s.id WHEN MATCHED AND s.id > 2 THEN DELETE;
SELECT * FROM m8 ORDER BY id;

-- case: merge.casts_and_constraints
-- Values are converted as in INSERT and UPDATE; a value that doesn't fit or a
-- NULL into NOT NULL fails the whole statement.
CREATE OR REPLACE TABLE m9 (id INT NOT NULL, n NUMBER(4,1), s VARCHAR(3) NOT NULL);
CREATE OR REPLACE TABLE m9_src (id VARCHAR, n VARCHAR, s VARCHAR);
INSERT INTO m9 VALUES (1, 1.0, 'a');
INSERT INTO m9_src VALUES ('1', '2.25', 'b'), ('2', '3.35', 'c');
MERGE INTO m9 USING m9_src s ON m9.id = s.id
  WHEN MATCHED THEN UPDATE SET n = s.n, s = s.s
  WHEN NOT MATCHED THEN INSERT (id, n, s) VALUES (s.id, s.n, s.s);
SELECT * FROM m9 ORDER BY id;
MERGE INTO m9 USING m9_src s ON m9.id = s.id WHEN MATCHED THEN UPDATE SET s = 'long!';
MERGE INTO m9 USING m9_src s ON m9.id = s.id WHEN MATCHED THEN UPDATE SET n = 12345;
MERGE INTO m9 USING m9_src s ON m9.id = s.id WHEN MATCHED AND s.id = '2' THEN UPDATE SET s = NULL;
MERGE INTO m9 USING (SELECT 'x' AS id) s ON m9.id = s.id WHEN MATCHED THEN DELETE;
MERGE INTO m9 USING (SELECT 5 AS id) s ON m9.id = s.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (s.id, 1);
SELECT * FROM m9 ORDER BY id;

-- case: merge.errors
-- Missing objects and columns, names that need a qualifier, an update of the
-- same column twice, and syntax slips.
CREATE OR REPLACE TABLE m10 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE m10_src (id INT, v VARCHAR);
MERGE INTO no_such_table_m USING m10_src s ON no_such_table_m.id = s.id WHEN MATCHED THEN DELETE;
MERGE INTO m10 USING no_such_table_m s ON m10.id = s.id WHEN MATCHED THEN DELETE;
MERGE INTO m10 USING m10_src s ON id = s.id WHEN MATCHED THEN DELETE;
MERGE INTO m10 USING m10_src s ON m10.id = s.id WHEN MATCHED THEN UPDATE SET v = v;
MERGE INTO m10 USING m10_src s ON m10.id = s.id WHEN MATCHED THEN UPDATE SET nope = 1;
MERGE INTO m10 USING m10_src s ON m10.id = s.id WHEN MATCHED THEN UPDATE SET v = 'a', v = 'b';
MERGE INTO m10 USING m10_src s ON m10.id = s.nope WHEN MATCHED THEN DELETE;
MERGE INTO m10 USING m10_src s WHEN MATCHED THEN DELETE;
MERGE m10 USING m10_src s ON m10.id = s.id WHEN MATCHED THEN DELETE;
MERGE INTO m10 USING m10_src s ON m10.id = s.id WHEN MATCHED THEN UPDATE SET m10.v = s.v;
MERGE INTO m10 t USING m10_src s ON t.id = s.id WHEN MATCHED THEN UPDATE SET t.v = s.v;
MERGE INTO m10 USING m10_src s ON m10.id = s.id WHEN NOT MATCHED THEN INSERT (id) VALUES (COUNT(*));
MERGE INTO m10 USING m10_src s ON 'abc' WHEN MATCHED THEN DELETE;
MERGE INTO m10 USING m10_src s ON m10.id = s.id WHEN MATCHED THEN UPDATE SET v = RANK() OVER (ORDER BY s.id);

-- case: merge.insert_scope
-- A WHEN NOT MATCHED clause reads the source only: names that both sides
-- have need no qualifier there (dbt writes them so). Whether a value that
-- would fail is looked at for a source row that is matched.
CREATE OR REPLACE TABLE m11 (id INT, v VARCHAR, n INT);
CREATE OR REPLACE TABLE m11_src (id INT, v VARCHAR);
INSERT INTO m11 VALUES (1, 'a', 1);
INSERT INTO m11_src VALUES (1, 'not a number'), (2, '22');
MERGE INTO m11 USING m11_src s ON m11.id = s.id WHEN NOT MATCHED AND id = 2 THEN INSERT (id, v) VALUES (id, v);
SELECT * FROM m11 ORDER BY id;
MERGE INTO m11 USING m11_src s ON m11.id = s.id + 10 WHEN NOT MATCHED THEN INSERT (id, v) VALUES ("ID" + 10, "V");
SELECT * FROM m11 ORDER BY id;
MERGE INTO m11 USING m11_src s ON m11.id = s.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (s.id, s.v::INT);
MERGE INTO m11 USING m11_src s ON m11.id = s.id WHEN NOT MATCHED AND m11.id IS NULL THEN INSERT (id) VALUES (s.id);
MERGE INTO m11 USING m11_src s ON m11.id = s.id WHEN NOT MATCHED THEN INSERT (id, n) VALUES (s.id, n);
MERGE INTO m11 USING m11 ON m11.id = m11.id WHEN MATCHED THEN DELETE;
MERGE INTO m11 USING m11_src s ON m11.id = s.id WHEN NOT MATCHED THEN INSERT (id, id) VALUES (s.id, s.id);
SELECT * FROM m11 ORDER BY id;

-- case: merge.by_name
-- UPDATE ALL BY NAME and INSERT ALL BY NAME pair the columns by name, in any order.
CREATE OR REPLACE TABLE m12 (id INT, x INT, y VARCHAR);
CREATE OR REPLACE TABLE m12_src (y VARCHAR, id INT, x INT);
INSERT INTO m12 VALUES (1, 10, 'a');
INSERT INTO m12_src VALUES ('A', 1, 11), ('B', 2, 20);
MERGE INTO m12 USING m12_src s ON m12.id = s.id
  WHEN MATCHED THEN UPDATE ALL BY NAME
  WHEN NOT MATCHED THEN INSERT ALL BY NAME;
SELECT * FROM m12 ORDER BY id;
