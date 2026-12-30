MATCH (p:Person {id: $p1}) RETURN COUNT { (p)<-[:FOLLOWS]-() } AS n
