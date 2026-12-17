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

const AUDITS = `
schema audits {
  id: String,
  vendor: String,
  final: {
    decision: String,
    controls: List({ id: String, title: String, status: String, weight: Integer? })
  }?
}

audits.insert [
  {
    id: "a1",
    vendor: "Acme",
    final: {
      decision: "approved",
      controls: [
        { id: "c1", title: "Encryption at rest", status: "pass", weight: 5 },
        { id: "c2", title: "Access reviews", status: "fail", weight: 3 },
        { id: "c3", title: "Backups", status: "fail" }
      ]
    }
  },
  {
    id: "a2",
    vendor: "Bolt",
    final: {
      decision: "rejected",
      controls: [{ id: "c4", title: "Encryption at rest", status: "fail", weight: 5 }]
    }
  },
  { id: "a3", vendor: "Cobalt" }
]
`;

const POSTS = `
schema people {
  id: String,
  name: String,
  city: String
}
schema posts {
  id: String,
  title: String,
  tags: List(String) = [],
  likes: List({ who: Ref(people), at: DateTime }) = []
}

people.insert [
  { id: "p1", name: "Ada", city: "Lagos" },
  { id: "p2", name: "Ben", city: "Accra" },
  { id: "p3", name: "Chi", city: "Lagos" }
]

posts.insert [
  {
    id: "s1",
    title: "Hello",
    tags: ["intro", "news"],
    likes: [
      { who: "p1", at: "2026-01-01T00:00:00Z" },
      { who: "p2", at: "2026-01-02T00:00:00Z" }
    ]
  },
  {
    id: "s2",
    title: "Rust tips",
    tags: ["rust"],
    likes: [{ who: "p3", at: "2026-01-03T00:00:00Z" }]
  },
  { id: "s3", title: "Quiet one" }
]
`;

const SHOPS = `
schema shops {
  id: String,
  name: String
}
schema stalls {
  id: String,
  shop: Ref(shops) as stalls,
  name: String
}
schema items {
  id: String,
  label: String,
  shop: Ref(shops)? as items,
  stall: Ref(stalls)? as items
}

shops.insert [{ id: "h1", name: "Market" }, { id: "h2", name: "Corner" }]

stalls.insert [
  { id: "t1", shop: "h1", name: "Fruit" },
  { id: "t2", shop: "h1", name: "Fish" }
]

items.insert [
  { id: "i1", label: "Scale", shop: "h1" },
  { id: "i2", label: "Apples", stall: "t1" },
  { id: "i3", label: "Mango", stall: "t1" },
  { id: "i4", label: "Tilapia", stall: "t2" },
  { id: "i5", label: "Till", shop: "h2" }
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
    next: "keep-a-snapshot-in-the-row",
  },

  {
    slug: "keep-a-snapshot-in-the-row",
    title: "Keep a snapshot inside the row",
    blurb: "Store a whole record as a typed object inside a row, then read it with a dot or turn its list into rows.",
    idea: "A nested object is not a blob. Its fields are typed, and `c in .list` turns a list into rows.",
    minutes: 8,
    setup: "",
    steps: [
      {
        title: "A field that holds an object",
        say: `Some data is a record that is finished once and never changes: the result of an audit, an invoice as sent, a form as submitted. You could spread it over several collections, or keep it **inside the row** as an object.

\`final: { ... }?\` declares an object with typed fields, and the \`?\` means a row may not have one yet. \`controls\` inside it is a list of small typed objects.

This is not a JSON blob you decode on every read. Every field has a type, and queries can reach into it.`,
        task: "Add a third audit, Cobalt, that has no `final` yet, then run it.",
        code: `schema audits {
  id: String,
  vendor: String,
  final: {
    decision: String,
    controls: List({ id: String, title: String, status: String, weight: Integer? })
  }?
}

audits.insert [
  {
    id: "a1",
    vendor: "Acme",
    final: {
      decision: "approved",
      controls: [{ id: "c1", title: "Backups", status: "pass", weight: 5 }]
    }
  },
  {
    id: "a2",
    vendor: "Bolt",
    final: { decision: "rejected", controls: [] }
  }
]

audits.select { vendor, decision: .final.decision }`,
        goal: { cells: [["Acme", "approved"], ["Bolt", "rejected"], ["Cobalt", null]] },
        hint: 'A row without the optional field: `{ id: "a3", vendor: "Cobalt" }`. Its decision reads as `null`.',
        solution: `schema audits {
  id: String,
  vendor: String,
  final: {
    decision: String,
    controls: List({ id: String, title: String, status: String, weight: Integer? })
  }?
}

audits.insert [
  {
    id: "a1",
    vendor: "Acme",
    final: {
      decision: "approved",
      controls: [{ id: "c1", title: "Backups", status: "pass", weight: 5 }]
    }
  },
  {
    id: "a2",
    vendor: "Bolt",
    final: { decision: "rejected", controls: [] }
  },
  { id: "a3", vendor: "Cobalt" }
]

audits.select { vendor, decision: .final.decision }`,
      },
      {
        title: "Is there one yet, and what is in it",
        say: `A dot reaches into the object: \`.final.decision\`. A row with no snapshot gives \`null\` instead of failing, and \`.final != null\` asks whether it has one.

A list inside the object is a collection like any other, so \`.final.controls.count()\` counts it.`,
        task: "For audits that have a `final`, show the vendor and how many controls it holds.",
        setup: AUDITS,
        code: `audits.select { vendor }`,
        goal: { cells: [["Acme", 3], ["Bolt", 1]] },
        hint: "Filter with `where { .final != null }`, then `.final.controls.count()`.",
        solution: `audits.where { .final != null }.select { vendor, controls: .final.controls.count() }`,
      },
      {
        title: "Turn the list into rows",
        say: `Sometimes you want one row per control, not one row per audit. In block form, \`c in .final.controls\` does that: for each audit, \`c\` takes each control in turn, and the lines after it run once per control.

The audit's own fields (\`vendor\`) and the control's fields (\`c.title\`) are both there, in the same line.`,
        task: "Show only the failing controls: the vendor and the control's title.",
        setup: AUDITS,
        code: `audits {
  where { .final != null }
  c in .final.controls
  select { vendor, title: c.title, status: c.status }
}`,
        goal: {
          cells: [["Acme", "Access reviews"], ["Acme", "Backups"], ["Bolt", "Encryption at rest"]],
        },
        hint: 'Add `where { c.status == "fail" }` after the `c in` line, and select `vendor, title: c.title`.',
        solution: `audits {
  where { .final != null }
  c in .final.controls
  where { c.status == "fail" }
  select { vendor, title: c.title }
}`,
      },
      {
        title: "Count without unnesting",
        say: `You do not always need rows. To count failing controls for each audit, filter the list in place, the way you filtered \`.orders\` earlier.

Use unnesting when you want a row per control, and a filtered list when you want one answer per audit.`,
        task: "Show each finished audit's vendor and how many of its controls failed.",
        setup: AUDITS,
        code: `audits.where { .final != null }.select { vendor }`,
        goal: { cells: [["Acme", 2], ["Bolt", 1]] },
        hint: '`.final.controls.where { .status == "fail" }.count()`',
        solution: `audits.where { .final != null }.select { vendor, failing: .final.controls.where { .status == "fail" }.count() }`,
      },
    ],
    sql: {
      says: "In SQL the same snapshot is usually jsonb, decoded on every read:",
      code: `SELECT a.vendor, c->>'title' AS title
FROM audits a,
     jsonb_array_elements(a.final->'controls') AS c
WHERE c->>'status' = 'fail';`,
    },
    next: "lists-not-join-tables",
  },

  {
    slug: "lists-not-join-tables",
    title: "Lists instead of join tables",
    blurb: "Tags, likes, and other many-to-many facts live on the row as lists, with no join table to maintain.",
    idea: "A list on the row replaces a join table, and a list of small objects replaces one with columns.",
    minutes: 8,
    setup: "",
    steps: [
      {
        title: "A list of values",
        say: `A post has tags. In SQL that is a \`tags\` table and a join table, or an array column you cannot join on. In OQL it is a field: \`tags: List(String)\`.

\`= []\` gives it a default, so a post can be inserted without tags. A list field with no default must be given in every insert.`,
        task: 'Give "Rust tips" the tags "rust" and "tips", then run it.',
        code: `schema posts {
  id: String,
  title: String,
  tags: List(String) = []
}

posts.insert [
  { id: "s1", title: "Hello", tags: ["intro", "news"] },
  { id: "s2", title: "Rust tips", tags: ["rust"] }
]

posts.select { title, n: .tags.count() }`,
        goal: { cells: [["Hello", 2], ["Rust tips", 2]] },
        hint: 'Put two strings in the list: `tags: ["rust", "tips"]`.',
        solution: `schema posts {
  id: String,
  title: String,
  tags: List(String) = []
}

posts.insert [
  { id: "s1", title: "Hello", tags: ["intro", "news"] },
  { id: "s2", title: "Rust tips", tags: ["rust", "tips"] }
]

posts.select { title, n: .tags.count() }`,
      },
      {
        title: "Ask a list a question",
        say: `A list answers the questions a collection does. \`.tags.contains("rust")\` is true when the list holds that value, so it works in \`where\`.`,
        task: 'List the titles of posts tagged "rust".',
        setup: POSTS,
        code: `posts.select { title }`,
        goal: { cells: [["Rust tips"]] },
        hint: 'Use `where { .tags.contains("rust") }` before the `select`.',
        solution: `posts.where { .tags.contains("rust") }.select { title }`,
      },
      {
        title: "A list of objects, with references",
        say: `A join table often has columns of its own: who liked the post, and when. Here that is a list of small objects, \`likes: List({ who: Ref(people), at: DateTime })\`.

A reference inside the list is still a reference, so a dot follows it. \`.likes.who.name\` is the names of everyone who liked the post.`,
        task: "Show each post's title and the names of the people who liked it.",
        setup: POSTS,
        code: `posts.select { title, likes: .likes.count() }`,
        goal: { cells: [["Hello", ["Ada", "Ben"]], ["Rust tips", ["Chi"]], ["Quiet one", []]] },
        hint: "Follow the reference: `.likes.who.name`.",
        solution: `posts.select { title, fans: .likes.who.name }`,
      },
      {
        title: "Filter inside the list",
        say: `Because the list holds rows with references, you can ask about the people they point at. \`.likes.where { .who.city == "Lagos" }\` keeps the likes from Lagos, and \`.exists()\` asks whether there is one.`,
        task: "List the titles of posts liked by anyone in Lagos.",
        setup: POSTS,
        code: `posts.select { title }`,
        goal: { cells: [["Hello"], ["Rust tips"]] },
        hint: 'In `where`, `.likes.where { .who.city == "Lagos" }.exists()`.',
        solution: `posts.where { .likes.where { .who.city == "Lagos" }.exists() }.select { title }`,
      },
      {
        title: "The latest like",
        say: `The columns on a join table are fields of the list's objects, so the latest-of-each idea from the other lesson applies here too: sort the list newest first and take the first.`,
        task: "Show each post's title and the name of the person who liked it most recently. A post nobody liked shows `null`.",
        setup: POSTS,
        code: `posts.select { title }`,
        goal: { cells: [["Hello", "Ben"], ["Rust tips", "Chi"], ["Quiet one", null]] },
        hint: "`.likes.sort { .at.desc }.first().who.name`",
        solution: `posts.select { title, latest: .likes.sort { .at.desc }.first().who.name }`,
      },
    ],
    sql: {
      says: "In SQL each of these is its own table and a join:",
      code: `CREATE TABLE post_likes (
  post_id text REFERENCES posts(id),
  person_id text REFERENCES people(id),
  at timestamptz
);
SELECT p.title, array_agg(pe.name)
FROM posts p
LEFT JOIN post_likes l ON l.post_id = p.id
LEFT JOIN people pe ON pe.id = l.person_id
GROUP BY p.id, p.title;`,
    },
    next: "add-collections-with-plus",
  },

  {
    slug: "add-collections-with-plus",
    title: "Add collections together",
    blurb: "Put two collections of the same kind end to end with +, where SQL would use a UNION ALL view.",
    idea: "`a + b` is every row of both. Name it once and use it as one collection.",
    minutes: 5,
    setup: SHOPS,
    steps: [
      {
        title: "The same rows, two routes",
        say: `Look at the schemas above. An item can belong to a shop directly, or to one of the shop's stalls. Both routes lead to the same kind of row, an \`items\` row, but a shop reaches them by two different paths: \`.items\` and \`.stalls.items\`.`,
        task: "Show each shop's name, the items directly on it (`direct`), and the items on its stalls (`via_stalls`).",
        code: `shops.select { name }`,
        goal: { cells: [["Market", 1, 3], ["Corner", 1, 0]] },
        hint: "Count both: `.items.count()` and `.stalls.items.count()`.",
        solution: `shops.select { name, direct: .items.count(), via_stalls: .stalls.items.count() }`,
      },
      {
        title: "Add them",
        say: `\`+\` puts two collections end to end: \`.items + .stalls.items\` is every item a shop has, by either route. Put it in brackets to go on and count it, sort it or read a field from it.

Most queries need that whole set, so \`+\` replaces a view that was a \`UNION ALL\` of the two.`,
        task: "Show each shop's name and the total number of items it has by either route.",
        code: `shops.select { name, direct: .items.count() }`,
        goal: { cells: [["Market", 4], ["Corner", 1]] },
        hint: "`(.items + .stalls.items).count()`",
        solution: `shops.select { name, total: (.items + .stalls.items).count() }`,
      },
      {
        title: "Name it once",
        say: `When the combined set is needed in several places, name it in a block and use the name, as you did with other pieces before. The name is a collection you can filter, count and read from.`,
        task: "Show shops that have more than one item in total: the name and the count.",
        code: `shops {
  all = .items + .stalls.items
  select { name, n: all.count() }
}`,
        goal: { cells: [["Market", 4]] },
        hint: "Add `where { all.count() > 1 }` before the `select`.",
        solution: `shops {
  all = .items + .stalls.items
  where { all.count() > 1 }
  select { name, n: all.count() }
}`,
      },
    ],
    sql: {
      says: "In SQL the combined set is a UNION ALL, usually hidden in a view:",
      code: `SELECT s.id AS shop_id, i.id FROM shops s JOIN items i ON i.shop = s.id
UNION ALL
SELECT st.shop, i.id FROM stalls st JOIN items i ON i.stall = st.id;`,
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
