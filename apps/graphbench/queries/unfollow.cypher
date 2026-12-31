MATCH (:Person {id: $p1})-[f:FOLLOWS]->(:Person {id: $p2}) DELETE f
