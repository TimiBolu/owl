SELECT count(*)
FROM follows mine
JOIN follows theirs ON theirs.follower = mine.followed
JOIN follows both_follow ON both_follow.follower = $1 AND both_follow.followed = theirs.followed
WHERE mine.follower = $1
