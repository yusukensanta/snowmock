-- Round 2 starter: VARIANT, OBJECT, ARRAY and PARSE_JSON. Not run by default.

-- case: variant.parse_json
-- What JSON text becomes: the kinds of values, number forms, duplicate keys,
-- key order in the output, and text that isn't JSON.
SELECT PARSE_JSON('1'), PARSE_JSON('1.50'), PARSE_JSON('1e3'), PARSE_JSON('"a"'), PARSE_JSON('true'), PARSE_JSON('null'),
       PARSE_JSON('[1, "a", null, [2]]'), PARSE_JSON('{"b": 1, "a": {"c": [1, 2]}}'), PARSE_JSON(' {"a" : 1 } ');
SELECT PARSE_JSON(NULL), PARSE_JSON(''), PARSE_JSON('null') IS NULL, IS_NULL_VALUE(PARSE_JSON('null')), PARSE_JSON('{"a": null}'):a IS NULL,
       PARSE_JSON('{"a": null}'):b IS NULL;
SELECT PARSE_JSON('12345678901234567890123456789012345678'), PARSE_JSON('123456789012345678901234567890123456789'), PARSE_JSON('0.1'),
       PARSE_JSON('1.0'), PARSE_JSON('-0'), PARSE_JSON('1E400');
SELECT PARSE_JSON('{"a": 1, "a": 2}');
SELECT PARSE_JSON('{"a": 1, "a": 2}', 'd');
SELECT PARSE_JSON('{a: 1}');
SELECT PARSE_JSON('{''a'': 1}');
SELECT PARSE_JSON('[1, 2');
SELECT PARSE_JSON('nonsense');
SELECT PARSE_JSON('1 2');
SELECT TRY_PARSE_JSON('[1, 2'), TRY_PARSE_JSON('{"a": 1}'), TRY_PARSE_JSON(NULL);
SELECT PARSE_JSON(1);
SELECT PARSE_JSON();

-- case: variant.paths_and_casts
-- Reading into a value with : . [] and GET, case-sensitive keys, a missing
-- key, and the cast of what comes out.
CREATE OR REPLACE TABLE vj (id INT, j VARIANT);
INSERT INTO vj SELECT 1, PARSE_JSON('{"name": "Ada", "Name": "upper", "n": 1.5, "tags": ["x", "y"], "nested": {"k": {"deep": true}}, "nil": null, "d": "2024-02-29"}');
INSERT INTO vj SELECT 2, PARSE_JSON('[10, 20, 30]');
INSERT INTO vj SELECT 3, NULL;
INSERT INTO vj SELECT 4, PARSE_JSON('"just a string"');
SELECT id, j:name, j:Name, j:NAME, j:"name", j['name'], GET(j, 'name'), GET_PATH(j, 'nested.k.deep'), j:nested.k.deep, j:tags[0], j:tags[5], j[0], j:missing
FROM vj ORDER BY id;
SELECT j:name::VARCHAR, j:n::NUMBER(5,2), j:n::INT, j:n::FLOAT, j:d::DATE, j:nested.k.deep::BOOLEAN, j:nil::VARCHAR, j:missing::INT, j:tags::VARCHAR,
       j:name::INT IS NULL
FROM vj WHERE id = 4 OR id = 3 ORDER BY id;
SELECT j:name::VARCHAR, j:n::NUMBER(5,2), j:n::INT, j:d::DATE, j:nested.k.deep::BOOLEAN, j:nil::VARCHAR, j:missing::INT, j:tags::VARCHAR FROM vj WHERE id = 1;
SELECT j:name::INT FROM vj WHERE id = 1;
SELECT j:tags::INT FROM vj WHERE id = 1;
SELECT TYPEOF(j), TYPEOF(j:name), TYPEOF(j:n), TYPEOF(j:tags), TYPEOF(j:nested), TYPEOF(j:nil), TYPEOF(j:missing), TYPEOF(j:nested.k.deep) FROM vj ORDER BY id;
SELECT id FROM vj WHERE j:name = 'Ada';
SELECT id FROM vj WHERE j:n > 1;
SELECT id FROM vj WHERE j:name = 1;
SELECT id, j FROM vj ORDER BY id;
DESCRIBE TABLE vj;

-- case: variant.insert_and_types
-- A VARIANT can't be written with VALUES and PARSE_JSON; what plain values
-- become in a VARIANT column, and the column types of semi-structured
-- expressions.
CREATE OR REPLACE TABLE vi (v VARIANT, o OBJECT, a ARRAY);
INSERT INTO vi (v) VALUES (PARSE_JSON('{"a": 1}'));
INSERT INTO vi (v) VALUES (1);
INSERT INTO vi (v) VALUES ('text');
INSERT INTO vi (v) SELECT 1;
INSERT INTO vi (v) SELECT 'text';
INSERT INTO vi (v) SELECT '{"a": 1}';
INSERT INTO vi (v) SELECT DATE '2024-02-29';
INSERT INTO vi (o) SELECT PARSE_JSON('[1]');
INSERT INTO vi (a) SELECT PARSE_JSON('{"a": 1}');
INSERT INTO vi (o, a) SELECT OBJECT_CONSTRUCT('k', 1), ARRAY_CONSTRUCT(1, 'a', NULL);
SELECT v, TYPEOF(v), o, a FROM vi ORDER BY TYPEOF(v), v::VARCHAR;
CREATE OR REPLACE TABLE vi_types AS
SELECT PARSE_JSON('1') AS pj, TO_VARIANT(1) AS tv, 1::VARIANT AS cv, OBJECT_CONSTRUCT('a', 1) AS oc, ARRAY_CONSTRUCT(1, 2) AS ac,
       PARSE_JSON('{"a": 1}'):a AS path, PARSE_JSON('[1]')[0] AS idx, TO_JSON(PARSE_JSON('{"a": 1}')) AS tj, TYPEOF(PARSE_JSON('1')) AS ty,
       ARRAY_SIZE(ARRAY_CONSTRUCT(1)) AS sz, OBJECT_KEYS(OBJECT_CONSTRUCT('a', 1)) AS ok, [1, 2] AS arr_lit, {'a': 1} AS obj_lit;
DESCRIBE TABLE vi_types;
SELECT * FROM vi_types;

-- case: object_array.construct
-- NULL values in OBJECT_CONSTRUCT are left out (kept with KEEP_NULL), keys
-- come out sorted, an odd number of arguments fails; arrays keep NULLs.
SELECT OBJECT_CONSTRUCT('b', 1, 'a', 'x', 'c', NULL), OBJECT_CONSTRUCT_KEEP_NULL('b', 1, 'c', NULL), OBJECT_CONSTRUCT(), OBJECT_CONSTRUCT('a', 1, 'a', 2),
       OBJECT_CONSTRUCT(NULL, 1);
SELECT OBJECT_CONSTRUCT('a');
SELECT OBJECT_CONSTRUCT(1, 2);
SELECT ARRAY_CONSTRUCT(), ARRAY_CONSTRUCT(1, NULL, 'a', 1.5, TRUE), ARRAY_CONSTRUCT_COMPACT(1, NULL, 2), ARRAY_SIZE(ARRAY_CONSTRUCT(NULL)),
       ARRAY_CONSTRUCT(1, 2)[1], ARRAY_CONSTRUCT(1, 2)[2], ARRAY_CONSTRUCT(1, 2)[-1], ARRAY_CONTAINS(1::VARIANT, ARRAY_CONSTRUCT(1, 2)),
       ARRAY_APPEND(ARRAY_CONSTRUCT(1), 2), ARRAY_CAT(ARRAY_CONSTRUCT(1), ARRAY_CONSTRUCT(2)), ARRAY_TO_STRING(ARRAY_CONSTRUCT(1, NULL, 'a'), ','),
       ARRAY_SLICE(ARRAY_CONSTRUCT(1, 2, 3), 1, 2), ARRAY_POSITION(2::VARIANT, ARRAY_CONSTRUCT(1, 2));
SELECT OBJECT_KEYS(OBJECT_CONSTRUCT('b', 1, 'a', 2)), OBJECT_INSERT(OBJECT_CONSTRUCT('a', 1), 'b', 2), OBJECT_DELETE(OBJECT_CONSTRUCT('a', 1, 'b', 2), 'a'),
       OBJECT_PICK(OBJECT_CONSTRUCT('a', 1, 'b', 2), 'b'), OBJECT_CONSTRUCT('a', 1):a, OBJECT_CONSTRUCT('a', 1)['a'];
SELECT OBJECT_INSERT(OBJECT_CONSTRUCT('a', 1), 'a', 2);
SELECT OBJECT_INSERT(OBJECT_CONSTRUCT('a', 1), 'a', 2, TRUE);
SELECT TO_JSON(OBJECT_CONSTRUCT('a', 1, 'b', ARRAY_CONSTRUCT(1, NULL))), TO_JSON(NULL), TO_JSON(PARSE_JSON('null')), TO_VARCHAR(PARSE_JSON('{"a":1}')),
       PARSE_JSON('{"a":1}')::VARCHAR, PARSE_JSON('"s"')::VARCHAR, TO_JSON(PARSE_JSON('"s"')), TO_JSON(1.50::VARIANT), TO_JSON('2024-02-29'::DATE::VARIANT);
SELECT OBJECT_AGG(k, v::VARIANT) FROM (VALUES ('b', 1), ('a', 2), ('c', NULL)) AS x (k, v);
SELECT OBJECT_AGG(k, v::VARIANT) FROM (VALUES ('a', 1), ('a', 2)) AS x (k, v);

-- case: variant.comparison_and_order
-- Ordering and equality of VARIANT values of mixed kinds, and grouping by one.
CREATE OR REPLACE TABLE vo (id INT, v VARIANT);
INSERT INTO vo SELECT column1, PARSE_JSON(column2) FROM VALUES (1, '1'), (2, '"1"'), (3, '1.0'), (4, 'true'), (5, 'null'), (6, '[1]'), (7, '{"a":1}'), (8, '2'), (9, '"a"');
INSERT INTO vo VALUES (10, NULL);
SELECT id, v FROM vo ORDER BY v, id;
SELECT v, COUNT(*) FROM vo GROUP BY v ORDER BY COUNT(*) DESC, MIN(id);
SELECT a.id, b.id FROM vo a JOIN vo b ON a.v = b.v AND a.id < b.id ORDER BY a.id, b.id;
SELECT id FROM vo WHERE v = 1 ORDER BY id;
SELECT id FROM vo WHERE v = '1' ORDER BY id;
SELECT id FROM vo WHERE v IS NULL ORDER BY id;
SELECT COUNT(v), COUNT(*), COUNT(DISTINCT v) FROM vo;

-- case: variant.print_forms
-- How values print: line breaks, indentation, key order, empty arrays and
-- objects, number forms, escapes (docs/internals/semi-structured.md).
SELECT PARSE_JSON('{"b": [1, "x", null], "a": {}, "B": [], "é": 1}');
SELECT PARSE_JSON('1.50'), PARSE_JSON('1.0'), PARSE_JSON('-0'), PARSE_JSON('1e3'), PARSE_JSON('1.912e2'), PARSE_JSON('1E-3'), PARSE_JSON('-1e-400');
SELECT 1.50::VARIANT, 1.5::FLOAT::VARIANT, TO_VARIANT(1.50::NUMBER(10,2)), 3::FLOAT::VARIANT;
SELECT 'NaN'::FLOAT::VARIANT;
SELECT PARSE_JSON('"a\\u0001b\\/c é \\ud83d\\ude00"'), TO_JSON(PARSE_JSON('"a\\u0001b\\/c é"'));
SELECT TO_JSON(PARSE_JSON('{"b":1,"a":[1,null,{"c":true}]}')), TO_JSON(1.5::FLOAT::VARIANT);
SELECT PARSE_JSON('[1,,2]');
SELECT PARSE_JSON('undefined');
SELECT PARSE_JSON('NaN');
SELECT PARSE_JSON('[1,]');
SELECT PARSE_JSON(TRUE);
SELECT PARSE_JSON('1', 'x');
SELECT PARSE_JSON('1', NULL);

-- case: variant.conversions
-- Casts to and from the three types, and what a VALUES list may build.
CREATE OR REPLACE TABLE vc (v VARIANT, o OBJECT, a ARRAY, n NUMBER, s VARCHAR);
INSERT INTO vc (v) VALUES (1.50), ('x');
INSERT INTO vc (v) VALUES (TRUE);
INSERT INTO vc (v) VALUES (NULL);
INSERT INTO vc (v) VALUES (TO_VARIANT(1));
INSERT INTO vc (v) VALUES ('x'::VARIANT);
SELECT * FROM VALUES (PARSE_JSON('1'));
INSERT INTO vc (v) SELECT TO_VARIANT(CURRENT_TIMESTAMP);
INSERT INTO vc (v) SELECT TO_VARIANT(TO_BINARY('00'));
INSERT INTO vc (o) SELECT '{"a": 1}';
INSERT INTO vc (a) SELECT 'x';
INSERT INTO vc (a) SELECT PARSE_JSON('{"a": 1}');
INSERT INTO vc (n) SELECT PARSE_JSON('1');
INSERT INTO vc (s) SELECT PARSE_JSON('1');
SELECT v, TYPEOF(v), o, a, n, s FROM vc ORDER BY TYPEOF(v), v::VARCHAR;
SELECT PARSE_JSON('1')::OBJECT;
SELECT 'x'::OBJECT;
SELECT 1::OBJECT;
SELECT 1::ARRAY, 'x'::ARRAY, PARSE_JSON('null')::ARRAY, PARSE_JSON('null')::OBJECT;
SELECT TRY_CAST('1' AS VARIANT);
SELECT TRY_CAST(PARSE_JSON('1') AS INT);
SELECT PARSE_JSON('"Ada"')::VARCHAR, PARSE_JSON('1.50')::VARCHAR, PARSE_JSON('true')::VARCHAR, PARSE_JSON('null')::VARCHAR, PARSE_JSON('{"k": [1, "x"]}')::VARCHAR,
       PARSE_JSON('1.5e0')::VARCHAR;
SELECT PARSE_JSON('1.5')::INT, PARSE_JSON('"12"')::INT, PARSE_JSON('"1.5"')::INT, PARSE_JSON('2.5e0')::NUMBER(5,1), PARSE_JSON('null')::INT, PARSE_JSON('"1e2"')::FLOAT;
SELECT PARSE_JSON('"abc"')::INT;
SELECT PARSE_JSON('[1]')::INT;
SELECT PARSE_JSON('{"a":1}')::BOOLEAN;
SELECT PARSE_JSON('true')::DATE;
SELECT PARSE_JSON('0')::BOOLEAN, PARSE_JSON('2')::BOOLEAN, PARSE_JSON('"yes"')::BOOLEAN, PARSE_JSON('0.0e0')::BOOLEAN;
SELECT PARSE_JSON('true')::INT;
SELECT PARSE_JSON('1700000000')::TIMESTAMP;
SELECT PARSE_JSON('1')::DATE;
SELECT PARSE_JSON('"00"')::BINARY;
SELECT PARSE_JSON('"2024-02-29 01:02:03 +01:00"')::TIMESTAMP_TZ;
SELECT PARSE_JSON('"abc"')::VARCHAR(2);
SELECT PARSE_JSON('[1]')::ARRAY::INT;
SELECT PARSE_JSON('{"a":1}')::OBJECT::VARCHAR, PARSE_JSON('[1,2]')::ARRAY::VARCHAR;
SELECT PARSE_JSON('1') AS pj, TO_VARIANT(1) AS tv, 1::VARIANT AS cv, PARSE_JSON('{}')::OBJECT AS o, PARSE_JSON('[]')::ARRAY AS a, TO_JSON(PARSE_JSON('1')) AS tj,
       IFF(TRUE, PARSE_JSON('1'), NULL) AS i;
INSERT INTO vc (a) VALUES (1);
INSERT INTO vc (o) SELECT PARSE_JSON('{"a": 1}');
INSERT INTO vc (a) SELECT PARSE_JSON('[1]');
SELECT PARSE_JSON('[1]')::OBJECT;
SELECT PARSE_JSON('{"a": 1}')::ARRAY;
SELECT PARSE_JSON('01');
SELECT PARSE_JSON('-00.5');
SELECT PARSE_JSON('0.30000000000000004e0')::FLOAT = 0.1::FLOAT + 0.2::FLOAT, PARSE_JSON('1.7976931348623157e308');

-- case: variant.path_edges
-- Keys and indexes at the edges, and comparisons of a path with scalars.
SELECT GET(PARSE_JSON('[1,2]'), -1), GET(PARSE_JSON('[1,2]'), '0'), GET(PARSE_JSON('{"0":1}'), 0);
SELECT GET(PARSE_JSON('[1,2]'), 1.0);
SELECT GET(PARSE_JSON('{"a":1}')::OBJECT, 0);
SELECT GET(PARSE_JSON('[1]')::ARRAY, 'a');
SELECT GET_PATH(PARSE_JSON('{"a b": {"c": 1}, "a": {"b": 2}}'), '["a b"].c'), GET_PATH(PARSE_JSON('{"a": {"b": 2}}'), 'a:b');
SELECT GET_PATH(PARSE_JSON('{"a": 1}'), '');
SELECT GET_PATH(PARSE_JSON('{"a": 1}'), 'a..b');
CREATE OR REPLACE TABLE vp (id INT, j VARIANT);
INSERT INTO vp SELECT 1, PARSE_JSON('{"name": "Ada", "n": 1.5, "s": "12", "t": true}');
SELECT j:n = 1.50, j:s = 12, j:n = '1.5', j:t = TRUE, j:missing = 1, 1 < j:n FROM vp;
SELECT j:t = 1 FROM vp;
SELECT j:n = TRUE FROM vp;
SELECT id FROM vp WHERE j:name = j:name;
SELECT id FROM vp ORDER BY j:n;
SELECT j:name, COUNT(*) FROM vp GROUP BY j:name;
SELECT id FROM vp WHERE j:n BETWEEN 1 AND 2;
SELECT id FROM vp WHERE j:n IN (1, 2);
SELECT id FROM vp WHERE j:name LIKE 'A%';

-- case: variant.kinds_and_array_agg
-- TYPEOF and IS_ at the edges, and what ARRAY_AGG does with NULLs and orders.
SELECT TYPEOF(PARSE_JSON('1.0')), TYPEOF(PARSE_JSON('1e2')), TYPEOF(1::VARIANT), TYPEOF(1.5::VARIANT), TYPEOF(NULL::VARIANT), TYPEOF(ARRAY_CONSTRUCT());
SELECT TYPEOF(1);
SELECT IS_DECIMAL(PARSE_JSON('1')), IS_DOUBLE(PARSE_JSON('1')), IS_INTEGER(PARSE_JSON('1.0')), IS_ARRAY(NULL), IS_NULL_VALUE(PARSE_JSON(''));
SELECT IS_ARRAY(1);
SELECT ARRAY_SIZE(OBJECT_CONSTRUCT());
SELECT ARRAY_SIZE('x');
SELECT OBJECT_KEYS(PARSE_JSON('1'));
SELECT OBJECT_KEYS(PARSE_JSON('null'));
CREATE OR REPLACE TABLE va (k VARCHAR, n INT);
INSERT INTO va VALUES ('a', 2), ('a', 1), ('a', NULL), ('b', 3);
SELECT ARRAY_AGG(n) FROM va WHERE FALSE;
SELECT k, ARRAY_AGG(n) WITHIN GROUP (ORDER BY n DESC), ARRAY_AGG(n) WITHIN GROUP (ORDER BY n) FROM va GROUP BY k ORDER BY k;
SELECT ARRAY_AGG(DISTINCT n) WITHIN GROUP (ORDER BY n) FROM va;
SELECT ARRAY_SIZE(ARRAY_AGG(n)) AS sz FROM va;
DESCRIBE RESULT LAST_QUERY_ID();
