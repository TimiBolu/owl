UNWIND $rows AS row
MATCH (:Person {id: row[0]})-[f:FOLLOWS]->(:Person {id: row[1]}) DELETE f
