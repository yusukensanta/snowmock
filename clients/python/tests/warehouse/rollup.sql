-- Queries in the style of TPC-DS over the same tables, written for this test.
;;
SELECT r.r_name, n.n_name, SUM(o.o_totalprice) total, COUNT(*) cnt, GROUPING(r.r_name) gr, GROUPING(n.n_name) gn FROM orders o JOIN customer c ON c.c_custkey=o.o_custkey JOIN nation n ON n.n_nationkey=c.c_nationkey JOIN region r ON r.r_regionkey=n.n_regionkey WHERE r.r_name IN ('ASIA','EUROPE') GROUP BY ROLLUP(r.r_name, n.n_name) ORDER BY gr, gn, r.r_name, n.n_name LIMIT 12
;;
SELECT l_returnflag, l_linestatus, SUM(l_quantity) q, AVG(l_discount) d, GROUPING(l_returnflag, l_linestatus) g FROM lineitem GROUP BY CUBE(l_returnflag, l_linestatus) ORDER BY g, l_returnflag NULLS LAST, l_linestatus NULLS LAST
;;
WITH m AS (SELECT DATE_TRUNC('month', o_orderdate) mon, SUM(o_totalprice) rev FROM orders GROUP BY 1) SELECT mon, rev, SUM(rev) OVER (ORDER BY mon ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) r3, AVG(rev) OVER (ORDER BY mon ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) centered, SUM(rev) OVER (PARTITION BY YEAR(mon) ORDER BY mon) ytd, MAX(rev) OVER (ORDER BY mon ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) prior_max FROM m ORDER BY mon LIMIT 12
;;
SELECT o_orderkey, o_orderdate, o_totalprice, SUM(o_totalprice) OVER (ORDER BY o_orderdate RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) running, COUNT(*) OVER (ORDER BY o_orderdate) c, FIRST_VALUE(o_totalprice) OVER (PARTITION BY o_orderstatus ORDER BY o_orderdate, o_orderkey) fv, LAST_VALUE(o_totalprice) OVER (PARTITION BY o_orderstatus ORDER BY o_orderdate, o_orderkey) lv FROM orders WHERE o_orderdate < '1992-02-01' ORDER BY o_orderdate, o_orderkey LIMIT 12
;;
SELECT n.n_name, p.p_brand, SUM(l.l_extendedprice*(1-l.l_discount)) rev, RANK() OVER (PARTITION BY n.n_name ORDER BY SUM(l.l_extendedprice*(1-l.l_discount)) DESC) rk, SUM(SUM(l.l_extendedprice*(1-l.l_discount))) OVER (PARTITION BY n.n_name) nat FROM lineitem l JOIN supplier s ON s.s_suppkey=l.l_suppkey JOIN nation n ON n.n_nationkey=s.s_nationkey JOIN part p ON p.p_partkey=l.l_partkey GROUP BY n.n_name, p.p_brand QUALIFY rk<=2 ORDER BY n.n_name, rk, p.p_brand LIMIT 12
;;
SELECT c_custkey FROM customer c JOIN orders o ON o.o_custkey=c.c_custkey WHERE o_orderdate BETWEEN '1993-01-01' AND '1993-03-31' INTERSECT SELECT o_custkey FROM orders WHERE o_orderdate BETWEEN '1994-01-01' AND '1994-03-31' EXCEPT SELECT o_custkey FROM orders WHERE o_orderdate BETWEEN '1995-01-01' AND '1995-03-31' ORDER BY 1 LIMIT 12
;;
WITH a AS (SELECT o_custkey k, SUM(o_totalprice) v FROM orders WHERE YEAR(o_orderdate)=1996 GROUP BY 1), b AS (SELECT o_custkey k, SUM(o_totalprice) v FROM orders WHERE YEAR(o_orderdate)=1997 GROUP BY 1) SELECT COALESCE(a.k,b.k) k, a.v y96, b.v y97, CASE WHEN a.v IS NULL THEN 'new' WHEN b.v IS NULL THEN 'lost' WHEN b.v > a.v THEN 'up' ELSE 'down' END st FROM a FULL JOIN b ON a.k=b.k ORDER BY k LIMIT 12
;;
WITH y AS (SELECT c_mktsegment seg, YEAR(o_orderdate) yr, SUM(o_totalprice) v, COUNT(*) n FROM orders JOIN customer ON c_custkey=o_custkey GROUP BY 1,2) SELECT cur.seg, cur.yr, cur.v, prev.v pv, ROUND((cur.v-prev.v)/prev.v*100, 2) growth, cur.v/cur.n avg_order FROM y cur LEFT JOIN y prev ON prev.seg=cur.seg AND prev.yr=cur.yr-1 ORDER BY cur.seg, cur.yr LIMIT 12
;;
SELECT bucket, COUNT(*) n, SUM(o_totalprice) total, RATIO_TO_REPORT(SUM(o_totalprice)) OVER () share, PERCENT_RANK() OVER (ORDER BY SUM(o_totalprice)) pr, CUME_DIST() OVER (ORDER BY COUNT(*)) cd FROM (SELECT o_totalprice, CASE WHEN o_totalprice < 50000 THEN 'a:small' WHEN o_totalprice < 150000 THEN 'b:medium' WHEN o_totalprice < 300000 THEN 'c:large' ELSE 'd:huge' END bucket FROM orders) GROUP BY bucket ORDER BY bucket
;;
WITH ch AS (SELECT 'air' channel, l_orderkey k, l_extendedprice v FROM lineitem WHERE l_shipmode IN ('AIR','REG AIR') UNION ALL SELECT 'ground', l_orderkey, l_extendedprice FROM lineitem WHERE l_shipmode IN ('TRUCK','RAIL') UNION ALL SELECT 'sea', l_orderkey, l_extendedprice FROM lineitem WHERE l_shipmode='SHIP'), t AS (SELECT channel, SUM(v) v, COUNT(DISTINCT k) orders FROM ch GROUP BY channel) SELECT channel, v, orders, v / (SELECT SUM(v) FROM t) frac, (SELECT MAX(v) FROM t) - v gap FROM t ORDER BY channel
;;
WITH s AS (SELECT s_suppkey, s_name, s_nationkey, SUM(l_quantity) q FROM supplier JOIN lineitem ON l_suppkey=s_suppkey GROUP BY 1,2,3) SELECT a.s_name, a.q, b.s_name other, b.q oq FROM s a JOIN s b ON a.s_nationkey % 5 = b.s_nationkey % 5 AND a.s_suppkey < b.s_suppkey WHERE a.q > (SELECT AVG(q) FROM s) ORDER BY a.s_name, b.s_name LIMIT 12
;;
SELECT p_type, p_size, COUNT(*) n, MEDIAN(p_retailprice) med, PERCENTILE_CONT(0.9) WITHIN GROUP (ORDER BY p_retailprice) p90, STDDEV(p_retailprice) sd, LISTAGG(p_brand, ',') WITHIN GROUP (ORDER BY p_brand, p_partkey) brands FROM part WHERE p_size <= 3 GROUP BY p_type, p_size ORDER BY p_type, p_size LIMIT 12
;;
SELECT n_name, yr, rev, LAG(rev) OVER (PARTITION BY n_name ORDER BY yr) prev, rev - LAG(rev, 1, 0) OVER (PARTITION BY n_name ORDER BY yr) delta, NTILE(4) OVER (ORDER BY rev, n_name, yr) q, DENSE_RANK() OVER (ORDER BY rev DESC) dr FROM (SELECT n_name, YEAR(l_shipdate) yr, SUM(l_extendedprice) rev FROM lineitem JOIN supplier ON s_suppkey=l_suppkey JOIN nation ON n_nationkey=s_nationkey GROUP BY ALL) ORDER BY n_name, yr LIMIT 12
;;
SELECT COALESCE(r_name,'ALL') region, COALESCE(o_orderpriority,'ALL') prio, COUNT(*) n, COUNT(DISTINCT o_custkey) custs, SUM(IFF(o_orderstatus='F',1,0)) f, COUNT_IF(o_totalprice>200000) big FROM orders JOIN customer ON c_custkey=o_custkey JOIN nation ON n_nationkey=c_nationkey JOIN region ON r_regionkey=n_regionkey GROUP BY GROUPING SETS ((r_name), (o_orderpriority), ()) ORDER BY region, prio
;;
WITH hi AS (SELECT l_partkey pk, SUM(l_quantity) q FROM lineitem GROUP BY 1) SELECT p_partkey, p_name, q FROM part JOIN hi ON pk=p_partkey WHERE q > (SELECT 1.2*AVG(q) FROM hi) AND EXISTS (SELECT 1 FROM partsupp WHERE ps_partkey=p_partkey AND ps_availqty>5000) AND p_partkey NOT IN (SELECT ps_partkey FROM partsupp WHERE ps_supplycost<20) ORDER BY q DESC, p_partkey LIMIT 12
;;
SELECT DATEADD(month, i, '1995-01-01'::DATE) mon, COALESCE(v.n,0) n, COALESCE(v.t,0) t, SUM(COALESCE(v.t,0)) OVER (ORDER BY i) cum FROM (SELECT ROW_NUMBER() OVER (ORDER BY SEQ4())-1 i FROM TABLE(GENERATOR(ROWCOUNT=>8))) g LEFT JOIN (SELECT DATE_TRUNC(month, o_orderdate) m, COUNT(*) n, SUM(o_totalprice) t FROM orders WHERE o_orderpriority='1-URGENT' GROUP BY 1) v ON v.m = DATEADD(month, g.i, '1995-01-01'::DATE) ORDER BY mon
