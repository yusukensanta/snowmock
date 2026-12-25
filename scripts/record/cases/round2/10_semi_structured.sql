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
