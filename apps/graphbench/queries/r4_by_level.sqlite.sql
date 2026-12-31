WITH
  a AS (SELECT followed AS id FROM follows WHERE follower = ?1),
  b AS (SELECT DISTINCT f.followed AS id FROM a JOIN follows f ON f.follower = a.id)
SELECT count(*) FROM (SELECT id FROM a UNION SELECT id FROM b) reached
