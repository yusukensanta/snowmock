{{ config(materialized='ephemeral') }}
select customer, max(ordered_on) as last_order from {{ ref('stg_orders') }} group by 1
