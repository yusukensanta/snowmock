{# One batch for each day from `begin` to today. A run takes today's batch and,
   for late rows, yesterday's (`lookback` is 1). #}
{{ config(materialized='incremental', incremental_strategy='microbatch', event_time='happened_on',
          begin=env_var('SNOWMOCK_MICRO_BEGIN'), batch_size='day') }}
select id, happened_on from {{ source('raw', 'events') }}
