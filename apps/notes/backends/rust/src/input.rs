//! Small rules for reading what a client sent, the same in every backend.

use serde_json::Value;

/// Text with the space around it taken off; absent text is empty.
pub fn trimmed(text: Option<&str>) -> String {
    text.unwrap_or("").trim().to_string()
}

/// Text, or none when it is absent or empty.
pub fn present(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.is_empty())
}

/// The texts of a list that are not blank, trimmed.
pub fn trimmed_list(list: Option<Vec<String>>) -> Vec<String> {
    list.unwrap_or_default().iter().map(|text| text.trim().to_string()).filter(|text| !text.is_empty()).collect()
}

pub fn count_words(text: &str) -> usize {
    text.split_whitespace().count()
}

/// A whole number from text, kept between the least and the most. Text
/// that is absent or is not a whole number gives the fallback.
pub fn whole(text: Option<&str>, fallback: i64, least: i64, most: i64) -> i64 {
    text.and_then(|text| text.trim().parse::<i64>().ok()).unwrap_or(fallback).clamp(least, most)
}

/// A whole number from a JSON value: a number, cut to a whole one, or text
/// that holds one. Anything else gives the fallback.
pub fn whole_json(value: &Value, fallback: i64, least: i64, most: i64) -> i64 {
    let number = match value {
        Value::Number(number) => number.as_f64().filter(|float| float.is_finite()).map(|float| float.trunc() as i64),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        Value::Bool(yes) => Some(i64::from(*yes)),
        _ => None,
    };
    number.unwrap_or(fallback).clamp(least, most)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn whole_numbers() {
        assert_eq!(whole(Some("7"), 20, 1, 100), 7);
        assert_eq!(whole(Some(" +7 "), 20, 1, 100), 7);
        assert_eq!(whole(Some("-3"), 20, 1, 100), 1);
        assert_eq!(whole(Some("1000"), 20, 1, 100), 100);
        assert_eq!(whole(Some("seven"), 20, 1, 100), 20);
        assert_eq!(whole(Some("7.5"), 20, 1, 100), 20);
        assert_eq!(whole(Some(""), 20, 1, 100), 20);
        assert_eq!(whole(None, 20, 1, 100), 20);
    }

    #[test]
    fn whole_numbers_from_json() {
        assert_eq!(whole_json(&json!(2), 0, 1, 10), 2);
        assert_eq!(whole_json(&json!(2.9), 0, 1, 10), 2);
        assert_eq!(whole_json(&json!("3"), 0, 1, 10), 3);
        assert_eq!(whole_json(&json!([3]), 0, 1, 10), 1);
        assert_eq!(whole_json(&json!(99), 0, 1, 10), 10);
    }

    #[test]
    fn lists_and_words() {
        assert_eq!(trimmed_list(Some(vec![" travel ".into(), " ".into(), "".into()])), ["travel"]);
        assert_eq!(trimmed_list(None), Vec::<String>::new());
        assert_eq!(count_words("  Ferry from\nDar es   Salaam. "), 5);
        assert_eq!(present(Some(String::new())), None);
    }
}
