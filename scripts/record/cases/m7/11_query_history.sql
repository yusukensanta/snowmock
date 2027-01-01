-- M7: what the history says of a statement of each kind.

-- case: query_history.statements
-- One statement of each kind in session b, whose history the next case reads.
--@ session=b
CREATE TABLE h_t (id INT, v VARCHAR);
--@ session=b
INSERT INTO h_t VALUES (1, 'a'), (2, 'b');
--@ session=b
INSERT INTO h_t SELECT SEQ4(), 'many' FROM TABLE(GENERATOR(ROWCOUNT => 1000));
--@ session=b
UPDATE h_t SET v = 'c' WHERE id = 1;
--@ session=b
DELETE FROM h_t WHERE id = 2;
--@ session=b
MERGE INTO h_t USING (SELECT 5000 AS id) s ON h_t.id = s.id WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id);
--@ session=b
SELECT COUNT(*) FROM h_t;
--@ session=b
SELECT v, COUNT(*) FROM h_t GROUP BY v ORDER BY v;
--@ session=b
SELECT v, COUNT(*) FROM h_t GROUP BY v ORDER BY v;
--@ session=b
SELECT 1;
--@ session=b
SELECT no_such_column FROM h_t;
--@ session=b
SELEC 1;
--@ session=b
SELECT 1 / 0 FROM h_t;
--@ session=b
CREATE TABLE h_ctas AS SELECT * FROM h_t;
--@ session=b
CREATE OR REPLACE VIEW h_v AS SELECT id FROM h_t;
--@ session=b
ALTER TABLE h_t ADD COLUMN w INT;
--@ session=b
CREATE STAGE h_s;
--@ session=b
COPY INTO @h_s/x FROM h_t;
--@ session=b
COPY INTO h_ctas FROM @h_s/x FILE_FORMAT = (TYPE = CSV ERROR_ON_COLUMN_COUNT_MISMATCH = FALSE);
--@ session=b
LIST @h_s;
--@ session=b
REMOVE @h_s;
--@ session=b
TRUNCATE TABLE h_t;
--@ session=b
SHOW TABLES;
--@ session=b
DESCRIBE TABLE h_t;
--@ session=b
EXPLAIN SELECT * FROM h_t;
--@ session=b
BEGIN;
--@ session=b
INSERT INTO h_t (id) VALUES (3);
--@ session=b
COMMIT;
--@ session=b
SET h_x = 1;
--@ session=b
SELECT $h_x;
--@ session=b
USE SCHEMA REC_DB.S_QUERY_HISTORY;
--@ session=b
ALTER SESSION SET QUERY_TAG = 'a tag';
--@ session=b
SELECT COUNT(*) FROM h_ctas WHERE id > 5;
--@ session=b
ALTER SESSION UNSET QUERY_TAG;
--@ session=b
CREATE PROCEDURE h_p() RETURNS INT LANGUAGE SQL AS 'BEGIN INSERT INTO h_t (id) VALUES (9); RETURN 1; END';
--@ session=b
CALL h_p();
--@ session=b
EXECUTE IMMEDIATE 'BEGIN SELECT 1; RETURN 2; END';
--@ session=b
SELECT * FROM TABLE(RESULT_SCAN(LAST_QUERY_ID()));
--@ session=b
GRANT SELECT ON TABLE h_t TO ROLE REC_ROLE_A;
--@ session=b
CREATE TABLE h_clone CLONE h_t;
--@ session=b
DROP TABLE h_clone;
--@ session=b
UNDROP TABLE h_clone;

-- case: query_history.rows
-- The rows of these statements, oldest first, and the same as a user without
-- rights sees them.
--@ session=b volatile
SELECT * FROM TABLE(REC_DB.INFORMATION_SCHEMA.QUERY_HISTORY_BY_SESSION(RESULT_LIMIT => 200)) WHERE SCHEMA_NAME = 'S_QUERY_HISTORY' ORDER BY START_TIME;
--@ volatile
SELECT QUERY_TYPE, EXECUTION_STATUS, ERROR_CODE, ROWS_PRODUCED, WAREHOUSE_SIZE, WAREHOUSE_TYPE FROM TABLE(REC_DB.INFORMATION_SCHEMA.QUERY_HISTORY_BY_WAREHOUSE(WAREHOUSE_NAME => 'REC_WH', RESULT_LIMIT => 20)) ORDER BY START_TIME;
--@ session=b volatile
SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS(LAST_QUERY_ID()));
SELECT v, COUNT(*) FROM h_ctas GROUP BY v ORDER BY v;
--@ volatile
SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS(LAST_QUERY_ID()));
SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS('00000000-0000-0000-0000-000000000000'));
--@ until=60 volatile
SELECT * FROM TABLE(REC_DB.INFORMATION_SCHEMA.COPY_HISTORY(TABLE_NAME => 'h_ctas', START_TIME => DATEADD(HOUR, -1, CURRENT_TIMESTAMP())));
--@ volatile
SELECT * FROM REC_DB.INFORMATION_SCHEMA.LOAD_HISTORY WHERE SCHEMA_NAME = 'S_QUERY_HISTORY';
GRANT USAGE ON DATABASE REC_DB TO ROLE REC_ROLE_A;
USE ROLE REC_ROLE_A;
--@ volatile
SELECT COUNT(*) > 0 FROM TABLE(REC_DB.INFORMATION_SCHEMA.QUERY_HISTORY_BY_SESSION());
SELECT COUNT(*) FROM TABLE(REC_DB.INFORMATION_SCHEMA.QUERY_HISTORY_BY_WAREHOUSE(WAREHOUSE_NAME => 'REC_WH'));
SELECT COUNT(*) FROM TABLE(REC_DB.INFORMATION_SCHEMA.WAREHOUSE_METERING_HISTORY(DATEADD(DAY, -1, CURRENT_DATE())));
