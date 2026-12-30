MATCH (a:Person {id: $p1}), (b:Person {id: $p2})
MATCH path = shortestPath((a)-[:FOLLOWS*..6]->(b))
RETURN length(path) AS steps
