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
