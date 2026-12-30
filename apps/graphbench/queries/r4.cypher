MATCH (:Person {id: $p1})-[:FOLLOWS*1..2]->(q) RETURN count(DISTINCT q) AS n
