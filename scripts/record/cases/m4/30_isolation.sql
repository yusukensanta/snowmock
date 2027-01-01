-- M4: what two sessions see of each other. A statement without a mark runs in
-- the session a.

-- case: isolation.read_committed
-- Session b reads before, during and after a transaction of a, and again
-- inside a transaction of its own.
ALTER SESSION SET LOCK_TIMEOUT = 5;
CREATE TABLE i1 (id INT, v VARCHAR);
INSERT INTO i1 VALUES (1, 'old');
BEGIN;
UPDATE i1 SET v = 'new' WHERE id = 1;
INSERT INTO i1 VALUES (2, 'added');
SELECT * FROM i1 ORDER BY id;
--@ session=b
SELECT * FROM i1 ORDER BY id;
--@ session=b
BEGIN;
--@ session=b
SELECT * FROM i1 ORDER BY id;
COMMIT;
--@ session=b
SELECT * FROM i1 ORDER BY id;
--@ session=b
INSERT INTO i1 VALUES (3, 'of b');
DELETE FROM i1 WHERE id = 2;
--@ session=b
SELECT * FROM i1 ORDER BY id;
SELECT * FROM i1 ORDER BY id;
--@ session=b
ROLLBACK;
SELECT * FROM i1 ORDER BY id;

-- case: isolation.clone_and_time_travel
-- A clone, CTAS and a read of the past by b while a has changed the table and
-- not committed; then the past of a transaction that is over.
CREATE TABLE i2 (id INT);
INSERT INTO i2 VALUES (1);
BEGIN;
INSERT INTO i2 VALUES (2);
SET i2_two = LAST_QUERY_ID();
--@ session=b
CREATE TABLE i2_clone CLONE i2;
--@ session=b
SELECT * FROM i2_clone ORDER BY id;
--@ session=b
CREATE TABLE i2_ctas AS SELECT * FROM i2;
--@ session=b
SELECT * FROM i2_ctas ORDER BY id;
--@ session=b
SELECT * FROM i2 AT (OFFSET => 0) ORDER BY id;
SELECT * FROM i2 AT (OFFSET => 0) ORDER BY id;
SELECT * FROM i2 AT (STATEMENT => $i2_two) ORDER BY id;
SELECT * FROM i2 BEFORE (STATEMENT => $i2_two) ORDER BY id;
INSERT INTO i2 VALUES (3);
COMMIT;
SELECT * FROM i2 AT (STATEMENT => $i2_two) ORDER BY id;
SELECT * FROM i2 BEFORE (STATEMENT => $i2_two) ORDER BY id;

-- case: isolation.streams
-- A stream read and consumed by a while b adds rows and commits, and a stream
-- that two transactions consume.
CREATE TABLE i3 (id INT);
CREATE TABLE i3_sink (id INT, who VARCHAR);
CREATE STREAM i3_s ON TABLE i3;
INSERT INTO i3 VALUES (1);
BEGIN;
SELECT id, METADATA$ACTION FROM i3_s ORDER BY id;
--@ session=b
INSERT INTO i3 VALUES (2);
SELECT id, METADATA$ACTION FROM i3_s ORDER BY id;
SELECT id FROM i3 ORDER BY id;
INSERT INTO i3_sink SELECT id, 'a' FROM i3_s;
--@ session=b
SELECT id, METADATA$ACTION FROM i3_s ORDER BY id;
COMMIT;
SELECT id, METADATA$ACTION FROM i3_s ORDER BY id;
BEGIN;
INSERT INTO i3_sink SELECT id, 'a' FROM i3_s;
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = 5;
--@ session=b
INSERT INTO i3_sink SELECT id, 'b' FROM i3_s;
SHOW LOCKS;
COMMIT;
--@ session=b
INSERT INTO i3_sink SELECT id, 'b' FROM i3_s;
SELECT * FROM i3_sink ORDER BY id, who;

-- case: isolation.ddl_meanwhile
-- b adds a column to, drops and replaces a table that a has read or changed
-- in an open transaction.
CREATE TABLE i4 (id INT);
INSERT INTO i4 VALUES (1);
BEGIN;
SELECT * FROM i4;
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = 5;
--@ session=b
ALTER TABLE i4 ADD COLUMN v INT DEFAULT 7;
SELECT * FROM i4;
INSERT INTO i4 (id) VALUES (2);
--@ session=b
ALTER TABLE i4 ADD COLUMN w INT;
--@ session=b
DROP TABLE i4;
SELECT * FROM i4;
COMMIT;
--@ session=b
UNDROP TABLE i4;
SELECT * FROM i4 ORDER BY id;
BEGIN;
INSERT INTO i4 (id) VALUES (3);
--@ session=b
CREATE OR REPLACE TABLE i4 (other INT);
SELECT * FROM i4;
ROLLBACK;
SELECT * FROM i4;

-- case: isolation.autocommit
-- AUTOCOMMIT off and on again: which statements open a transaction, and what
-- turning it on does to one that is open.
CREATE TABLE i5 (id INT);
ALTER SESSION SET AUTOCOMMIT = FALSE;
SHOW TABLES LIKE 'I5';
SELECT CURRENT_TRANSACTION() IS NULL;
SET i5_x = 1;
SELECT CURRENT_TRANSACTION() IS NULL;
SELECT COUNT(*) FROM i5;
SELECT CURRENT_TRANSACTION() IS NULL;
INSERT INTO i5 VALUES (1);
SELECT CURRENT_TRANSACTION() IS NULL;
--@ session=b
SELECT COUNT(*) FROM i5;
ALTER SESSION SET AUTOCOMMIT = TRUE;
--@ session=b
SELECT COUNT(*) FROM i5;
ROLLBACK;
SELECT COUNT(*) FROM i5;
BEGIN;
INSERT INTO i5 VALUES (2);
ALTER SESSION SET AUTOCOMMIT = TRUE;
--@ session=b
SELECT COUNT(*) FROM i5;
ALTER SESSION SET AUTOCOMMIT = FALSE;
--@ session=b
SELECT COUNT(*) FROM i5;
ROLLBACK;
SELECT COUNT(*) FROM i5;
CREATE SEQUENCE i5_q;
INSERT INTO i5 VALUES (3);
CREATE SEQUENCE i5_r;
ALTER TABLE i5 RENAME TO i5_new;
--@ session=b
SELECT COUNT(*) FROM i5_new;
ROLLBACK;
SELECT COUNT(*) FROM i5_new;
