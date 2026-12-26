-- CREATE TABLE ... LIKE: what of the source's definition is copied.

-- case: like.copies_definition
-- Column names, types, NOT NULL, defaults and comments come along; rows don't.
CREATE OR REPLACE TABLE l_src (
  id INT NOT NULL,
  v VARCHAR(10) DEFAULT 'dflt' COMMENT 'a column comment',
  n NUMBER(10,2),
  created TIMESTAMP_NTZ(3),
  flag BOOLEAN DEFAULT TRUE
) COMMENT = 'a table comment';
INSERT INTO l_src (id, n) VALUES (1, 1.5), (2, 2.5);
CREATE TABLE l1 LIKE l_src;
SELECT COUNT(*) FROM l1;
DESCRIBE TABLE l1;
DESCRIBE TABLE l_src;
SHOW TABLES LIKE 'L1';
INSERT INTO l1 (id) VALUES (10);
SELECT id, v, n, flag FROM l1;
INSERT INTO l1 (v) VALUES ('no id');

-- case: like.autoincrement_and_keys
-- An AUTOINCREMENT column and declared keys in the copy.
CREATE OR REPLACE TABLE l2_src (id INT AUTOINCREMENT START 100 INCREMENT 10, code VARCHAR(5) UNIQUE, PRIMARY KEY (id));
INSERT INTO l2_src (code) VALUES ('a'), ('b');
CREATE OR REPLACE TABLE l2 LIKE l2_src;
DESCRIBE TABLE l2;
INSERT INTO l2 (code) VALUES ('x');
--@ volatile
SELECT id, code FROM l2;
SHOW PRIMARY KEYS IN TABLE l2;
SHOW UNIQUE KEYS IN TABLE l2;

-- case: like.conflicts
-- The new name exists: plain, IF NOT EXISTS and OR REPLACE. A source that
-- isn't there, the source as its own copy, and a view as the source.
CREATE OR REPLACE TABLE l3_src (id INT, v VARCHAR);
CREATE OR REPLACE TABLE l3 (other INT);
CREATE TABLE l3 LIKE l3_src;
CREATE TABLE IF NOT EXISTS l3 LIKE l3_src;
DESCRIBE TABLE l3;
CREATE OR REPLACE TABLE l3 LIKE l3_src;
DESCRIBE TABLE l3;
CREATE TABLE l3_x LIKE no_such_table_l;
CREATE TABLE IF NOT EXISTS l3_x LIKE no_such_table_l;
CREATE OR REPLACE TABLE l3_src LIKE l3_src;
DESCRIBE TABLE l3_src;
CREATE OR REPLACE VIEW l3_v AS SELECT id, v FROM l3_src;
CREATE TABLE l3_from_view LIKE l3_v;
DESCRIBE TABLE l3_from_view;
DROP VIEW l3_v;

-- case: like.kinds_and_schemas
-- A temporary or transient copy of a permanent table, a copy in another
-- schema, and extra clauses after LIKE.
CREATE OR REPLACE TABLE l4_src (id INT, v VARCHAR);
CREATE OR REPLACE TEMPORARY TABLE l4_temp LIKE l4_src;
CREATE OR REPLACE TRANSIENT TABLE l4_trans LIKE l4_src;
SHOW TABLES LIKE 'L4%';
CREATE SCHEMA IF NOT EXISTS s_like_other;
CREATE OR REPLACE TABLE s_like_other.l4_copy LIKE l4_src;
DESCRIBE TABLE s_like_other.l4_copy;
CREATE OR REPLACE TABLE l4_c LIKE l4_src COMMENT = 'own comment';
SHOW TABLES LIKE 'L4_C';
CREATE TABLE l4_bad LIKE l4_src (extra INT);
CREATE TABLE l4_bad (extra INT) LIKE l4_src;
CREATE TABLE l4_bad LIKE l4_src AS SELECT 1;
CREATE TABLE l4_bad LIKE;
DROP SCHEMA s_like_other;
