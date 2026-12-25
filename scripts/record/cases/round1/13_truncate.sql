-- TRUNCATE and the status text of DDL statements.

-- case: truncate.forms
-- With and without the word TABLE, on a full and on an empty table; the
-- answer is a status line, not a count.
CREATE OR REPLACE TABLE t1 (id INT, v VARCHAR);
INSERT INTO t1 VALUES (1, 'a'), (2, 'b');
TRUNCATE TABLE t1;
SELECT COUNT(*) FROM t1;
TRUNCATE TABLE t1;
INSERT INTO t1 VALUES (3, 'c');
TRUNCATE t1;
SELECT COUNT(*) FROM t1;
INSERT INTO t1 VALUES (4, 'd');
TRUNCATE TABLE IF EXISTS t1;
TRUNCATE IF EXISTS t1;
SELECT COUNT(*) FROM t1;

-- case: truncate.missing
-- A table that isn't there, with and without IF EXISTS, also in a schema or
-- database that isn't there.
TRUNCATE TABLE no_such_table_t;
TRUNCATE no_such_table_t;
TRUNCATE TABLE IF EXISTS no_such_table_t;
TRUNCATE TABLE no_such_schema_t.t1;
TRUNCATE TABLE IF EXISTS no_such_schema_t.t1;
TRUNCATE TABLE no_such_db_t.public.t1;
TRUNCATE TABLE IF EXISTS no_such_db_t.public.t1;

-- case: truncate.keeps_definition
-- Columns, defaults and the next value of an AUTOINCREMENT column after a
-- truncate, and a truncate of a view, which is not a table.
CREATE OR REPLACE TABLE t2 (id INT AUTOINCREMENT START 1 INCREMENT 1, v VARCHAR DEFAULT 'd');
INSERT INTO t2 (v) VALUES ('a'), ('b');
TRUNCATE TABLE t2;
INSERT INTO t2 (v) VALUES ('c');
--@ volatile
SELECT id, v FROM t2;
DESCRIBE TABLE t2;
CREATE OR REPLACE VIEW t2_v AS SELECT * FROM t2;
TRUNCATE TABLE t2_v;
TRUNCATE TABLE IF EXISTS t2_v;
DROP VIEW t2_v;

-- case: truncate.syntax
TRUNCATE TABLE t1 WHERE id = 1;
TRUNCATE TABLE t1, t2;
TRUNCATE TABLE;
TRUNCATE TABLE "t1";

-- case: ddl.status_text
-- The one-row status of CREATE, CREATE OR REPLACE, IF NOT EXISTS (when the
-- object exists and when not), ALTER, DROP and DROP IF EXISTS.
CREATE TABLE st1 (id INT);
CREATE TABLE st1 (id INT);
CREATE TABLE IF NOT EXISTS st1 (id INT);
CREATE TABLE IF NOT EXISTS st2 (id INT);
CREATE OR REPLACE TABLE st1 (id INT);
CREATE OR REPLACE TABLE IF NOT EXISTS st1 (id INT);
ALTER TABLE st1 ADD COLUMN v VARCHAR;
ALTER TABLE st1 RENAME TO st3;
ALTER TABLE IF EXISTS no_such_table_st ADD COLUMN v VARCHAR;
DROP TABLE st3;
DROP TABLE st3;
DROP TABLE IF EXISTS st3;
DROP TABLE IF EXISTS st2;
UNDROP TABLE st2;
DROP TABLE st2;
CREATE VIEW sv1 AS SELECT 1 AS a;
CREATE VIEW sv1 AS SELECT 1 AS a;
CREATE VIEW IF NOT EXISTS sv1 AS SELECT 1 AS a;
CREATE OR REPLACE VIEW sv1 AS SELECT 2 AS a;
DROP VIEW sv1;
DROP VIEW sv1;
DROP VIEW IF EXISTS sv1;
CREATE SCHEMA st_schema;
CREATE SCHEMA st_schema;
CREATE SCHEMA IF NOT EXISTS st_schema;
DROP SCHEMA st_schema;
DROP SCHEMA IF EXISTS st_schema;
