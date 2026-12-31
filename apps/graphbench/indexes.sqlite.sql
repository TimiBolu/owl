-- Made after the rows are in, as a load is usually done. Each also holds the
-- rest of the key, so the reads need nothing but the index.
CREATE INDEX follows_back ON follows (followed, follower);
CREATE INDEX follows_newest ON follows (follower, at DESC);
