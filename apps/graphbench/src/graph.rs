//! The people and who follows whom, the same every time for the same sizes.

use std::collections::{HashMap, HashSet};

pub struct Follow {
    pub follower: u32,
    pub followed: u32,
    /// When, and different for every follow, so that "newest" has one answer.
    pub at: i64,
}

pub struct Graph {
    pub people: u32,
    pub follows: Vec<Follow>,
    /// People who follow three to ten others, and are followed by as few.
    pub few: Vec<u32>,
    /// The hundred who follow the most.
    pub following_many: Vec<u32>,
    /// The hundred with the most followers.
    pub followed_by_many: Vec<u32>,
}

pub fn name(person: u32) -> String {
    const FIRST: [&str; 8] = ["Ada", "Bola", "Chidi", "Dayo", "Efe", "Femi", "Grace", "Halima"];
    const LAST: [&str; 7] = ["Adeyemi", "Bello", "Cole", "Danjuma", "Eze", "Falana", "Garba"];
    format!("{} {} {person}", FIRST[person as usize % 8], LAST[person as usize / 8 % 7])
}

pub fn joined(person: u32) -> i64 {
    1_600_000_000 + i64::from(person) * 977
}

pub struct Random(pub u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    pub fn of(&mut self, people: &[u32]) -> u32 {
        people[self.below(people.len())]
    }
}

/// Picks people so that the one of rank `r` is picked in proportion to
/// `1 / r^skew`: a few very often and most seldom, as in a social network.
struct Skewed {
    order: Vec<u32>,
    sums: Vec<f64>,
}

impl Skewed {
    fn new(people: u32, skew: f64, random: &mut Random) -> Self {
        let mut order: Vec<u32> = (1..=people).collect();
        for at in (1..order.len()).rev() {
            order.swap(at, random.below(at + 1));
        }
        let sums = (1..=people)
            .scan(0.0, |sum, rank| {
                *sum += f64::from(rank).powf(-skew);
                Some(*sum)
            })
            .collect();
        Self { order, sums }
    }

    fn pick(&self, random: &mut Random) -> u32 {
        let total = self.sums[self.sums.len() - 1];
        let mark = (random.next() >> 11) as f64 / (1_u64 << 53) as f64 * total;
        self.order[self.sums.partition_point(|sum| *sum < mark).min(self.order.len() - 1)]
    }
}

impl Graph {
    pub fn new(people: u32, follows: usize) -> Self {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        let followers = Skewed::new(people, 0.7, &mut random);
        let followed = Skewed::new(people, 0.8, &mut random);
        let mut seen = HashSet::with_capacity(follows);
        let mut made = Vec::with_capacity(follows);
        let mut out = vec![0_u32; people as usize + 1];
        let mut back = vec![0_u32; people as usize + 1];
        while made.len() < follows {
            let pair = (followers.pick(&mut random), followed.pick(&mut random));
            if pair.0 == pair.1 || !seen.insert(pair) {
                continue;
            }
            out[pair.0 as usize] += 1;
            back[pair.1 as usize] += 1;
            made.push(Follow { follower: pair.0, followed: pair.1, at: 1_700_000_000_000 + made.len() as i64 * 1_013 });
        }
        let most = |counts: &[u32]| {
            let mut order: Vec<u32> = (1..=people).collect();
            order.sort_by_key(|person| (std::cmp::Reverse(counts[*person as usize]), *person));
            order.truncate(100);
            order
        };
        let small = 3..=10;
        let few = (1..=people)
            .filter(|person| small.contains(&out[*person as usize]) && small.contains(&back[*person as usize]))
            .collect();
        Self { people, few, following_many: most(&out), followed_by_many: most(&back), follows: made }
    }

    /// How many of those a person follows follow each other person.
    pub fn followed_by_theirs(&self, person: u32) -> HashMap<u32, u32> {
        let theirs: HashSet<u32> =
            self.follows.iter().filter(|follow| follow.follower == person).map(|follow| follow.followed).collect();
        let mut counts = HashMap::new();
        for follow in self.follows.iter().filter(|follow| theirs.contains(&follow.follower)) {
            *counts.entry(follow.followed).or_default() += 1;
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_graph_is_the_same_each_time_and_nobody_follows_twice() {
        let (one, two) = (Graph::new(2_000, 20_000), Graph::new(2_000, 20_000));
        let pairs = |graph: &Graph| graph.follows.iter().map(|f| (f.follower, f.followed, f.at)).collect::<Vec<_>>();
        assert_eq!(pairs(&one), pairs(&two));
        let distinct: HashSet<_> = one.follows.iter().map(|f| (f.follower, f.followed)).collect();
        assert_eq!(distinct.len(), 20_000);
        assert!(one.follows.iter().all(|f| f.follower != f.followed && f.follower <= 2_000 && f.followed >= 1));
        assert!(!one.few.is_empty());
    }
}
