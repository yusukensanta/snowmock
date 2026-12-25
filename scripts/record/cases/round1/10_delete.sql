-- DELETE: which rows go, what the answer looks like, and how it fails.

-- case: delete.result_shape
-- The answer to a DELETE is one row with a count; its column name and type are
-- part of what clients read. Also the answer of the setup DDL and INSERT.
CREATE OR REPLACE TABLE d1 (id INT, v VARCHAR);
INSERT INTO d1 VALUES (1, 'a'), (2, 'b'), (3, NULL), (4, 'd');
DELETE FROM d1 WHERE id = 1;
DELETE FROM d1 WHERE id = 999;
DELETE FROM d1 WHERE id IN (2, 3);
SELECT * FROM d1 ORDER BY id;
DELETE FROM d1;
DELETE FROM d1;
SELECT COUNT(*) FROM d1;

-- case: delete.null_in_where
-- A predicate that is NULL for a row must leave the row alone, for =, <>, NOT,
-- IN and NOT IN alike. Only IS NULL and the null-safe forms select such rows.
CREATE OR REPLACE TABLE d2 (id INT, v VARCHAR, n INT);
INSERT INTO d2 VALUES (1, 'a', 10), (2, NULL, 20), (3, 'c', NULL), (4, NULL, NULL), (5, 'e', 50);
DELETE FROM d2 WHERE v <> 'a';
SELECT * FROM d2 ORDER BY id;
DELETE FROM d2 WHERE NOT (n = 10);
SELECT * FROM d2 ORDER BY id;
DELETE FROM d2 WHERE n NOT IN (10, NULL);
SELECT * FROM d2 ORDER BY id;
DELETE FROM d2 WHERE n IN (10, NULL);
SELECT * FROM d2 ORDER BY id;
DELETE FROM d2 WHERE v = NULL;
DELETE FROM d2 WHERE NULL;
SELECT * FROM d2 ORDER BY id;
DELETE FROM d2 WHERE v IS NULL AND n IS NOT NULL;
SELECT * FROM d2 ORDER BY id;
DELETE FROM d2 WHERE v IS NOT DISTINCT FROM NULL;
SELECT * FROM d2 ORDER BY id;
DELETE FROM d2 WHERE EQUAL_NULL(n, NULL);
SELECT * FROM d2 ORDER BY id;

-- case: delete.where_constant
-- TRUE deletes all, FALSE none; a number or string as the whole condition.
CREATE OR REPLACE TABLE d3 (id INT);
INSERT INTO d3 VALUES (1), (2), (3);
DELETE FROM d3 WHERE FALSE;
DELETE FROM d3 WHERE 1 = 0;
DELETE FROM d3 WHERE 0;
DELETE FROM d3 WHERE 'yes';
DELETE FROM d3 WHERE 'not a boolean';
DELETE FROM d3 WHERE id;
SELECT COUNT(*) FROM d3;
DELETE FROM d3 WHERE TRUE;
SELECT COUNT(*) FROM d3;

-- case: delete.where_subquery
-- IN, NOT IN (with a NULL in the subquery), EXISTS and a correlated scalar subquery.
CREATE OR REPLACE TABLE d4 (id INT, grp VARCHAR);
CREATE OR REPLACE TABLE d4_keys (id INT);
INSERT INTO d4 VALUES (1, 'x'), (2, 'x'), (3, 'y'), (4, 'y'), (5, 'z'), (6, NULL);
INSERT INTO d4_keys VALUES (1), (3), (NULL);
DELETE FROM d4 WHERE id NOT IN (SELECT id FROM d4_keys);
SELECT COUNT(*) FROM d4;
DELETE FROM d4 WHERE id IN (SELECT id FROM d4_keys);
SELECT * FROM d4 ORDER BY id;
DELETE FROM d4 WHERE EXISTS (SELECT 1 FROM d4_keys k WHERE k.id = d4.id + 1);
SELECT * FROM d4 ORDER BY id;
DELETE FROM d4 WHERE id = (SELECT MAX(id) FROM d4);
SELECT * FROM d4 ORDER BY id;
DELETE FROM d4 WHERE id = (SELECT id FROM d4_keys);

-- case: delete.alias
-- A table alias with and without AS, and qualified column names.
CREATE OR REPLACE TABLE d5 (id INT, v VARCHAR);
INSERT INTO d5 VALUES (1, 'a'), (2, 'b'), (3, 'c');
DELETE FROM d5 t WHERE t.id = 1;
DELETE FROM d5 AS t WHERE t.id = 2;
DELETE FROM d5 t WHERE d5.id = 3;
DELETE FROM d5 WHERE d5.id = 3;
SELECT COUNT(*) FROM d5;

-- case: delete.using
-- DELETE ... USING joins the target to other tables. A target row that matches
-- several USING rows is deleted once; what the count says is the question.
CREATE OR REPLACE TABLE d6 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE d6_src (id INT, tag VARCHAR);
INSERT INTO d6 VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (NULL, 'n');
INSERT INTO d6_src VALUES (1, 'p'), (1, 'q'), (1, 'r'), (2, 'p'), (NULL, 'p'), (9, 'p');
DELETE FROM d6 USING d6_src WHERE d6.id = d6_src.id AND d6_src.tag = 'q';
SELECT * FROM d6 ORDER BY id;
INSERT INTO d6 VALUES (1, 'a');
DELETE FROM d6 USING d6_src WHERE d6.id = d6_src.id;
SELECT * FROM d6 ORDER BY id;
DELETE FROM d6 t USING d6_src s WHERE t.id IS NOT DISTINCT FROM s.id;
SELECT * FROM d6 ORDER BY id;
DELETE FROM d6 USING (SELECT 3 AS id UNION ALL SELECT 3) s WHERE d6.id = s.id;
SELECT * FROM d6 ORDER BY id;

-- case: delete.using_more
-- Two USING tables, a USING table without a join condition (a cross join),
-- an empty USING table, and the target itself in USING.
CREATE OR REPLACE TABLE d7 (id INT);
CREATE OR REPLACE TABLE d7_a (id INT);
CREATE OR REPLACE TABLE d7_b (id INT);
CREATE OR REPLACE TABLE d7_empty (id INT);
INSERT INTO d7 VALUES (1), (2), (3), (4), (5);
INSERT INTO d7_a VALUES (1), (2), (3);
INSERT INTO d7_b VALUES (2), (3), (4);
DELETE FROM d7 USING d7_a, d7_b WHERE d7.id = d7_a.id AND d7_a.id = d7_b.id;
SELECT * FROM d7 ORDER BY id;
DELETE FROM d7 USING d7_empty;
DELETE FROM d7 USING d7_empty WHERE d7.id = 1;
SELECT COUNT(*) FROM d7;
DELETE FROM d7 USING d7 AS other WHERE d7.id = other.id + 3;
SELECT * FROM d7 ORDER BY id;
DELETE FROM d7 USING d7_a WHERE d7.id = 5;
SELECT * FROM d7 ORDER BY id;
DELETE FROM d7 USING d7_a;
SELECT COUNT(*) FROM d7;

-- case: delete.errors
-- Missing table, missing column, ambiguous column with USING, wrong type in
-- the condition, a conversion that fails on some row, and syntax slips.
CREATE OR REPLACE TABLE d8 (id INT, v VARCHAR);
CREATE OR REPLACE TABLE d8_src (id INT);
INSERT INTO d8 VALUES (1, '1'), (2, 'two');
DELETE FROM no_such_table_d;
DELETE FROM no_such_table_d WHERE id = 1;
DELETE FROM d8 WHERE nope = 1;
DELETE FROM d8 USING d8_src WHERE id = 1;
DELETE FROM d8 WHERE v = 1;
DELETE FROM d8 WHERE v::INT = 2;
DELETE FROM d8 WHERE id = 'abc';
DELETE FROM d8 WHERE id + DATE '2024-01-01' = 1;
DELETE d8 WHERE id = 1;
DELETE FROM d8 WHERE;
DELETE FROM d8 LIMIT 1;
DELETE FROM d8 ORDER BY id;
DELETE FROM d8, d8_src;
DELETE FROM d8 WHERE COUNT(*) > 0;
SELECT * FROM d8 ORDER BY id;

-- case: delete.quoted_and_qualified
-- Schema-qualified and database-qualified targets, and a quoted mixed-case name.
CREATE OR REPLACE TABLE "Mixed Del" ("Id" INT, v VARCHAR);
INSERT INTO "Mixed Del" VALUES (1, 'a'), (2, 'b');
DELETE FROM "Mixed Del" WHERE "Id" = 1;
DELETE FROM "Mixed Del" WHERE id = 2;
DELETE FROM mixed_del;
DELETE FROM s_delete."Mixed Del" WHERE "Id" = 2;
DELETE FROM {{DB}}.s_delete."Mixed Del";
DROP TABLE "Mixed Del";
