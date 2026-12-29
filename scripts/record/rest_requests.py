"""The `rest` part of driver.py: what the REST API (`/api/v2`) answers to the
requests that `snowflake.core` and `snow object create` send (#1214): status
codes, error bodies, headers, `createMode` and `ifExists`, paging, and a
request that is answered with 202.

It uses the session token of the connection, as those clients do. Collections
of the account are only asked for with a filter for the run's own names, or
for their status alone. Of an answer, only the strings of the fields in `SHOWN`
are written, and of a header only those in `HEADERS`; all others appear as
their length or their name. Messages are free text, so what looks like an
address or a host is replaced in them, and the script prints each one at the
end, to be read before the recording is committed.
"""

from __future__ import annotations

import json
import re
import time
from collections.abc import Callable
from typing import Any
from urllib.parse import parse_qsl, quote, unquote, urlencode, urlsplit

from slow_requests import without_ids
from snowflake.connector.vendored.requests import Session
from snowflake.connector.vendored.requests.adapters import HTTPAdapter

# The fields whose text says how the API works or was sent by this script. The
# names of the account, the user and its roles are replaced in them, as in
# every line (`Recorder.clean`).
SHOWN = {
    "message", "code", "error_code", "status", "name", "kind", "comment", "options", "database_name", "schema_name",
    "owner", "owner_role_type", "created_on", "dropped_on", "datatype", "default", "query", "cluster_by",
    "constraint_type", "column_names", "table_type", "log_level", "trace_level", "resultHandler", "result_handler",
}  # fmt: skip

HEADERS = {"allow", "content-type", "link", "location", "retry-after", "www-authenticate"}

# What can be in a message beside the names that are known.
PRIVATE = re.compile(
    r"[\w.+%-]+(?:@|%40)[\w.-]+"  # an e-mail address
    r"|https?://(?!docs\.snowflake\.com/)[^\s\"']+"  # a URL, or a host without one
    r"|[\w.<>-]+\.(?:snowflakecomputing\.\w+|snowflake\.app|amazonaws\.com)[^\s\"']*"
    # The address of a machine, first the longer kind: with `::`, or in eight parts.
    r"|(?<![\w:])(?=[0-9a-f:.]*::|(?:[0-9a-f]{1,4}:){7})[0-9a-f]{0,4}(?::[0-9a-f]{0,4}){2,8}(?:\.\d{1,3}){0,3}(?![\w:])"
    r"|\b\d{1,3}(?:\.\d{1,3}){3}\b",
    re.IGNORECASE,
)

# How long a request that was answered with 202 is asked for, in seconds.
PATIENCE = 180

# Answers after which `snowflake.core` waits and sends the request again.
BUSY = {429, 503, 504}

# Seconds that the part may take before it leaves out the rest.
BUDGET = 900

# The answer to a request whose token has expired.
EXPIRED = "390112"


def shown(value: Any, key: str = "") -> Any:
    """`value` with every string replaced that isn't in a field of `SHOWN`."""
    if isinstance(value, dict):
        return {k: shown(v, k) for k, v in value.items()}
    if isinstance(value, list):
        return [shown(v, key) for v in value]
    if isinstance(value, str) and (key not in SHOWN or "//" in value and key != "message"):
        return f"<text of {len(value)}>"
    return PRIVATE.sub("<private>", without_ids(value)) if isinstance(value, str) else value


def path_of(*names: str) -> str:
    """A path whose names are written as `snowflake.core` writes them."""
    return "/api/v2/" + "/".join(quote(name, safe="") for name in names)


def place(url: str) -> str:
    """The path of a URL, its page and the names of its other parameters."""
    try:
        parts = urlsplit(url)
    except ValueError:
        return f"<text of {len(url)}>"
    if parts.scheme or parts.netloc or not parts.path.startswith("/api/"):
        return f"<text of {len(url)}>"
    query = [f"{k}={v if k == 'page' and v.isdigit() else '…'}" for k, v in parse_qsl(parts.query, keep_blank_values=True)]
    return without_ids(unquote(parts.path)) + ("?" + "&".join(query) if query else "")


def header(name: str, value: str) -> str | None:
    """The value of a header, where it says nothing about the account."""
    if name not in HEADERS:
        return None
    if name == "location":
        return place(value)
    if name == "link":
        return re.sub(r"<([^>]*)>", lambda link: f"<{place(link[1])}>", value) if re.fullmatch(LINKS, value) else f"<text of {len(value)}>"
    return shown(value, "message")


# As in `</api/v2/results/…?page=0>; rel="first",…`.
LINKS = r"\s*<[^>]*>(?:;\s*rel=\"\w+\")?(?:\s*,\s*<[^>]*>(?:;\s*rel=\"\w+\")?)*\s*"


class OutOfTime(Exception):
    """The part has taken longer than `BUDGET`."""


class Requests:
    """Sends requests in the session of the connection and writes the answers."""

    def __init__(self, rec: Any, prefix: str) -> None:
        """`prefix` begins the names of the databases of this run."""
        self.rec, self.rest, self.prefix = rec, rec.conn.rest, prefix
        self.messages: set[str] = set()
        self.started = time.monotonic()
        self.http = Session()
        # The connector's own sessions send a request again without a word.
        for scheme in ("https://", "http://"):
            self.http.mount(scheme, HTTPAdapter(max_retries=0))

    def send(self, method: str, path: str, body: Any = None, *, token: str | None = "", case: str = "", **query: Any) -> Any:
        """Sends one request and writes its answer, again while the server is busy. A `body`
        that is text goes as it is, and without a `token` there is no `Authorization`.
        `case` says what the line can't, as names are replaced in it."""
        answer = None
        for attempt in range(4):
            if time.monotonic() - self.started > BUDGET:
                raise OutOfTime
            answer = self.once(method, path, body, token, {"case": case} if case else {}, query)
            if answer is None:
                return None
            if answer.status_code in BUSY and attempt < 3:
                time.sleep(wait_for(answer.headers.get("Retry-After"), attempt))
            elif token == "" and code_of(answer) == EXPIRED and attempt == 0:
                self.rest._renew_session()
            else:
                break
        return answer

    def once(self, method: str, path: str, body: Any, token: str | None, line: dict[str, Any], query: dict[str, Any]) -> Any:
        wrong = token != ""
        token = token if wrong else self.rest.token
        headers = {"Accept": "application/json"}
        if token is not None:
            headers["Authorization"] = f'Snowflake Token="{token}"'
        data = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            data = body if isinstance(body, str) else json.dumps(body)
        url = f"{self.rest.server_url}{path}" + (f"?{urlencode(query, quote_via=quote)}" if query else "")
        line |= {"method": method, "path": place(path), "query": query, "body": body}
        if wrong:
            line["token"] = "none" if token is None else "wrong"
        started = time.monotonic()
        try:
            answer = self.http.request(method, url, data=data, headers=headers, timeout=120, allow_redirects=False)
        except Exception as e:  # noqa: BLE001  the other requests must go on
            # Its text can hold the URL, so only its kind is kept.
            self.rec.write("rest", {**line, "driver_error": {"kind": type(e).__name__}})
            return None
        line |= {
            "status": answer.status_code,
            "seconds": round(time.monotonic() - started),
            "headers": {k.lower(): header(k.lower(), v) for k, v in sorted(answer.headers.items())},
        }
        try:
            line["answer"] = self.own(path, answer.status_code, shown(answer.json()))
        except ValueError:
            # A page of a proxy, or nothing.
            line["answer_text"] = f"<text of {len(answer.text)}>"
        self.rec.write("rest", line)
        texts = [*messages(line.get("answer")), line["headers"].get("www-authenticate") or ""]
        self.messages |= {str(self.rec.clean(m)) for m in texts if m}
        return answer

    def own(self, path: str, status: int, answer: Any) -> Any:
        """`answer` without what is the account's own, should a filter not have worked."""
        collection = path.removeprefix("/api/v2/")
        if status >= 300 or "/" in collection:
            return answer
        if collection == "databases" and isinstance(answer, list):
            return [one if self.prefix in str(one).upper() else "<another database>" for one in answer]
        if collection == "databases" and isinstance(answer, dict) and set(answer) <= {"status", "message", "code"}:
            return answer
        return f"<{type(answer).__name__} of {len(answer) if isinstance(answer, (dict, list)) else 1}>"

    def pages(self, answer: Any) -> None:
        """Asks for the pages that a `Link` names, two at most, and for one that isn't there."""
        if answer is None:
            return
        links = re.findall(r"<(/api/v2/results/[^>?]*)\?page=(\d+)>", answer.headers.get("Link") or "")
        if not links:
            # `snowflake.core` also looks for a large result that only the body names.
            if answer.status_code == 200 and (where := result_of(answer)):
                self.send("GET", where)
            return
        last = max(int(page) for _, page in links)
        for page in sorted({0, last, last + 1}):
            self.send("GET", links[0][0], page=page)

    def until_done(self, answer: Any) -> None:
        """Asks for the result of a request that was answered with 202."""
        if answer is None or answer.status_code != 202:
            return
        where = answer.headers.get("Location") or result_of(answer)
        if not where or not where.startswith("/api/v2/"):
            return
        started = time.monotonic()
        while time.monotonic() - started < PATIENCE:
            again = self.send("GET", where)
            if again is None or again.status_code != 202:
                # Is it still there?
                self.send("GET", where)
                if again is not None:
                    self.pages(again)
                return
            time.sleep(10)


def result_of(answer: Any) -> str | None:
    """The path of the result that the body of `answer` names."""
    try:
        found = answer.json()
    except ValueError:
        return None
    if not isinstance(found, dict):
        return None
    where = found.get("resultHandler") or found.get("result_handler")
    if not isinstance(where, str):
        return None
    return where if where.startswith("/") else path_of("results", where)


def wait_for(asked: str | None, attempt: int) -> float:
    """Seconds to wait for a busy server: what it asks for, up to a minute."""
    return min(int(asked), 60) if asked and asked.isdecimal() else 2.0 * 2**attempt


def code_of(answer: Any) -> str:
    try:
        found = answer.json()
    except ValueError:
        return ""
    return str(found.get("error_code") or found.get("code")) if isinstance(found, dict) else ""


def messages(value: Any) -> list[str]:
    """Every `message` and `status` in an answer, however deep."""
    if isinstance(value, list):
        return [m for one in value for m in messages(one)]
    if not isinstance(value, dict):
        return []
    own = [v for k, v in value.items() if k in {"message", "status"} and isinstance(v, str)]
    return own + [m for one in value.values() for m in messages(one)]


def rest(rec: Any, db: str, more: str) -> None:
    """`db` is the database of the run, and `more` the name for another one that is made here."""
    # Renews the session's token if it has to be, as only a statement does.
    rec.run("rest", "SELECT CURRENT_DATABASE(), CURRENT_SCHEMA()")
    api = Requests(rec, db)
    send = api.send
    # Longer than a request is held: is it answered with 202, and what then?
    slow = "SELECT SYSTEM$WAIT(60) AS a"
    slow_path = path_of("databases", db, "schemas", "PUBLIC", "tables:as-select")
    groups: dict[str, Callable[[], Any]] = {
        "tokens": lambda: tokens(send, more),
        "databases": lambda: databases(send, more),
        "schemas": lambda: schemas(send, db, more),
        "tables": lambda: tables(send, db),
        "views and stages": lambda: api.pages(views_and_stages(send, db)),
        "a slow query": lambda: api.until_done(send("POST", slow_path, {"name": "SLOW"}, query=slow)),
    }
    for name, group in groups.items():
        try:
            group()
        except Exception as e:  # noqa: BLE001  the rest must go on; its text can hold a URL
            rec.write("rest", {"group": name, "ended_by": type(e).__name__})
            print(f"  {name}: ended early ({type(e).__name__})")
    # The session has done all this: which database and schema are its own now?
    rec.run("rest", "SELECT CURRENT_DATABASE(), CURRENT_SCHEMA()")
    rec.run("rest", f"USE SCHEMA {db}.PUBLIC")
    print("  The messages of the REST API as they are written. Look for names, hosts and addresses before you commit the file:")
    for message in sorted(api.messages):
        print("   ", json.dumps(message, ensure_ascii=False))


def tokens(send: Any, more: str) -> None:
    mine = path_of("databases", more)
    send("GET", mine, token=None)
    send("GET", mine, token="not a token")
    send("GET", "/api/v2/no-such-things")
    # `snow object create` asks where objects of a type are made. The account's own are not written.
    send("GET", path_of("tables"))
    send("GET", path_of("databases", more, "tables"))
    send("GET", path_of("warehouses", "SNOWMOCK_RECORD_MISSING"))
    send("GET", path_of("roles", "SNOWMOCK_RECORD_MISSING"))
    send("PATCH", mine, {})


def databases(send: Any, more: str) -> None:
    every, mine = path_of("databases"), path_of("databases", more)
    send("GET", every, like=f"{more}%")
    send("GET", mine)
    send("DELETE", mine)
    # The first is what `snowflake.core` sends for a Python `True`.
    for yes in ("True", "true", "false", "nonsense"):
        send("DELETE", mine, ifExists=yes)
    # What isn't a definition of a database, while there is none of the name.
    for body in ({"name": more, "color": "red"}, {"name": more, "kind": "nonsense"}):
        send("POST", every, body)
        send("DELETE", mine, ifExists="true")
    send("POST", every, {"name": more, "comment": "it's \"one\"", "dropped_on": None})
    send("POST", every, {"name": more})
    for mode in ("errorIfExists", "ifNotExists", "orReplace", "or_replace", "nonsense"):
        send("POST", every, {"name": more, "comment": mode}, createMode=mode)
    send("GET", mine)
    send("GET", path_of("databases", more.lower()), case="the name in lower case")
    send("GET", path_of("databases", f'"{more}"'), case="the name in quotes")
    send("GET", path_of("databases", f'"{more.lower()}"'), case="the name in lower case, in quotes")
    send("GET", every, like=f"{more}%", showLimit=1)
    send("GET", every, like=f"{more.lower()}%", case="the pattern in lower case")
    send("GET", every, startsWith=more)
    send("GET", every, startsWith=more.lower(), case="the start in lower case")
    send("GET", every, startsWith=more, showLimit=0)
    send("GET", every, startsWith=more, showLimit="many")
    send("GET", every, like=f"{more}%", noSuchParameter=1)
    # Create or alter.
    send("PUT", mine, {"name": more, "comment": "altered"})
    send("GET", mine)
    send("DELETE", mine)
    send("GET", mine)
    for yes in ("True", "true"):
        send("GET", every, like=f"{more}%", history=yes)
    send("POST", f"{mine}:undrop")
    send("POST", f"{mine}:undrop")
    send("DELETE", mine, restrict="true")


def schemas(send: Any, db: str, more: str) -> None:
    every = path_of("databases", db, "schemas")

    def one(name: str) -> str:
        return path_of("databases", db, "schemas", name)

    send("GET", every)
    send("GET", every, showLimit=1)
    send("GET", every, showLimit=1, fromName="INFORMATION_SCHEMA")
    # In a database that isn't there.
    send("GET", path_of("databases", more, "schemas"))
    send("GET", path_of("databases", more, "schemas", "S"))
    send("POST", path_of("databases", more, "schemas"), {"name": "S"})
    send("DELETE", path_of("databases", more, "schemas", "S"), ifExists="true")
    send("POST", every, {"name": "s", "comment": "first"})
    send("POST", every, {"name": "kept", "managed_access": True, "data_retention_time_in_days": 0})
    send("POST", every, {"name": '"low s"', "kind": "TRANSIENT"})
    # What isn't a definition. Here, as all that these could make is dropped with the database.
    for body in ("{", "[]", "", {}, {"name": 1}, {"name": "no name"}, {"name": "x1", "color": "red"}, {"name": "x2", "kind": "nonsense"}):
        send("POST", every, body)
    send("GET", every, like="%s%")
    for name in ("S", "s", '"s"', '"low s"', "low s"):
        send("GET", one(name))
    send("PUT", one("S"), {"name": "S", "comment": "second"})
    send("PUT", one("S"), {"name": "OTHER"})
    send("GET", every)
    for _ in range(2):
        send("DELETE", one("S"))
    send("DELETE", one('"low s"'), ifExists="true")


def tables(send: Any, db: str) -> None:
    at = ("databases", db, "schemas", "PUBLIC", "tables")
    every, one, rich = path_of(*at), path_of(*at, "T1"), path_of(*at, "RICH")
    plain = [{"name": "id", "datatype": "int"}, {"name": "n", "datatype": "number(10, 2)"}]
    columns = [
        {"name": "id", "datatype": "int", "nullable": False, "autoincrement": True},
        {"name": '"low c"', "datatype": "varchar(10)", "default": "'x'", "comment": "a column"},
        {"name": "at", "datatype": "timestamp"},
        {"name": "v", "datatype": "variant"},
    ]
    key = [{"name": "k", "constraint_type": "PRIMARY KEY", "column_names": ["id"]}]
    send("GET", every)
    send("GET", one)
    send("GET", path_of("databases", db, "schemas", "MISSING", "tables"))
    send("POST", path_of("databases", db, "schemas", "MISSING", "tables"), {"name": "t1", "columns": plain})
    for name in ("t1", "t3"):
        send("POST", every, {"name": name, "columns": plain, "comment": "a table"})
    # As `snowflake.core` sends each.
    send("POST", every, {"name": "t2", "columns": plain}, createMode="errorIfExists", copyGrants="False")
    send("POST", every, {"name": "t1", "columns": plain})
    send("POST", every, {"name": "t1", "columns": plain}, createMode="ifNotExists")
    send("POST", every, {"name": "t2", "kind": "TRANSIENT", "columns": plain}, createMode="orReplace")
    # Each thing apart as well, as one that is refused would hide the others.
    send("POST", every, {"name": "rich", "columns": columns, "constraints": key, "cluster_by": ["id"], "row_timestamp": None})
    for i, column in enumerate(columns):
        send("POST", every, {"name": f"r{i}", "columns": [column]})
    send("POST", every, {"name": "r_key", "columns": plain, "constraints": key})
    send("POST", every, {"name": "r_own_key", "columns": [{**plain[0], "constraints": [{"constraint_type": "PRIMARY KEY"}]}]})
    send("POST", every, {"name": "r_cluster", "columns": plain, "cluster_by": ["id"]})
    for wrong in ([], [{"name": "a"}], [{"name": "a", "datatype": "nonsense"}], [{"datatype": "int"}], [plain[1], plain[1]]):
        send("POST", every, {"name": "wrong", "columns": wrong})
    send("GET", one)
    send("GET", rich)
    send("GET", every)
    for yes in ("True", "true"):
        send("GET", every, deep=yes)
    send("GET", every, showLimit=1)
    send("GET", every, showLimit=1, fromName="T1")
    send("GET", every, fromName="T1")
    send("PUT", one, {"name": "T1", "columns": [*plain, {"name": "added", "datatype": "date"}]})
    send("GET", one)
    send("POST", f"{every}:as-select", {"name": "T4"}, query="SELECT 1 AS a, 'x' AS b")
    send("POST", f"{every}:as-select", {"name": "T5"}, query="SELECT no_such_column")
    send("POST", f"{one}:create-like", {"name": "T6"}, createMode="errorIfExists")
    send("POST", f"{one}:clone", {"name": "T7"}, createMode="errorIfExists", targetDatabase=db, targetSchema="PUBLIC")
    send("POST", f"{one}:swap-with", targetDatabase=db, targetSchema="PUBLIC", targetName="T2")
    send("DELETE", one)
    send("DELETE", one)
    send("DELETE", one, ifExists="true")
    send("GET", every, history="true", like="t1")
    send("POST", f"{one}:undrop")


def views_and_stages(send: Any, db: str) -> Any:
    """Gives back the answer with the longest list."""
    at = ("databases", db, "schemas", "PUBLIC")
    views, stages = path_of(*at, "views"), path_of(*at, "stages")
    view = {"name": "v1", "columns": [{"name": "a", "comment": "a column"}], "query": "SELECT 1 AS a", "comment": "a view"}
    send("POST", views, view)
    send("POST", views, view)
    send("POST", views, {"name": "v2", "secure": True, "columns": [{"name": "b"}], "query": "SELECT 1 AS b"})
    send("POST", views, {"name": "v3", "query": "SELECT 1 AS c"})
    send("POST", views, {"name": "v4", "columns": [{"name": "a"}], "query": "SELECT no_such_column"})
    send("GET", views)
    send("GET", path_of(*at, "views", "V1"))
    send("GET", path_of(*at, "views", "MISSING"))
    # A table is no view.
    send("GET", path_of(*at, "views", "T3"))
    send("GET", path_of(*at, "tables", "V1"))
    send("DELETE", path_of(*at, "tables", "V1"))
    send("DELETE", path_of(*at, "views", "V1"))
    send("POST", stages, {"name": "s1", "comment": "a stage"})
    send("POST", stages, {"name": "s1"})
    send("GET", stages)
    send("GET", path_of(*at, "stages", "S1"))
    send("GET", path_of(*at, "stages", "S1", "files"))
    send("GET", path_of(*at, "stages", "MISSING"))
    send("DELETE", path_of(*at, "stages", "S1"))
    send("DELETE", path_of(*at, "stages", "S1"), ifExists="true")
    # A list with more rows, none of them the account's.
    return send("GET", path_of("databases", db, "schemas", "INFORMATION_SCHEMA", "views"))
