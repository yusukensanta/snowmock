{{ config(materialized='view', secure=true, post_hook="insert into {{ target.schema }}.hooklog select '{{ this.name }}'", pre_hook="create table if not exists {{ target.schema }}.hooklog (n varchar)") }}
select * from {{ ref('stg_orders') }}
