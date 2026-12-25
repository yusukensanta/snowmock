-- Round 2 starter: Time Travel after a table has changed. Statement ids are
-- kept in session variables; nothing here waits for the clock.

-- case: time_travel.before_statement
-- BEFORE the id of a DML statement shows the table without it, AT shows it
-- with it. The same for UPDATE, DELETE and TRUNCATE.
CREATE OR REPLACE TABLE th (id INT, v VARCHAR);
INSERT INTO th VALUES (1, 'a'), (2, 'b');
SET q_insert = LAST_QUERY_ID();
UPDATE th SET v = 'changed' WHERE id = 1;
SET q_update = LAST_QUERY_ID();
DELETE FROM th WHERE id = 2;
SET q_delete = LAST_QUERY_ID();
TRUNCATE TABLE th;
SET q_truncate = LAST_QUERY_ID();
INSERT INTO th VALUES (9, 'after');
SELECT * FROM th ORDER BY id;
SELECT * FROM th BEFORE (STATEMENT => $q_insert) ORDER BY id;
SELECT * FROM th AT (STATEMENT => $q_insert) ORDER BY id;
SELECT * FROM th BEFORE (STATEMENT => $q_update) ORDER BY id;
SELECT * FROM th AT (STATEMENT => $q_update) ORDER BY id;
SELECT * FROM th BEFORE (STATEMENT => $q_delete) ORDER BY id;
SELECT * FROM th AT (STATEMENT => $q_delete) ORDER BY id;
SELECT * FROM th BEFORE (STATEMENT => $q_truncate) ORDER BY id;
SELECT * FROM th AT (STATEMENT => $q_truncate) ORDER BY id;
SELECT o.id, o.v, n.v FROM th BEFORE (STATEMENT => $q_update) o LEFT JOIN th AT (STATEMENT => $q_update) n ON o.id = n.id ORDER BY o.id;
SELECT 1;
SET q_select = LAST_QUERY_ID();
SELECT * FROM th AT (STATEMENT => $q_select) ORDER BY id;
SELECT * FROM th BEFORE (STATEMENT => $q_select) ORDER BY id;

-- case: time_travel.restore
-- Putting old rows back with INSERT ... SELECT and with CLONE, and a clone
-- of the state before a statement.
INSERT INTO th SELECT * FROM th BEFORE (STATEMENT => $q_delete);
SELECT * FROM th ORDER BY id;
CREATE OR REPLACE TABLE th_clone CLONE th BEFORE (STATEMENT => $q_update);
SELECT * FROM th_clone ORDER BY id;
CREATE OR REPLACE TABLE th_ctas AS SELECT * FROM th AT (STATEMENT => $q_insert);
SELECT * FROM th_ctas ORDER BY id;

-- case: time_travel.schema_change
-- A column added or dropped after the point asked for: which columns the
-- old state shows.
ALTER TABLE th ADD COLUMN extra INT;
SET q_add = LAST_QUERY_ID();
UPDATE th SET extra = 1;
SELECT * FROM th BEFORE (STATEMENT => $q_add) ORDER BY id;
SELECT * FROM th BEFORE (STATEMENT => $q_update) ORDER BY id;
ALTER TABLE th DROP COLUMN v;
SET q_drop_col = LAST_QUERY_ID();
SELECT * FROM th BEFORE (STATEMENT => $q_drop_col) ORDER BY id;
SELECT * FROM th ORDER BY id;

-- case: time_travel.replaced_and_dropped
-- CREATE OR REPLACE makes a new table whose history starts over; the old
-- one comes back with UNDROP after the new one is renamed away.
CREATE OR REPLACE TABLE tr (id INT);
INSERT INTO tr VALUES (1);
SET q_tr_insert = LAST_QUERY_ID();
CREATE OR REPLACE TABLE tr (id INT, v VARCHAR);
SELECT * FROM tr BEFORE (STATEMENT => $q_tr_insert);
SELECT * FROM tr AT (STATEMENT => $q_tr_insert);
UNDROP TABLE tr;
ALTER TABLE tr RENAME TO tr_new;
UNDROP TABLE tr;
SELECT * FROM tr;
SELECT * FROM tr AT (STATEMENT => $q_tr_insert);
DROP TABLE tr;
SELECT * FROM tr AT (STATEMENT => $q_tr_insert);
SHOW TABLES HISTORY LIKE 'TR';
UNDROP TABLE tr;
SELECT * FROM tr;

-- case: time_travel.transaction_statements
-- A statement inside a transaction that was rolled back, used as the point.
CREATE OR REPLACE TABLE tq (id INT);
INSERT INTO tq VALUES (1);
BEGIN;
INSERT INTO tq VALUES (2);
SET q_rolled_back = LAST_QUERY_ID();
ROLLBACK;
SELECT * FROM tq AT (STATEMENT => $q_rolled_back) ORDER BY id;
SELECT * FROM tq BEFORE (STATEMENT => $q_rolled_back) ORDER BY id;
SELECT * FROM tq ORDER BY id;
