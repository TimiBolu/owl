MATCH (:Person {id: $p1})-[:FOLLOWS]->(a)
WITH collect(a) AS theirs
UNWIND theirs AS a
MATCH (a)-[:FOLLOWS]->(b) WHERE b IN theirs
RETURN count(*) AS n
