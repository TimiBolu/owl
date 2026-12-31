//! The nine reads, as `queries/` writes them for each system. Where there is
//! more than one sensible way to write one, every way is timed and the
//! fastest stands for the system.

use crate::graph::{Graph, Random};

/// A way of writing a read: the name of its file, and what the file holds.
pub type Form = (&'static str, &'static str);

macro_rules! forms {
    ($($file:literal),+) => { &[$(($file, include_str!(concat!("../queries/", $file)))),+] };
}

macro_rules! named {
    ($($name:literal),+) => { &[$(($name, "")),+] };
}

#[derive(Clone, Copy, PartialEq)]
pub enum About {
    /// Whom a person follows, onwards.
    Following,
    /// Who follows a person.
    Followers,
    /// Two people.
    Pair,
}

pub struct Read {
    pub name: &'static str,
    pub question: &'static str,
    pub about: About,
    /// The fields of an answer, in the order the SQL gives them. None where
    /// the answer is one number.
    pub fields: &'static [&'static str],
    pub oql: &'static [Form],
    pub postgres: &'static [Form],
    pub cypher: &'static [Form],
    pub dql: &'static [Form],
    pub sqlite: &'static [Form],
    /// Written out in `mongo.rs`, by name.
    pub mongo_lists: &'static [Form],
    pub mongo_follows: &'static [Form],
}

pub static READS: [Read; 9] = [
    Read {
        name: "r1",
        question: "one person by id",
        about: About::Following,
        fields: &["id", "name", "joined"],
        oql: forms!("r1.oql"),
        postgres: forms!("r1.pg.sql"),
        cypher: forms!("r1.cypher"),
        dql: forms!("r1.dql"),
        sqlite: forms!("r1.sqlite.sql"),
        mongo_lists: named!("r1"),
        mongo_follows: named!("r1"),
    },
    Read {
        name: "r2",
        question: "the ten newest they follow",
        about: About::Following,
        fields: &["id", "name", "at"],
        oql: forms!("r2.oql", "r2_from_follows.oql"),
        postgres: forms!("r2.pg.sql"),
        cypher: forms!("r2.cypher", "r2_named_last.cypher", "r2_from_index.cypher"),
        dql: forms!("r2.dql"),
        sqlite: forms!("r2.sqlite.sql"),
        mongo_lists: named!("r2", "r2 by the server"),
        mongo_follows: named!("r2", "r2 by the server"),
    },
    Read {
        name: "r3",
        question: "how many follow them",
        about: About::Followers,
        fields: &[],
        oql: forms!("r3.oql", "r3_from_follows.oql"),
        postgres: forms!("r3.pg.sql"),
        cypher: forms!("r3.cypher", "r3_by_match.cypher"),
        dql: forms!("r3.dql"),
        sqlite: forms!("r3.sqlite.sql"),
        mongo_lists: named!("r3"),
        mongo_follows: named!("r3"),
    },
    Read {
        name: "r4",
        question: "people within two hops",
        about: About::Following,
        fields: &[],
        oql: forms!("r4.oql"),
        postgres: forms!("r4.pg.sql", "r4_by_level.pg.sql", "r4_by_set.pg.sql"),
        cypher: forms!("r4.cypher", "r4_by_level.cypher"),
        dql: forms!("r4.dql", "r4_by_recurse.dql"),
        sqlite: forms!("r4.sqlite.sql", "r4_by_level.sqlite.sql", "r4_by_set.sqlite.sql"),
        mongo_lists: named!("r4", "r4 by $graphLookup"),
        mongo_follows: named!("r4", "r4 by $graphLookup"),
    },
    Read {
        name: "r5",
        question: "people within three hops",
        about: About::Following,
        fields: &[],
        oql: forms!("r5.oql"),
        postgres: forms!("r5.pg.sql", "r5_by_level.pg.sql", "r5_by_set.pg.sql"),
        cypher: forms!("r5.cypher"),
        dql: forms!("r5.dql", "r5_by_recurse.dql"),
        sqlite: forms!("r5.sqlite.sql", "r5_by_level.sqlite.sql", "r5_by_set.sqlite.sql"),
        mongo_lists: named!("r5", "r5 by $graphLookup"),
        mongo_follows: named!("r5", "r5 by $graphLookup"),
    },
    Read {
        name: "r6",
        question: "people within four hops",
        about: About::Following,
        fields: &[],
        oql: forms!("r6.oql"),
        postgres: forms!("r6.pg.sql", "r6_by_level.pg.sql", "r6_by_set.pg.sql"),
        cypher: forms!("r6.cypher"),
        dql: forms!("r6.dql", "r6_by_recurse.dql"),
        sqlite: forms!("r6.sqlite.sql", "r6_by_level.sqlite.sql", "r6_by_set.sqlite.sql"),
        mongo_lists: named!("r6", "r6 by $graphLookup"),
        mongo_follows: named!("r6"),
    },
    Read {
        name: "r7",
        question: "whom those they follow follow most",
        about: About::Following,
        fields: &["followed", "by"],
        oql: forms!("r7.oql", "r7_named_last.oql"),
        postgres: forms!("r7.pg.sql"),
        cypher: forms!("r7.cypher", "r7_named_last.cypher"),
        dql: forms!("r7.dql", "r7_by_paths.dql"),
        sqlite: forms!("r7.sqlite.sql"),
        mongo_lists: named!("r7", "r7 counted here"),
        mongo_follows: named!("r7", "r7 by the server"),
    },
    Read {
        name: "r8",
        question: "follows among those they follow",
        about: About::Following,
        fields: &[],
        oql: forms!("r8.oql", "r8_by_exists.oql"),
        postgres: forms!("r8.pg.sql"),
        cypher: forms!("r8.cypher", "r8_by_list.cypher"),
        dql: forms!("r8.dql"),
        sqlite: forms!("r8.sqlite.sql", "r8_by_in.sqlite.sql", "r8_in_order.sqlite.sql"),
        mongo_lists: named!("r8", "r8 counted here"),
        mongo_follows: named!("r8"),
    },
    Read {
        name: "r9",
        question: "the shortest path to another",
        about: About::Pair,
        fields: &["steps"],
        oql: forms!("r9.oql"),
        postgres: forms!("r9.pg.sql", "r9_from_both_ends.pg.sql"),
        cypher: forms!("r9.cypher", "r9_by_shortest_1.cypher"),
        dql: forms!("r9.dql", "r9_from_both_ends.dql"),
        sqlite: forms!("r9.sqlite.sql", "r9_from_both_ends.sqlite.sql"),
        mongo_lists: named!("r9"),
        mongo_follows: named!("r9"),
    },
];

impl Read {
    /// The people one asking is about: one of few follows or one of many.
    pub fn people(&self, graph: &Graph, many: bool, random: &mut Random) -> Vec<u32> {
        let from = match (many, self.about) {
            (false, _) => &graph.few,
            (true, About::Followers) => &graph.followed_by_many,
            (true, _) => &graph.following_many,
        };
        let first = random.of(from);
        let mut people = vec![first];
        while self.about == About::Pair && people.len() < 2 {
            let second = random.of(from);
            if second != first {
                people.push(second);
            }
        }
        people
    }
}
