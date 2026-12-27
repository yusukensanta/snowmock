//! PROTOTYPE for the ADR on wide timestamps (#973): what each way to hold one costs.
#![allow(clippy::all, clippy::pedantic, clippy::unwrap_used, clippy::disallowed_methods, missing_docs)]
use std::sync::Arc;
use std::time::Instant;

use arrow::array::*;
use arrow::datatypes::*;
use datafusion::common::ScalarValue;
use datafusion::datasource::MemTable;
use datafusion::logical_expr::{col, lit};
use datafusion::parquet::arrow::ArrowWriter;
use datafusion::parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use datafusion::prelude::*;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Rep { Ns, Us, Dec, Fsb, Fsb17, S1, S1Key, S2 }
use Rep::*;

fn fields(r: Rep) -> Fields {
    match r {
        S2 => Fields::from(vec![
            Field::new("s", DataType::Timestamp(TimeUnit::Second, None), true),
            Field::new("n", DataType::Int32, true)]),
        _ => Fields::from(vec![Field::new("n", DataType::Decimal128(38, 0), true)]),
    }
}

fn build(r: Rep, v: &[i128]) -> ArrayRef {
    let dec = || Arc::new(Decimal128Array::from_iter_values(v.iter().copied()).with_precision_and_scale(38, 0).unwrap()) as ArrayRef;
    match r {
        Ns => Arc::new(TimestampNanosecondArray::from_iter_values(v.iter().map(|v| *v as i64))),
        Us => Arc::new(TimestampMicrosecondArray::from_iter_values(v.iter().map(|v| (v.div_euclid(1000)) as i64))),
        Dec => dec(),
        Fsb => Arc::new(FixedSizeBinaryArray::try_from_iter(v.iter().map(|v| ((*v as u128) ^ (1u128 << 127)).to_be_bytes())).unwrap()),
        Fsb17 => Arc::new(FixedSizeBinaryArray::try_from_iter(v.iter().map(|v| { let mut b = [1u8; 17]; b[..16].copy_from_slice(&((*v as u128) ^ (1u128 << 127)).to_be_bytes()); b })).unwrap()),
        S1 | S1Key => Arc::new(StructArray::new(fields(r), vec![dec()], None)),
        S2 => Arc::new(StructArray::new(fields(r), vec![
            Arc::new(TimestampSecondArray::from_iter_values(v.iter().map(|v| v.div_euclid(1_000_000_000) as i64))),
            Arc::new(Int32Array::from_iter_values(v.iter().map(|v| v.rem_euclid(1_000_000_000) as i32)))], None)),
    }
}

const ROWS: usize = 2_000_000;
const DISTINCT: u64 = 200_000;

fn rng(x: &mut u64) -> u64 { *x ^= *x << 13; *x ^= *x >> 7; *x ^= *x << 17; *x }

fn ctx(r: Rep, vals: &[i128], g: &[i32], dims: &[i128]) -> SessionContext {
    let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
    let ts = build(r, vals);
    let schema = Arc::new(Schema::new(vec![Field::new("ts", ts.data_type().clone(), true), Field::new("g", DataType::Int32, false)]));
    let whole = RecordBatch::try_new(schema.clone(), vec![ts, Arc::new(Int32Array::from(g.to_vec()))]).unwrap();
    let mut parts: Vec<Vec<RecordBatch>> = vec![vec![]; 4];
    let mut at = 0;
    while at < whole.num_rows() {
        let n = 8192.min(whole.num_rows() - at);
        parts[(at / 8192) % 4].push(whole.slice(at, n));
        at += n;
    }
    ctx.register_table("t", Arc::new(MemTable::try_new(schema, parts).unwrap())).unwrap();
    let d = build(r, dims);
    let schema = Arc::new(Schema::new(vec![Field::new("ts", d.data_type().clone(), true)]));
    ctx.register_table("d", Arc::new(MemTable::try_new(schema.clone(), vec![vec![RecordBatch::try_new(schema, vec![d]).unwrap()]]).unwrap())).unwrap();
    ctx
}

async fn time(ctx: &SessionContext, sql: &str) -> Result<(f64, usize, String), String> {
    let mut best = f64::MAX; let mut rows = 0; let mut first = String::new();
    for _ in 0..3 {
        let df = ctx.sql(sql).await.map_err(|e| e.to_string())?;
        let t = Instant::now();
        let out = df.collect().await.map_err(|e| e.to_string())?;
        best = best.min(t.elapsed().as_secs_f64() * 1000.0);
        rows = out.iter().map(|b| b.num_rows()).sum();
        if rows == 1 { first = arrow::util::pretty::pretty_format_batches(&out).unwrap().to_string().lines().nth(3).unwrap_or("").to_string(); }
    }
    Ok((best, rows, first))
}

#[tokio::main]
async fn main() {
    let mut x = 88172645463325252u64;
    let base = 946_684_800_000_000_000i128;
    let pool: Vec<i128> = (0..DISTINCT).map(|_| base + (rng(&mut x) % 900_000_000_000_000_000) as i128).collect();
    let vals: Vec<i128> = (0..ROWS).map(|_| pool[(rng(&mut x) % DISTINCT) as usize]).collect();
    let g: Vec<i32> = (0..ROWS).map(|_| (rng(&mut x) % 1000) as i32).collect();
    let dims: Vec<i128> = pool.iter().step_by(4).copied().collect();
    let mid = base + 450_000_000_000_000_000;
    for _ in 0..3 {
        let ns = build(Ns, &vals);
        let t = Instant::now();
        let mut b = FixedSizeBinaryBuilder::with_capacity(ROWS, 16);
        for v in ns.as_primitive::<TimestampNanosecondType>() { match v { Some(v) => b.append_value((i128::from(v) ^ i128::MIN).to_be_bytes()).unwrap(), None => b.append_null() } }
        let wide = b.finish();
        let widen = t.elapsed();
        let t = Instant::now();
        let narrow: Option<Vec<Option<i64>>> = wide.iter().map(|v| match v { Some(v) => i64::try_from(i128::from_be_bytes(v.try_into().unwrap()) ^ i128::MIN).ok().map(Some), None => Some(None) }).collect();
        println!("widen {:.1} ms, narrow {:.1} ms, {}", widen.as_secs_f64() * 1e3, t.elapsed().as_secs_f64() * 1e3, narrow.unwrap().len());
    }
    println!("rows {ROWS}, distinct {DISTINCT}, milliseconds, best of 3");
    for r in [Ns, Us, Dec, Fsb, Fsb17, S1, S1Key, S2] {
        let c = ctx(r, &vals, &g, &dims);
        let keyed = r == S1Key;
        let k = |t: &str| if keyed { format!("get_field({t}ts, 'n')") } else { format!("{t}ts") };
        let b = |e: String| if keyed { format!("named_struct('n', {e})") } else { e };
        // The filter, with a typed constant.
        let mut best = f64::MAX; let mut n = 0; let mut err = None;
        for _ in 0..3 {
            let l = ScalarValue::try_from_array(&build(r, &[mid]), 0).unwrap();
            let p = if keyed { datafusion::functions::core::expr_fn::get_field(col("ts"), "n").lt(lit(ScalarValue::Decimal128(Some(mid), 38, 0))) } else { col("ts").lt(lit(l)) };
            let df = c.table("t").await.unwrap().filter(p);
            let t = Instant::now();
            match df { Ok(df) => match df.count().await { Ok(c) => { n = c; best = best.min(t.elapsed().as_secs_f64() * 1000.0) } Err(e) => err = Some(e.to_string()) }, Err(e) => err = Some(e.to_string()) }
        }
        println!("{r:?} filter: {}", err.unwrap_or(format!("{best:.0} ms, {n}")));
        let qs = [
            ("join", format!("SELECT count(*) c FROM t JOIN d ON {} = {}", k("t."), k("d."))),
            ("group", format!("SELECT {} v, count(*) c FROM t GROUP BY {}", b(k("")), k(""))),
            ("group2", format!("SELECT {} v, g % 4 h, count(*) c FROM t GROUP BY {}, g % 4", b(k("")), k(""))),
            ("sort", format!("SELECT ts FROM t ORDER BY {}", k(""))),
            ("minmax", format!("SELECT {} lo, {} hi FROM t", b(format!("min({})", k(""))), b(format!("max({})", k(""))))),
            ("minmax_by_g", format!("SELECT g, {} lo, {} hi FROM t GROUP BY g", b(format!("min({})", k(""))), b(format!("max({})", k(""))))),
            ("window", format!("SELECT ts, row_number() OVER (PARTITION BY g ORDER BY {}) r FROM t", k(""))),
            ("minover", format!("SELECT ts, {} r FROM t", b(format!("min({}) OVER (PARTITION BY g)", k(""))))),
            ("distinct", format!("SELECT count(DISTINCT {}) c FROM t", k(""))),
        ];
        for (name, q) in qs {
            match time(&c, &q).await {
                Ok((ms, n, first)) => println!("{r:?} {name}: {ms:.0} ms, {n} rows {first}"),
                Err(e) => println!("{r:?} {name}: FAILS {}", e.lines().next().unwrap_or("").chars().take(160).collect::<String>()),
            }
        }
        // Parquet, one file as snowmock writes it.
        for (what, v) in [("random", vals.clone()), ("ordered_ms", (0..ROWS as i128).map(|i| base + i * 1_000_000).collect::<Vec<_>>())] {
            let a = build(r, &v);
            let s = Arc::new(Schema::new(vec![Field::new("ts", a.data_type().clone(), true)]));
            let batch = RecordBatch::try_new(s.clone(), vec![a]).unwrap();
            let (mut w_ms, mut r_ms, mut size) = (f64::MAX, f64::MAX, 0);
            for _ in 0..3 {
                let t = Instant::now();
                let mut buf = Vec::new();
                let mut w = ArrowWriter::try_new(&mut buf, s.clone(), None).unwrap();
                w.write(&batch).unwrap(); w.close().unwrap();
                w_ms = w_ms.min(t.elapsed().as_secs_f64() * 1000.0);
                size = buf.len();
                let t = Instant::now();
                let got: usize = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(buf)).unwrap().build().unwrap().map(|b| b.unwrap().num_rows()).sum();
                assert_eq!(got, ROWS);
                r_ms = r_ms.min(t.elapsed().as_secs_f64() * 1000.0);
            }
            println!("{r:?} parquet {what}: write {w_ms:.0} ms, read {r_ms:.0} ms, {} KB", size / 1024);
        }
        // The far ends, where the representation has them.
        if r != Ns {
            let far = [253_402_300_799_999_999_999i128, 253_402_300_799_999_999_998, 253_402_300_799_999_999_999, -62_135_596_800_000_000_000, 0, -1];
            let c = ctx(r, &far, &[0; 6], &[253_402_300_799_999_999_999]);
            for (name, q) in [("far order", format!("SELECT ts FROM t ORDER BY {} DESC", k(""))), ("far join", format!("SELECT count(*) FROM t JOIN d ON {} = {}", k("t."), k("d."))), ("far group", format!("SELECT count(*) FROM (SELECT {} FROM t GROUP BY {})", k(""), k("")))] {
                match c.sql(&q).await { Ok(df) => match df.collect().await { Ok(o) => println!("{r:?} {name}\n{}", arrow::util::pretty::pretty_format_batches(&o).unwrap()), Err(e) => println!("{r:?} {name}: FAILS {e}") }, Err(e) => println!("{r:?} {name}: FAILS {e}") }
            }
        }
    }
    // What the engine itself does with the types, without a rule of snowmock.
    println!("== coercions and functions");
    for r in [Ns, Us, Dec, Fsb, S1, S2] {
        let c = ctx(r, &[0, 1], &[1, 2], &[0]);
        for q in ["SELECT * FROM t WHERE ts = '1970-01-01'", "SELECT * FROM t WHERE ts < DATE '9999-12-31'", "SELECT * FROM t WHERE ts = 0", "SELECT ts + 1 FROM t", "SELECT sum(ts) FROM t", "SELECT ts + INTERVAL '1 day' FROM t", "SELECT coalesce(ts, 5) FROM t", "SELECT ts || 'a' FROM t", "SELECT CAST(ts AS VARCHAR) FROM t", "SELECT ts FROM t UNION ALL SELECT 5", "SELECT ts FROM t UNION ALL SELECT TIMESTAMP '2020-01-01'", "SELECT date_trunc('day', ts) FROM t", "SELECT max(ts) FROM t", "SELECT greatest(ts, ts) FROM t", "SELECT lag(ts) OVER (ORDER BY ts) FROM t", "SELECT CAST(ts AS BYTEA) FROM t", "SELECT ts FROM t INTERSECT SELECT ts FROM d", "SELECT array_agg(ts) FROM t", "SELECT CASE WHEN g = 1 THEN ts END FROM t"] {
            let out = match c.sql(q).await { Ok(df) => { let ty = df.schema().field(0).data_type().clone(); match df.collect().await { Ok(_) => format!("ok -> {ty}"), Err(e) => format!("run error: {}", e.to_string().lines().next().unwrap_or("").chars().take(90).collect::<String>()) } }, Err(e) => format!("plan error: {}", e.to_string().lines().next().unwrap_or("").chars().take(90).collect::<String>()) };
            println!("{r:?} | {q} | {out}");
        }
    }
    println!("== NTZ beside LTZ, without a rule of snowmock");
    let c = SessionContext::new();
    let dec = |n: &str| format!("named_struct('{n}', CAST(5 AS DECIMAL(38,0)))");
    let fsb = |w: usize| format!("arrow_cast(x'{}', 'FixedSizeBinary({w})')", "80".repeat(w));
    for (what, a, b) in [
        ("struct ntz/ltz", dec("ntz"), dec("ltz")),
        ("struct ntz/text", dec("ntz"), "named_struct('variant', '5')".to_string()),
        ("struct ntz/ts", dec("ntz"), "arrow_cast(5, 'Timestamp(Nanosecond, None)')".to_string()),
        ("fsb 16/17", fsb(16), fsb(17)),
        ("fsb 16/text", fsb(16), "'5'".to_string()),
        ("fsb 16/number", fsb(16), "5".to_string()),
        ("struct ntz(fsb)/ltz(fsb17)", format!("named_struct('ntz', {})", fsb(16)), format!("named_struct('ltz', {})", fsb(17))),
        ("struct ntz(fsb)/text", format!("named_struct('ntz', {})", fsb(16)), "named_struct('variant', '5')".to_string()),
        ("fsb 16/binary", fsb(16), "x'80'".to_string()),
        ("fsb 16/ts", fsb(16), "arrow_cast(5, 'Timestamp(Nanosecond, None)')".to_string()),
        ("dec/number", "CAST(5 AS DECIMAL(38,0))".to_string(), "5".to_string()),
    ] {
        for q in [format!("SELECT {a} = {b}"), format!("SELECT {a} x UNION ALL SELECT {b}"), format!("SELECT coalesce({a}, {b})"), format!("SELECT CASE WHEN random() < 2 THEN {a} ELSE {b} END"), format!("SELECT greatest({a}, {b})"), format!("SELECT nullif({a}, {b})"), format!("SELECT count(*) FROM (SELECT {a} x) l JOIN (SELECT {b} x) r USING (x)"), format!("SELECT {a} IN (SELECT {b})")] {
            let out = match c.sql(&q).await { Ok(df) => match df.collect().await { Ok(o) => format!("ok: {} = {}", o[0].schema().field(0).data_type(), arrow::util::pretty::pretty_format_batches(&o).unwrap().to_string().lines().nth(3).unwrap_or("").trim()), Err(e) => format!("run error: {}", e.to_string().lines().next().unwrap_or("").chars().take(100).collect::<String>()) }, Err(e) => format!("plan error: {}", e.to_string().lines().next().unwrap_or("").chars().take(100).collect::<String>()) };
            println!("{what} | {} | {out}", &q.replace(&a, "A").replace(&b, "B"));
        }
    }
}
