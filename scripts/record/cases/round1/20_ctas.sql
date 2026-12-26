-- CREATE TABLE ... AS SELECT: status, counts and above all the column types
-- that expressions get. DESCRIBE TABLE shows the type as the catalog keeps it.

-- case: ctas.result_shape
-- What CTAS answers (a status line, not a count), also for an empty result.
CREATE OR REPLACE TABLE c_src (id INT, v VARCHAR(10), n NUMBER(10,2));
INSERT INTO c_src VALUES (1, 'a', 1.5), (2, 'b', 2.5), (3, NULL, NULL);
CREATE TABLE c1 AS SELECT * FROM c_src;
SELECT * FROM c1 ORDER BY id;
DESCRIBE TABLE c1;
CREATE TABLE c1_empty AS SELECT * FROM c_src WHERE FALSE;
SELECT COUNT(*) FROM c1_empty;
DESCRIBE TABLE c1_empty;
DROP TABLE c1;
DROP TABLE c1_empty;

-- case: ctas.number_types
-- Precision and scale of literals, casts, arithmetic and aggregates as a
-- table column, where the scale and the digits before the point both matter.
CREATE OR REPLACE TABLE c2 AS
SELECT 1 AS lit_int,
       123456789012 AS lit_big,
       1.5 AS lit_dec,
       -0.001 AS lit_neg,
       1e2 AS lit_exp,
       1::INT AS cast_int,
       1::NUMBER(5,2) AS cast_num,
       1::TINYINT AS cast_tiny,
       1::FLOAT AS cast_float,
       1 + 1 AS add_int,
       1.5 + 2.25 AS add_dec,
       2 * 3.5 AS mul,
       1 / 3 AS div_int,
       10.0 / 4 AS div_dec,
       7 % 3 AS modulo,
       -(5) AS negated,
       TRUE AS bool_true;
DESCRIBE TABLE c2;
SELECT * FROM c2;

-- case: ctas.number_types_from_columns
CREATE OR REPLACE TABLE c3_src (i INT, n NUMBER(10,2), t NUMBER(3,0), f FLOAT);
INSERT INTO c3_src VALUES (1, 1.25, 7, 0.5), (2, 2.75, 8, 1.5);
CREATE OR REPLACE TABLE c3 AS
SELECT i + n AS add_in,
       i * n AS mul_in,
       n * n AS mul_nn,
       i / t AS div_it,
       n / t AS div_nt,
       n + f AS add_nf,
       t + t AS add_tt,
       ROUND(n) AS round0,
       ROUND(n, 1) AS round1,
       ABS(n) AS abs_n,
       n::INT AS cast_int
FROM c3_src;
DESCRIBE TABLE c3;
CREATE OR REPLACE TABLE c3_agg AS
SELECT SUM(i) AS sum_i, SUM(n) AS sum_n, AVG(i) AS avg_i, AVG(n) AS avg_n, MIN(t) AS min_t, MAX(n) AS max_n,
       COUNT(*) AS cnt, COUNT(DISTINCT i) AS cnt_d, SUM(f) AS sum_f, AVG(f) AS avg_f
FROM c3_src;
DESCRIBE TABLE c3_agg;
SELECT * FROM c3_agg;

-- case: ctas.string_types
-- Lengths of string literals, concatenation and functions, and what a string
-- column of the source keeps.
CREATE OR REPLACE TABLE c4_src (s VARCHAR(10), u VARCHAR, c CHAR(3), b BINARY(8));
INSERT INTO c4_src VALUES ('abc', 'unbounded', 'xyz', TO_BINARY('00FF', 'HEX'));
CREATE OR REPLACE TABLE c4 AS
SELECT 'abc' AS lit,
       '' AS lit_empty,
       'héllo' AS lit_accent,
       'a' || 'bc' AS concat_lit,
       s || '!' AS concat_col,
       s || s AS concat_cols,
       s || u AS concat_unbounded,
       UPPER(s) AS upper_s,
       SUBSTR(s, 1, 2) AS substr_s,
       LEFT(s, 2) AS left_s,
       LPAD(s, 20, '*') AS lpad_s,
       REPEAT(s, 3) AS repeat_s,
       TRIM(s) AS trim_s,
       REPLACE(s, 'a', 'bbb') AS replace_s,
       s::VARCHAR(4) AS cast_short,
       s::VARCHAR AS cast_unbounded,
       1::VARCHAR AS num_as_str,
       c AS char_col,
       b AS bin_col,
       TO_BINARY('AB', 'HEX') AS bin_lit,
       COALESCE(s, 'fallback value') AS coalesce_s,
       IFF(s = 'abc', 'yes', 'no!!') AS iff_s,
       CASE WHEN s = 'x' THEN 'short' ELSE 'much longer text' END AS case_s
FROM c4_src;
DESCRIBE TABLE c4;
SELECT * FROM c4;

-- case: ctas.null_literal
-- A bare NULL has no type of its own; the column type it gets, alone, cast,
-- and beside a typed value.
CREATE OR REPLACE TABLE c5 AS
SELECT NULL AS bare,
       NULL::INT AS as_int,
       NULL::VARCHAR(7) AS as_str,
       NULL::DATE AS as_date,
       COALESCE(NULL, NULL) AS coalesce_nulls,
       IFF(TRUE, NULL, NULL) AS iff_nulls,
       NVL(NULL, 1) AS nvl_num,
       NULL + 1 AS null_plus,
       NULL || 'a' AS null_concat;
DESCRIBE TABLE c5;
SELECT * FROM c5;
INSERT INTO c5 (bare) VALUES ('text into the untyped column');
INSERT INTO c5 (bare) VALUES (1);
SELECT bare FROM c5 ORDER BY bare;

-- case: ctas.date_time_types
-- Date, time and timestamp literals and functions, with their scale, and
-- which timestamp type the plain word TIMESTAMP means.
CREATE OR REPLACE TABLE c6 AS
SELECT DATE '2024-02-29' AS d,
       TIME '12:34:56' AS t,
       TIME '12:34:56.789' AS t_frac,
       TIMESTAMP '2024-02-29 12:34:56' AS ts,
       TIMESTAMP '2024-02-29 12:34:56.123456789' AS ts_frac,
       '2024-02-29 12:34:56'::TIMESTAMP_NTZ AS ntz,
       '2024-02-29 12:34:56'::TIMESTAMP_LTZ AS ltz,
       '2024-02-29 12:34:56 +09:00'::TIMESTAMP_TZ AS tz,
       '2024-02-29 12:34:56'::TIMESTAMP_NTZ(3) AS ntz3,
       '2024-02-29 12:34:56'::TIMESTAMP_NTZ(0) AS ntz0,
       '12:34:56'::TIME(0) AS t0,
       CURRENT_TIMESTAMP() AS now_ts,
       CURRENT_DATE() AS now_d,
       CURRENT_TIME() AS now_t,
       SYSDATE() AS now_sys,
       LOCALTIMESTAMP() AS now_local,
       CURRENT_TIMESTAMP(3) AS now_ts3,
       DATEADD(DAY, 1, DATE '2024-02-29') AS d_plus,
       DATEADD(HOUR, 1, DATE '2024-02-29') AS d_plus_hour,
       DATE_TRUNC('MONTH', TIMESTAMP '2024-02-29 12:34:56') AS ts_trunc,
       DATE '2024-02-29' + 1 AS d_arith,
       DATE '2024-03-01' - DATE '2024-02-29' AS d_diff,
       TO_DATE('2024-02-29') AS to_d,
       TO_TIMESTAMP('2024-02-29 12:34:56') AS to_ts;
DESCRIBE TABLE c6;
SELECT d, t, t_frac, ts, ts_frac, ntz, ltz, tz, ntz3, ntz0, t0, d_plus, d_plus_hour, ts_trunc, d_arith, d_diff, to_d, to_ts FROM c6;

-- case: ctas.nullability
-- Which columns of a CTAS are NOT NULL: a NOT NULL source column, a literal,
-- an expression over NOT NULL columns, an aggregate.
CREATE OR REPLACE TABLE c7_src (a INT NOT NULL, b INT, s VARCHAR NOT NULL);
INSERT INTO c7_src VALUES (1, 2, 'x');
CREATE OR REPLACE TABLE c7 AS
SELECT a, b, s, a + 1 AS a_plus, a + b AS a_b, 1 AS lit, 'x' AS lit_s, s || 'y' AS s_cat,
       COALESCE(b, 0) AS coalesce_b, NULLIF(a, 1) AS nullif_a, a::VARCHAR AS a_str
FROM c7_src;
DESCRIBE TABLE c7;
CREATE OR REPLACE TABLE c7_agg AS SELECT COUNT(*) AS cnt, SUM(a) AS sum_a, MAX(s) AS max_s FROM c7_src;
DESCRIBE TABLE c7_agg;

-- case: ctas.column_list
-- Names only rename; names with types convert. Too few or too many names, a
-- type the value can't be converted to, and a NOT NULL in the list.
CREATE OR REPLACE TABLE c8_src (id INT, v VARCHAR(10));
INSERT INTO c8_src VALUES (1, '10'), (2, '20');
CREATE OR REPLACE TABLE c8 (a, b) AS SELECT id, v FROM c8_src;
DESCRIBE TABLE c8;
CREATE OR REPLACE TABLE c8 (a NUMBER(5,1), b INT) AS SELECT id, v FROM c8_src;
DESCRIBE TABLE c8;
SELECT * FROM c8 ORDER BY a;
CREATE OR REPLACE TABLE c8 (a VARCHAR(1), b VARCHAR(1)) AS SELECT id, v FROM c8_src;
CREATE OR REPLACE TABLE c8 (a DATE, b INT) AS SELECT id, v FROM c8_src;
CREATE OR REPLACE TABLE c8 (a) AS SELECT id, v FROM c8_src;
CREATE OR REPLACE TABLE c8 (a, b, c) AS SELECT id, v FROM c8_src;
CREATE OR REPLACE TABLE c8 (a INT, b) AS SELECT id, v FROM c8_src;
CREATE OR REPLACE TABLE c8 (a INT NOT NULL, b VARCHAR DEFAULT 'x') AS SELECT id, v FROM c8_src;
DESCRIBE TABLE c8;
CREATE OR REPLACE TABLE c8 (a INT NOT NULL, b VARCHAR) AS SELECT NULL, v FROM c8_src;
CREATE OR REPLACE TABLE c8 (a, a) AS SELECT id, v FROM c8_src;
SELECT * FROM c8 ORDER BY a;

-- case: ctas.column_names
-- Names that expressions get when the query gives none, duplicates in the
-- query, and quoted or lower-case aliases.
CREATE OR REPLACE TABLE c9_src (id INT, v VARCHAR);
INSERT INTO c9_src VALUES (1, 'a');
CREATE OR REPLACE TABLE c9 AS SELECT id + 1, UPPER(v), 1, 'x', COUNT(*) OVER () FROM c9_src;
DESCRIBE TABLE c9;
CREATE OR REPLACE TABLE c9 AS SELECT id, id FROM c9_src;
CREATE OR REPLACE TABLE c9 AS SELECT id, v AS id FROM c9_src;
CREATE OR REPLACE TABLE c9 AS SELECT a.id, b.id FROM c9_src a JOIN c9_src b ON a.id = b.id;
CREATE OR REPLACE TABLE c9 AS SELECT id AS "lower", v AS "With Space", id AS UPPER_NAME FROM c9_src;
DESCRIBE TABLE c9;
SELECT * FROM c9;

-- case: ctas.conflicts
-- The table exists: plain CREATE, IF NOT EXISTS (the query must not run or
-- change anything), OR REPLACE (new shape), and both together.
CREATE OR REPLACE TABLE c10 AS SELECT 1 AS a;
CREATE TABLE c10 AS SELECT 2 AS b;
CREATE TABLE IF NOT EXISTS c10 AS SELECT 2 AS b;
SELECT * FROM c10;
CREATE TABLE IF NOT EXISTS c10 AS SELECT 1 / 0 AS b;
CREATE TABLE IF NOT EXISTS c10 AS SELECT * FROM no_such_table_c;
CREATE OR REPLACE TABLE c10 AS SELECT 'now a string' AS b, 2 AS c;
SELECT * FROM c10;
CREATE OR REPLACE TABLE IF NOT EXISTS c10 AS SELECT 3 AS d;
CREATE OR REPLACE TABLE c10 AS SELECT * FROM c10;
SELECT * FROM c10;
CREATE TABLE IF NOT EXISTS c10_new AS SELECT 5 AS e;
SELECT * FROM c10_new;
DROP TABLE c10_new;

-- case: ctas.failure_leaves_nothing
-- A query that fails at run time must not leave a table behind, and with OR
-- REPLACE must leave the old table as it was.
CREATE OR REPLACE TABLE c11_src (v VARCHAR);
INSERT INTO c11_src VALUES ('1'), ('x');
CREATE TABLE c11 AS SELECT v::INT AS n FROM c11_src;
SELECT * FROM c11;
CREATE OR REPLACE TABLE c11_keep AS SELECT 1 AS kept;
CREATE OR REPLACE TABLE c11_keep AS SELECT v::INT AS n FROM c11_src;
SELECT * FROM c11_keep;

-- case: ctas.variants
-- A view over a CTAS source, CTAS from VALUES, from a set operation, with
-- ORDER BY and LIMIT, as a TEMPORARY and a TRANSIENT table, and a view as source.
CREATE OR REPLACE TABLE c12 AS SELECT * FROM (VALUES (1, 'a'), (2, 'bb')) AS x (id, v);
DESCRIBE TABLE c12;
CREATE OR REPLACE TABLE c12_u AS SELECT 1 AS n, 'a' AS s UNION ALL SELECT 2.5, 'bcd';
DESCRIBE TABLE c12_u;
SELECT * FROM c12_u ORDER BY n;
CREATE OR REPLACE TABLE c12_l AS SELECT id FROM c12 ORDER BY id DESC LIMIT 1;
SELECT * FROM c12_l;
CREATE OR REPLACE TEMPORARY TABLE c12_t AS SELECT * FROM c12;
CREATE OR REPLACE TRANSIENT TABLE c12_tr AS SELECT * FROM c12;
SHOW TABLES LIKE 'C12%';
CREATE OR REPLACE VIEW c12_v AS SELECT id * 2 AS twice, v FROM c12;
CREATE OR REPLACE TABLE c12_from_v AS SELECT * FROM c12_v;
DESCRIBE TABLE c12_from_v;
CREATE TABLE c12_bad AS SELECT;
CREATE TABLE c12_bad AS INSERT INTO c12 VALUES (3, 'c');
CREATE TABLE c12_bad AS SELECT * FROM c12_bad;
