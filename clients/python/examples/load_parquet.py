"""Loads a Parquet file by the names of its columns.

Writing the file needs pyarrow: pip install "snowflake-connector-python[pandas]".
"""

import tempfile
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq
from _connect import connect

with connect() as conn, tempfile.TemporaryDirectory() as folder:
    path = Path(folder) / "cities.parquet"
    pq.write_table(pa.table({"name": ["Oslo", "Rome"], "population": [710000, 2750000]}), path)

    cur = conn.cursor()
    cur.execute("CREATE OR REPLACE TABLE cities (name VARCHAR, population INT)")
    cur.execute("CREATE OR REPLACE STAGE files")
    cur.execute(f"PUT 'file://{path.as_posix()}' @files AUTO_COMPRESS = FALSE")
    cur.execute(
        "COPY INTO cities FROM @files/cities.parquet"
        " FILE_FORMAT = (TYPE = PARQUET) MATCH_BY_COLUMN_NAME = CASE_INSENSITIVE"
    )
    cur.execute("SELECT name, population FROM cities ORDER BY name")
    print(cur.fetchall())
