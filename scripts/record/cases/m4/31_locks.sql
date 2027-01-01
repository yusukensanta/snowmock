-- M4: which statements of two sessions wait for each other, for how long, and
-- how a wait ends. "seconds" in the output says how long a statement took.

-- case: locks.timeout
-- a holds a table it has updated; b runs each kind of statement against it
-- with LOCK_TIMEOUT = 5.
CREATE TABLE l1 (id INT, v INT);
INSERT INTO l1 VALUES (1, 0), (2, 0);
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = 5;
BEGIN;
UPDATE l1 SET v = v + 1 WHERE id = 1;
--@ session=b
SELECT * FROM l1 ORDER BY id;
--@ session=b
INSERT INTO l1 VALUES (3, 0);
--@ session=b
UPDATE l1 SET v = v + 10 WHERE id = 1;
--@ session=b
UPDATE l1 SET v = v + 10 WHERE id = 2;
--@ session=b
UPDATE l1 SET v = v + 10 WHERE id = 99;
--@ session=b
DELETE FROM l1 WHERE id = 2;
--@ session=b
MERGE INTO l1 USING (SELECT 1 AS id) s ON l1.id = s.id WHEN MATCHED THEN UPDATE SET v = 100;
--@ session=b
MERGE INTO l1 USING (SELECT 50 AS id) s ON l1.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (50, 0);
--@ session=b
INSERT OVERWRITE INTO l1 VALUES (1, 1);
--@ session=b
TRUNCATE TABLE l1;
--@ session=b
ALTER TABLE l1 ADD COLUMN w INT;
--@ session=b
ALTER TABLE l1 RENAME COLUMN w TO ww;
--@ session=b
ALTER TABLE l1 SET COMMENT = 'c';
SHOW LOCKS;
COMMIT;
SELECT * FROM l1 ORDER BY id;

-- case: locks.insert_holds
-- The same when a has only inserted.
CREATE TABLE l2 (id INT, v INT);
INSERT INTO l2 VALUES (1, 0);
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = 5;
BEGIN;
INSERT INTO l2 VALUES (2, 0);
SHOW LOCKS;
--@ session=b
INSERT INTO l2 VALUES (3, 0);
--@ session=b
UPDATE l2 SET v = 1 WHERE id = 1;
--@ session=b
DELETE FROM l2 WHERE id = 3;
--@ session=b
TRUNCATE TABLE l2;
COMMIT;
SELECT * FROM l2 ORDER BY id;

-- case: locks.released
-- b waits until a commits, and until a rolls back: how long, and what b's
-- UPDATE then works on.
CREATE TABLE l3 (id INT, v INT);
INSERT INTO l3 VALUES (1, 0);
BEGIN;
UPDATE l3 SET v = v + 1 WHERE id = 1;
--@ session=b background=yes
UPDATE l3 SET v = v + 10 WHERE id = 1;
--@ wait=6
SHOW LOCKS;
SHOW TRANSACTIONS;
COMMIT;
--@ session=b
SELECT * FROM l3;
BEGIN;
UPDATE l3 SET v = 1000 WHERE id = 1;
--@ session=b background=yes
DELETE FROM l3 WHERE v = 11;
--@ wait=4
ROLLBACK;
--@ session=b
SELECT * FROM l3;
INSERT INTO l3 VALUES (5, 5);
BEGIN;
UPDATE l3 SET v = 6 WHERE id = 5;
--@ session=b background=yes
UPDATE l3 SET v = 50 WHERE v = 5;
--@ wait=4
COMMIT;
--@ session=b
SELECT * FROM l3;

-- case: locks.zero_and_statement_timeout
-- LOCK_TIMEOUT = 0, a STATEMENT_TIMEOUT_IN_SECONDS shorter than the wait, and
-- values that are refused.
CREATE TABLE l4 (id INT);
INSERT INTO l4 VALUES (1);
BEGIN;
DELETE FROM l4;
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = 0;
--@ session=b
DELETE FROM l4;
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = -1;
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = 60, STATEMENT_TIMEOUT_IN_SECONDS = 5;
--@ session=b
DELETE FROM l4;
--@ session=b
ALTER SESSION SET STATEMENT_TIMEOUT_IN_SECONDS = 120;
--@ session=b
SHOW PARAMETERS LIKE 'LOCK_TIMEOUT' IN SESSION;
ROLLBACK;

-- case: locks.error_in_a_transaction
-- A lock timeout inside a transaction of b: whether it stays open, with and
-- without TRANSACTION_ABORT_ON_ERROR, and another error with it.
CREATE TABLE l5 (id INT);
CREATE TABLE l5_other (id INT);
INSERT INTO l5 VALUES (1);
BEGIN;
DELETE FROM l5;
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = 3;
--@ session=b
BEGIN;
--@ session=b
INSERT INTO l5_other VALUES (1);
--@ session=b
DELETE FROM l5;
--@ session=b
SELECT CURRENT_TRANSACTION() IS NULL;
--@ session=b
COMMIT;
SELECT COUNT(*) FROM l5_other;
--@ session=b
ALTER SESSION SET TRANSACTION_ABORT_ON_ERROR = TRUE;
--@ session=b
BEGIN;
--@ session=b
INSERT INTO l5_other VALUES (2);
--@ session=b
DELETE FROM l5;
--@ session=b
SELECT CURRENT_TRANSACTION() IS NULL;
--@ session=b
INSERT INTO l5_other VALUES (3);
--@ session=b
COMMIT;
SELECT COUNT(*) FROM l5_other;
--@ session=b
BEGIN;
--@ session=b
INSERT INTO l5_other VALUES (4);
--@ session=b
SELECT 1 / 0;
--@ session=b
SELECT CURRENT_TRANSACTION() IS NULL;
--@ session=b
COMMIT;
SELECT COUNT(*) FROM l5_other;
ROLLBACK;

-- case: locks.deadlock
-- Each of two transactions holds a table and asks for the other's.
CREATE TABLE l6 (id INT);
CREATE TABLE l7 (id INT);
INSERT INTO l6 VALUES (1);
INSERT INTO l7 VALUES (1);
--@ session=b
ALTER SESSION SET LOCK_TIMEOUT = 60;
ALTER SESSION SET LOCK_TIMEOUT = 60;
BEGIN;
UPDATE l6 SET id = 2;
--@ session=b
BEGIN;
--@ session=b
UPDATE l7 SET id = 3;
--@ session=b background=yes
UPDATE l6 SET id = 3;
--@ wait=4
UPDATE l7 SET id = 2;
SELECT CURRENT_TRANSACTION() IS NULL;
COMMIT;
--@ session=b
SELECT CURRENT_TRANSACTION() IS NULL;
--@ session=b
COMMIT;
SELECT (SELECT MAX(id) FROM l6), (SELECT MAX(id) FROM l7);

-- case: locks.aborted_by_another
-- a ends b's transaction, found by its name, which is of this run only: what
-- b's next statements are told.
CREATE TABLE l8 (id INT);
--@ session=b
BEGIN NAME REC_TX;
--@ session=b
INSERT INTO l8 VALUES (1);
SHOW TRANSACTIONS;
SET l8_t = (SELECT MAX("id") FROM TABLE(RESULT_SCAN(LAST_QUERY_ID())) WHERE UPPER("name") = 'REC_TX');
SELECT SYSTEM$ABORT_TRANSACTION($l8_t);
SELECT SYSTEM$ABORT_TRANSACTION($l8_t);
--@ session=b
SELECT CURRENT_TRANSACTION() IS NULL;
--@ session=b
INSERT INTO l8 VALUES (2);
--@ session=b
COMMIT;
SELECT * FROM l8 ORDER BY id;
