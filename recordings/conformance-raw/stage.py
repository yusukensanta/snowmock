"""Writes failing.txt and the explanations for the areas that are in the checkout."""
import os,re
R='/home/user/snowmock/'
G={
'dual-without-a-database':('in a session without a current database, `SELECT 1 FROM DUAL` is refused with `090105`. Snowflake runs it.',['select.dual_and_no_from']),
'functions-and-clauses-missing':('`PARSE_XML` is unknown, `COLLATE` is refused (#761), and so are `ALTER TABLE … SWAP WITH` and `SAMPLE` behind a `VALUES` list without parentheses around it (`001003`).',['semi_structured.parse_xml','strings.collate','ddl.swap','sampling.sizes']),
'lengths-of-table-functions':('the text columns of `FLATTEN` (`KEY`, `PATH`) and of `SPLIT_TO_TABLE` (`VALUE`) are `VARCHAR(16777216)`, on Snowflake `VARCHAR(134217728)`. The values are the same.',['semi_structured.flatten','semi_structured.flatten_path_recursive','strings.split_to_table']),
'missing-objects':("`002003` for a table or view that doesn't exist has the SQLSTATE `02000` in `DROP`, and `42S02` on Snowflake; for a sequence, a schema, a stage or a function both say `02000`. `USE DATABASE` and `USE SCHEMA` of a missing one fail with `002003`, on Snowflake with `002043`.",['ddl.create_table','ddl.drop_missing','session.use_missing']),
'refused-with-another-code':(None,['sets.column_count','select.order_by_position_out_of_range','subqueries.two_columns','aggregates.nested_refused','windows.in_where_refused','strings.wrong_argument_count']),
'reserved-column-names':('`CREATE TABLE t (select INT)` makes the table. Snowflake refuses the reserved word with `001003`.',['ddl.reserved_and_unknown_type']),
'skew-and-kurtosis':('`SKEW` and `KURTOSIS` differ here from about the 12th digit on, as Snowflake computes them in steps of its own. For other values the difference can start earlier ([aggregates](internals/aggregates.md)).',['aggregates.skew_kurtosis']),
'status-of-create-procedure':('`CREATE PROCEDURE` says `Procedure P1 successfully created.`, and Snowflake `Function P1 successfully created.`',['scripting.procedure']),
'system-typeof':("`SYSTEM$TYPEOF` of a number doesn't say how it is stored (`[SB1]`), and its result is a `VARCHAR(16777216)` instead of a `VARCHAR(134217728)` ([functions](internals/functions.md)).",['functions.system_typeof']),
'types-in-a-recursive-query':('a column that the recursive branch takes from a table has the type `NUMBER(38,0)`. Snowflake keeps the type that both branches have, here `NUMBER(1,0)` (#1594). The values are the same.',['ctes.recursive_tree']),
'types-of-session-variables':('a variable set to a whole number is `NUMBER(38,0)` in a query that also computes something or has a `FROM`, as in `SELECT $v, $v + 1`. Snowflake gives it the digits of the value, `NUMBER(1,0)` for 5; `SELECT $v` alone does so here too.',['session.set_variable']),
'using-over-a-list-of-values':("`JOIN … USING` and `NATURAL JOIN` between two `VALUES` lists with column aliases join them. Snowflake doesn't find the aliases and fails with `002004`, or `001080` for `SELECT *` over a `NATURAL JOIN`. Over tables both work the same.",['joins.natural','joins.using']),
}
REFUSED=[('sets.column_count','branches of a `UNION` with different numbers of columns (`001789`)'),
('select.order_by_position_out_of_range','an `ORDER BY` position past the last column (`002024`)'),
('subqueries.two_columns','a subquery with two columns where one value is needed (`002096`, `001044`)'),
('aggregates.nested_refused','an aggregate inside an aggregate (`002082`) or in `WHERE` (`002035`)'),
('windows.in_where_refused','a window function in `WHERE` (`002063`)'),
('strings.wrong_argument_count','a function with too few or too many arguments (`000938`, `000939`)')]
areas={f[:-4] for f in os.listdir(R+'clients/conformance/cases/core')}
here=lambda ids:[i for i in ids if i.split('.')[0] in areas]
fail='';text=''
for g,(why,ids) in sorted(G.items()):
    ids=sorted(here(ids))
    if not ids: continue
    if why is None: why='Snowflake refuses the statement with an error of its own, and snowmock with `SNOWMOCK-0001`: '+'; '.join(t for i,t in REFUSED if i in ids)+'.'
    fail+=f'\n== {g}\n'+''.join(i+'\n' for i in ids); text+=f'- **{g}**: {why}\n'
p=R+'clients/conformance/failing.txt'; t=open(p).read(); i=t.index('\n== '); open(p,'w').write(t[:i]+fail)
p=R+'docs/compatibility.md'; t=open(p).read()
a=t.index('- **',t.index('## Conformance cases that fail')); b=t.index('## Findings from recordings'); open(p,'w').write(t[:a]+text+'\n'+t[b:])
