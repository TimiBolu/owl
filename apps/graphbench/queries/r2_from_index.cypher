MATCH ()-[f:FOLLOWS]->(q) WHERE f.follower = $p1 AND f.at > 0
WITH q, f.at AS at ORDER BY f.follower DESC, f.at DESC LIMIT 10
RETURN q.id AS id, q.name AS name, at
