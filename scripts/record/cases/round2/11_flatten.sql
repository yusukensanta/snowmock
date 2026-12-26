-- Round 2 starter: FLATTEN.

-- case: flatten.columns
-- The six output columns for an array, an object and a scalar, and the
-- order rows come in.
SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[10, "a", null, [1, 2], {"k": 1}]'))) ORDER BY index;
SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{"b": 1, "a": [1, 2], "c": null}'))) ORDER BY key;
SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('1')));
SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[]')));
SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{}')));
SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('null')));
SELECT * FROM TABLE(FLATTEN(INPUT => NULL));
SELECT * FROM TABLE(FLATTEN(PARSE_JSON('[1, 2]'))) ORDER BY index;
SELECT * FROM TABLE(FLATTEN(INPUT => ARRAY_CONSTRUCT(1, 2))) ORDER BY index;
SELECT * FROM TABLE(FLATTEN(INPUT => SPLIT('a,b', ','))) ORDER BY index;
SELECT * FROM TABLE(FLATTEN(INPUT => 'a string'));
SELECT * FROM TABLE(FLATTEN(INPUT => 1));
SELECT * FROM TABLE(FLATTEN());

-- case: flatten.options
-- OUTER keeps an input that produces nothing; RECURSIVE goes into nested
-- values; PATH starts lower down; MODE limits what is opened.
SELECT seq, key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[]'), OUTER => TRUE));
SELECT seq, key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('1'), OUTER => TRUE));
SELECT seq, key, path, index, value FROM TABLE(FLATTEN(INPUT => NULL, OUTER => TRUE));
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{"a": [1, {"b": 2}], "c": {"d": 3}}'), RECURSIVE => TRUE)) ORDER BY path;
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{"a": [1, {"b": 2}], "c": {"d": 3}}'), PATH => 'a')) ORDER BY path;
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{"a": [1, {"b": 2}], "c": {"d": 3}}'), PATH => 'c.d'));
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{"a": [1, {"b": 2}], "c": {"d": 3}}'), PATH => 'missing'));
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{"a": [1, 2]}'), MODE => 'ARRAY'));
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1, 2]'), MODE => 'OBJECT'));
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{"a": [1, {"b": 2}]}'), RECURSIVE => TRUE, MODE => 'OBJECT')) ORDER BY path;
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1]'), MODE => 'NONSENSE'));
SELECT key, path, index, value FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1]'), NONSENSE => TRUE));

-- case: flatten.lateral
-- Joined to a table: one output row per element, rows with nothing to
-- flatten dropped unless OUTER, SEQ per input row, and THIS.
CREATE OR REPLACE TABLE fl (id INT, j VARIANT);
INSERT INTO fl SELECT column1, PARSE_JSON(column2) FROM VALUES (1, '[10, 20]'), (2, '[]'), (3, NULL), (4, '{"a": 1}'), (5, '[30]');
SELECT t.id, f.index, f.key, f.value FROM fl t, LATERAL FLATTEN(INPUT => t.j) f ORDER BY t.id, f.index;
SELECT t.id, f.index, f.key, f.value FROM fl t, LATERAL FLATTEN(INPUT => t.j, OUTER => TRUE) f ORDER BY t.id, f.index;
SELECT t.id, f.value FROM fl t, TABLE(FLATTEN(INPUT => t.j)) f ORDER BY t.id, f.index;
SELECT t.id, f.value FROM fl t LEFT JOIN LATERAL FLATTEN(INPUT => t.j) f ORDER BY t.id, f.index;
SELECT t.id, f.value::INT + 1, f.this FROM fl t, LATERAL FLATTEN(INPUT => t.j) f WHERE t.id IN (1, 5) ORDER BY t.id, f.index;
SELECT t.id, SUM(f.value::INT), COUNT(*) FROM fl t, LATERAL FLATTEN(INPUT => t.j) f WHERE IS_ARRAY(t.j) GROUP BY t.id ORDER BY t.id;
SELECT COUNT(DISTINCT f.seq), MIN(f.seq), MAX(f.seq) FROM fl t, LATERAL FLATTEN(INPUT => t.j) f;
SELECT t.id, a.value, b.value FROM fl t, LATERAL FLATTEN(INPUT => t.j) a, LATERAL FLATTEN(INPUT => t.j) b WHERE t.id = 1 ORDER BY a.index, b.index;
SELECT value FROM fl, LATERAL FLATTEN(INPUT => j) ORDER BY 1;
SELECT f.value FROM fl t, LATERAL FLATTEN(INPUT => t.nope) f;
CREATE OR REPLACE TABLE fl_types AS SELECT f.* FROM fl t, LATERAL FLATTEN(INPUT => t.j) f;
DESCRIBE TABLE fl_types;

-- case: flatten.paths_and_joins
-- PATH of keys that aren't plain names, the column types, and joins.
SELECT key, path FROM TABLE(FLATTEN(INPUT => PARSE_JSON('{"a b": 1, "1x": 2, "é": 3, "a": {"c d": 4}}'), RECURSIVE => TRUE)) ORDER BY path;
SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1]')));
DESCRIBE RESULT LAST_QUERY_ID();
SELECT * FROM TABLE(FLATTEN(INPUT => PARSE_JSON('[1]'), OUTER => 1));
SELECT * FROM TABLE(FLATTEN(INPUT => 'x'));
SELECT * FROM TABLE(FLATTEN(INPUT => 1));
CREATE OR REPLACE TABLE fj (id INT, j VARIANT);
INSERT INTO fj SELECT column1, PARSE_JSON(column2) FROM VALUES (1, '[10, 20]'), (2, '[]'), (3, NULL);
SELECT fj.id, f.value FROM fj LEFT JOIN LATERAL FLATTEN(INPUT => fj.j) f ON TRUE ORDER BY fj.id, f.index;
SELECT fj.id, f.value FROM fj INNER JOIN LATERAL FLATTEN(INPUT => fj.j) f ON f.index = 1 ORDER BY fj.id;
SELECT fj.id, f.seq FROM fj, LATERAL FLATTEN(INPUT => fj.j) f ORDER BY fj.id, f.index;
