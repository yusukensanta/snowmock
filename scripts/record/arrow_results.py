"""The `arrow` part of driver.py: the answers to statements as they arrive, with
`queryResultFormat`, the Arrow stream of `rowsetBase64` and every chunk (#880).

The payloads are kept whole and can't be searched by eye, so they are searched
here for the names that the recording hides. One that holds a name goes to a file
in the home directory instead, not to be committed: a short name can be there by
chance, and the run can't be repeated at will. Of an answer only the fields in `KEPT` are written: the URL and the headers
or key of a chunk give access to the result and never are.
"""

from __future__ import annotations

import base64
import datetime as dt
import gzip
import json
import time
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

KEPT = (
    "queryResultFormat", "rowtype", "rowset", "total", "returned", "statementTypeId",
    "version", "resultTypes", "errorCode", "sqlState",
)  # fmt: skip

# Bytes of chunks, as downloaded, that one answer may put into the recording.
MOST_CHUNK_BYTES = 20_000_000

WITHHELD = "<withheld: holds a hidden name>"


class Lost(Exception):
    """The server no longer answers."""


def holds_a_name(rec: Any, payload: bytes) -> bool:
    """Whether `payload` has one of the account's names in it, in any case."""
    text = payload.lower()
    return any(
        name.lower().encode() in text
        for name, shown in rec.names.items()
        # The throwaway database and roles are the recording's own.
        if shown.startswith("<") or shown == "ROLE_FIRST"
    )


def inflated(payload: bytes) -> bytes:
    return gzip.decompress(payload) if payload[:2] == b"\x1f\x8b" else payload


def checked(rec: Any, payload: bytes) -> str:
    """`payload` in base64, unless it holds a name."""
    text = base64.b64encode(payload).decode("ascii")
    if not holds_a_name(rec, inflated(payload)):
        return text
    rec.withheld += 1
    with rec.aside.open("a", encoding="utf-8") as out:
        out.write(json.dumps({"number": rec.withheld, "payload": text}) + "\n")
    return f"{WITHHELD}, number {rec.withheld}"


def download(rec: Any, url: str, headers: dict[str, str]) -> bytes:
    """The bytes of a chunk as they are sent, fetched as the connector fetches
    them, so that its proxy and certificate settings apply."""
    for attempt in (1, 2, 3):
        try:
            with rec.conn.rest.use_requests_session(url) as session:
                answer = session.request("get", url=url, headers=headers, timeout=120, stream=True)
                if answer.status_code != 200:
                    raise OSError(f"status {answer.status_code}")
                return answer.raw.read(decode_content=False)
        except Exception:
            if attempt == 3:
                raise
            time.sleep(attempt * 2)
    raise AssertionError("unreachable")


def chunk_headers(data: dict[str, Any]) -> dict[str, str]:
    """What the connector sends to fetch a chunk."""
    if "chunkHeaders" in data:
        return dict(data["chunkHeaders"])
    if data.get("qrmk") is None:
        return {}
    return {
        "x-amz-server-side-encryption-customer-algorithm": "AES256",
        "x-amz-server-side-encryption-customer-key": data["qrmk"],
    }


def chunks_of(rec: Any, data: dict[str, Any]) -> list[dict[str, Any]]:
    headers, out, total = chunk_headers(data), [], 0
    for chunk in data.get("chunks") or []:
        line = {k: chunk.get(k) for k in ("rowCount", "uncompressedSize", "compressedSize")}
        if total > MOST_CHUNK_BYTES:
            line["left_out"] = "the recording is large enough"
        else:
            try:
                payload = download(rec, chunk["url"], headers)
                total += len(payload)
                line["payload"] = checked(rec, payload)
            except Exception as e:  # noqa: BLE001  its text can hold the signed URL
                line["download_error"] = type(e).__name__
                rec.failed_downloads += 1
        out.append(line)
    return out


def write_answer(rec: Any, sql: str, request: str, answer: dict[str, Any]) -> None:
    data = answer.get("data") or {}
    line: dict[str, Any] = {
        "part": "arrow",
        "sql": sql,
        "request": request,
        "success": answer.get("success"),
        # Also of a success: an async statement's first answer has one.
        "code": answer.get("code"),
        # Which fields there were, so that one this script doesn't keep shows.
        "fields": sorted(data),
        "chunk_header_names": sorted(data.get("chunkHeaders") or {}),
        "has_qrmk": data.get("qrmk") is not None,
        "results": len((data.get("resultIds") or "").split(",")) if data.get("resultIds") else 0,
        **{k: data[k] for k in KEPT if k in data},
    }
    if not answer.get("success"):
        line["message"] = answer.get("message")
    line = rec.clean(line)
    # After the names were replaced: a replacement inside base64 would break it.
    if data.get("rowsetBase64") is not None:
        line["rowsetBase64"] = checked(rec, base64.b64decode(data["rowsetBase64"]))
    if data.get("chunks"):
        line["chunks"] = chunks_of(rec, data)
    rec.out.write(json.dumps(line, ensure_ascii=False) + "\n")
    rec.out.flush()


class Listener:
    """Keeps what the server answers on a connection's query requests."""

    def __init__(self, conn: Any) -> None:
        self.answers: list[tuple[str, dict[str, Any]]] = []
        self.rest = conn.rest
        self.send = self.rest.request

        def request(url: str, *args: Any, **kwargs: Any) -> Any:
            answer = self.send(url, *args, **kwargs)
            path = urlsplit(url).path
            if path.startswith("/queries/") and isinstance(answer, dict):
                kind = "query" if path.endswith("query-request") else path.rsplit("/", 1)[-1]
                self.answers.append((kind, answer))
            return answer

        self.rest.request = request

    def close(self) -> None:
        self.rest.request = self.send


def run(rec: Any, listener: Listener, sql: str, *, mode: str = "sync", **options: Any) -> None:
    """Runs one statement and writes every answer it took."""
    listener.answers.clear()
    cur = rec.conn.cursor()
    failed = None
    try:
        if mode == "async":
            cur.execute_async(sql)
            cur.get_results_from_sfqid(cur.sfqid)
            cur.fetchone()
        else:
            cur.execute(sql, **options)
            while mode == "multi" and cur.nextset():
                pass
    except Exception as e:  # noqa: BLE001  the server's answer is recorded below
        failed = {"kind": type(e).__name__, "errno": getattr(e, "errno", None)}
    finally:
        cur.close()
    for number, (request, answer) in enumerate(listener.answers, start=1):
        try:
            write_answer(rec, sql, f"{mode}:{request}:{number}", answer)
        except Exception as e:  # noqa: BLE001  the other statements must go on
            rec.write("arrow", {"sql": sql, "not_written": type(e).__name__})
    if failed:
        rec.write("arrow", {"sql": sql, "driver_error": failed})
        if not listener.answers:
            raise Lost(f"no answer to `{rec.clean(sql)}`")


# The years at both ends, the second before 1970, and NULL.
INSTANTS = ("0001-01-01 00:00:00", "1969-12-31 23:59:59.5", "9999-12-31 23:59:59.999999999", None)
SCALES = (0, 3, 7, 9)


def written(value: str | None) -> str:
    return "NULL" if value is None else f"'{value}'"


def values(rows: list[tuple[str | None, ...]]) -> list[str]:
    """Each row of a table as an `INSERT` writes it, with its number first. A row
    has a statement of its own, so that a refused one doesn't lose the others."""
    return [f"({i}, {', '.join(map(written, row))})" for i, row in enumerate(rows)]


def tables() -> list[tuple[str, str, list[str]]]:
    """A table for each group of types: its name, columns and rows."""
    nines = "9" * 38
    out = [
        # NUMBER of each precision, with small values and with the largest ones,
        # which shows whether precision or value picks the integer width.
        ("n_small", "a NUMBER(2,0), b NUMBER(9,0), c NUMBER(18,0), d NUMBER(38,0)",
         values([("1", "1", "1", "1"), ("-1", "-1", "-1", "-1"), (None,) * 4])),
        ("n_large", "a NUMBER(2,0), b NUMBER(9,0), c NUMBER(18,0), d NUMBER(38,0)",
         values([("99", "9" * 9, "9" * 18, nines), ("-99", "-" + "9" * 9, "-" + "9" * 18, "-" + nines)])),
        ("n_width", "a NUMBER(38,0), b NUMBER(38,0), c NUMBER(38,0), d NUMBER(38,0), e NUMBER(38,0)",
         values([("127", "128", "32768", "2147483648", "9223372036854775808")])),
        ("n_scaled", "a NUMBER(4,2), b NUMBER(10,2), c NUMBER(18,9), d NUMBER(38,10), e NUMBER(38,37)",
         values([("1.25", "1.25", "1.5", "1.5", "0.5"), ("-99.99", "99999999.99", "-999999999.999999999",
                 "9" * 28 + ".9999999999", "-9." + "9" * 37), (None,) * 5])),
        ("floats", "f FLOAT", values([("0.5",), ("-1e308",), ("inf",), ("-inf",), ("NaN",), (None,)])),
        ("others", "b BOOLEAN, s VARCHAR, s5 VARCHAR(5), x BINARY",
         values([("true", "é日🎉", "abc", "00FF"), ("false", "", "", ""), (None,) * 4])),
        ("dates", "d DATE", values([("0001-01-01",), ("1969-12-31",), ("9999-12-31",), (None,)])),
        ("times", ", ".join(f"t{s} TIME({s})" for s in SCALES),
         values([("00:00:00",) * 4, ("23:59:59.999999999",) * 4, (None,) * 4])),
    ]  # fmt: skip
    for kind, offsets in (("NTZ", ("",)), ("LTZ", (" +00:00",)), ("TZ", (" +09:00", " -08:00"))):
        rows = [
            (None,) * 4 if at is None else (at + offset,) * 4 for offset in offsets for at in INSTANTS
        ]
        columns = ", ".join(f"t{s} TIMESTAMP_{kind}({s})" for s in SCALES)
        out.append((f"ts_{kind.lower()}", columns, values(rows)))
    return out


def arrow(rec: Any) -> None:
    """What #880 needs to answer in Arrow."""
    from snowflake.connector.cursor import CAN_USE_ARROW_RESULT_FORMAT

    if not CAN_USE_ARROW_RESULT_FORMAT:
        raise SystemExit("this connector has no Arrow support, so the server would answer in JSON")
    rec.withheld, rec.failed_downloads = 0, 0
    rec.aside = Path.home() / f"snowmock-withheld-{dt.datetime.now(dt.UTC):%Y%m%dT%H%M%S}.jsonl"
    listener = Listener(rec.conn)

    def each(*statements: str, **options: Any) -> None:
        for sql in statements:
            run(rec, listener, sql, **options)

    try:
        # Not UTC, so that LTZ and TZ don't look like NTZ.
        each("ALTER SESSION SET TIMEZONE = 'America/Los_Angeles'")
        for name, columns, rows in tables():
            each(f"CREATE TABLE ar_{name} (id INT, {columns})")
            each(*(f"INSERT INTO ar_{name} VALUES {row}" for row in rows))
            each(f"SELECT * FROM ar_{name} ORDER BY id")
        for name, expression in (
            ("variant", """PARSE_JSON('{"b":[1.5,null],"a":"x"}')"""),
            ("object", "OBJECT_CONSTRUCT('a', 1)"),
            ("array", "ARRAY_CONSTRUCT(1, 'x', NULL)"),
        ):
            each(f"SELECT {expression} AS {name}_value, NULL::{name.upper()} AS {name}_null")
        each("SELECT 1, -1, 1000000, 1.5, 'a', TRUE, NULL")
        each("SELECT * FROM ar_n_small WHERE FALSE")
        # Large enough for chunks, and it compresses well.
        each(
            "SELECT SEQ4() AS n, REPEAT('x', 100) AS pad, DATEADD(second, SEQ4(), '2000-01-01'::TIMESTAMP_TZ) AS at "
            "FROM TABLE(GENERATOR(ROWCOUNT => 100000)) ORDER BY n"
        )
        # Which statements are answered in which format.
        each(
            "CREATE TABLE ar_kinds (a INT)",
            "INSERT INTO ar_kinds VALUES (1), (2)",
            "UPDATE ar_kinds SET a = 3 WHERE a = 1",
            "DELETE FROM ar_kinds WHERE a = 2",
            "MERGE INTO ar_kinds USING (SELECT 4 AS a) s ON ar_kinds.a = s.a WHEN NOT MATCHED THEN INSERT VALUES (s.a)",
            "SELECT a FROM ar_kinds",
            "SELECT * FROM TABLE(RESULT_SCAN(LAST_QUERY_ID()))",
            "SHOW TABLES LIKE 'AR_KINDS'",
            "SELECT * FROM TABLE(RESULT_SCAN(LAST_QUERY_ID()))",
            "DESCRIBE TABLE ar_kinds",
            "EXECUTE IMMEDIATE $$ BEGIN RETURN 1; END $$",
            "DROP TABLE ar_kinds",
        )
        each("SELECT 1 AS a; SELECT 'x' AS b", mode="multi", num_statements=2)
        each("SELECT 1 AS a", mode="async")
        each("ALTER SESSION SET TIMEZONE = 'UTC'")
    finally:
        listener.close()
    print(
        f"arrow: {rec.withheld} payloads withheld for a name, {rec.failed_downloads} chunk downloads failed"
        " (both should be 0)"
    )
    if rec.withheld:
        print(f"the withheld payloads are in {rec.aside}; do not commit that file")
