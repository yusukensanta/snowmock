"""pandas' `read_sql` and `to_sql`, and Alembic migrations."""

import datetime as dt

import pandas as pd
import pytest
import sqlalchemy as sa
from alembic import command
from alembic.config import Config
from alembic.migration import MigrationContext
from alembic.operations import Operations


def test_to_sql_and_read_sql(engine):
    frame = pd.DataFrame(
        {
            "i": [1, 2, 3],
            "f": [1.5, None, 3.5],
            "s": ["a", None, "c"],
            "b": [True, False, True],
            "at": pd.to_datetime(["2024-01-01 10:00:00.123456", None, "2024-03-01 00:00:00.000000"]),
            "day": [dt.date(2024, 1, 1), None, dt.date(2024, 1, 3)],
        }
    )
    assert frame.to_sql("frame", engine, index=False) == 3
    read = pd.read_sql("select * from frame order by i", engine)
    pd.testing.assert_frame_equal(read, frame, check_dtype=False)


def test_to_sql_appends_in_chunks(engine):
    frame = pd.DataFrame({"a": range(2500)})
    frame.to_sql("big", engine, index=False, chunksize=1000, method="multi")
    frame.to_sql("big", engine, index=False, if_exists="append")
    read = pd.read_sql(sa.text("select count(*) as n, sum(a) as total from big where a >= :low"), engine, params={"low": 0})
    assert read.to_dict("records") == [{"n": 5000, "total": 2 * sum(range(2500))}]


ENV = """
from alembic import context

with context.config.attributes["engine"].connect() as connection:
    context.configure(connection=connection)
    with context.begin_transaction():
        context.run_migrations()
"""


def test_upgrade_and_downgrade(engine, tmp_path):
    config = Config()
    config.set_main_option("script_location", str(tmp_path / "migrations"))
    command.init(Config(str(tmp_path / "alembic.ini")), str(tmp_path / "migrations"))
    (tmp_path / "migrations" / "env.py").write_text(ENV)
    config.attributes["engine"] = engine
    command.revision(config, "add a table", rev_id="0001")
    script = next((tmp_path / "migrations" / "versions").glob("0001*.py"))
    text = script.read_text()
    text = text.replace("    pass", "    op.create_table('made', sa.Column('x', sa.Integer()))", 1)
    script.write_text(text.replace("    pass", "    op.drop_table('made')", 1))

    def state():
        with engine.connect() as c:
            versions = c.execute(sa.text("select version_num from alembic_version")).scalars().all()
        return sa.inspect(engine).has_table("made"), versions

    command.upgrade(config, "head")
    assert state() == (True, ["0001"])
    command.downgrade(config, "base")
    assert state() == (False, [])


def test_alembic_changes_columns(engine):
    with engine.begin() as c:
        c.exec_driver_sql("create table t (id int, n varchar(10), extra int default 1)")
    with engine.connect() as c:
        context = MigrationContext.configure(c)
        with context.begin_transaction():
            op = Operations(context)
            op.alter_column("t", "n", type_=sa.String(20), nullable=False, existing_type=sa.String(10))
            op.create_table_comment("t", "changed")
            op.alter_column("t", "extra", nullable=False, existing_type=sa.Integer)
            op.drop_column("t", "id")
    inspector = sa.inspect(engine)
    assert [(c["name"], str(c["type"]), c["nullable"]) for c in inspector.get_columns("t")] == [
        ("n", "VARCHAR(20)", False),
        ("extra", "DECIMAL(38, 0)", False),
    ]
    assert inspector.get_table_comment("t") == {"text": "changed"}
    # Snowflake has no savepoints.
    with pytest.raises(sa.exc.ProgrammingError, match="unexpected 'SAVEPOINT'"), engine.begin() as c:
        with c.begin_nested():
            pass


def test_alembic_gives_a_column_another_sequence(engine):
    with engine.begin() as c:
        for sql in (
            "create sequence one",
            "create sequence hundred start = 100",
            "create table q (a int, n int default one.nextval, t time(3))",
        ):
            c.exec_driver_sql(sql)
    with engine.connect() as c:
        context = MigrationContext.configure(c)
        with context.begin_transaction():
            Operations(context).alter_column("q", "n", server_default=sa.text("hundred.nextval"))
    with engine.begin() as c:
        c.exec_driver_sql("insert into q (a) values (1)")
        assert c.exec_driver_sql("select n from q").scalar() == 100
    # Snowflake changes no scale of a time.
    with pytest.raises(sa.exc.ProgrammingError, match="cannot change column T"), engine.begin() as c:
        c.exec_driver_sql("alter table q alter column t set data type time(9)")
