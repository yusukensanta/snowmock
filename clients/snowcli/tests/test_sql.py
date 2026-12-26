"""`snow connection` and `snow sql`."""


def test_connection_test(snow):
    assert snow.json("connection", "test")["Status"] == "OK"


def test_values_of_a_query(snow):
    rows = snow.sql("select 1 a, 'x' b, null c, 1.50::number(10,2) d, '2026-01-02'::date e, 0.1::float f")
    assert rows == [{"A": 1, "B": "x", "C": None, "D": "1.50", "E": "2026-01-02", "F": 0.1}]


def test_csv_output(snow):
    assert snow("sql", "-q", "select 1 a, 'x,y' b, null c", "--format", "csv") == 'A,B,C\n1,"x,y",\n'


def test_several_statements_from_a_file_and_from_input(snow):
    (snow.work / "s.sql").write_text("select 1 one;\n-- a comment\nselect $$a;b$$ s;\n")
    assert snow.json("sql", "-f", "s.sql") == [[{"ONE": 1}], [{"S": "a;b"}]]
    assert "TWO" in snow("sql", "-i", stdin="select 2 two; select 3 three;")


def test_variables(snow):
    assert snow.sql("select 1 a") == [{"A": 1}]
    rows = snow.json("sql", "-q", "select '<% name %>' n, <% num %> m", "-D", "name=bob", "-D", "num=5")
    assert rows == [{"N": "bob", "M": 5}]


def test_an_error_has_snowflakes_code_and_ends_the_statements(snow):
    done = snow.run("sql", "-q", f"select 1; select * from {snow.db}.s.nope; select 3 never")
    assert done.returncode == 1
    assert "002003" in done.stdout + done.stderr
    assert "never" not in done.stdout.lower().replace("select 3 never", "")


def test_the_connections_database_and_schema(snow):
    at = ["--database", snow.db, "--schema", "s"]
    snow("sql", "-q", "create table t (i int, s string); insert into t values (1, 'a'), (2, null)", *at)
    assert snow.json("sql", "-q", "select * from t order by i", *at) == [{"I": 1, "S": "a"}, {"I": 2, "S": None}]
