WITH a AS MATERIALIZED (SELECT $1::integer AS id UNION SELECT followed FROM follows WHERE follower = $1)
SELECT count(DISTINCT followed) FROM follows WHERE follower IN (
  SELECT id FROM a UNION SELECT followed FROM follows WHERE follower IN (SELECT id FROM a))
