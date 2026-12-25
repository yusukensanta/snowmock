-- Views: what they show after the tables under them change, how names in
-- them are resolved, and what can't be done to them.

-- case: view.basic
-- A view is read like a table; DESCRIBE and SHOW give its columns and text.
CREATE OR REPLACE TABLE v_base (id INT, v VARCHAR(10), n NUMBER(10,2));
INSERT INTO v_base VALUES (1, 'a', 1.5), (2, 'b', 2.5), (3, NULL, NULL);
CREATE OR REPLACE VIEW v1 AS SELECT id, v, n * 2 AS doubled FROM v_base WHERE id < 3;
SELECT * FROM v1 ORDER BY id;
SELECT COUNT(*), SUM(doubled) FROM v1;
DESCRIBE VIEW v1;
DESCRIBE TABLE v1;
SHOW VIEWS LIKE 'V1';
SELECT GET_DDL('VIEW', 'v1');
INSERT INTO v_base VALUES (0, 'zero', 0);
SELECT * FROM v1 ORDER BY id;

-- case: view.column_list
-- A column list renames the query's columns. Too few or too many names,
-- duplicates, and columns the query leaves without a usable name.
CREATE OR REPLACE VIEW v2 (a, b) AS SELECT id, v FROM v_base;
SELECT a, b FROM v2 ORDER BY a;
SELECT id FROM v2;
DESCRIBE VIEW v2;
CREATE OR REPLACE VIEW v2 (a) AS SELECT id, v FROM v_base;
CREATE OR REPLACE VIEW v2 (a, b, c) AS SELECT id, v FROM v_base;
CREATE OR REPLACE VIEW v2 (a, a) AS SELECT id, v FROM v_base;
CREATE OR REPLACE VIEW v2 AS SELECT id, id FROM v_base;
CREATE OR REPLACE VIEW v2 AS SELECT id + 1, UPPER(v) FROM v_base;
DESCRIBE VIEW v2;
CREATE OR REPLACE VIEW v2 (a, b) AS SELECT id + 1, UPPER(v) FROM v_base;
DESCRIBE VIEW v2;
CREATE OR REPLACE VIEW v2 (a COMMENT 'first', b COMMENT 'second') AS SELECT id, v FROM v_base;
DESCRIBE VIEW v2;
CREATE OR REPLACE VIEW v2 (a INT, b VARCHAR) AS SELECT id, v FROM v_base;

-- case: view.star_is_fixed_at_creation
-- SELECT * in a view lists the columns the table had when the view was made.
-- A column added later doesn't show; what a query through the view says then.
CREATE OR REPLACE TABLE v3_base (id INT, v VARCHAR);
INSERT INTO v3_base VALUES (1, 'a');
CREATE OR REPLACE VIEW v3 AS SELECT * FROM v3_base;
ALTER TABLE v3_base ADD COLUMN extra INT;
SELECT * FROM v3;
DESCRIBE VIEW v3;
CREATE OR REPLACE VIEW v3_named AS SELECT id, v FROM v3_base;
ALTER TABLE v3_base ADD COLUMN extra2 INT;
SELECT * FROM v3_named;

-- case: view.column_dropped_or_renamed
-- The table loses or renames a column the view names. The view stays in the
-- catalog; reading it fails. With the column back it works again.
CREATE OR REPLACE TABLE v4_base (id INT, v VARCHAR, w VARCHAR);
INSERT INTO v4_base VALUES (1, 'a', 'x');
CREATE OR REPLACE VIEW v4 AS SELECT id, v FROM v4_base;
CREATE OR REPLACE VIEW v4_star AS SELECT * FROM v4_base;
ALTER TABLE v4_base DROP COLUMN w;
SELECT * FROM v4;
SELECT * FROM v4_star;
ALTER TABLE v4_base RENAME COLUMN v TO v_new;
SELECT * FROM v4;
SELECT id FROM v4;
DESCRIBE VIEW v4;
SHOW VIEWS LIKE 'V4';
ALTER TABLE v4_base RENAME COLUMN v_new TO v;
SELECT * FROM v4;

-- case: view.column_type_changed
-- The table is replaced by one whose column has another type or order; the
-- view's types follow the table, or the read fails.
CREATE OR REPLACE TABLE v5_base (id INT, v VARCHAR(5));
INSERT INTO v5_base VALUES (1, 'a');
CREATE OR REPLACE VIEW v5 AS SELECT id, v FROM v5_base;
DESCRIBE VIEW v5;
ALTER TABLE v5_base ALTER COLUMN v SET DATA TYPE VARCHAR(50);
DESCRIBE VIEW v5;
SELECT * FROM v5;
CREATE OR REPLACE TABLE v5_base (v NUMBER(10,2), id VARCHAR);
INSERT INTO v5_base VALUES (1.5, 'one');
SELECT * FROM v5;
DESCRIBE VIEW v5;
CREATE OR REPLACE VIEW v5_star AS SELECT * FROM v5_base;
CREATE OR REPLACE TABLE v5_base (v NUMBER(10,2), id VARCHAR, more INT);
SELECT * FROM v5_star;
CREATE OR REPLACE TABLE v5_base (only_one INT);
SELECT * FROM v5_star;

-- case: view.table_dropped
-- The table under a view is dropped, then made again under the same name.
CREATE OR REPLACE TABLE v6_base (id INT);
INSERT INTO v6_base VALUES (1);
CREATE OR REPLACE VIEW v6 AS SELECT id FROM v6_base;
DROP TABLE v6_base;
SELECT * FROM v6;
DESCRIBE VIEW v6;
SHOW VIEWS LIKE 'V6';
CREATE TABLE v6_base (id INT);
INSERT INTO v6_base VALUES (2);
SELECT * FROM v6;
DROP TABLE v6_base;
UNDROP TABLE v6_base;
SELECT * FROM v6;
CREATE OR REPLACE VIEW v6_missing AS SELECT * FROM no_such_table_v;
CREATE OR REPLACE VIEW v6_missing AS SELECT nope FROM v6_base;

-- case: view.name_resolution
-- An unqualified table name in a view means the view's own schema, not the
-- schema in use when the view is read. Each schema here has its own T.
CREATE SCHEMA IF NOT EXISTS s_views_other;
CREATE OR REPLACE TABLE res_t (who VARCHAR);
INSERT INTO res_t VALUES ('table in the view schema');
CREATE OR REPLACE TABLE s_views_other.res_t (who VARCHAR);
INSERT INTO s_views_other.res_t VALUES ('table in the other schema');
CREATE OR REPLACE VIEW res_v AS SELECT who FROM res_t;
CREATE OR REPLACE VIEW s_views_other.res_v2 AS SELECT who FROM res_t;
SELECT * FROM res_v;
SELECT * FROM s_views_other.res_v2;
USE SCHEMA s_views_other;
SELECT CURRENT_SCHEMA();
SELECT * FROM s_views.res_v;
SELECT * FROM res_v2;
SELECT * FROM res_v;
CREATE OR REPLACE VIEW s_views.res_v3 AS SELECT who FROM res_t;
SELECT * FROM s_views.res_v3;
SELECT GET_DDL('VIEW', 's_views.res_v3');
USE SCHEMA s_views;
SELECT * FROM res_v3;
SELECT * FROM {{DB}}.s_views_other.res_v2;
DROP SCHEMA s_views_other;
SELECT * FROM res_v3;

-- case: view.not_writable
-- Views can't be written through.
CREATE OR REPLACE TABLE v8_base (id INT, v VARCHAR);
INSERT INTO v8_base VALUES (1, 'a');
CREATE OR REPLACE VIEW v8 AS SELECT id, v FROM v8_base;
INSERT INTO v8 VALUES (2, 'b');
INSERT INTO v8 (id) SELECT 3;
UPDATE v8 SET v = 'x';
UPDATE v8 SET v = 'x' WHERE id = 999;
DELETE FROM v8;
DELETE FROM v8 WHERE id = 1;
MERGE INTO v8 USING (SELECT 1 AS id) s ON v8.id = s.id WHEN MATCHED THEN DELETE;
TRUNCATE TABLE v8;
ALTER TABLE v8 ADD COLUMN extra INT;
DROP TABLE v8;
DROP TABLE IF EXISTS v8;
SELECT * FROM v8_base;
DROP VIEW v8_base;
DROP VIEW IF EXISTS v8_base;

-- case: view.conflicts
-- A view named like a table and the other way round, OR REPLACE across kinds.
CREATE OR REPLACE TABLE v9_name (id INT);
CREATE VIEW v9_name AS SELECT 1 AS a;
CREATE OR REPLACE VIEW v9_name AS SELECT 1 AS a;
CREATE VIEW IF NOT EXISTS v9_name AS SELECT 1 AS a;
CREATE OR REPLACE VIEW v9_view AS SELECT 1 AS a;
CREATE TABLE v9_view (id INT);
CREATE OR REPLACE TABLE v9_view (id INT);
CREATE TABLE IF NOT EXISTS v9_view (id INT);
SHOW OBJECTS LIKE 'V9%';

-- case: view.over_view_and_query_forms
-- A view over a view, a view with ORDER BY and LIMIT, with a CTE, with a
-- join and aggregates; a view that reads itself; a view without FROM.
CREATE OR REPLACE TABLE v10_base (id INT, grp VARCHAR, n INT);
INSERT INTO v10_base VALUES (1, 'x', 10), (2, 'x', 20), (3, 'y', 30);
CREATE OR REPLACE VIEW v10_a AS SELECT grp, SUM(n) AS total, COUNT(*) AS cnt FROM v10_base GROUP BY grp;
CREATE OR REPLACE VIEW v10_b AS SELECT grp, total / cnt AS mean FROM v10_a;
SELECT * FROM v10_b ORDER BY grp;
DESCRIBE VIEW v10_a;
DESCRIBE VIEW v10_b;
CREATE OR REPLACE VIEW v10_top AS SELECT id FROM v10_base ORDER BY n DESC LIMIT 2;
SELECT * FROM v10_top ORDER BY id;
CREATE OR REPLACE VIEW v10_cte AS WITH big AS (SELECT * FROM v10_base WHERE n > 10) SELECT id FROM big;
SELECT * FROM v10_cte ORDER BY id;
CREATE OR REPLACE VIEW v10_const AS SELECT 1 AS one, 'x' AS ex, NULL AS nothing, CURRENT_DATE() AS today;
DESCRIBE VIEW v10_const;
CREATE OR REPLACE VIEW v10_self AS SELECT * FROM v10_self;
CREATE OR REPLACE VIEW v10_a AS SELECT * FROM v10_b;
DROP VIEW v10_a;
SELECT * FROM v10_b;
CREATE VIEW v10_bad AS;
CREATE VIEW v10_bad AS INSERT INTO v10_base VALUES (9, 'z', 9);
