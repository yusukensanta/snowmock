"""Core and ORM statements as SQLAlchemy writes them for Snowflake."""

import datetime as dt
import decimal

import sqlalchemy as sa
from snowflake.sqlalchemy import ARRAY, OBJECT, VARIANT, CopyIntoStorage, CSVFormatter, ExternalStage, MergeInto
from sqlalchemy import orm


def rows(engine, statement):
    with engine.connect() as c:
        return [tuple(r) for r in c.execute(sa.text(statement) if isinstance(statement, str) else statement)]


def table(engine, name="t"):
    metadata = sa.MetaData()
    t = sa.Table(
        name,
        metadata,
        sa.Column("id", sa.Integer, sa.Sequence(f"{name}_seq"), primary_key=True),
        sa.Column("name", sa.String(20)),
        sa.Column("amount", sa.Numeric(10, 2)),
        sa.Column("day", sa.Date),
        sa.Column("at", sa.DateTime),
        sa.Column("raw", sa.LargeBinary),
    )
    metadata.create_all(engine)
    return t


def test_core_insert_select_update_delete(engine):
    t = table(engine)
    day, at = dt.date(2024, 1, 2), dt.datetime(2024, 1, 2, 3, 4, 5, 123456)
    with engine.begin() as c:
        c.execute(
            sa.insert(t),
            [
                {"name": "a", "amount": decimal.Decimal("1.50"), "day": day, "at": at, "raw": b"\x00\xff"},
                {"name": "b", "amount": decimal.Decimal("2.25"), "day": None, "at": None, "raw": None},
            ],
        )
    with engine.connect() as c:
        first = c.execute(sa.select(t).order_by(t.c.name)).first()
    assert tuple(first)[1:] == ("a", decimal.Decimal("1.50"), day, at, b"\x00\xff")
    with engine.begin() as c:
        assert c.execute(sa.update(t).values(amount=t.c.amount + 1).where(t.c.name == "a")).rowcount == 1
        assert c.execute(sa.delete(t).where(t.c.name == "b")).rowcount == 1
    assert rows(engine, sa.select(t.c.name, t.c.amount)) == [("a", decimal.Decimal("2.50"))]


def test_rollback_takes_changes_back(engine):
    t = table(engine)
    with engine.begin() as c:
        c.execute(sa.insert(t).values(name="a"))
    with engine.connect() as c:
        transaction = c.begin()
        c.execute(sa.delete(t))
        transaction.rollback()
    assert rows(engine, sa.select(t.c.name)) == [("a",)]


def test_orm(engine):
    class Base(orm.DeclarativeBase):
        pass

    class User(Base):
        __tablename__ = "users"
        id = sa.Column(sa.Integer, sa.Sequence("user_seq"), primary_key=True)
        name = sa.Column(sa.String(30))
        items = orm.relationship("Item", cascade="all, delete-orphan")

    class Item(Base):
        __tablename__ = "items"
        id = sa.Column(sa.Integer, sa.Sequence("item_seq"), primary_key=True)
        user_id = sa.Column(sa.ForeignKey("users.id"))
        label = sa.Column(sa.String)

    Base.metadata.create_all(engine)
    with orm.Session(engine) as s:
        ann = User(name="ann", items=[Item(label="p"), Item(label="q")])
        s.add_all([ann, User(name="bob")])
        s.commit()
        assert sorted(i.label for i in ann.items) == ["p", "q"]
        bob = s.scalars(sa.select(User).where(User.name == "bob")).one()
        bob.name = "bobby"
        s.delete(ann)
        s.commit()
        assert [u.name for u in s.scalars(sa.select(User))] == ["bobby"]
        assert s.scalar(sa.select(sa.func.count()).select_from(Item)) == 0
        s.execute(sa.insert(User), [{"name": f"u{n}"} for n in range(500)])
        s.commit()
        counts = sa.select(sa.func.count(User.id), sa.func.count(sa.distinct(User.id)))
        assert tuple(s.execute(counts).one()) == (501, 501)


def test_semi_structured_columns(engine):
    metadata = sa.MetaData()
    t = sa.Table("s", metadata, sa.Column("v", VARIANT), sa.Column("a", ARRAY), sa.Column("o", OBJECT))
    metadata.create_all(engine)
    with engine.begin() as c:
        c.execute(
            sa.insert(t).from_select(
                ["v", "a", "o"],
                sa.select(
                    sa.func.parse_json('{"k":[1,null,"x"]}'),
                    sa.func.parse_json('[1,"two"]'),
                    sa.func.parse_json('{"a":1}'),
                ),
            )
        )
    assert rows(engine, sa.select(t)) == [({"k": [1, None, "x"]}, [1, "two"], {"a": 1})]
    assert rows(engine, sa.select(t.c.v["k"], t.c.a[1], t.c.o["a"])) == [([1, None, "x"], "two", 1)]


def test_merge_into(engine):
    target, source = table(engine, "target"), table(engine, "source")
    with engine.begin() as c:
        c.execute(sa.insert(target).values(id=1, name="old"))
        c.execute(sa.insert(source), [{"id": 1, "name": "new"}, {"id": 2, "name": "more"}])
        merge = MergeInto(target, source, target.c.id == source.c.id)
        merge.when_matched_then_update().values(name=source.c.name)
        merge.when_not_matched_then_insert().values(id=source.c.id, name=source.c.name)
        c.execute(merge)
    assert rows(engine, sa.select(target.c.id, target.c.name).order_by(target.c.id)) == [(1, "new"), (2, "more")]


def test_copy_into_a_stage_and_back(engine):
    source, copy = table(engine, "source"), table(engine, "copied")
    with engine.begin() as c:
        c.execute(sa.insert(source), [{"name": "a"}, {"name": "b"}])
        c.exec_driver_sql("create stage st")
        csv = CSVFormatter().field_delimiter(",")
        c.execute(CopyIntoStorage(from_=source, into=ExternalStage(name="st", path="out/"), formatter=csv))
        c.execute(CopyIntoStorage(from_=ExternalStage(name="st", path="out/"), into=copy, formatter=csv))
    assert rows(engine, sa.select(copy.c.name).order_by(copy.c.name)) == [("a",), ("b",)]
