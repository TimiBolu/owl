UNWIND $rows AS row
MATCH (a:Person {id: row[0]}), (b:Person {id: row[1]})
MERGE (a)-[f:FOLLOWS]->(b) ON CREATE SET f.follower = row[0], f.at = row[2]
