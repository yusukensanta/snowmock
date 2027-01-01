-- The procedure that answers the calls of calls.sql, for a schema of your own that is
-- the current one. It goes on with what has no answer yet, so it can be called again.

CREATE OR REPLACE PROCEDURE ANSWER(LO INT, HI INT) RETURNS VARCHAR LANGUAGE SQL EXECUTE AS CALLER AS $$
DECLARE
  todo RESULTSET; rs RESULTSET; q VARCHAR; one VARCHAR; ty VARCHAR; done INT := 0; got ARRAY := [];
BEGIN
  EXECUTE IMMEDIATE 'ALTER SESSION SET TIMEZONE = ''America/Los_Angeles''';
  todo := (SELECT n, grp, call FROM calls WHERE n BETWEEN :LO AND :HI AND n NOT IN (SELECT n FROM answers) ORDER BY n);
  LET c CURSOR FOR todo;
  FOR x IN c DO
    LET at INT := x.n;
    LET source VARCHAR := IFF(x.grp LIKE 'aggregate%', 'SELECT 1 AS id, ', 'SELECT id, ') || x.call || ' AS r FROM b';
    BEGIN
      -- The type first: a cast to text cuts a second's fraction and a VARIANT's type.
      q := 'SELECT ANY_VALUE(SYSTEM$TYPEOF(r)) FROM (' || source || ')';
      rs := (EXECUTE IMMEDIATE :q);
      LET t CURSOR FOR rs;
      OPEN t;
      FETCH t INTO ty;
      CLOSE t;
      LET txt VARCHAR := CASE
        WHEN ty LIKE 'TIME(%' THEN 'TO_CHAR(r, ''HH24:MI:SS.FF9'')'
        WHEN ty LIKE 'TIMESTAMP_NTZ%' THEN 'TO_CHAR(r, ''YYYY-MM-DD HH24:MI:SS.FF9'')'
        WHEN ty LIKE 'TIMESTAMP%' THEN 'TO_CHAR(r, ''YYYY-MM-DD HH24:MI:SS.FF9 TZH:TZM'')'
        WHEN ty LIKE 'VARIANT%' THEN 'TYPEOF(r) || '' '' || TO_JSON(r)'
        ELSE 'r::VARCHAR' END;
      -- ARRAY_AGG leaves NULL out, so it gets a mark.
      q := 'SELECT TO_JSON(ARRAY_AGG(COALESCE(' || txt || ', ''<NULL>'')) WITHIN GROUP (ORDER BY id)) FROM (' || source || ')';
      rs := (EXECUTE IMMEDIATE :q);
      LET k CURSOR FOR rs;
      OPEN k;
      FETCH k INTO one;
      CLOSE k;
      one := one || ' ' || ty;
    EXCEPTION WHEN OTHER THEN
      one := 'ERR ' || SQLCODE || ' ' || SQLSTATE || ' ' || REPLACE(REPLACE(SQLERRM, '\n', '\\n'), '\r', '\\r');
    END;
    got := ARRAY_APPEND(got, ARRAY_CONSTRUCT(at, one));
    done := done + 1;
    IF (MOD(done, 200) = 0) THEN
      INSERT INTO answers SELECT value[0]::INT, value[1]::VARCHAR FROM TABLE(FLATTEN(:got));
      got := [];
    END IF;
  END FOR;
  INSERT INTO answers SELECT value[0]::INT, value[1]::VARCHAR FROM TABLE(FLATTEN(:got));
  RETURN done || ' answered';
END;
$$;
