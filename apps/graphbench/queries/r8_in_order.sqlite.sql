-- CROSS JOIN is taken in the order written, which SQLite otherwise gets wrong here.
SELECT count(*)
FROM follows mine
CROSS JOIN follows theirs ON theirs.follower = mine.followed
CROSS JOIN follows both_follow ON both_follow.follower = ?1 AND both_follow.followed = theirs.followed
WHERE mine.follower = ?1
