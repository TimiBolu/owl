SELECT count(DISTINCT followed) FROM follows WHERE follower IN (
  SELECT ?1 UNION SELECT followed FROM follows WHERE follower = ?1)
