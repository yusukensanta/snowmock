"""`snow stage`: a driver's PUT and GET, LIST and REMOVE behind the commands."""


def names(rows):
    return sorted(row["name"] for row in rows)


def test_files_go_up_and_come_down(snow):
    stage = f"@{snow.db}.s.files"
    snow("stage", "create", stage[1:])
    (snow.work / "people.csv").write_text("i,s\n1,a\n2,b\n")
    tree = snow.work / "tree" / "sub"
    tree.mkdir(parents=True)
    (tree / "b.txt").write_text("yy\n")
    (tree.parent / "a.txt").write_text("x\n")

    (uploaded,) = snow.json("stage", "copy", "people.csv", stage)
    assert (uploaded["status"], uploaded["source_size"]) == ("UPLOADED", 12)
    snow("stage", "copy", "tree", f"{stage}/tree", "--recursive")
    listed = names(snow.json("stage", "list-files", stage))
    assert listed == ["files/people.csv", "files/tree/a.txt", "files/tree/sub/b.txt"]
    matched = snow.json("stage", "list-files", stage, "--pattern", ".*txt")
    assert names(matched) == ["files/tree/a.txt", "files/tree/sub/b.txt"]

    (snow.work / "down").mkdir()
    snow("stage", "copy", f"{stage}/tree", "down", "--recursive")
    assert (snow.work / "down" / "sub" / "b.txt").read_text() == "yy\n"

    snow("stage", "remove", stage[1:], "tree/")
    assert names(snow.json("stage", "list-files", stage)) == ["files/people.csv"]
    snow("stage", "drop", stage[1:])


def test_a_csv_file_is_loaded(snow):
    stage = f"@{snow.db}.s.load"
    table = f"{snow.db}.s.people"
    snow("stage", "create", stage[1:])
    (snow.work / "people.csv").write_text("i,s\n1,a\n2,b\n")
    snow("stage", "copy", "people.csv", stage)
    snow.sql(f"create table {table} (i int, s string)")
    (loaded,) = snow.sql(f"copy into {table} from {stage} file_format = (type = csv skip_header = 1)")
    assert (loaded["status"], loaded["rows_loaded"]) == ("LOADED", 2)
    assert snow.sql(f"select * from {table} order by i") == [{"I": 1, "S": "a"}, {"I": 2, "S": "b"}]
