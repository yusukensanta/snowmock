-- INSERT counts and INSERT OVERWRITE.

-- case: insert.result_shape
-- The count column of INSERT ... VALUES, INSERT ... SELECT and an INSERT of
-- nothing.
CREATE OR REPLACE TABLE i1 (id INT, v VARCHAR);
INSERT INTO i1 VALUES (1, 'a');
INSERT INTO i1 VALUES (2, 'b'), (3, 'c'), (4, 'd');
INSERT INTO i1 SELECT id + 10, v FROM i1;
INSERT INTO i1 SELECT * FROM i1 WHERE FALSE;
INSERT INTO i1 (id) SELECT 99;
SELECT COUNT(*) FROM i1;

-- case: insert.overwrite_basic
-- OVERWRITE empties the table and inserts in one statement; the count is of
-- the inserted rows only.
CREATE OR REPLACE TABLE i2 (id INT, v VARCHAR);
INSERT INTO i2 VALUES (1, 'a'), (2, 'b'), (3, 'c');
INSERT OVERWRITE INTO i2 VALUES (10, 'x');
SELECT * FROM i2 ORDER BY id;
INSERT OVERWRITE INTO i2 SELECT 20, 'y' UNION ALL SELECT 21, 'z';
SELECT * FROM i2 ORDER BY id;
INSERT OVERWRITE INTO i2 (id) VALUES (30);
SELECT * FROM i2 ORDER BY id;

-- case: insert.overwrite_from_self
-- The source may read the table that is being overwritten; it sees the old
-- rows. An empty source leaves the table empty.
CREATE OR REPLACE TABLE i3 (id INT, v VARCHAR);
INSERT INTO i3 VALUES (1, 'a'), (2, 'b'), (3, 'c');
INSERT OVERWRITE INTO i3 SELECT id * 10, v FROM i3 WHERE id > 1;
SELECT * FROM i3 ORDER BY id;
INSERT OVERWRITE INTO i3 SELECT * FROM i3 WHERE FALSE;
SELECT COUNT(*) FROM i3;

-- case: insert.overwrite_failure_keeps_rows
-- When the insert part fails, the old rows must still be there.
CREATE OR REPLACE TABLE i4 (id INT NOT NULL, v VARCHAR(2));
INSERT INTO i4 VALUES (1, 'a'), (2, 'b');
INSERT OVERWRITE INTO i4 VALUES (3, 'toolong');
INSERT OVERWRITE INTO i4 VALUES (NULL, 'c');
INSERT OVERWRITE INTO i4 SELECT 'abc', 'c';
INSERT OVERWRITE INTO i4 VALUES (1, 'a', 'extra');
SELECT * FROM i4 ORDER BY id;

-- case: insert.overwrite_errors
-- Missing table, a view as the target, and the words in another order.
CREATE OR REPLACE TABLE i5 (id INT);
CREATE OR REPLACE VIEW i5_v AS SELECT id FROM i5;
INSERT OVERWRITE INTO no_such_table_i VALUES (1);
INSERT OVERWRITE INTO i5_v VALUES (1);
INSERT INTO OVERWRITE i5 VALUES (1);
INSERT OVERWRITE i5 VALUES (1);
INSERT OVERWRITE TABLE i5 VALUES (1);
DROP VIEW i5_v;

-- case: insert.overwrite_keeps_autoincrement
-- Whether an AUTOINCREMENT column starts over after OVERWRITE.
CREATE OR REPLACE TABLE i6 (id INT AUTOINCREMENT START 1 INCREMENT 1, v VARCHAR);
INSERT INTO i6 (v) VALUES ('a'), ('b');
INSERT OVERWRITE INTO i6 (v) VALUES ('c');
--@ volatile
SELECT id, v FROM i6;
