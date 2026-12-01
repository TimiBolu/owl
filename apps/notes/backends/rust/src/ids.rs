use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// A new id: the prefix, the time in milliseconds in base 36, and four
/// random base 36 characters. Ids made later sort later.
pub fn new_id(prefix: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let mut id = String::from(prefix);
    id.push_str(&base36(now.as_millis()));
    let mut random = scrambled(now.as_nanos() as u64);
    for _ in 0..4 {
        id.push(char::from(DIGITS[(random % 36) as usize]));
        random /= 36;
    }
    id
}

fn base36(mut number: u128) -> String {
    let mut digits = Vec::new();
    loop {
        digits.push(DIGITS[(number % 36) as usize]);
        number /= 36;
        if number == 0 {
            break;
        }
    }
    digits.reverse();
    String::from_utf8(digits).expect("the digits are ASCII")
}

/// A step of a counter mixed with the clock, then scrambled: enough to keep
/// two ids made in one millisecond apart, without a crate for randomness.
fn scrambled(clock: u64) -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut x = COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed) ^ clock;
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_36() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
        assert_eq!(base36(1_700_000_000_000), "loyw3v28");
    }

    #[test]
    fn an_id_is_its_prefix_the_time_and_four_more() {
        let id = new_id("nb");
        assert!(id.starts_with("nb"));
        // The time is eight digits until the year 2059.
        assert_eq!(id.len(), 2 + 8 + 4);
        assert!(id.bytes().all(|byte| DIGITS.contains(&byte)));
    }

    #[test]
    fn ids_made_together_differ() {
        let ids: std::collections::HashSet<String> = (0..200).map(|_| new_id("n")).collect();
        assert!(ids.len() >= 199, "{} of 200 differ", ids.len());
    }
}
