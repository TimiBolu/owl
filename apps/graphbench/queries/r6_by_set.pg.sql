WITH
  a AS MATERIALIZED (SELECT $1::integer AS id UNION SELECT followed FROM follows WHERE follower = $1),
  b AS MATERIALIZED (SELECT id FROM a UNION SELECT followed FROM follows WHERE follower IN (SELECT id FROM a))
SELECT count(DISTINCT followed) FROM follows WHERE follower IN (
  SELECT id FROM b UNION SELECT followed FROM follows WHERE follower IN (SELECT id FROM b))
