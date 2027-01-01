-- The procedure that answers the calls of calls.sql, for a schema of your own that is
-- the current one. It goes on with what has no answer yet, so it can be called again.

CREATE OR REPLACE PROCEDURE ANSWER(LO INT, HI INT) RETURNS VARCHAR LANGUAGE SQL EXECUTE AS CALLER AS $$
DECLARE
  todo RESULTSET; rs RESULTSET; q VARCHAR; one VARCHAR; done INT := 0; got ARRAY := [];
BEGIN
  EXECUTE IMMEDIATE 'ALTER SESSION SET TIMEZONE = ''America/Los_Angeles''';
  todo := (SELECT n, grp, call FROM calls WHERE n BETWEEN :LO AND :HI AND n NOT IN (SELECT n FROM answers) ORDER BY n);
  LET c CURSOR FOR todo;
  FOR x IN c DO
    LET at INT := x.n;
    IF (x.grp LIKE 'aggregate%') THEN
      q := 'SELECT TO_JSON(ARRAY_CONSTRUCT(COALESCE(r::VARCHAR, ''-''))) || '' '' || SYSTEM$TYPEOF(r) FROM (SELECT ' || x.call || ' AS r FROM b)';
    ELSE
      q := 'SELECT TO_JSON(ARRAY_AGG(COALESCE(r::VARCHAR, ''-'')) WITHIN GROUP (ORDER BY id)) || '' '' || ANY_VALUE(SYSTEM$TYPEOF(r)) FROM (SELECT id, ' || x.call || ' AS r FROM b)';
    END IF;
    BEGIN
      rs := (EXECUTE IMMEDIATE :q);
      LET k CURSOR FOR rs;
      OPEN k;
      FETCH k INTO one;
      CLOSE k;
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
