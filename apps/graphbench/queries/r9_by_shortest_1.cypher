MATCH path = SHORTEST 1 (a:Person {id: $p1})-[:FOLLOWS]->{1,6}(b:Person {id: $p2})
RETURN length(path) AS steps
