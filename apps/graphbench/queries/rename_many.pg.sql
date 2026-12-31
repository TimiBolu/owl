UPDATE people p SET name = new.name
FROM unnest($1::integer[], $2::text[]) AS new (id, name)
WHERE p.id = new.id
