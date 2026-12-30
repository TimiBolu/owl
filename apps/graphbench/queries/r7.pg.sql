SELECT theirs.followed, count(*) AS by
FROM follows mine JOIN follows theirs ON theirs.follower = mine.followed
WHERE mine.follower = $1
GROUP BY theirs.followed ORDER BY by DESC, theirs.followed LIMIT 10
