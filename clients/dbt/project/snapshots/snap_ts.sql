{% snapshot orders_snapshot_ts %}
{{ config(target_schema='SNAP', unique_key='id', strategy='timestamp', updated_at='ordered_at') }}
select * from {{ ref('raw_orders') }}
{% endsnapshot %}
