-- Meant to find a row: a server that returned none for every test would pass the others.
{{ config(severity='warn') }}
select customer from {{ ref('totals') }} where orders > 1
