WITH
  a AS (SELECT followed AS id FROM follows WHERE follower = ?1),
  b AS (SELECT DISTINCT f.followed AS id FROM a JOIN follows f ON f.follower = a.id),
  c AS (SELECT DISTINCT f.followed AS id FROM b JOIN follows f ON f.follower = b.id)
SELECT count(*) FROM (SELECT id FROM a UNION SELECT id FROM b UNION SELECT id FROM c) reached
