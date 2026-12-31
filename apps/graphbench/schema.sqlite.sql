-- People who follow people. A person is found by the row's own number, and a
-- follow lies in the index of its key, so neither is looked up twice.
CREATE TABLE people (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  joined INTEGER NOT NULL
);
CREATE TABLE follows (
  follower INTEGER NOT NULL REFERENCES people,
  followed INTEGER NOT NULL REFERENCES people,
  at INTEGER NOT NULL,
  PRIMARY KEY (follower, followed)
) WITHOUT ROWID;
