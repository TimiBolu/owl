-- Made after the rows are in, as a load is usually done.
ALTER TABLE follows ADD PRIMARY KEY (follower, followed);
CREATE INDEX follows_back ON follows (followed, follower);
CREATE INDEX follows_newest ON follows (follower, at DESC);
ALTER TABLE follows ADD FOREIGN KEY (follower) REFERENCES people;
ALTER TABLE follows ADD FOREIGN KEY (followed) REFERENCES people;
