UNWIND $rows AS row MATCH (p:Person {id: row[0]}) SET p.name = row[1]
