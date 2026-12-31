SELECT p.id, p.name, f.at
FROM follows f JOIN people p ON p.id = f.followed
WHERE f.follower = ?1 ORDER BY f.at DESC LIMIT 10
