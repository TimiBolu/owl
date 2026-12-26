-- PostgreSQL's way of asking what the .sql file beside this one asks.
SELECT substr(t.opened, 1, 7) AS month,
  COUNT(*) AS opened,
  SUM((t.closed IS NOT NULL)::int) AS closed,
  SUM((t.assignee IS NULL)::int) AS unowned,
  SUM((EXISTS (SELECT 1 FROM tasks_labels l WHERE l.parent = t.id AND l.value = 'urgent'))::int) AS urgent,
  SUM(t.points) AS points
FROM tasks t GROUP BY month ORDER BY month
