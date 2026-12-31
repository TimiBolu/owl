INSERT INTO follows (follower, followed, at)
SELECT * FROM unnest($1::integer[], $2::integer[], $3::bigint[])
