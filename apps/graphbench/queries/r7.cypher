MATCH (:Person {id: $p1})-[:FOLLOWS]->()-[:FOLLOWS]->(q)
RETURN q.id AS followed, count(*) AS by ORDER BY by DESC, followed LIMIT 10
