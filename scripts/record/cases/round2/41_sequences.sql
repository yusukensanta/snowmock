-- Sequences: options, NEXTVAL, defaults, SHOW and DESCRIBE.
-- What snowmock answers today is in docs/internals/sequences.md
-- ("Not verified against Snowflake").

-- case: sequences.show
CREATE SEQUENCE s START 7 INCREMENT 3 COMMENT = 'seven';
SELECT s.NEXTVAL;
SHOW SEQUENCES;
DESCRIBE SEQUENCE s;
CREATE SEQUENCE ordered_one ORDER;
SHOW SEQUENCES LIKE 'ordered_one';

-- case: sequences.many_references
-- The documentation's example: values of the second statement.
CREATE SEQUENCE s5 START = 1 INCREMENT = 5;
--@ together
SELECT s5.NEXTVAL a, s5.NEXTVAL b, s5.NEXTVAL c, s5.NEXTVAL d;
--@ together
SELECT s5.NEXTVAL a, s5.NEXTVAL b, s5.NEXTVAL c, s5.NEXTVAL d;

-- case: sequences.rows
CREATE SEQUENCE per_row;
--@ unordered
SELECT per_row.NEXTVAL FROM (VALUES (1), (2), (3)) v(x);
SELECT per_row.NEXTVAL;

-- case: sequences.bad_options
CREATE SEQUENCE z INCREMENT 0;
CREATE SEQUENCE z START 1.5;
CREATE SEQUENCE z START 9223372036854775808;
CREATE SEQUENCE z START 1 START 2;
CREATE SEQUENCE z CYCLE;

-- case: sequences.alter
CREATE SEQUENCE a;
SELECT a.NEXTVAL;
SELECT a.NEXTVAL;
SELECT a.NEXTVAL;
ALTER SEQUENCE a SET INCREMENT = -4;
SELECT a.NEXTVAL;
SELECT a.NEXTVAL;
ALTER SEQUENCE a SET START = 5;
ALTER SEQUENCE a SET INCREMENT = 0;
ALTER SEQUENCE a SET ORDER;

-- case: sequences.range
CREATE SEQUENCE last_value START 9223372036854775807;
SELECT last_value.NEXTVAL;
SELECT last_value.NEXTVAL;

-- case: sequences.defaults
CREATE SEQUENCE d;
CREATE TABLE t (id INT DEFAULT d.NEXTVAL, v INT);
DESCRIBE TABLE t;
INSERT INTO t (v) VALUES (1), (2), (3);
--@ unordered
SELECT id FROM t;
UPDATE t SET v = d.NEXTVAL;
--@ unordered
SELECT v FROM t;
DROP SEQUENCE d;
INSERT INTO t (v) VALUES (1);

-- case: sequences.names
CREATE TABLE nv (nextval INT);
INSERT INTO nv VALUES (42);
CREATE SEQUENCE nv;
SELECT nv.NEXTVAL FROM nv;
SELECT s.CURRVAL;

-- case: sequences.identity_columns
CREATE TABLE ai (id INT IDENTITY(5, 2) ORDER, v INT);
DESCRIBE TABLE ai;
SELECT column_name, is_identity, identity_generation, identity_start, identity_increment, identity_cycle, identity_ordered, column_default FROM INFORMATION_SCHEMA.COLUMNS WHERE table_schema = CURRENT_SCHEMA() AND table_name = 'AI' ORDER BY ordinal_position;
INSERT INTO ai (v) VALUES (1), (2), (3);
INSERT INTO ai VALUES (100, 0);
INSERT INTO ai (v) VALUES (4);
--@ unordered
SELECT id FROM ai;
TRUNCATE TABLE ai;
INSERT INTO ai (v) VALUES (1);
SELECT id FROM ai;
CREATE TABLE ai2 (id INT AUTOINCREMENT START 10 INCREMENT 10 NOORDER, f FLOAT AUTOINCREMENT, v INT);
DESCRIBE TABLE ai2;

-- case: sequences.identity_errors
CREATE TABLE b (id VARCHAR AUTOINCREMENT);
CREATE TABLE b (id INT AUTOINCREMENT DEFAULT 5);
CREATE TABLE b (id INT IDENTITY(1, 0));
CREATE TABLE b (id INT IDENTITY(1.5, 1));
ALTER TABLE ai ADD COLUMN id2 INT AUTOINCREMENT;
