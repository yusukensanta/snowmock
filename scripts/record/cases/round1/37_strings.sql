-- SPLIT, HASH, MD5, UUID_STRING, STARTSWITH / ENDSWITH / CONTAINS.

-- case: split.basics
-- The result is an array of strings. An empty separator, a separator that
-- isn't found, separators at the ends and next to each other, and NULLs.
SELECT SPLIT('a,b,c', ','), SPLIT('a,b,c', ';'), SPLIT('a,,c', ','), SPLIT(',a,', ','), SPLIT('', ','), SPLIT('abc', ''), SPLIT(',', ','),
       SPLIT('a--b--c', '--'), SPLIT('a.b', '.'), SPLIT('a b  c', ' '), SPLIT('aXbxc', 'x');
SELECT SPLIT(NULL, ','), SPLIT('a,b', NULL), SPLIT(NULL, NULL);
SELECT ARRAY_SIZE(SPLIT('a,b,c', ',')), SPLIT('a,b,c', ',')[0], SPLIT('a,b,c', ',')[2], SPLIT('a,b,c', ',')[3], SPLIT('a,b,c', ',')[0]::VARCHAR,
       ARRAY_SIZE(SPLIT('', ',')), ARRAY_SIZE(SPLIT('abc', ''));
SELECT s, SPLIT(s, ',') FROM (VALUES ('1,2'), ('x'), (NULL), ('')) AS x (s) ORDER BY s;
SELECT SPLIT(123, '2');
SELECT SPLIT('a,b', 1);
SELECT SPLIT('a,b');
SELECT SPLIT();
SELECT SPLIT('a,b', ',', 1);
CREATE OR REPLACE TABLE sp_types AS SELECT SPLIT('a,b', ',') AS arr, SPLIT('a,b', ',')[0] AS el, SPLIT_PART('a,b', ',', 1) AS part;
DESCRIBE TABLE sp_types;

-- case: hash.basics
-- HASH gives a signed 64-bit number that depends on the value and its type
-- family, takes any number of arguments, and never NULL.
SELECT HASH(1), HASH('1'), HASH(1.0), HASH(1::FLOAT), HASH(1::NUMBER(38,0)), HASH(1.00), HASH(TRUE), HASH('a'), HASH('A'), HASH('');
SELECT HASH(NULL), HASH(NULL::INT), HASH(NULL::VARCHAR), HASH(NULL, NULL), HASH(1, NULL), HASH(NULL, 1);
SELECT HASH(1, 2), HASH(2, 1), HASH(1, 'a'), HASH('a', 1), HASH(1, 2, 3), HASH((1)), HASH(12), HASH('1', '2'), HASH('12');
SELECT HASH(DATE '2024-01-01'), HASH(TIMESTAMP '2024-01-01 00:00:00'), HASH('2024-01-01'), HASH(TIME '00:00:00'),
       HASH('2024-01-01 00:00:00 +00:00'::TIMESTAMP_TZ), HASH('2024-01-01 09:00:00 +09:00'::TIMESTAMP_TZ), HASH(TO_BINARY('00', 'HEX'));
SELECT HASH(0), HASH(-0), HASH(0.0::FLOAT), HASH(-0.0::FLOAT), HASH('NaN'::FLOAT), HASH(-1), HASH(9223372036854775807),
       HASH(99999999999999999999999999999999999999), HASH(0.1), HASH(0.10), HASH(1e0);
SELECT HASH(*) FROM (VALUES (1, 'a'), (2, 'b')) AS x (i, s) ORDER BY i;
SELECT HASH(i, s) FROM (VALUES (1, 'a'), (2, 'b')) AS x (i, s) ORDER BY i;
SELECT HASH();
CREATE OR REPLACE TABLE h_types AS SELECT HASH(1) AS h, HASH(NULL) AS h_null, MD5('a') AS m, MD5_HEX('a') AS mh, MD5_BINARY('a') AS mb,
       MD5_NUMBER_LOWER64('a') AS ml, MD5_NUMBER_UPPER64('a') AS mu, SHA1('a') AS s1, SHA2('a') AS s2, UUID_STRING() AS u;
DESCRIBE TABLE h_types;

-- case: md5.basics
-- Lower-case hex of the MD5 of the text; numbers and dates are hashed as
-- their text form; NULL gives NULL.
SELECT MD5('a'), MD5(''), MD5('A'), MD5('snowflake'), MD5('héllo'), MD5(' '), MD5_HEX('a'), MD5_BINARY('a'), LENGTH(MD5('a'));
SELECT MD5(NULL), MD5(NULL::VARCHAR), MD5_BINARY(NULL);
SELECT MD5(1), MD5('1'), MD5(1.0), MD5('1.0'), MD5(1.50), MD5('1.50'), MD5(1::FLOAT), MD5(1.5::FLOAT), MD5(TRUE), MD5('true');
SELECT MD5(DATE '2024-01-01'), MD5('2024-01-01'), MD5(TIMESTAMP '2024-01-01 00:00:00'), MD5(TO_BINARY('61', 'HEX')), MD5(TO_BINARY('FF', 'HEX'));
SELECT MD5_NUMBER_LOWER64('a'), MD5_NUMBER_UPPER64('a'), SHA1('a'), SHA2('a'), SHA2('a', 256), SHA2('a', 224), SHA2('a', 512), SHA1(NULL);
SELECT SHA2('a', 100);
SELECT MD5();
SELECT MD5('a', 'b');

-- case: uuid_string.shape
-- A random UUID can only be checked by its shape: length, the dashes, the
-- version digit, lower case, and that two calls differ. With a namespace
-- and a name the result is fixed.
SELECT LENGTH(UUID_STRING()), UUID_STRING() RLIKE '[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}',
       UUID_STRING() = UUID_STRING(), UUID_STRING() = LOWER(UUID_STRING()), SUBSTR(UUID_STRING(), 15, 1);
--@ volatile
SELECT UUID_STRING();
SELECT COUNT(DISTINCT u), COUNT(*) FROM (SELECT UUID_STRING() AS u FROM (VALUES (1), (2), (3), (4), (5)) AS x (i));
SELECT COUNT(DISTINCT a), COUNT(DISTINCT b), COUNT_IF(a = b) FROM (SELECT UUID_STRING() AS a, UUID_STRING() AS b FROM (VALUES (1), (2), (3)) AS x (i));
SELECT UUID_STRING('fe971b24-9572-4005-b22f-351e9c09274d', 'foo'), UUID_STRING('fe971b24-9572-4005-b22f-351e9c09274d', 'foo'),
       UUID_STRING('fe971b24-9572-4005-b22f-351e9c09274d', ''), UUID_STRING('FE971B24-9572-4005-B22F-351E9C09274D', 'foo');
-- The compare mode masks anything that looks like a UUID, so the fixed ones are
-- also read without their dashes.
SELECT REPLACE(UUID_STRING('fe971b24-9572-4005-b22f-351e9c09274d', 'foo'), '-', ''), REPLACE(UUID_STRING('fe971b24-9572-4005-b22f-351e9c09274d', ''), '-', ''),
       REPLACE(UUID_STRING('00000000-0000-0000-0000-000000000000', 'foo'), '-', '');
SELECT UUID_STRING('fe971b24-9572-4005-b22f-351e9c09274d', NULL), UUID_STRING(NULL, 'foo');
SELECT UUID_STRING('not a uuid', 'foo');
SELECT UUID_STRING('fe971b24-9572-4005-b22f-351e9c09274d');
SELECT UUID_STRING(1, 2, 3);

-- case: startswith.basics
-- Case-sensitive tests of a prefix, a suffix and a part. An empty pattern
-- is found in every string; NULL on either side gives NULL.
SELECT STARTSWITH('snowflake', 'snow'), STARTSWITH('snowflake', 'Snow'), STARTSWITH('snowflake', 'flake'), STARTSWITH('snowflake', ''),
       STARTSWITH('', ''), STARTSWITH('', 'a'), STARTSWITH('a', 'ab'), STARTSWITH('snowflake', 'snowflake');
SELECT ENDSWITH('snowflake', 'flake'), ENDSWITH('snowflake', 'FLAKE'), ENDSWITH('snowflake', 'snow'), ENDSWITH('snowflake', ''),
       ENDSWITH('', ''), ENDSWITH('e', 'ke'), ENDSWITH('snowflake', 'snowflake');
SELECT CONTAINS('snowflake', 'owf'), CONTAINS('snowflake', 'OWF'), CONTAINS('snowflake', ''), CONTAINS('', ''), CONTAINS('', 'a'),
       CONTAINS('snowflake', 'snowflakes'), CONTAINS('a%b', '%'), CONTAINS('a_b', '_'), CONTAINS('abc', 'a_c');
SELECT STARTSWITH(NULL, 'a'), STARTSWITH('a', NULL), STARTSWITH(NULL, NULL), ENDSWITH(NULL, 'a'), ENDSWITH('a', NULL), CONTAINS(NULL, 'a'),
       CONTAINS('a', NULL), STARTSWITH(NULL, ''), CONTAINS(NULL::VARCHAR, NULL::VARCHAR);
SELECT STARTSWITH('héllo', 'hé'), ENDSWITH('héllo', 'llo'), CONTAINS('日本語', '本'), STARTSWITH('日本語', '日本'), ENDSWITH('ab ', ' '),
       STARTSWITH(' ab', 'ab');
SELECT s, STARTSWITH(s, 'a'), ENDSWITH(s, 'c'), CONTAINS(s, 'b') FROM (VALUES ('abc'), ('cba'), (''), (NULL), ('b')) AS x (s) ORDER BY s;
SELECT s, p, STARTSWITH(s, p), CONTAINS(s, p) FROM (VALUES ('abc', 'ab'), ('abc', ''), ('abc', NULL), (NULL, 'a')) AS x (s, p) ORDER BY s, p;

-- case: startswith.types_and_errors
-- Numbers and dates as arguments, binary values, and wrong argument counts.
SELECT STARTSWITH(12345, 12);
SELECT STARTSWITH('12345', 12);
SELECT CONTAINS(12345, '34');
SELECT ENDSWITH(1.50, '0');
SELECT STARTSWITH(DATE '2024-01-01', '2024');
SELECT STARTSWITH(TRUE, 't');
SELECT STARTSWITH(TO_BINARY('AABB', 'HEX'), TO_BINARY('AA', 'HEX')), ENDSWITH(TO_BINARY('AABB', 'HEX'), TO_BINARY('BB', 'HEX')),
       CONTAINS(TO_BINARY('AABBCC', 'HEX'), TO_BINARY('BB', 'HEX'));
SELECT STARTSWITH(TO_BINARY('AABB', 'HEX'), 'AA');
SELECT STARTSWITH('a');
SELECT STARTSWITH();
SELECT STARTSWITH('a', 'b', 'c');
SELECT ENDSWITH('a');
SELECT CONTAINS('a');
SELECT CONTAINS('a', 'b', 'c');
SELECT STARTSWITH('abc' COLLATE 'en-ci', 'AB'), ENDSWITH('abc' COLLATE 'en-ci', 'BC'), CONTAINS('abc' COLLATE 'en-ci', 'B');
CREATE OR REPLACE TABLE sw_types AS SELECT STARTSWITH('a', 'a') AS sw, ENDSWITH('a', 'a') AS ew, CONTAINS('a', 'a') AS ct,
       STARTSWITH(NULL, 'a') AS sw_null;
DESCRIBE TABLE sw_types;
