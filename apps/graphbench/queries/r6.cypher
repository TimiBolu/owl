MATCH (:Person {id: $p1})-[:FOLLOWS*1..4]->(q) RETURN count(DISTINCT q) AS n
