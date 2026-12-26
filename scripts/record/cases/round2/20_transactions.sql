-- Round 2 starter: transactions as one session sees them.

-- case: txn.commit_and_rollback
-- Changes inside a transaction are visible to the session at once, stay
-- after COMMIT and vanish after ROLLBACK. The status text of each statement.
CREATE OR REPLACE TABLE tx1 (id INT, v VARCHAR);
INSERT INTO tx1 VALUES (1, 'before');
SELECT CURRENT_TRANSACTION();
BEGIN;
--@ volatile
SELECT CURRENT_TRANSACTION();
SELECT CURRENT_TRANSACTION() IS NOT NULL;
INSERT INTO tx1 VALUES (2, 'in txn');
UPDATE tx1 SET v = 'changed' WHERE id = 1;
SELECT * FROM tx1 ORDER BY id;
ROLLBACK;
SELECT CURRENT_TRANSACTION();
SELECT * FROM tx1 ORDER BY id;
BEGIN TRANSACTION;
DELETE FROM tx1 WHERE id = 1;
INSERT INTO tx1 VALUES (3, 'kept');
COMMIT;
SELECT * FROM tx1 ORDER BY id;
START TRANSACTION;
TRUNCATE TABLE tx1;
ROLLBACK;
SELECT * FROM tx1 ORDER BY id;
BEGIN WORK;
COMMIT WORK;
BEGIN TRANSACTION NAME named_txn;
ROLLBACK WORK;

-- case: txn.without_begin
-- COMMIT and ROLLBACK with no transaction open, BEGIN twice, and what
-- happens to the outer transaction.
COMMIT;
ROLLBACK;
CREATE OR REPLACE TABLE tx2 (id INT);
BEGIN;
INSERT INTO tx2 VALUES (1);
BEGIN;
INSERT INTO tx2 VALUES (2);
ROLLBACK;
SELECT * FROM tx2 ORDER BY id;
ROLLBACK;
SELECT * FROM tx2 ORDER BY id;
COMMIT;

-- case: txn.ddl_commits
-- A DDL statement inside a transaction commits what came before it and
-- runs on its own, so a later ROLLBACK undoes only what came after.
CREATE OR REPLACE TABLE tx3 (id INT);
BEGIN;
INSERT INTO tx3 VALUES (1);
CREATE OR REPLACE TABLE tx3_other (id INT);
SELECT CURRENT_TRANSACTION() IS NULL;
INSERT INTO tx3 VALUES (2);
ROLLBACK;
SELECT * FROM tx3 ORDER BY id;
BEGIN;
INSERT INTO tx3 VALUES (3);
ALTER TABLE tx3 ADD COLUMN v VARCHAR;
ROLLBACK;
SELECT * FROM tx3 ORDER BY id;

-- case: txn.error_inside
-- A statement that fails inside a transaction doesn't end it; the earlier
-- changes can still be committed.
CREATE OR REPLACE TABLE tx4 (id INT NOT NULL);
BEGIN;
INSERT INTO tx4 VALUES (1);
INSERT INTO tx4 VALUES (NULL);
SELECT * FROM no_such_table_tx;
SELECT CURRENT_TRANSACTION() IS NOT NULL;
INSERT INTO tx4 VALUES (2);
COMMIT;
SELECT * FROM tx4 ORDER BY id;

-- case: txn.autocommit_off
-- With AUTOCOMMIT off a DML statement opens a transaction by itself.
CREATE OR REPLACE TABLE tx5 (id INT);
ALTER SESSION SET AUTOCOMMIT = FALSE;
SELECT CURRENT_TRANSACTION() IS NULL;
INSERT INTO tx5 VALUES (1);
SELECT CURRENT_TRANSACTION() IS NULL;
ROLLBACK;
SELECT COUNT(*) FROM tx5;
INSERT INTO tx5 VALUES (2);
COMMIT;
SELECT COUNT(*) FROM tx5;
SELECT 1;
SELECT CURRENT_TRANSACTION() IS NULL;
ALTER SESSION SET AUTOCOMMIT = TRUE;
SELECT CURRENT_TRANSACTION() IS NULL;
