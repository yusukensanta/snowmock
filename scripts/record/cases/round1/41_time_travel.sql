-- AT / BEFORE on a table that was just made: mostly the errors for points
-- before the table existed. Time Travel after changes is in round 2.

-- case: time_travel.fresh_table_offset
-- An offset of 0 is now. An offset that reaches back before the table was
-- created has nothing to show, and one beyond the retention time neither.
CREATE OR REPLACE TABLE tt1 (id INT, v VARCHAR);
INSERT INTO tt1 VALUES (1, 'a'), (2, 'b');
SELECT * FROM tt1 AT (OFFSET => 0) ORDER BY id;
SELECT COUNT(*) FROM tt1 AT (OFFSET => -0);
SELECT * FROM tt1 AT (OFFSET => -3600);
SELECT * FROM tt1 AT (OFFSET => -86400);
SELECT * FROM tt1 AT (OFFSET => -86401);
SELECT * FROM tt1 AT (OFFSET => -8640000);
SELECT * FROM tt1 AT (OFFSET => 60);
SELECT * FROM tt1 BEFORE (OFFSET => -3600);
SELECT * FROM tt1 AT (OFFSET => -1.5);
SELECT * FROM tt1 AT (OFFSET => '-60');
SELECT * FROM tt1 AT (OFFSET => NULL);
SELECT * FROM tt1 AT (OFFSET => -60 * 60);

-- case: time_travel.fresh_table_timestamp
-- A timestamp before the table existed, one in the future, the current
-- time, and values of the wrong type.
SELECT * FROM tt1 AT (TIMESTAMP => '2020-01-01 00:00:00'::TIMESTAMP_LTZ);
SELECT * FROM tt1 AT (TIMESTAMP => '2020-01-01 00:00:00'::TIMESTAMP_NTZ);
SELECT * FROM tt1 AT (TIMESTAMP => '2020-01-01 00:00:00'::TIMESTAMP_TZ);
SELECT * FROM tt1 BEFORE (TIMESTAMP => '2020-01-01 00:00:00'::TIMESTAMP_LTZ);
SELECT * FROM tt1 AT (TIMESTAMP => '2999-01-01 00:00:00'::TIMESTAMP_LTZ);
SELECT * FROM tt1 AT (TIMESTAMP => DATEADD(HOUR, -1, CURRENT_TIMESTAMP()));
SELECT * FROM tt1 AT (TIMESTAMP => DATEADD(DAY, -2, CURRENT_TIMESTAMP()));
SELECT * FROM tt1 AT (TIMESTAMP => DATEADD(DAY, -100, CURRENT_TIMESTAMP()));
SELECT COUNT(*) FROM tt1 AT (TIMESTAMP => CURRENT_TIMESTAMP());
SELECT * FROM tt1 AT (TIMESTAMP => '2020-01-01 00:00:00');
SELECT * FROM tt1 AT (TIMESTAMP => DATE '2020-01-01');
SELECT * FROM tt1 AT (TIMESTAMP => 1577836800);
SELECT * FROM tt1 AT (TIMESTAMP => TO_TIMESTAMP_LTZ(1577836800));
SELECT * FROM tt1 AT (TIMESTAMP => NULL);
SELECT * FROM tt1 AT (TIMESTAMP => 'nonsense');

-- case: time_travel.fresh_table_statement
-- A query id that doesn't exist, one that isn't a query id at all, and the
-- id of the statement that created the table.
SELECT * FROM tt1 AT (STATEMENT => '00000000-0000-0000-0000-000000000000');
SELECT * FROM tt1 BEFORE (STATEMENT => '00000000-0000-0000-0000-000000000000');
SELECT * FROM tt1 AT (STATEMENT => 'nonsense');
SELECT * FROM tt1 BEFORE (STATEMENT => '');
SELECT * FROM tt1 AT (STATEMENT => NULL);
SELECT * FROM tt1 AT (STATEMENT => 12345);
CREATE OR REPLACE TABLE tt2 (id INT);
SET tt2_created = LAST_QUERY_ID();
SELECT * FROM tt2 AT (STATEMENT => $tt2_created);
SELECT * FROM tt2 BEFORE (STATEMENT => $tt2_created);
INSERT INTO tt2 VALUES (1);
SET tt2_inserted = LAST_QUERY_ID();
SELECT * FROM tt2 AT (STATEMENT => $tt2_inserted);
SELECT * FROM tt2 BEFORE (STATEMENT => $tt2_inserted);
SELECT * FROM tt2 BEFORE (STATEMENT => LAST_QUERY_ID());
UNSET tt2_created;
UNSET tt2_inserted;

-- case: time_travel.syntax
-- Unknown keys, several keys, AT with an alias, on a view, on a subquery,
-- on a temporary table and on something with no history.
SELECT * FROM tt1 AT (NONSENSE => 1);
SELECT * FROM tt1 AT ();
SELECT * FROM tt1 AT (OFFSET => 0, TIMESTAMP => CURRENT_TIMESTAMP());
SELECT * FROM tt1 AT OFFSET => 0;
SELECT * FROM tt1 AT (OFFSET = 0);
SELECT * FROM tt1 AT (OFFSET => 0) t WHERE t.id = 1;
SELECT * FROM tt1 t AT (OFFSET => 0);
SELECT * FROM tt1 AT (OFFSET => 0) AS t JOIN tt1 BEFORE (OFFSET => 0) AS u ON t.id = u.id ORDER BY t.id;
SELECT * FROM tt1 AT (OFFSET => 0) BEFORE (OFFSET => 0);
SELECT * FROM tt1 AT (STREAM => 'no_such_stream');
CREATE OR REPLACE VIEW tt1_v AS SELECT * FROM tt1;
SELECT COUNT(*) FROM tt1_v AT (OFFSET => 0);
SELECT * FROM tt1_v AT (OFFSET => -3600);
SELECT * FROM (SELECT * FROM tt1) AT (OFFSET => 0);
SELECT * FROM (VALUES (1)) AT (OFFSET => 0);
CREATE OR REPLACE TEMPORARY TABLE tt_temp (id INT);
SELECT * FROM tt_temp AT (OFFSET => 0);
SELECT * FROM tt_temp AT (OFFSET => -3600);
SELECT * FROM no_such_table_tt AT (OFFSET => 0);
CREATE OR REPLACE VIEW tt1_at_v AS SELECT * FROM tt1 AT (OFFSET => 0);
SELECT COUNT(*) FROM tt1_at_v;

-- case: time_travel.retention_zero
-- A table that keeps no history: the present can still be read, the past not.
CREATE OR REPLACE TABLE tt3 (id INT) DATA_RETENTION_TIME_IN_DAYS = 0;
INSERT INTO tt3 VALUES (1);
SELECT * FROM tt3 AT (OFFSET => 0);
SELECT * FROM tt3 AT (OFFSET => -1);
SELECT * FROM tt3 BEFORE (STATEMENT => LAST_QUERY_ID());
SHOW TABLES LIKE 'TT3';
CREATE OR REPLACE TRANSIENT TABLE tt4 (id INT) DATA_RETENTION_TIME_IN_DAYS = 2;
CREATE OR REPLACE TABLE tt5 (id INT) DATA_RETENTION_TIME_IN_DAYS = 91;

-- case: time_travel.clone_and_undrop_errors
-- CLONE ... AT before the table existed, and UNDROP of a table that was
-- never dropped or never existed.
CREATE TABLE tt1_clone CLONE tt1 AT (OFFSET => -3600);
CREATE TABLE tt1_clone CLONE tt1 BEFORE (TIMESTAMP => '2020-01-01 00:00:00'::TIMESTAMP_LTZ);
CREATE TABLE tt1_clone CLONE tt1 AT (OFFSET => 0);
SELECT COUNT(*) FROM tt1_clone;
UNDROP TABLE tt1;
UNDROP TABLE no_such_table_tt;
DROP TABLE tt1_clone;
UNDROP TABLE tt1_clone;
SELECT COUNT(*) FROM tt1_clone;
