"""The `slow` part of driver.py: what a driver is told about a statement that
runs longer than a request is held, and about a request that it sends again
with the same `requestId` (#1257).

Each HTTP answer is written, the ones that the driver asks for by itself
included. Of an answer only the fields in `KEPT` are written, with query ids
replaced, and of a URL only its path and the names of its parameters.
"""

from __future__ import annotations

import json
import re
import threading
import time
import uuid
from typing import Any
from urllib.parse import parse_qsl, urlsplit

KEPT = (
    "queryResultFormat", "rowtype", "rowset", "total", "returned", "statementTypeId",
    "errorCode", "sqlState", "queryAbortsAfterSecs", "getResultUrl", "progressDesc",
)  # fmt: skip

# The parameters whose values say how often a request was sent.
SHOWN_PARAMETERS = {"retryCount", "retryReason", "disableOfflineChunks"}

ID = re.compile(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", re.IGNORECASE)


def without_ids(value: Any) -> Any:
    if isinstance(value, str):
        return ID.sub("<id>", value)
    if isinstance(value, list):
        return [without_ids(v) for v in value]
    if isinstance(value, dict):
        return {k: without_ids(v) for k, v in value.items()}
    return value


class Exchanges:
    """Writes every answer that the connection gets while a case runs."""

    def __init__(self, rec: Any) -> None:
        self.rec, self.case, self.lock = rec, "", threading.Lock()
        self.started = time.monotonic()
        self.send = rec.conn.rest._request_exec
        rec.conn.rest._request_exec = self.exchange

    def stop(self) -> None:
        self.rec.conn.rest._request_exec = self.send

    def begin(self, case: str) -> None:
        self.case, self.started = case, time.monotonic()

    def exchange(self, *args: Any, **kwargs: Any) -> Any:
        sent = time.monotonic() - self.started
        try:
            answer = self.send(*args, **kwargs)
        except BaseException as e:
            # An attempt that the connector makes again. The text of the error can
            # hold a URL, so only its kind is kept.
            with self.lock:
                self.rec.write("slow", {"case": self.case, "failed_attempt": type(e).__name__, "sent_after_seconds": round(sent), "failed_after_seconds": round(time.monotonic() - self.started)})
            raise
        url = urlsplit(kwargs.get("full_url") or "")
        parameters = {k: v if k in SHOWN_PARAMETERS else "" for k, v in parse_qsl(url.query)}
        line: dict[str, Any] = {
            "case": self.case,
            "method": kwargs.get("method"),
            "path": without_ids(url.path),
            "parameters": parameters,
            "sent_after_seconds": round(sent),
            "answered_after_seconds": round(time.monotonic() - self.started),
        }
        if isinstance(answer, dict):
            data = answer.get("data") if isinstance(answer.get("data"), dict) else {}
            kept = {k: data[k] for k in KEPT if k in data}
            # A path on the server; a URL with a host would name the account.
            if not str(kept.get("getResultUrl", "/")).startswith("/"):
                kept["getResultUrl"] = "<not a path>"
            line |= without_ids({
                "success": answer.get("success"),
                "code": answer.get("code"),
                "message": answer.get("message"),
                # Which fields there were, so that one this script doesn't keep shows.
                "fields": sorted(data),
                **kept,
            })
        with self.lock:
            self.rec.write("slow", line)
        return answer


def slow(rec: Any) -> None:
    conn = rec.conn
    seen = Exchanges(rec)

    def case(name: str, run: Any) -> None:
        seen.begin(name)
        try:
            run()
        except Exception as e:  # noqa: BLE001  its text can hold a URL, so only its kind is kept
            rec.write("slow", {"case": name, "driver_error": {"kind": type(e).__name__, "errno": getattr(e, "errno", None)}})

    def rows(cur: Any) -> None:
        # A real account answers in Arrow, which `KEPT` doesn't have.
        values = [[str(v) for v in row] for row in cur.fetchall()]
        with seen.lock:
            rec.write("slow", {"case": seen.case, "rows": values})

    def statement(sql: str) -> None:
        with conn.cursor() as cur:
            cur.execute(sql)
            rows(cur)

    def asynchronous() -> None:
        with conn.cursor() as cur:
            cur.execute_async("SELECT SYSTEM$WAIT(50)")
            cur.get_results_from_sfqid(cur.sfqid)
            rows(cur)

    def body(sql: str) -> dict[str, Any]:
        return {
            "sqlText": sql,
            "asyncExec": False,
            "sequenceId": conn._next_sequence_counter(),
            "querySubmissionTime": int(time.time() * 1000),
        }

    def send(request: str, data: dict[str, Any], again: bool = False) -> None:
        url = f"/queries/v1/query-request?requestId={request}"
        conn.rest.request(url + ("&retryCount=1&retryReason=0" if again else ""), json.loads(json.dumps(data)))

    def resent_when_done() -> None:
        statement("CREATE OR REPLACE TABLE resent_done (a INT)")
        request, data = str(uuid.uuid4()), body("INSERT INTO resent_done VALUES (1)")
        send(request, data)
        send(request, data, again=True)
        # Without the mark of a resend.
        send(request, data)
        statement("SELECT COUNT(*) FROM resent_done")

    def resent_while_running() -> None:
        statement("CREATE OR REPLACE TABLE resent_running (a INT)")
        request = str(uuid.uuid4())
        data = body("INSERT INTO resent_running SELECT 1 FROM (SELECT SYSTEM$WAIT(20))")
        first = threading.Thread(target=send, args=(request, data))
        first.start()
        time.sleep(5)
        send(request, data, again=True)
        first.join()
        statement("SELECT COUNT(*) FROM resent_running")

    try:
        # Long enough to be asked for twice, and within `network_timeout`.
        case("over 45 seconds", lambda: statement("SELECT SYSTEM$WAIT(95)"))
        case("over 45 seconds, asynchronous", asynchronous)
        case("sent again when done", resent_when_done)
        case("sent again while running", resent_while_running)
    finally:
        seen.stop()
