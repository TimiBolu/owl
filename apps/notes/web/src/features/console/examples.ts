/** Queries to try in the console. The last two are there to be refused. */
export const EXAMPLES = [
  "notes.where { .words > 25 }.sort { .words desc }.select { title, words, author: .author.name }",
  "notebooks.select { name, below: .walk(.children).name }",
  "users.select { name, tags: .written.tags.distinct().count() }.sort { .tags desc }",
  "notes.group_by { author: .author.name }.select { author, n: count(), words: sum(.words) }",
  "notes.where { .wrds > 10 }",
  'notes.where { .id == "n01" }.delete()',
] as const;
