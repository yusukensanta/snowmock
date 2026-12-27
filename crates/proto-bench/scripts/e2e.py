import os, subprocess, sys, time, socket, shutil, urllib.request, datetime
import snowflake.connector
S = __import__("os").environ["PROTO_DIR"]  # holds the binaries that server() names
def server(binary, data):
    s = socket.socket(); s.bind(("127.0.0.1", 0)); port = s.getsockname()[1]; s.close()
    p = subprocess.Popen([f"{S}/{binary}", "--host", "127.0.0.1", "--port", str(port), "--log-format", "pretty", "--data-dir", data], env={**os.environ, "SNOWMOCK_LOG": "error"}, stdout=subprocess.DEVNULL)
    for _ in range(100):
        try: urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1); break
        except OSError: time.sleep(0.1)
    c = snowflake.connector.connect(account="snowmock", user="t", password="t", host="127.0.0.1", port=port, protocol="http", login_timeout=10, enable_server_session_keep_alive_auto_detection=False)
    c.cursor().execute("create database if not exists d"); c.cursor().execute("use schema d.public")
    return p, c
def run(c, *qs):
    for q in qs:
        try:
            cur = c.cursor().execute(q); r = cur.fetchall()
            print("  ", q, "->", r[:6], [(d.name, d.type_code, d.scale) for d in cur.description][:1] if q.lower().startswith("select") else "")
        except Exception as e: print("  ", q, "-> ERROR", str(e).replace("\n", " ")[:190])
def stop(p, c): c.close(); p.terminate(); p.wait()
data = f"{S}/data"; shutil.rmtree(data, ignore_errors=True); os.makedirs(data)
print("1. main writes"); p, c = server("snowmock", data)
run(c, "create or replace table old (id int, ts timestamp_ntz)", "insert into old values (1, '2024-01-01 00:00:00.123456789'), (2, null), (3, '1969-12-31 23:59:59.999999999')", "insert into old values (4, '9999-12-31')", "select * from old order by id")
stop(p, c)
print("2. the prototype reads it and writes"); p, c = server("snowmock-wide2", data)
run(c, "select * from old order by id",
 "select '9999-12-31 23:59:59.999999999'::timestamp_ntz, '0001-01-01'::timestamp_ntz(3)",
 "insert into old values (5, '2025-05-05 05:05:05.555555555')", "select * from old order by ts",
 "create or replace table far (id int, ts timestamp_ntz)",
 "insert into far values (1, '9999-12-31'), (2, '2024-01-01 00:00:00.123456789'), (3, '0001-01-01'), (4, '9999-12-31'), (5, null)",
 "select * from far order by ts desc nulls last",
 "select ts, count(*) from far group by ts order by ts",
 "select min(ts), max(ts) from far",
 "select count(*) from far where ts = '9999-12-31'::timestamp_ntz",
 "select count(*) from far where ts > '2100-01-01'::timestamp_ntz",
 "select count(*) from far where ts between '1600-01-01'::timestamp_ntz and '2100-01-01'::timestamp_ntz",
 "select f.id, o.id from far f join old o on f.ts = o.ts",
 "select id, row_number() over (order by ts) r, lag(ts) over (order by ts) l from far order by id",
 "select distinct ts from far order by 1", "select count(distinct ts) from far",
 "select ts from far union select ts from old order by 1",
 "select coalesce(ts, '9999-12-31'::timestamp_ntz) from far order by id",
 "select greatest(ts, '2100-01-01'::timestamp_ntz) from far order by id",
 "select case when id = 1 then ts end from far order by id",
 "describe table far")
print("   not adapted in the prototype:")
run(c, "select ts from far where ts = '9999-12-31'", "select ts::varchar from far", "select ts::date from far", "select ts + 1 from far", "select sum(ts) from far", "select dateadd('day', 1, ts) from far", "select year(ts) from far", "select date_trunc('year', ts) from far", "select to_char(ts, 'YYYY') from far", "select ts::timestamp_ltz from far", "select ts::variant from far", "select datediff('day', ts, ts) from far",
 "select ts = x'00' from far", "select ts::binary from far", "select hex_encode(ts) from far", "select length(ts) from far", "select ts || x'00' from far", "select ts from far union all select x'00'", "select coalesce(ts, x'00') from far", "select md5(ts) from far", "select octet_length(ts) from far", "select case when id = 1 then ts else x'00' end from far", "select base64_encode(ts) from far", "select left(ts, 2) from far", "select iff(true, ts, x'00') from far", "select listagg(ts) from far", "select to_varchar(ts) from far", "select concat(ts, 'a') from far", "select array_agg(ts) from far", "select hash(ts) from far", "select approx_count_distinct(ts) from far","select mode(ts) from far", "select any_value(ts) from far", "select equal_null(ts, ts) from far", "select ts in ('9999-12-31'::timestamp_ntz) from far")
stop(p, c)
print("3. main reads what the prototype wrote"); p, c = server("snowmock", data)
run(c, "select * from old order by id", "select * from far order by id", "select id from far order by id", "select count(*) from far where ts > '2100-01-01'", "select count(*) from far", "insert into far values (6, '2024-01-01')", "drop table far")
stop(p, c)
