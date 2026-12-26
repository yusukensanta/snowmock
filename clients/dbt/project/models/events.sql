{{ config(materialized='incremental', unique_key='id') }}
select id, customer, amount, ordered_on from {{ ref('stg_orders') }}
{% if is_incremental() %} where ordered_on >= (select max(ordered_on) from {{ this }}) {% endif %}
