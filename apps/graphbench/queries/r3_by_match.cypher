MATCH (:Person {id: $p1})<-[f:FOLLOWS]-() RETURN count(f) AS n
