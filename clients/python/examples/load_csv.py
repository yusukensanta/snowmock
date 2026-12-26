"""Loads a CSV file: PUT it into a stage, COPY it into a table, query it."""

import tempfile
from pathlib import Path

from _connect import connect

with connect() as conn, tempfile.TemporaryDirectory() as folder:
    path = Path(folder) / "orders.csv"
    path.write_text("id,customer,amount\n1,Ada,19.99\n2,Ada,5.00\n3,Lin,42.50\n")

    cur = conn.cursor()
    cur.execute("CREATE OR REPLACE TABLE orders (id INT, customer VARCHAR, amount NUMBER(10,2))")
    cur.execute("CREATE OR REPLACE STAGE files")
    cur.execute(f"PUT 'file://{path.as_posix()}' @files")
    cur.execute("COPY INTO orders FROM @files/orders.csv FILE_FORMAT = (TYPE = CSV SKIP_HEADER = 1)")
    cur.execute("SELECT customer, SUM(amount) FROM orders GROUP BY customer ORDER BY customer")
    print(cur.fetchall())
