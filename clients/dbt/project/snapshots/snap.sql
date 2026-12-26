{% snapshot orders_snapshot %}
{{ config(target_schema='SNAP', unique_key='id', strategy='check', check_cols=['amount']) }}
select * from {{ ref('raw_orders') }}
{% endsnapshot %}
