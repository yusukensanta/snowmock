select id, customer, amount, ordered_at::date as ordered_on from {{ ref('raw_orders') }}
