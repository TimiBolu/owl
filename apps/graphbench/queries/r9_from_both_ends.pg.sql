WITH RECURSIVE ahead(id, depth) AS (
  SELECT $1::integer, 0
  UNION
  SELECT f.followed, a.depth + 1 FROM ahead a JOIN follows f ON f.follower = a.id WHERE a.depth < 3),
behind(id, depth) AS (
  SELECT $2::integer, 0
  UNION
  SELECT f.follower, b.depth + 1 FROM behind b JOIN follows f ON f.followed = b.id WHERE b.depth < 3)
SELECT a.depth + b.depth AS steps FROM ahead a JOIN behind b USING (id) ORDER BY steps LIMIT 1
