//! A note's text as a vector of 64 numbers, the same in every backend.
//!
//! Owl stores and searches vectors and does not make them. A real app would
//! ask an embedding model; this stands in for one with nothing to install:
//! each word adds one, signed, at a place chosen by its hash. The rule is
//! set out in `apps/notes/README.md`.

const PLACES: usize = 64;

const STOP_WORDS: &str =
    "the and of to in is it for on with a an that this are be as at by or so then into after how what does who";

/// The vector for a text, or none when it holds no words that count.
pub fn embed(text: &str) -> Option<Vec<f64>> {
    let mut vector = vec![0.0f64; PLACES];
    // Only the 26 letters are lowered, so that every language does the same.
    let lowered = text.to_ascii_lowercase();
    let words = lowered.split(|letter: char| !(letter.is_ascii_lowercase() || letter.is_ascii_digit()));
    for word in words {
        if word.len() < 2 || STOP_WORDS.split(' ').any(|stop| stop == word) {
            continue;
        }
        let hash = fnv1a(word.as_bytes());
        vector[hash as usize % PLACES] += if hash & 0x8000_0000 == 0 { 1.0 } else { -1.0 };
    }
    let length = vector.iter().map(|x| x * x).sum::<f64>().sqrt();
    if length == 0.0 {
        return None;
    }
    Some(vector.iter().map(|x| (x / length * 1e6).round() / 1e6).collect())
}

/// A vector as a query takes one. Owl keeps a vector's numbers as `f32`,
/// which is what the generated parameter is.
pub fn as_stored(vector: Vec<f64>) -> Vec<f32> {
    vector.into_iter().map(|number| number as f32).collect()
}

/// The vector for a note: its title, body and tags, joined by spaces.
pub fn note_vector(title: &str, body: &str, tags: &[String]) -> Option<Vec<f64>> {
    embed(&format!("{title} {body} {}", tags.join(" ")))
}

/// FNV-1a, 32 bits.
fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(2166136261, |hash, &byte| (hash ^ u32::from(byte)).wrapping_mul(16777619))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_is_fnv1a() {
        assert_eq!(fnv1a(b""), 0x811c9dc5);
        assert_eq!(fnv1a(b"a"), 0xe40c292c);
        assert_eq!(fnv1a(b"foobar"), 0xbf9cf968);
    }

    #[test]
    fn words_that_carry_nothing_make_no_vector() {
        assert_eq!(embed(""), None);
        assert_eq!(embed("of the and"), None);
        assert_eq!(embed("a ! b"), None);
    }

    #[test]
    fn a_vector_has_64_places_and_length_one() {
        let vector = embed("Jollof rice with fried plantain").expect("words that count");
        assert_eq!(vector.len(), 64);
        let length = vector.iter().map(|x| x * x).sum::<f64>().sqrt();
        assert!((length - 1.0).abs() < 1e-5, "{length}");
        // Four words that count, at four places: each is a half.
        assert_eq!(vector.iter().filter(|x| x.abs() == 0.5).count(), 4);
    }

    #[test]
    fn case_and_what_lies_between_words_do_not_matter() {
        assert_eq!(embed("THE Database, and its INDEX!"), embed("database its index"));
        // Letters outside the 26 end a word and are not lowered.
        assert_eq!(embed("naïve café"), embed("na ve caf"));
    }
}
