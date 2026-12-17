// The "Learn a concept" lessons. Each takes one idea of OQL, gives the visitor a small
// database to try it on, and asks them to write a line or two. The page runs the engine in the
// visitor's tab (src/lib/lessonEngine.ts), so every answer shown is the engine's own.
//
// Prose is plain text with `code` and **bold** marked inline; a blank line starts a paragraph.
// `npm run lessons` runs every starter and solution on the real engine and checks the goals, so
// a lesson that stops being true is found before it is published.

export type Goal = {
  /**
   * The values the last statement must give, one row after another and in the order its fields
   * were selected. Names of fields do not matter, so the visitor can call them what they like.
   */
  cells: unknown[][];
  /** Whether the rows must come in this order. Otherwise any order will do. */
  ordered?: boolean;
};

export type Step = {
  title: string;
  /** What to read before trying it. */
  say: string;
  /** What to do, in a sentence. Left out when there is only something to read and run. */
  task?: string;
  /** What is in the editor to begin with. */
  code: string;
  /** What the last statement must give. A step with none is done by running it. */
  goal?: Goal;
  hint?: string;
  /** One way to do it. Checked against the goal by `npm run lessons`. */
  solution: string;
  /** OQL run, after the lesson's own, to give this step more to work on. */
  setup?: string;
};

export type Lesson = {
  slug: string;
  title: string;
  /** What the index says about it. */
  blurb: string;
  /** The idea, in one line. */
  idea: string;
  minutes: number;
  /** Run before every step: a database to work on. */
  setup: string;
  steps: Step[];
  /** How the same thing is written in SQL, for those who know it. */
  sql?: { says: string; code: string };
  /** What to read next. */
  next?: string;
};

const PEOPLE_ONLY = `
schema people {
  id: String,
  name: String,
  city: String
}

people.insert [
  { id: "p1", name: "Ada", city: "Lagos" },
  { id: "p2", name: "Ben", city: "Accra" },
  { id: "p3", name: "Chi", city: "Lagos" },
  { id: "p4", name: "Dayo", city: "Abuja" }
]
`;

const PEOPLE = PEOPLE_ONLY + `
schema orders {
  id: String,
  buyer: Ref(people) as orders,
  total: Integer,
  status: String,
  placed: DateTime
}

orders.insert [
  { id: "o1", buyer: "p1", total: 120, status: "paid", placed: "2026-01-05T00:00:00Z" },
  { id: "o2", buyer: "p1", total: 40, status: "paid", placed: "2026-02-10T00:00:00Z" },
  { id: "o3", buyer: "p2", total: 75, status: "refunded", placed: "2026-01-20T00:00:00Z" },
  { id: "o4", buyer: "p3", total: 200, status: "paid", placed: "2026-03-01T00:00:00Z" },
  { id: "o5", buyer: "p1", total: 15, status: "pending", placed: "2026-03-15T00:00:00Z" }
]
`;

export const LESSONS: Lesson[] = [
  {
    slug: "follow-a-link-both-ways",
    title: "Follow a link both ways",
    blurb: "Describe your data, link two collections with a reference, then follow the link forward with a dot and backward by naming it.",
    idea: "`Ref` points one way. `as` names the way back.",
    minutes: 9,
    setup: "",
    steps: [
      {
        title: "Describe a collection",
        say: `Everything starts with a **schema**. It names a collection and says which fields each row has, and their types. Rows are then added with \`insert\`, and a query reads them back.

This database is empty. Run the editor and it creates \`people\`, adds Ada, and shows her.`,
        task: "Add Ben, from Accra, as a second person, then run it.",
        code: `schema people {
  id: String,
  name: String,
  city: String
}

people.insert [
  { id: "p1", name: "Ada", city: "Lagos" }
]

people.select { id, name, city }`,
        goal: { cells: [["p1", "Ada", "Lagos"], ["p2", "Ben", "Accra"]] },
        hint: "Add another `{ ... }` inside `insert [ ]`, with a comma after the one before it.",
        solution: `schema people {
  id: String,
  name: String,
  city: String
}

people.insert [
  { id: "p1", name: "Ada", city: "Lagos" },
  { id: "p2", name: "Ben", city: "Accra" }
]

people.select { id, name, city }`,
      },
      {
        title: "Point at another collection",
        say: `A second collection can point at the first. An order's \`buyer\` is not text: it is declared \`Ref(people)\`, a link to a row of \`people\`. When you insert an order, you give the id of the person it points at, \`"p1"\`.

Then a dot follows the link: \`.buyer.name\` is "the name of this order's buyer". There is no join to write.`,
        task: "Add a second order, o2, for Ada (p1) of 40, then run it.",
        setup: PEOPLE_ONLY,
        code: `schema orders {
  id: String,
  buyer: Ref(people),
  total: Integer
}

orders.insert [
  { id: "o1", buyer: "p1", total: 120 }
]

orders.select { id, total, who: .buyer.name }`,
        goal: { cells: [["o1", 120, "Ada"], ["o2", 40, "Ada"]] },
        hint: 'A second line in the list: `{ id: "o2", buyer: "p1", total: 40 }`.',
        solution: `schema orders {
  id: String,
  buyer: Ref(people),
  total: Integer
}

orders.insert [
  { id: "o1", buyer: "p1", total: 120 },
  { id: "o2", buyer: "p1", total: 40 }
]

orders.select { id, total, who: .buyer.name }`,
      },
      {
        title: "Now the other way",
        say: `Following a link forward is the easy half. The harder question is the other way: **which orders point at this person?**

The database already knows, because \`buyer\` is stored on every order. What a person row needs is a *name* for "the orders that point at me". Look at the \`orders\` schema above, which now has one:

\`buyer: Ref(people) as orders\`

Read it as "an order's buyer is a person, and from that person the orders are called \`orders\`". So on a person, \`.orders\` is their orders.`,
        task: "Show each person's name and how many orders they have. Dayo has none.",
        setup: PEOPLE,
        code: `people.select { name }`,
        goal: { cells: [["Ada", 3], ["Ben", 1], ["Chi", 1], ["Dayo", 0]] },
        hint: "`.orders` is a collection of the person's orders. `.count()` counts it.",
        solution: `people.select { name, orders: .orders.count() }`,
      },
      {
        title: "Ask more of the way back",
        say: `What comes back from \`.orders\` is a collection, so everything you can do to a collection works on it: \`where\`, \`sort\`, \`.total.sum()\`.

This is what a \`LEFT JOIN ... GROUP BY\` does in SQL. Here a person with no orders simply has an empty collection, so Dayo is not lost.`,
        task: "Show each person's name and the total of their **paid** orders only.",
        setup: PEOPLE,
        code: `people.select { name, spent: .orders.total.sum() }`,
        goal: { cells: [["Ada", 160], ["Ben", 0], ["Chi", 200], ["Dayo", 0]] },
        hint: 'Filter the orders first: `.orders.where { .status == "paid" }`.',
        solution: `people.select { name, spent: .orders.where { .status == "paid" }.total.sum() }`,
      },
      {
        title: "When `as` is not optional",
        say: `If you leave \`as\` out, the way back is named after the collection that holds the \`Ref\`, so \`buyer: Ref(people)\` alone would also give \`.orders\`.

It matters when **two references go from one collection to the same target**. A ticket is opened by one person and assigned to another:

\`opened_by: Ref(people) as opened\`
\`assigned_to: Ref(people) as assigned\`

Both would want to be called \`tickets\` on a person. \`as\` gives each its own name.`,
        task: "For Ben, show how many tickets he opened and how many are assigned to him.",
        setup: PEOPLE + `
schema tickets {
  id: String,
  title: String,
  opened_by: Ref(people) as opened,
  assigned_to: Ref(people) as assigned
}
tickets.insert [
  { id: "t1", title: "Login fails", opened_by: "p2", assigned_to: "p1" },
  { id: "t2", title: "Slow search", opened_by: "p2", assigned_to: "p3" },
  { id: "t3", title: "Typo on home", opened_by: "p1", assigned_to: "p2" }
]`,
        code: `people.where { .name == "Ben" }.select { name }`,
        goal: { cells: [["Ben", 2, 1]] },
        hint: "`.opened` and `.assigned` are two different collections on the same person.",
        solution: `people.where { .name == "Ben" }.select { name, opened: .opened.count(), assigned: .assigned.count() }`,
      },
    ],
    sql: {
      says: "The same question in SQL, where each direction is a join written out by hand:",
      code: `SELECT p.name, COUNT(o.id) AS orders
FROM people p
LEFT JOIN orders o ON o.buyer = p.id
GROUP BY p.id, p.name;`,
    },
    next: "give-rows-their-own-methods",
  },

  {
    slug: "give-rows-their-own-methods",
    title: "Give rows their own methods",
    blurb: "Write a rule once as a function on a row, then call it by name on any row, like a field that is worked out.",
    idea: "A function that takes a row can be called as `.name()` on that row.",
    minutes: 6,
    setup: PEOPLE,
    steps: [
      {
        title: "A rule you keep repeating",
        say: `"A big order is one of 100 or more" is a rule. Written inline it works, but it is copied into every query that needs it, and the copies drift apart.`,
        task: "Run it. Then change the limit to 50 and see which rows come back.",
        code: `orders.where { .total >= 100 }.select { id, total }`,
        solution: `orders.where { .total >= 50 }.select { id, total }`,
      },
      {
        title: "Say it once, as a function",
        say: `A function whose first parameter is a row is a **method** of that row. Declare it with the collection as the type:

\`fn big(o: orders) { o.total >= 100 }\`

Now any order can be asked \`.big()\`. It reads like a field, and the rule lives in one place.`,
        task: "Run it, and see `.big()` used inside `where`.",
        code: `fn big(o: orders) { o.total >= 100 }

orders.where { .big() }.select { id, total }`,
        solution: `fn big(o: orders) { o.total >= 100 }

orders.where { .big() }.select { id, total }`,
      },
      {
        title: "A function can follow links",
        say: `The body of a function can use everything a query can, including the way back from the last lesson. A function on a person can look at their orders:

\`fn spent(p: people) { p.orders.where { .status == "paid" }.total.sum() }\``,
        task: "Use `.spent()` to list each person's name and what they spent, biggest first.",
        code: `fn spent(p: people) { p.orders.where { .status == "paid" }.total.sum() }

people.select { name }`,
        goal: {
          cells: [["Chi", 200], ["Ada", 160], ["Ben", 0], ["Dayo", 0]],
          ordered: true,
        },
        hint: "Call it in `select` as `spent: .spent()`, then add `.sort { .spent.desc }` after the select.",
        solution: `fn spent(p: people) { p.orders.where { .status == "paid" }.total.sum() }

people.select { name, spent: .spent() }.sort { .spent.desc }`,
      },
      {
        title: "Use it anywhere the row is",
        say: `Because \`.spent()\` is a method of a person, it works in \`where\`, \`sort\` and \`select\` alike. Nobody has to remember the formula, and changing the rule changes it everywhere.`,
        task: "List the names of people who have spent more than 100.",
        code: `fn spent(p: people) { p.orders.where { .status == "paid" }.total.sum() }

people.select { name }`,
        goal: { cells: [["Ada"], ["Chi"]] },
        hint: "`where { .spent() > 100 }`, then select the name.",
        solution: `fn spent(p: people) { p.orders.where { .status == "paid" }.total.sum() }

people.where { .spent() > 100 }.select { name }`,
      },
    ],
    sql: {
      says: "SQL would use a view, or a join and a CASE copied into each query:",
      code: `CREATE VIEW people_spent AS
SELECT p.id, p.name,
       COALESCE(SUM(o.total) FILTER (WHERE o.status = 'paid'), 0) AS spent
FROM people p LEFT JOIN orders o ON o.buyer = p.id
GROUP BY p.id, p.name;`,
    },
    next: "name-the-pieces",
  },

  {
    slug: "name-the-pieces",
    title: "Name the pieces of a query",
    blurb: "Give the middle of a query a name and use it twice, the way you would in a sentence. No CTE needed.",
    idea: "Inside a block, `name = expression` is a local you can use in the lines below.",
    minutes: 6,
    setup: PEOPLE,
    steps: [
      {
        title: "The same expression, twice",
        say: `This query needs a person's paid orders three times: to count them, to total them, and to leave out people who have none. Written out, the expression is repeated.`,
        task: "Run it. Notice how much of it is the same text.",
        code: `people
  .where { .orders.where { .status == "paid" }.exists() }
  .select {
    name,
    paid_orders: .orders.where { .status == "paid" }.count(),
    spent: .orders.where { .status == "paid" }.total.sum()
  }`,
        solution: `people
  .where { .orders.where { .status == "paid" }.exists() }
  .select {
    name,
    paid_orders: .orders.where { .status == "paid" }.count(),
    spent: .orders.where { .status == "paid" }.total.sum()
  }`,
      },
      {
        title: "Open a block and name it",
        say: `Write the collection, then a brace. Inside, each line is either a step (\`where\`, \`select\`) or a name for a value: \`paid = .orders.where { ... }\`.

A name is worked out once for each row and can be used in every line after it. The last line is the \`select\`.`,
        task: "Run it. Then add `spent` the same way you added `paid`.",
        code: `people {
  paid = .orders.where { .status == "paid" }
  where { paid.exists() }
  select { name, paid_orders: paid.count() }
}`,
        solution: `people {
  paid = .orders.where { .status == "paid" }
  spent = paid.total.sum()
  where { paid.exists() }
  select { name, paid_orders: paid.count(), spent }
}`,
        goal: { cells: [["Ada", 2, 160], ["Chi", 1, 200]] },
      },
      {
        title: "Names can build on names",
        say: `A name can use the ones above it, so a long question becomes a few short lines, each one easy to check on its own.

When a name is also a field you want back, write it alone in the \`select\`: \`select { name, spent }\` means \`spent: spent\`.`,
        task: "Show name, paid order count and what was spent, for people who spent over 100.",
        code: `people {
  paid = .orders.where { .status == "paid" }
  select { name }
}`,
        goal: { cells: [["Ada", 2, 160], ["Chi", 1, 200]] },
        hint: "Add `spent = paid.total.sum()`, then `where { spent > 100 }`, and select `name, paid_orders: paid.count(), spent`.",
        solution: `people {
  paid = .orders.where { .status == "paid" }
  spent = paid.total.sum()
  where { spent > 100 }
  select { name, paid_orders: paid.count(), spent }
}`,
      },
      {
        title: "Sort and limit go after the block",
        say: `\`select\` has to be the last line inside the block, because it is what the rows turn into. Anything you want to do to the finished rows goes after the closing brace, as it would after any query:

\`}.sort { .spent.desc }.limit(1)\``,
        task: "Find the single biggest spender.",
        code: `people {
  paid = .orders.where { .status == "paid" }
  spent = paid.total.sum()
  select { name, spent }
}`,
        goal: { cells: [["Chi", 200]] },
        hint: "After the closing brace, add `.sort { .spent.desc }.limit(1)`.",
        solution: `people {
  paid = .orders.where { .status == "paid" }
  spent = paid.total.sum()
  select { name, spent }
}.sort { .spent.desc }.limit(1)`,
      },
    ],
    sql: {
      says: "In SQL the named pieces are common table expressions, and each has to be joined back:",
      code: `WITH paid AS (
  SELECT buyer, COUNT(*) AS n, SUM(total) AS spent
  FROM orders WHERE status = 'paid' GROUP BY buyer
)
SELECT p.name, paid.n, paid.spent
FROM people p JOIN paid ON paid.buyer = p.id
ORDER BY paid.spent DESC LIMIT 1;`,
    },
    next: "the-latest-of-each",
  },

  {
    slug: "the-latest-of-each",
    title: "The latest of each",
    blurb: "Take the newest order of every customer without DISTINCT ON, window functions or a lateral join.",
    idea: "`.sort { .placed.desc }.first()` is the newest. Do it on the way back from each row.",
    minutes: 5,
    setup: PEOPLE,
    steps: [
      {
        title: "Newest first, then take one",
        say: `"The latest order of each person" is a question SQL answers with \`DISTINCT ON\`, a window function or a lateral join, depending on the database.

Here it is two small words you already know. Sort a person's orders newest first, and take the first.`,
        task: "Run it. Dayo has no orders, so Dayo's answer is `null` and the row is still there.",
        code: `people.select {
  name,
  last_order: .orders.sort { .placed.desc }.first().id
}`,
        solution: `people.select {
  name,
  last_order: .orders.sort { .placed.desc }.first().id
}`,
      },
      {
        title: "Take more than one thing from it",
        say: `\`.first()\` gives the order itself, not only its id, so you can read any of its fields. Repeating the sort for each field works but is noisy. The block form from the last lesson names it once.`,
        task: "Show each person's name with the id and the total of their latest order.",
        code: `people {
  latest = .orders.sort { .placed.desc }.first()
  select { name }
}`,
        goal: { cells: [["Ada", "o5", 15], ["Ben", "o3", 75], ["Chi", "o4", 200], ["Dayo", null, null]] },
        hint: "Select `latest.id` and `latest.total` under names of your choice.",
        solution: `people {
  latest = .orders.sort { .placed.desc }.first()
  select { name, order_id: latest.id, total: latest.total }
}`,
      },
      {
        title: "Latest that matches",
        say: `Filter before you pick. "The latest **paid** order" is the same shape with a \`where\` first.`,
        task: "Show each person's name and the date of their latest paid order. People with none should show `null`.",
        code: `people.select { name }`,
        goal: {
          cells: [
            ["Ada", "2026-02-10T00:00:00+00:00"],
            ["Ben", null],
            ["Chi", "2026-03-01T00:00:00+00:00"],
            ["Dayo", null],
          ],
        },
        hint: 'Start from `.orders.where { .status == "paid" }`, sort it newest first, `.first().placed`.',
        solution: `people.select {
  name,
  last_paid: .orders.where { .status == "paid" }.sort { .placed.desc }.first().placed
}`,
      },
    ],
    sql: {
      says: "In Postgres, the newest order per person:",
      code: `SELECT DISTINCT ON (p.id) p.name, o.id
FROM people p
LEFT JOIN orders o ON o.buyer = p.id
ORDER BY p.id, o.placed DESC;`,
    },
  },
];

export type Shape = { name: string; text: string; fields: string[] };

/** The `schema` statements in some OQL, as written, with the names of their fields in order. */
export function schemasIn(source: string): Shape[] {
  const found: Shape[] = [];
  const start = /(^|\n)\s*schema\s+(\w+)\s*\{/g;
  for (let m = start.exec(source); m; m = start.exec(source)) {
    const open = m.index + m[0].length - 1;
    let depth = 0;
    let end = open;
    for (; end < source.length; end++) {
      if (source[end] === "{") depth++;
      else if (source[end] === "}" && --depth === 0) break;
    }
    const body = source.slice(open + 1, end);
    const fields = [...body.matchAll(/(?:^|,|\n)\s*(\w+)\s*:/g)].map((one) => one[1]);
    found.push({ name: m[2], text: source.slice(m.index, end + 1).trim(), fields });
  }
  return found;
}

export const lessonBySlug = (slug: string) => LESSONS.find((lesson) => lesson.slug === slug);

/** The answer a lesson step checks: the rows of the last statement, as the engine gave them. */
export type Gave = { rows: Record<string, unknown>[]; columns: string[]; errors: string[] };

const sameValue = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/**
 * Whether an answer meets a goal. Returns nothing when it does, and otherwise what to tell the
 * visitor: not that it is wrong, but what is different.
 */
export function missed(goal: Goal | undefined, gave: Gave): string | null {
  if (gave.errors.length) return null;
  if (!goal) return null;
  const rows = gave.rows.map((row) => gave.columns.map((name) => row[name] ?? null));
  const want = goal.cells;
  if (rows.length !== want.length) {
    return `It gives ${rows.length} ${rows.length === 1 ? "row" : "rows"}; the task wants ${want.length}.`;
  }
  const key = (row: unknown[]) => JSON.stringify(row);
  const left = goal.ordered ? rows.map(key) : rows.map(key).sort();
  const right = goal.ordered ? want.map(key) : want.map(key).sort();
  if (left.every((row, i) => row === right[i])) return null;
  const columns = want[0]?.length ?? 0;
  if (gave.columns.length !== columns) {
    return `It gives ${gave.columns.length} ${gave.columns.length === 1 ? "field" : "fields"} in each row; the task wants ${columns}.`;
  }
  const first = left.findIndex((row, i) => row !== right[i]);
  const got = JSON.parse(left[first]) as unknown[];
  const should = JSON.parse(right[first]) as unknown[];
  const at = got.findIndex((value, i) => !sameValue(value, should[i]));
  return `A row reads ${JSON.stringify(got[at])} where the task wants ${JSON.stringify(should[at])}.`;
}
