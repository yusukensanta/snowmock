"""Loads JSON lines into a VARIANT column and reads their fields."""

import tempfile
from pathlib import Path

from _connect import connect

with connect() as conn, tempfile.TemporaryDirectory() as folder:
    path = Path(folder) / "events.json"
    path.write_text('{"user": "Ada", "tags": ["a", "b"]}\n{"user": "Lin", "tags": ["c"]}\n')

    cur = conn.cursor()
    cur.execute("CREATE OR REPLACE TABLE events (body VARIANT)")
    cur.execute("CREATE OR REPLACE STAGE files")
    cur.execute(f"PUT 'file://{path.as_posix()}' @files")
    cur.execute("COPY INTO events FROM @files/events.json FILE_FORMAT = (TYPE = JSON)")
    cur.execute(
        "SELECT body:user::VARCHAR, tag.value::VARCHAR FROM events,"
        " LATERAL FLATTEN(INPUT => body:tags) tag ORDER BY 1, 2"
    )
    print(cur.fetchall())
