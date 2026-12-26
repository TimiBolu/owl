-- PostgreSQL's way of asking what the .sql file beside this one asks.
SELECT u.id,
  (SELECT COALESCE(json_agg(x.o), '[]'::json) FROM (
     SELECT json_build_object('id', p.id, 'salary', p.salary) AS o
     FROM people p WHERE p.unit = u.id ORDER BY p.salary DESC, p.id LIMIT 3) x) AS top
FROM units u ORDER BY u.id
