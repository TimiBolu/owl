MATCH (:Person {id: $p1})-[:FOLLOWS]->(a)
WITH collect(a) AS first
CALL (first) {
  UNWIND first AS a RETURN a AS q
  UNION
  UNWIND first AS a MATCH (a)-[:FOLLOWS]->(b) RETURN b AS q
}
RETURN count(q) AS n
