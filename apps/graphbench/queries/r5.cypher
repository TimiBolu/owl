MATCH (:Person {id: $p1})-[:FOLLOWS*1..3]->(q) RETURN count(DISTINCT q) AS n
