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

/// How many steps each of latitude and longitude is cut into for a cell
/// number: 2^31, which is under two centimetres on the ground.
const STEPS: f64 = 2_147_483_647.0;
const BITS: u32 = 31;

fn spread(value: u32) -> u64 {
    let mut bits = u64::from(value);
    bits = (bits | (bits << 16)) & 0x0000_FFFF_0000_FFFF;
    bits = (bits | (bits << 8)) & 0x00FF_00FF_00FF_00FF;
    bits = (bits | (bits << 4)) & 0x0F0F_0F0F_0F0F_0F0F;
    bits = (bits | (bits << 2)) & 0x3333_3333_3333_3333;
    (bits | (bits << 1)) & 0x5555_5555_5555_5555
}

fn gathered(bits: u64) -> u32 {
    let mut bits = bits & 0x5555_5555_5555_5555;
    bits = (bits | (bits >> 1)) & 0x3333_3333_3333_3333;
    bits = (bits | (bits >> 2)) & 0x0F0F_0F0F_0F0F_0F0F;
    bits = (bits | (bits >> 4)) & 0x00FF_00FF_00FF_00FF;
    bits = (bits | (bits >> 8)) & 0x0000_FFFF_0000_FFFF;
    (bits | (bits >> 16)) as u32
}

fn steps(latitude: f64, longitude: f64) -> (u32, u32) {
    let step = |part: f64| (part.clamp(0.0, 1.0) * STEPS) as u32;
    (step((latitude + 90.0) / 180.0), step((longitude + 180.0) / 360.0))
}

/// The cell a point is in, as one number: the steps of its latitude and
/// of its longitude with their bits taken in turn. Points near each other
/// mostly have numbers near each other, so an ordered index of the
/// numbers finds the points of a place in a few runs of its keys.
pub fn cell(latitude: f64, longitude: f64) -> i64 {
    let (north, east) = steps(latitude, longitude);
    ((spread(north) << 1) | spread(east)) as i64
}

/// Where a cell is, to within its own size.
pub fn place_of(cell: i64) -> (f64, f64) {
    let cell = cell as u64;
    let (north, east) = (gathered(cell >> 1), gathered(cell));
    (
        f64::from(north) / STEPS * 180.0 - 90.0,
        f64::from(east) / STEPS * 360.0 - 180.0,
    )
}

/// Runs of cell numbers that between them hold every cell of a box, and
/// as few others as `most` runs allow. Each run is its first and last
/// number. The box is cut in four again and again: a quarter wholly
/// inside is a run, one wholly outside is dropped, and the rest are cut
/// further until there would be too many.
fn runs_of_box(south_west: (f64, f64), north_east: (f64, f64), most: usize, runs: &mut Vec<(i64, i64)>) {
    let (south, west) = steps(south_west.0, south_west.1);
    let (north, east) = steps(north_east.0, north_east.1);
    // A square of cells: its southmost and westmost steps, and how many
    // times the whole has been cut to reach it.
    let run_of = |(low_north, low_east, cuts): (u32, u32, u32)| {
        let first = (spread(low_north) << 1) | spread(low_east);
        let cells = 1u64 << (2 * (BITS - cuts));
        (first as i64, (first + (cells - 1)) as i64)
    };
    let mut whole = Vec::new();
    let mut partly = vec![(0u32, 0u32, 0u32)];
    while !partly.is_empty() && partly[0].2 < BITS && whole.len() + partly.len() <= most {
        let mut cut = Vec::new();
        for (low_north, low_east, cuts) in partly {
            let side = 1u32 << (BITS - cuts - 1);
            for (north_half, east_half) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let (low_north, low_east) = (low_north + north_half * side, low_east + east_half * side);
                let (high_north, high_east) = (low_north + (side - 1), low_east + (side - 1));
                if high_north < south || low_north > north || high_east < west || low_east > east {
                    continue;
                }
                let inside = low_north >= south && high_north <= north && low_east >= west && high_east <= east;
                match inside {
                    true => whole.push((low_north, low_east, cuts + 1)),
                    false => cut.push((low_north, low_east, cuts + 1)),
                }
            }
        }
        partly = cut;
    }
    runs.extend(whole.into_iter().chain(partly).map(run_of));
}

/// Runs of cell numbers that between them hold every point within so
/// many metres of a place. They hold others too: what is found in them is
/// still to be measured.
pub fn runs_within(from: (f64, f64), metres: f64) -> Vec<(i64, i64)> {
    let everywhere = vec![(0, i64::MAX)];
    let turn = metres / EARTH_RADIUS;
    if !turn.is_finite() || turn >= std::f64::consts::FRAC_PI_2 {
        return everywhere;
    }
    // A little over, so that rounding never leaves a point out.
    let spare = 1e-6;
    let (south, north) = (from.0 - turn.to_degrees() - spare, from.0 + turn.to_degrees() + spare);
    let mut runs = Vec::new();
    let most = 48;
    if south <= -90.0 || north >= 90.0 {
        // The circle holds a pole, so it reaches every longitude.
        runs_of_box((south.max(-90.0), -180.0), (north.min(90.0), 180.0), most, &mut runs);
    } else {
        let wide = (turn.sin() / from.0.to_radians().cos()).min(1.0).asin().to_degrees() + spare;
        let (west, east) = (from.1 - wide, from.1 + wide);
        if wide >= 180.0 {
            runs_of_box((south, -180.0), (north, 180.0), most, &mut runs);
        } else if west < -180.0 {
            runs_of_box((south, west + 360.0), (north, 180.0), most / 2, &mut runs);
            runs_of_box((south, -180.0), (north, east), most / 2, &mut runs);
        } else if east > 180.0 {
            runs_of_box((south, west), (north, 180.0), most / 2, &mut runs);
            runs_of_box((south, -180.0), (north, east - 360.0), most / 2, &mut runs);
        } else {
            runs_of_box((south, west), (north, east), most, &mut runs);
        }
    }
    runs.sort_unstable();
    let mut joined: Vec<(i64, i64)> = Vec::with_capacity(runs.len());
    for (first, last) in runs {
        match joined.last_mut() {
            Some(before) if before.1.saturating_add(1) >= first => before.1 = before.1.max(last),
            _ => joined.push((first, last)),
        }
    }
    joined
}

/// The name an index of a point field's cells gives as its one field.
pub fn cell_field(field: &str) -> String {
    format!("cell({field})")
}

/// The point field an index field written by [`cell_field`] is of.
pub fn field_of_cell(index_field: &str) -> Option<&str> {
    index_field.strip_prefix("cell(")?.strip_suffix(')')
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

    #[test]
    fn the_runs_of_a_circle_hold_every_point_in_it_and_few_outside() {
        // A cell number gives back its place.
        let (latitude, longitude) = place_of(cell(6.5244, 3.3792));
        assert!((latitude - 6.5244).abs() < 1e-6 && (longitude - 3.3792).abs() < 1e-6);
        let held = |runs: &[(i64, i64)], at: (f64, f64)| {
            let number = cell(at.0, at.1);
            runs.iter().any(|(first, last)| (*first..=*last).contains(&number))
        };
        // A deterministic scatter of points over the whole earth.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64
        };
        let scattered: Vec<(f64, f64)> = (0..4000).map(|_| (next() * 180.0 - 90.0, next() * 360.0 - 180.0)).collect();
        for (from, radius) in [
            ((6.5244, 3.3792), 5_000.0),
            ((6.5244, 3.3792), 2_000_000.0),
            ((0.0, 179.99), 300_000.0),
            ((89.5, 10.0), 200_000.0),
            ((-45.0, -179.0), 9_000_000.0),
            ((51.5, 0.0), 30_000_000.0),
        ] {
            let runs = runs_within(from, radius);
            assert!(runs.len() <= 60, "{} runs", runs.len());
            assert!(held(&runs, from));
            let mut inside = 0;
            let mut taken = 0;
            for at in &scattered {
                let near = metres(from, *at) <= radius;
                inside += usize::from(near);
                taken += usize::from(held(&runs, *at));
                assert!(!near || held(&runs, *at), "{at:?} is within {radius} of {from:?} and in no run");
            }
            assert!(taken >= inside);
        }
        // A small circle takes a small part of the earth: none of these.
        let runs = runs_within((6.5244, 3.3792), 5_000.0);
        assert!(scattered.iter().filter(|at| held(&runs, **at)).count() <= 2);
        assert!(!held(&runs, (6.7, 3.3792)));
        assert!(held(&runs, (6.56, 3.3792)));
    }
}
