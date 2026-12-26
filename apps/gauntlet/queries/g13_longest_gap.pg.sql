-- PostgreSQL's way of asking what the .sql file beside this one asks.
WITH paired AS (
  SELECT e.person,
    EXTRACT(EPOCH FROM (e.at)::timestamptz) - EXTRACT(EPOCH FROM (LAG(e.at) OVER w)::timestamptz) AS gap,
    LEAD(e.kind) OVER w AS after
  FROM events e WINDOW w AS (PARTITION BY e.person ORDER BY e.at, e.id))
SELECT person, MAX(gap) AS longest, SUM((after = 'deploy')::int) AS deploys_next
FROM paired WHERE gap IS NOT NULL
GROUP BY person ORDER BY longest DESC, person ASC LIMIT 20
