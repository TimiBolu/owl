//! Parsed queries kept by their text, so that a query asked again is not
//! tokenized and parsed again.
//!
//! Parsing reads only the text, never a schema or any data, so one cache
//! serves the whole process and nothing ever makes an entry stale.

use crate::parser::{parse_oql, OQLQuery};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, RwLock};

/// Text longer than this is parsed every time: it is usually rows written
/// out in full, which are not asked again.
const LONGEST_TEXT: usize = 4 * 1024;

/// How many queries one generation holds. At most two are kept.
const GENERATION: usize = 512;

/// Two generations: when the newer is full it becomes the older, and what
/// was in the older is forgotten unless it has been asked for since. A hit
/// in the newer one takes only the read lock and writes nothing.
#[derive(Default)]
struct Generations {
    newer: HashMap<Box<str>, Arc<OQLQuery>>,
    older: HashMap<Box<str>, Arc<OQLQuery>>,
}

impl Generations {
    fn keep(&mut self, text: &str, query: Arc<OQLQuery>) {
        if self.newer.len() >= GENERATION {
            self.older = std::mem::take(&mut self.newer);
        }
        self.newer.insert(text.into(), query);
    }
}

static CACHE: LazyLock<RwLock<Generations>> = LazyLock::new(Default::default);

/// [`parse_oql`], remembering what it returned for each text. A text that
/// does not parse is not remembered.
pub fn parse_oql_cached(input: &str) -> Result<Arc<OQLQuery>, Box<dyn std::error::Error>> {
    if input.len() > LONGEST_TEXT {
        return parse_oql(input).map(Arc::new);
    }
    // A panic while the lock was held cannot leave a map half changed in a
    // way that matters here, so a poisoned lock is used as it is.
    let older = {
        let cache = CACHE
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(query) = cache.newer.get(input) {
            return Ok(Arc::clone(query));
        }
        cache.older.get(input).cloned()
    };
    let query = match older {
        Some(query) => query,
        None => Arc::new(parse_oql(input)?),
    };
    CACHE
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .keep(input, Arc::clone(&query));
    Ok(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_text_is_parsed_once() {
        let text = r#"cached.where { .id == "once" }"#;
        let first = parse_oql_cached(text).unwrap();
        let again = parse_oql_cached(text).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(*first, parse_oql(text).unwrap());
    }

    #[test]
    fn errors_and_long_texts_are_not_kept() {
        assert!(parse_oql_cached("cached.where {").is_err());
        assert!(parse_oql_cached("cached.where {").is_err());
        let long = format!(
            r#"cached.where {{ .id == "{}" }}"#,
            "x".repeat(LONGEST_TEXT)
        );
        let first = parse_oql_cached(&long).unwrap();
        let again = parse_oql_cached(&long).unwrap();
        assert!(!Arc::ptr_eq(&first, &again));
    }

    #[test]
    fn a_full_generation_keeps_what_is_still_asked_for() {
        let query = Arc::new(parse_oql("cached").unwrap());
        let mut cache = Generations::default();
        for number in 0..=GENERATION * 2 {
            cache.keep(&number.to_string(), Arc::clone(&query));
        }
        assert!(cache.newer.len() + cache.older.len() <= GENERATION * 2);
        assert!(!cache.older.contains_key("0") && !cache.newer.contains_key("0"));
        assert!(cache
            .newer
            .contains_key((GENERATION * 2).to_string().as_str()));
    }
}
