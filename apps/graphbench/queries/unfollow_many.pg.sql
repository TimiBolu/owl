DELETE FROM follows f
USING unnest($1::integer[], $2::integer[]) AS gone (follower, followed)
WHERE f.follower = gone.follower AND f.followed = gone.followed
