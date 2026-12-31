WITH RECURSIVE reached(id, depth) AS (
  SELECT followed, 1 FROM follows WHERE follower = ?1
  UNION
  SELECT f.followed, r.depth + 1 FROM reached r JOIN follows f ON f.follower = r.id WHERE r.depth < 6)
SELECT depth FROM reached WHERE id = ?2 LIMIT 1
