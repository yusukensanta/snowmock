-- ZEROIFNULL, NVL and their relatives: values, types and wrong calls.

-- case: zeroifnull.basics
SELECT ZEROIFNULL(NULL), ZEROIFNULL(5), ZEROIFNULL(0), ZEROIFNULL(-1.5), ZEROIFNULL(NULL::NUMBER(10,2)), ZEROIFNULL(1.5::FLOAT),
       ZEROIFNULL(NULL::FLOAT), ZEROIFNULL(1 / 3);
SELECT n, ZEROIFNULL(n) FROM (VALUES (1), (NULL), (3)) AS x (n) ORDER BY n;
SELECT ZEROIFNULL('5');
SELECT ZEROIFNULL('abc');
SELECT ZEROIFNULL(NULL::VARCHAR);
SELECT ZEROIFNULL(TRUE);
SELECT ZEROIFNULL(DATE '2024-01-01');
SELECT ZEROIFNULL();
SELECT ZEROIFNULL(1, 2);
SELECT NULLIFZERO(0), NULLIFZERO(5), NULLIFZERO(0.0), NULLIFZERO(NULL), NULLIFZERO(0::FLOAT), NULLIFZERO(-0.0::FLOAT);
SELECT NULLIFZERO('0');

-- case: zeroifnull.result_types
CREATE OR REPLACE TABLE zn_types (i INT, n NUMBER(10,2), f FLOAT, t NUMBER(3,0) NOT NULL);
INSERT INTO zn_types VALUES (NULL, NULL, NULL, 1);
CREATE OR REPLACE TABLE zn_out AS
SELECT ZEROIFNULL(i) AS z_i, ZEROIFNULL(n) AS z_n, ZEROIFNULL(f) AS z_f, ZEROIFNULL(t) AS z_t, ZEROIFNULL(NULL) AS z_null,
       ZEROIFNULL(1.5) AS z_lit, NULLIFZERO(i) AS nz_i, NULLIFZERO(n) AS nz_n, NULLIFZERO(t) AS nz_t,
       NVL(i, 0) AS nvl_i, NVL(n, 0) AS nvl_n, NVL(n, 1.2345) AS nvl_n_wider, NVL(i, n) AS nvl_i_n, NVL(f, 1) AS nvl_f,
       NVL(t, 0) AS nvl_t, NVL(i, t) AS nvl_i_t, IFNULL(i, 0) AS ifnull_i, COALESCE(i, n, 0) AS coalesce_3,
       NVL2(i, n, 0) AS nvl2_n, NVL(NULL, NULL) AS nvl_nulls, NVL('a', 'bcd') AS nvl_str, NVL(NULL, 'bcd') AS nvl_null_str
FROM zn_types;
DESCRIBE TABLE zn_out;
SELECT * FROM zn_out;

-- case: nvl.values
SELECT NVL(NULL, 1), NVL(2, 1), NVL(NULL, NULL), NVL('a', 'b'), NVL(NULL, 'b'), NVL('', 'b'), NVL(0, 1), NVL(FALSE, TRUE),
       NVL(NULL::DATE, DATE '2024-01-01'), IFNULL(NULL, 'x'), NVL2(NULL, 'set', 'unset'), NVL2(0, 'set', 'unset'), NVL2('', 'set', 'unset');
SELECT a, b, NVL(a, b), IFNULL(a, b), COALESCE(a, b), NVL2(a, b, -1)
FROM (VALUES (1, 10), (NULL, 20), (3, NULL), (NULL, NULL)) AS x (a, b) ORDER BY a, b;

-- case: nvl.mixed_types
-- Arguments of different types: number with string, number with boolean,
-- date with timestamp, date with string. The second argument must not be
-- evaluated into an error when the first is not NULL.
SELECT NVL(1, 2.5), NVL(NULL, 2.5), NVL(1::FLOAT, 2), NVL(1, 2::FLOAT), NVL(DATE '2024-01-01', TIMESTAMP '2024-01-02 03:04:05'),
       NVL(NULL::DATE, TIMESTAMP '2024-01-02 03:04:05');
SELECT NVL(1, '2');
SELECT NVL('1', 2);
SELECT NVL(NULL, '2') + 1;
SELECT NVL(1, 'abc');
SELECT NVL(NULL::INT, 'abc');
SELECT NVL('abc', 1);
SELECT NVL(1, TRUE);
SELECT NVL(TRUE, 'yes');
SELECT NVL(DATE '2024-01-01', '2024-01-02');
SELECT NVL(DATE '2024-01-01', 'not a date');
SELECT NVL(NULL::DATE, 'not a date');
SELECT NVL(DATE '2024-01-01', 1);
SELECT NVL(1, 1 / 0);
SELECT NVL(NULL, 1 / 0);
SELECT NVL(n, 1 / n) FROM (VALUES (0), (1)) AS x (n) ORDER BY 1;
SELECT NVL(n, 1 / 0) FROM (VALUES (0), (1)) AS x (n) ORDER BY 1;

-- case: nvl.argument_count
SELECT NVL();
SELECT NVL(1);
SELECT NVL(1, 2, 3);
SELECT IFNULL(1);
SELECT NVL2(1, 2);
SELECT NVL2(1, 2, 3, 4);
SELECT COALESCE(1);
SELECT COALESCE();
