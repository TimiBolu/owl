MATCH (:Person {id: $p1})-[:FOLLOWS]->()-[:FOLLOWS]->(q)
WITH q, count(*) AS by
RETURN q.id AS followed, by ORDER BY by DESC, followed LIMIT 10
