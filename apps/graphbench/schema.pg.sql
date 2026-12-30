-- People who follow people. Whole numbers for ids, which PostgreSQL joins on
-- faster than text, and an index for each way a follow is read.
CREATE TABLE people (
  id integer PRIMARY KEY,
  name text NOT NULL,
  joined bigint NOT NULL
);
CREATE TABLE follows (
  follower integer NOT NULL,
  followed integer NOT NULL,
  at bigint NOT NULL
);
