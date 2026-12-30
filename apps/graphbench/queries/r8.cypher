MATCH (p:Person {id: $p1})-[:FOLLOWS]->(a)-[:FOLLOWS]->(b)<-[:FOLLOWS]-(p)
RETURN count(*) AS n
