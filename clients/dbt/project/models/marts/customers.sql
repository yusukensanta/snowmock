{{ config(materialized='table', transient=false, cluster_by=['customer'], tags=['x']) }}
with e as (select * from {{ ref('eph') }}), t as (select * from {{ ref('totals') }})
select t.customer, t.orders, e.last_order, {{ dbt.dateadd('day', 1, 'e.last_order') }} as next_day,
  {{ dbt.datediff('e.last_order', dbt.current_timestamp(), 'day') }} as age, md5(t.customer) as key,
  {{ dbt.concat(["t.customer", "'-'", "t.orders"]) }} as label, cast(1 as {{ dbt.type_string() }}) as one
from t join e on e.customer = t.customer
