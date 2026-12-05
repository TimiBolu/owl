//! Points on the earth, and how far apart they are.
//!
//! A point is a list of two numbers, `[latitude, longitude]`, in degrees:
//! it is written, stored and returned as that list. A field declared
//! `Point` takes nothing else, so its values are always in range.

use crate::document::Value;
use crate::error::{OQLError, OQLResult};

/// The mean radius of the earth, in metres.
const EARTH_RADIUS: f64 = 6_371_008.8;

/// The latitude and longitude of a list of two numbers, whatever they are.
/// `None` for anything that is not such a list.
pub fn pair(value: &Value) -> Option<(f64, f64)> {
    let Value::List(items) = value else {
        return None;
    };
    let number = |item: &Value| match item {
        Value::Float(number) => Some(*number),
        Value::Integer(number) => Some(*number as f64),
        _ => None,
    };
    match items.as_slice() {
        [latitude, longitude] => Some((number(latitude)?, number(longitude)?)),
        _ => None,
    }
}

/// Why two numbers are not a point, or `None` when they are one.
pub fn out_of_range(latitude: f64, longitude: f64) -> Option<String> {
    if !latitude.is_finite() || !longitude.is_finite() {
        return Some("a point holds two finite numbers".to_string());
    }
    if !(-90.0..=90.0).contains(&latitude) {
        return Some(format!("a point is [latitude, longitude], and latitude {latitude} is not between -90 and 90"));
    }
    if !(-180.0..=180.0).contains(&longitude) {
        return Some(format!("a point is [latitude, longitude], and longitude {longitude} is not between -180 and 180"));
    }
    None
}

/// A value as a point, for a function or a search named `what`.
pub fn point(what: &str, value: &Value) -> OQLResult<(f64, f64)> {
    let failed = |message: String| OQLError::FunctionError { message };
    let Some((latitude, longitude)) = pair(value) else {
        return Err(failed(format!(
            "{what} takes a point, [latitude, longitude], and was given {}",
            value.to_string_repr()
        )));
    };
    match out_of_range(latitude, longitude) {
        Some(why) => Err(failed(format!("{what}: {why}"))),
        None => Ok((latitude, longitude)),
    }
}

/// How far apart two points are along the surface, in metres.
pub fn metres(from: (f64, f64), to: (f64, f64)) -> f64 {
    let (lat1, lat2) = (from.0.to_radians(), to.0.to_radians());
    let (dlat, dlng) = (lat2 - lat1, (to.1 - from.1).to_radians());
    let a = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlng / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS * a.sqrt().min(1.0).asin()
}

/// Whether a point is in the box with these two opposite corners. The
/// corners are given south-west then north-east, so a box whose west is
/// east of its east is one that crosses the line where longitude turns
/// from 180 to -180.
pub fn in_box(point: (f64, f64), south_west: (f64, f64), north_east: (f64, f64)) -> bool {
    let north_south = point.0 >= south_west.0 && point.0 <= north_east.0;
    let east_west = match south_west.1 <= north_east.1 {
        true => point.1 >= south_west.1 && point.1 <= north_east.1,
        false => point.1 >= south_west.1 || point.1 <= north_east.1,
    };
    north_south && east_west
}

/// `distance(a, b)` of two points, when that is what they are: two plain
/// lists of two numbers. `None` leaves them to be read as vectors, which
/// is what a packed vector always is.
pub fn distance(args: &[Value]) -> Option<OQLResult<Value>> {
    let [a, b] = args else {
        return None;
    };
    pair(a)?;
    pair(b)?;
    Some((|| Ok(Value::Float(metres(point("distance()", a)?, point("distance()", b)?))))())
}

/// The functions of points, by name.
pub const FUNCTIONS: [(&str, fn(&[Value]) -> OQLResult<Value>); 1] = [("within", |args| match args {
    [Value::Null, _, _] => Ok(Value::Boolean(false)),
    [at, south_west, north_east] => Ok(Value::Boolean(in_box(
        point("within()", at)?,
        point("within()", south_west)?,
        point("within()", north_east)?,
    ))),
    _ => Err(OQLError::FunctionError {
        message: format!(
            "within() takes a point and the south-west and north-east corners of a box, and was given {} values",
            args.len()
        ),
    }),
})];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances_are_those_of_the_earth() {
        let (lagos, london) = ((6.5244, 3.3792), (51.5074, -0.1278));
        let far = metres(lagos, london);
        assert!((far - 5_000_000.0).abs() < 60_000.0, "{far}");
        assert_eq!(metres(lagos, lagos), 0.0);
        // A degree of latitude is about 111 km anywhere.
        let degree = metres((10.0, 20.0), (11.0, 20.0));
        assert!((degree - 111_195.0).abs() < 200.0, "{degree}");
        // Across the line where longitude turns over, near is near.
        assert!(metres((0.0, 179.9), (0.0, -179.9)) < 23_000.0);
    }

    #[test]
    fn a_box_may_cross_the_line_where_longitude_turns_over() {
        assert!(in_box((1.0, 1.0), (0.0, 0.0), (2.0, 2.0)));
        assert!(!in_box((3.0, 1.0), (0.0, 0.0), (2.0, 2.0)));
        assert!(in_box((0.0, -179.5), (-1.0, 179.0), (1.0, -179.0)));
        assert!(!in_box((0.0, 0.0), (-1.0, 179.0), (1.0, -179.0)));
    }

    #[test]
    fn only_a_list_of_two_numbers_in_range_is_a_point() {
        let list = |items: &[f64]| Value::List(items.iter().map(|n| Value::Float(*n)).collect());
        assert_eq!(pair(&list(&[6.5, 3.3])), Some((6.5, 3.3)));
        assert_eq!(pair(&list(&[1.0, 2.0, 3.0])), None);
        assert!(point("x", &list(&[91.0, 0.0])).is_err());
        assert!(point("x", &list(&[0.0, 181.0])).is_err());
        assert!(distance(&[list(&[0.0, 0.0]), Value::Vector(vec![0.0, 1.0])]).is_none());
    }
}
