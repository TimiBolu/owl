WITH mine AS MATERIALIZED (SELECT followed FROM follows WHERE follower = ?1)
SELECT count(*) FROM follows
WHERE follower IN (SELECT followed FROM mine) AND followed IN (SELECT followed FROM mine)
