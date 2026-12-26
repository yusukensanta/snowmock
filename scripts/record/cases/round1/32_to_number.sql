-- TO_NUMBER / TO_DECIMAL / TO_NUMERIC and TRY_TO_NUMBER.

-- case: to_number.from_strings
-- Without precision and scale the result is a whole number, rounded half away
-- from zero. Spaces, signs, exponents and an empty string.
SELECT TO_NUMBER('123'), TO_NUMBER('123.456'), TO_NUMBER('123.5'), TO_NUMBER('-123.5'), TO_NUMBER('0.5'), TO_NUMBER('-0.5'),
       TO_NUMBER('1.5'), TO_NUMBER('2.5');
SELECT TO_NUMBER(' 12 '), TO_NUMBER('+12'), TO_NUMBER('-12'), TO_NUMBER('1e3'), TO_NUMBER('1E-2'), TO_NUMBER('.5'), TO_NUMBER('5.'),
       TO_NUMBER('007'), TO_NUMBER('-0');
SELECT TO_NUMBER('');
SELECT TO_NUMBER(' ');
SELECT TO_NUMBER('abc');
SELECT TO_NUMBER('12abc');
SELECT TO_NUMBER('1,234');
SELECT TO_NUMBER('1 234');
SELECT TO_NUMBER('$12');
SELECT TO_NUMBER('0x1F');
SELECT TO_NUMBER('1.2.3');
SELECT TO_NUMBER('--1');
SELECT TO_NUMBER('1e');
SELECT TO_NUMBER('inf');
SELECT TO_NUMBER('NaN');
SELECT TO_NUMBER('true');

-- case: to_number.precision_and_scale
-- With one argument more it is the precision (scale 0), with two, precision
-- and scale. Values with more digits before the point than fit fail; extra
-- digits after it are rounded.
SELECT TO_NUMBER('123.456', 10, 2), TO_NUMBER('123.455', 10, 2), TO_NUMBER('123.445', 10, 2), TO_NUMBER('-123.455', 10, 2),
       TO_NUMBER('123.456', 10), TO_NUMBER('123.456', 6, 3), TO_NUMBER('0.000000001', 38, 9), TO_NUMBER('1', 38, 37);
SELECT TO_NUMBER('123.456', 5, 3);
SELECT TO_NUMBER('999.995', 5, 2);
SELECT TO_NUMBER('99.995', 4, 2);
SELECT TO_NUMBER('1234', 3);
SELECT TO_NUMBER('12345678901234567890123456789012345678'), TO_NUMBER('-99999999999999999999999999999999999999');
SELECT TO_NUMBER('123456789012345678901234567890123456789');
SELECT TO_NUMBER('99999999999999999999999999999999999999.5');
SELECT TO_NUMBER('1', 39, 0);
SELECT TO_NUMBER('1', 0, 0);
SELECT TO_NUMBER('1', 10, 11);
SELECT TO_NUMBER('1', 10, -1);
SELECT TO_NUMBER('1', 38, 38);
SELECT TO_NUMBER('0.5', 38, 38);
SELECT TO_NUMBER('1', 10, 2, 3);
SELECT TO_NUMBER();
SELECT TO_NUMBER('1', NULL);
SELECT TO_NUMBER('1', p) FROM (SELECT 10 AS p);

-- case: to_number.result_types
CREATE OR REPLACE TABLE tn_types AS
SELECT TO_NUMBER('1') AS plain, TO_NUMBER('1', 10) AS p_only, TO_NUMBER('1', 10, 2) AS p_s, TO_DECIMAL('1.5', 5, 1) AS dec_name,
       TO_NUMERIC('1.5', 5, 1) AS numeric_name, TRY_TO_NUMBER('1') AS try_plain, TRY_TO_NUMBER('1', 10, 2) AS try_p_s,
       TRY_TO_DECIMAL('x', 5, 1) AS try_dec, TRY_TO_NUMERIC('1') AS try_numeric, TO_NUMBER(1.25) AS from_dec,
       TO_NUMBER(1.25, 10, 1) AS from_dec_p_s, TO_NUMBER(1.5::FLOAT) AS from_float, TO_NUMBER(12) AS from_int,
       TO_NUMBER('1', '9') AS with_format, TO_NUMBER('1.5', '9.9', 5, 1) AS with_format_p_s, TO_NUMBER(NULL) AS from_null,
       '1.5'::NUMBER AS cast_plain, '1.5'::NUMBER(5,1) AS cast_p_s, '1.5'::DECIMAL AS cast_decimal, '1.5'::INT AS cast_int;
DESCRIBE TABLE tn_types;
SELECT * FROM tn_types;

-- case: to_number.from_other_types
-- Numbers (rounded, not cut), floats incl. the special values, booleans,
-- dates and NULL.
SELECT TO_NUMBER(1.5), TO_NUMBER(2.5), TO_NUMBER(-1.5), TO_NUMBER(1.45, 10, 1), TO_NUMBER(1.55, 10, 1), TO_NUMBER(12345, 3);
SELECT TO_NUMBER(1.5::FLOAT), TO_NUMBER(2.5::FLOAT), TO_NUMBER(0.1::FLOAT + 0.2::FLOAT, 20, 18), TO_NUMBER(1e20::FLOAT), TO_NUMBER(-0.0::FLOAT);
SELECT TO_NUMBER(1e40::FLOAT);
SELECT TO_NUMBER('inf'::FLOAT);
SELECT TO_NUMBER('NaN'::FLOAT);
SELECT TO_NUMBER(TRUE);
SELECT TO_NUMBER(TRUE::INT), TRUE::INT, FALSE::NUMBER(3,1);
SELECT TO_NUMBER(DATE '2024-01-01');
SELECT TO_NUMBER(TIMESTAMP '2024-01-01 00:00:00');
SELECT TO_NUMBER(NULL), TO_NUMBER(NULL::VARCHAR, 10, 2), TO_NUMBER(NULL::FLOAT);
SELECT TO_NUMBER(v) FROM (VALUES ('1'), ('2.5'), (NULL)) AS x (v) ORDER BY 1;
SELECT TO_NUMBER(v) FROM (VALUES ('1'), ('x')) AS x (v);

-- case: to_number.formats
-- A format model as the second argument: digits, a decimal point, group
-- separators, signs, currency, and input that doesn't fit the model.
SELECT TO_NUMBER('123', '999'), TO_NUMBER('12', '999'), TO_NUMBER('12.3', '99.9'), TO_NUMBER('12.34', '99.99', 10, 2),
       TO_NUMBER('1,234', '9,999'), TO_NUMBER('1,234,567.89', '9,999,999.99', 12, 2), TO_NUMBER('0012', '0000');
SELECT TO_NUMBER('$12.50', '$99.99', 6, 2), TO_NUMBER('-12', 'S99'), TO_NUMBER('+12', 'S99'), TO_NUMBER('12-', '99S'),
       TO_NUMBER('12-', '99MI'), TO_NUMBER('<12>', '99PR'), TO_NUMBER('1.2E3', '9.9EEEE'), TO_NUMBER('FF', 'XX'),
       TO_NUMBER('ff', 'XXXX'), TO_NUMBER('12.5', 'TM9', 5, 1), TO_NUMBER('1e2', 'TME');
SELECT TO_NUMBER('1234', '999');
SELECT TO_NUMBER('12.34', '99.9');
SELECT TO_NUMBER('12', '99.99');
SELECT TO_NUMBER('1234', '9,999');
SELECT TO_NUMBER('12', 'abc');
SELECT TO_NUMBER('12', '');
SELECT TO_NUMBER('GG', 'XX');
SELECT TO_NUMBER(12, '99');
SELECT TO_NUMBER('12,5', '99D9');
SELECT TO_NUMBER('1.234,5', '9G999D9', 6, 1);

-- case: try_to_number.basics
-- The TRY_ form gives NULL where the other fails on the input value, but a
-- wrong call is still an error.
SELECT TRY_TO_NUMBER('123'), TRY_TO_NUMBER('abc'), TRY_TO_NUMBER(''), TRY_TO_NUMBER(' 1 '), TRY_TO_NUMBER('1e3'),
       TRY_TO_NUMBER('1,234'), TRY_TO_NUMBER('1,234', '9,999'), TRY_TO_NUMBER('12.5'), TRY_TO_NUMBER('12.5', 10, 1),
       TRY_TO_NUMBER('1234', 3), TRY_TO_NUMBER('999.995', 5, 2), TRY_TO_NUMBER(NULL),
       TRY_TO_NUMBER('123456789012345678901234567890123456789'), TRY_TO_NUMBER('inf'), TRY_TO_NUMBER('12', 'abc');
SELECT TRY_TO_NUMBER(123);
SELECT TRY_TO_NUMBER(1.5);
SELECT TRY_TO_NUMBER(1.5::FLOAT);
SELECT TRY_TO_NUMBER(TRUE);
SELECT TRY_TO_NUMBER(DATE '2024-01-01');
SELECT TRY_TO_NUMBER('1', 39, 0);
SELECT TRY_TO_NUMBER('1', 10, 11);
SELECT TRY_TO_NUMBER();
SELECT TRY_TO_NUMBER('1', 10, 2, 3);
SELECT TRY_CAST('12.5' AS NUMBER(5,1)), TRY_CAST('abc' AS NUMBER), TRY_CAST('1234' AS NUMBER(3,0)), TRY_CAST('12.5' AS INT);
SELECT TRY_CAST(12 AS NUMBER);
SELECT v, TRY_TO_NUMBER(v), TRY_TO_NUMBER(v, 5, 2), TRY_TO_DECIMAL(v, '99.9', 5, 1)
FROM (VALUES ('1'), ('22.25'), ('x'), (NULL), ('1e2'), ('99999')) AS x (v) ORDER BY v;
