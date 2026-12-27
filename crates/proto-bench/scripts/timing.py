import sys, time, statistics, shutil, os
exec(open(__import__("os").path.join(__import__("os").path.dirname(__file__), "e2e.py")).read().split('data = f"{S}/data"')[0])
N = 1000000
val = "('20' || lpad((seq4() % 30)::varchar, 2, '0') || '-01-' || lpad((seq4() % 28 + 1)::varchar, 2, '0') || ' 0' || (seq4() % 10)::varchar || ':00:00.' || lpad((seq4() % 100000)::varchar, 9, '0'))"
Q = [("cast", "select count(x::timestamp_ntz) from src"), ("cast+store", "create or replace table t as select g, x::timestamp_ntz ts from src"), ("read+compare", "select count(*) from t where ts > '2015-01-01'::timestamp_ntz"), ("group", "select count(*) from (select ts, count(*) c from t group by ts)"), ("join", "select count(*) from t a join (select distinct ts from t where g = 1) b on a.ts = b.ts"), ("sort", "select ts from t order by ts limit 10 offset 500000"), ("minmax by g", "select g, min(ts), max(ts) from t group by g"), ("to Python, 100k rows", "select ts from t limit 100000")]
for b in ["snowmock-main2", "snowmock-wide2", "snowmock-main2", "snowmock-wide2"]:
    d = f"{S}/tdata"; shutil.rmtree(d, ignore_errors=True); os.makedirs(d)
    p, c = server(b, d); cur = c.cursor()
    cur.execute(f"create or replace table src as select seq4() % 1000 g, {val} x from table(generator(rowcount => {N}))")
    out = []
    for name, q in Q:
        ts = []
        for _ in range(3):
            t = time.perf_counter(); r = cur.execute(q).fetchall(); ts.append((time.perf_counter() - t) * 1000)
        out.append(f"{name}={min(ts):.0f} {r if len(r)==1 else len(r)}")
    print(b, "; ".join(out)); stop(p, c)
    print("  files:", sorted(os.path.getsize(os.path.join(a, f)) // 1024 for a, _, fs in os.walk(d) for f in fs if f.endswith("parquet"))[-3:], "KB")
