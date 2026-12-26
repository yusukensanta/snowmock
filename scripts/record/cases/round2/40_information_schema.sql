-- INFORMATION_SCHEMA views: TABLES, COLUMNS, SCHEMATA and VIEWS.
-- What snowmock answers today is in docs/internals/information-schema.md
-- ("Not verified against Snowflake").

-- case: info_schema.setup
CREATE TABLE t (id NUMBER(10,2) NOT NULL DEFAULT 0, name VARCHAR(20) COMMENT 'who', note STRING, f FLOAT, b BINARY, at TIMESTAMP_NTZ);
CREATE TRANSIENT TABLE tr (x INT);
CREATE TEMPORARY TABLE tmp (x INT);
INSERT INTO t (id, name) VALUES (1, 'a'), (2, 'b');
CREATE VIEW v AS SELECT id FROM t;
CREATE SECURE VIEW sv AS SELECT id FROM t;

-- case: info_schema.shapes
-- Only the columns matter: every column's type, precision, scale and nullability.
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.TABLES WHERE table_schema = CURRENT_SCHEMA();
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.COLUMNS WHERE table_schema = CURRENT_SCHEMA();
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.SCHEMATA;
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.VIEWS WHERE table_schema = CURRENT_SCHEMA();

-- case: info_schema.tables
--@ unordered
SELECT table_name, table_type, is_transient, is_temporary, row_count, retention_time, auto_clustering_on, clustering_key, is_iceberg, is_dynamic, is_immutable, is_hybrid, error_logging, is_cluster_by_auto FROM INFORMATION_SCHEMA.TABLES WHERE table_schema = CURRENT_SCHEMA();
SELECT bytes IS NULL, last_altered IS NULL, last_ddl IS NULL, last_ddl_by IS NULL, created IS NULL, table_owner = CURRENT_ROLE() FROM INFORMATION_SCHEMA.TABLES WHERE table_schema = CURRENT_SCHEMA() AND table_name = 'T';
SELECT table_name FROM INFORMATION_SCHEMA.TABLES WHERE table_schema = CURRENT_SCHEMA() AND table_name = 't';

-- case: info_schema.columns
SELECT column_name, ordinal_position, column_default, is_nullable, data_type, character_maximum_length, character_octet_length, numeric_precision, numeric_precision_radix, numeric_scale, datetime_precision, is_identity, data_type_alias, kind, comment FROM INFORMATION_SCHEMA.COLUMNS WHERE table_schema = CURRENT_SCHEMA() AND table_name = 'T' ORDER BY ordinal_position;
--@ unordered
SELECT table_name, COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS WHERE table_schema = CURRENT_SCHEMA() AND table_name IN ('V', 'SV') GROUP BY 1;

-- case: info_schema.views
--@ unordered
SELECT table_name, view_definition, is_secure, check_option, is_updatable, insertable_into FROM INFORMATION_SCHEMA.VIEWS WHERE table_schema = CURRENT_SCHEMA();

-- case: info_schema.schemata
SELECT schema_name, schema_owner, is_transient, is_managed_access, retention_time, created IS NULL, last_altered IS NULL, comment FROM INFORMATION_SCHEMA.SCHEMATA WHERE schema_name IN ('INFORMATION_SCHEMA', 'PUBLIC') ORDER BY 1;

-- case: info_schema.itself
SELECT COUNT(*) > 0 FROM INFORMATION_SCHEMA.TABLES WHERE table_schema = 'INFORMATION_SCHEMA';
SELECT COUNT(*) > 0 FROM INFORMATION_SCHEMA.VIEWS WHERE table_schema = 'INFORMATION_SCHEMA';
SELECT COUNT(*) > 0 FROM INFORMATION_SCHEMA.COLUMNS WHERE table_schema = 'INFORMATION_SCHEMA';
SELECT table_owner, table_type, row_count, created IS NULL FROM INFORMATION_SCHEMA.TABLES WHERE table_schema = 'INFORMATION_SCHEMA' AND table_name = 'TABLES';
SHOW TABLES IN SCHEMA INFORMATION_SCHEMA;
--@ volatile
SHOW VIEWS IN SCHEMA INFORMATION_SCHEMA;
DESCRIBE VIEW INFORMATION_SCHEMA.TABLES;

-- case: info_schema.errors
SELECT * FROM INFORMATION_SCHEMA.NO_SUCH_VIEW;
SELECT * FROM NO_SUCH_DB_SNOWMOCK.INFORMATION_SCHEMA.TABLES;
INSERT INTO INFORMATION_SCHEMA.TABLES (table_name) VALUES ('X');
DELETE FROM INFORMATION_SCHEMA.TABLES;
CREATE TABLE INFORMATION_SCHEMA.mine (a INT);
CREATE SCHEMA INFORMATION_SCHEMA;
DROP SCHEMA INFORMATION_SCHEMA;

-- case: info_schema.other_views
CREATE SEQUENCE sq START 5 INCREMENT 2;
SELECT sq.NEXTVAL;
SELECT data_type, numeric_precision, numeric_precision_radix, numeric_scale, start_value, minimum_value, maximum_value, next_value, "INCREMENT", cycle_option, ordered FROM INFORMATION_SCHEMA.SEQUENCES WHERE sequence_schema = CURRENT_SCHEMA() AND sequence_name = 'SQ';
CREATE STAGE st;
SELECT stage_url, stage_region, stage_type FROM INFORMATION_SCHEMA.STAGES WHERE stage_schema = CURRENT_SCHEMA() AND stage_name = 'ST';
CREATE FILE FORMAT ff TYPE = CSV FIELD_DELIMITER = '|' SKIP_HEADER = 1 NULL_IF = ('NULL');
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.FILE_FORMATS WHERE file_format_schema = CURRENT_SCHEMA() AND file_format_name = 'FF';
SELECT file_format_type, record_delimiter, field_delimiter, skip_header, date_format, escape, trim_space, field_optionally_enclosed_by, null_if, compression, error_on_column_count_mismatch FROM INFORMATION_SCHEMA.FILE_FORMATS WHERE file_format_schema = CURRENT_SCHEMA() AND file_format_name = 'FF';
CREATE FUNCTION add_one(x NUMBER) RETURNS NUMBER AS 'x + 1';
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.FUNCTIONS WHERE function_schema = CURRENT_SCHEMA() AND function_name = 'ADD_ONE';
SELECT argument_signature, data_type, function_language, function_definition, volatility, is_null_call, is_secure, is_external, is_aggregate FROM INFORMATION_SCHEMA.FUNCTIONS WHERE function_schema = CURRENT_SCHEMA() AND function_name = 'ADD_ONE';
SELECT is_transient, retention_time, type, owner_role_type, last_altered IS NULL FROM INFORMATION_SCHEMA.DATABASES WHERE database_name = CURRENT_DATABASE();
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.DATABASES;
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.SEQUENCES;
--@ volatile
SELECT * FROM INFORMATION_SCHEMA.STAGES;

-- case: information_schema.roles
-- The rows name the account's roles and user: keep the columns and counts only.
SELECT COUNT(*) FROM information_schema.enabled_roles WHERE role_name IN ('PUBLIC', CURRENT_ROLE());
SELECT DISTINCT is_grantable FROM information_schema.applicable_roles;
SELECT table_name, column_name, data_type, character_maximum_length, is_nullable FROM information_schema.columns WHERE table_name IN ('APPLICABLE_ROLES', 'ENABLED_ROLES') ORDER BY table_name, ordinal_position;
