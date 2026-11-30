//! Reads a Google Maps Timeline export (the .json the phone's Timeline settings "Export" makes, or
//! the older Takeout files) and turns it into one GPS track per day.
//!
//! Three layouts are understood, all by looking for the fields they are known to have, so a
//! file that has changed a little still gives what it can:
//!  * phone export: `semanticSegments` (with `timelinePath` points) and `rawSignals` (GPS fixes);
//!    older iPhone exports are a bare list of such segments with `geo:lat,lng` points;
//!  * Takeout `Records.json`: `locations` with `latitudeE7`, `longitudeE7` and a timestamp;
//!  * Takeout monthly files: `timelineObjects` with `activitySegment.simplifiedRawPath.points`.
//!
//! The days are written as small `.kml` files into the tracks folder (see `tracks.rs`), so
//! cleaning, snapping and replay work on them like on any other track and a big export is only
//! read once.

use crate::json::{self, Json};
use crate::kml::parse_time;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug)]
pub struct Fix {
    /// Seconds since 1970 (UTC).
    pub t: f64,
    pub lon: f64,
    pub lat: f64,
}

pub struct Day {
    /// Local calendar date, "2026-11-28".
    pub date: String,
    /// Seconds east of UTC at the start of the day's first fix (for the clock times in the name).
    pub offset_s: i64,
    /// The day's movement, split wherever the phone was quiet for a while.
    pub stretches: Vec<Vec<Fix>>,
}

pub struct Found {
    pub days: Vec<Day>,
    /// Days left out because the file reaches further back than `MAX_DAYS`.
    pub older_dropped: usize,
}

/// Raw GPS fixes are used for a day when there are at least this many; otherwise the (sparser)
/// path Google worked out. Mixing the two would draw the same trip twice, slightly apart.
const RAW_MIN_FIXES: usize = 20;
/// Fixes that admit to being worse than this are ignored (cell and WiFi guesses).
const MAX_ACCURACY_M: f64 = 60.0;
/// Quiet for this long ends a stretch.
const STRETCH_GAP_S: f64 = 900.0;
/// A day that moved less than this is not worth a track.
const MIN_TRACK_KM: f64 = 0.1;
/// A run of fixes that stays within this many metres for `STAY_SECS` is someone standing still:
/// only its first and last fix are kept, instead of a scribble.
const STAY_RADIUS_M: f64 = 30.0;
const STAY_SECS: f64 = 300.0;
/// The most recent this many days are kept (about thirteen years): effectively everything, but a
/// damaged file cannot fill the tracks folder without end.
pub const MAX_DAYS: usize = 5000;
const EARTH_M: f64 = 6_371_000.0;

// ------------------------------------------------------------------ small readers

fn valid(lon: f64, lat: f64) -> bool {
    lon.is_finite() && lat.is_finite() && lon.abs() <= 180.0 && lat.abs() <= 90.0 && !(lon == 0.0 && lat == 0.0)
}

/// "37.77°, -122.41°", "geo:37.77,-122.41" or "37.77,-122.41" as (lon, lat).
fn latlng(s: &str) -> Option<(f64, f64)> {
    let s = s.trim().trim_start_matches("geo:");
    let mut it = s.split(',');
    let num = |t: &str| t.split(';').next().unwrap_or("").trim().trim_end_matches('°').trim().parse::<f64>().ok();
    let lat = num(it.next()?)?;
    let lon = num(it.next()?)?;
    valid(lon, lat).then_some((lon, lat))
}

/// A time given as an ISO string, as milliseconds (number or digit string) since 1970, or as
/// seconds since 1970.
fn when(v: &Json) -> Option<f64> {
    match v {
        Json::Str(s) => {
            let s = s.trim();
            if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) {
                s.parse::<f64>().ok().map(|ms| if ms > 1e11 { ms / 1000.0 } else { ms })
            } else {
                parse_time(s)
            }
        }
        Json::Num(n) => Some(if *n > 1e11 { n / 1000.0 } else { *n }),
        _ => None,
    }
}

/// The "+hh:mm" at the end of an ISO time, in seconds. `None` for "Z" (the zone is not said).
fn offset_s(text: &str) -> Option<i64> {
    let t = text.trim();
    if !t.is_ascii() || t.len() < 20 {
        return None;
    }
    let mut rest = &t[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let sign = match rest.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits: String = rest[1..].chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 2 {
        return None;
    }
    let h = digits[..2].parse::<i64>().ok()?;
    let m = if digits.len() >= 4 { digits[2..4].parse::<i64>().ok()? } else { 0 };
    Some(sign * (h * 3600 + m * 60))
}

/// The offset from UTC in force at time `t`: the one the file's own timestamps used, or failing
/// that the sun's (one hour per 15 degrees of longitude), which puts midnight in the right place.
fn local_offset(table: &[(f64, i64)], t: f64, lon: f64) -> i64 {
    if table.is_empty() {
        return (lon / 15.0).round() as i64 * 3600;
    }
    let i = table.partition_point(|e| e.0 <= t);
    table[i.saturating_sub(1)].1
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

fn date_text(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn iso(t: f64) -> String {
    let s = t.floor() as i64;
    let (y, m, d) = civil_from_days(s.div_euclid(86_400));
    let r = s.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", r / 3600, r % 3600 / 60, r % 60)
}

fn clock(t: f64, offset: i64) -> String {
    let r = (t.floor() as i64 + offset).rem_euclid(86_400);
    format!("{:02}:{:02}", r / 3600, r % 3600 / 60)
}

fn dist_m(a: &Fix, b: &Fix) -> f64 {
    let (la, lb) = (a.lat.to_radians(), b.lat.to_radians());
    let dx = (b.lon - a.lon).to_radians() * ((la + lb) / 2.0).cos();
    EARTH_M * (dx * dx + (lb - la) * (lb - la)).sqrt()
}

// ------------------------------------------------------------------ reading the JSON

#[derive(Default)]
struct Collected {
    /// GPS fixes as the phone recorded them.
    raw: Vec<Fix>,
    /// Points of the path Google worked out (also timed).
    path: Vec<Fix>,
    /// (UTC time, seconds east of UTC) wherever a timestamp said which.
    offsets: Vec<(f64, i64)>,
}

fn note_offset(c: &mut Collected, text: Option<&str>, t: Option<f64>) {
    if let (Some(text), Some(t)) = (text, t) {
        if let Some(o) = offset_s(text) {
            c.offsets.push((t, o));
        }
    }
}

fn segment(c: &mut Collected, s: &Json) {
    let start_text = s.str_at("startTime");
    let start = s.get("startTime").and_then(when);
    note_offset(c, start_text, start);
    let Some(points) = s.get("timelinePath").and_then(Json::as_arr) else { return };
    for p in points {
        let Some((lon, lat)) = p.get("point").and_then(Json::as_str).and_then(latlng) else { continue };
        let t = p.get("time").and_then(when).or_else(|| {
            // iPhone exports give minutes after the segment's start
            let m = match p.get("durationMinutesOffsetFromStartTime")? {
                Json::Str(s) => s.trim().parse::<f64>().ok()?,
                Json::Num(n) => *n,
                _ => return None,
            };
            Some(start? + m * 60.0)
        });
        if let Some(t) = t {
            c.path.push(Fix { t, lon, lat });
        }
    }
}

fn position(c: &mut Collected, p: &Json) {
    let ll = ["LatLng", "latLng", "latlng"].iter().find_map(|k| p.str_at(k)).and_then(latlng);
    let Some((lon, lat)) = ll else { return };
    if p.get("accuracyMeters").and_then(Json::as_f64).map_or(false, |a| a > MAX_ACCURACY_M) {
        return;
    }
    let Some(t) = p.get("timestamp").and_then(when) else { return };
    note_offset(c, p.str_at("timestamp"), Some(t));
    c.raw.push(Fix { t, lon, lat });
}

/// A `latitudeE7` / `longitudeE7` entry (Takeout).
fn e7_fix(out: &mut Vec<Fix>, l: &Json) {
    let (Some(lat), Some(lon)) = (l.get("latitudeE7").and_then(Json::as_f64), l.get("longitudeE7").and_then(Json::as_f64)) else { return };
    let (lat, lon) = (lat / 1e7, lon / 1e7);
    if !valid(lon, lat) {
        return;
    }
    let acc = l.get("accuracy").or_else(|| l.get("accuracyMeters")).and_then(Json::as_f64);
    if acc.map_or(false, |a| a > MAX_ACCURACY_M) {
        return;
    }
    if let Some(t) = l.get("timestamp").or_else(|| l.get("timestampMs")).and_then(when) {
        out.push(Fix { t, lon, lat });
    }
}

fn collect(root: &Json) -> Result<Collected, String> {
    let mut c = Collected::default();
    let mut known = false;
    let segments = match root {
        Json::Arr(a) => Some(&a[..]),
        _ => root.get("semanticSegments").and_then(Json::as_arr),
    };
    if let Some(segs) = segments {
        known = true;
        for s in segs {
            segment(&mut c, s);
        }
    }
    if let Some(raw) = root.get("rawSignals").and_then(Json::as_arr) {
        known = true;
        for r in raw {
            if let Some(p) = r.get("position") {
                position(&mut c, p);
            }
        }
    }
    if let Some(locs) = root.get("locations").and_then(Json::as_arr) {
        known = true;
        for l in locs {
            e7_fix(&mut c.raw, l);
        }
    }
    if let Some(objs) = root.get("timelineObjects").and_then(Json::as_arr) {
        known = true;
        for o in objs {
            let pts = o.get("activitySegment").and_then(|a| a.get("simplifiedRawPath")).and_then(|p| p.get("points")).and_then(Json::as_arr);
            for p in pts.unwrap_or(&[]) {
                e7_fix(&mut c.path, p);
            }
        }
    }
    if known {
        Ok(c)
    } else {
        Err("not a Google Maps Timeline file".to_string())
    }
}

// ------------------------------------------------------------------ making days

/// Standing still leaves a scribble of GPS noise: collapse each long stay to its two ends.
fn collapse_stays(f: Vec<Fix>) -> Vec<Fix> {
    let mut out = Vec::with_capacity(f.len());
    let mut i = 0;
    while i < f.len() {
        let mut j = i;
        while j + 1 < f.len() && dist_m(&f[i], &f[j + 1]) < STAY_RADIUS_M {
            j += 1;
        }
        if j > i && f[j].t - f[i].t >= STAY_SECS {
            out.push(f[i]);
            out.push(f[j]);
            i = j + 1;
        } else {
            out.push(f[i]);
            i += 1;
        }
    }
    out
}

fn stretches(mut f: Vec<Fix>) -> Vec<Vec<Fix>> {
    f.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    f.dedup_by(|b, a| b.t == a.t);
    let f = collapse_stays(f);
    let mut out: Vec<Vec<Fix>> = Vec::new();
    for p in f {
        match out.last_mut() {
            Some(s) if p.t - s.last().map_or(0.0, |l| l.t) <= STRETCH_GAP_S => s.push(p),
            _ => out.push(vec![p]),
        }
    }
    out.retain(|s| s.len() >= 2);
    out
}

fn group(v: &[Fix], offsets: &[(f64, i64)]) -> BTreeMap<i64, Vec<Fix>> {
    let mut m: BTreeMap<i64, Vec<Fix>> = BTreeMap::new();
    for p in v {
        let off = local_offset(offsets, p.t, p.lon);
        m.entry(((p.t + off as f64) / 86_400.0).floor() as i64).or_default().push(*p);
    }
    m
}

/// Every day of movement in a Timeline file, oldest first.
pub fn days(text: &str) -> Result<Found, String> {
    let text = text.trim_start_matches('\u{feff}');
    let root = json::parse(text)?;
    let mut c = collect(&root)?;
    drop(root);
    c.offsets.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut raw = group(&c.raw, &c.offsets);
    let mut path = group(&c.path, &c.offsets);
    let keys: BTreeSet<i64> = raw.keys().chain(path.keys()).copied().collect();
    let mut out: Vec<Day> = Vec::new();
    for k in keys {
        let (r, p) = (raw.remove(&k).unwrap_or_default(), path.remove(&k).unwrap_or_default());
        let fixes = if r.len() >= RAW_MIN_FIXES || p.len() < 2 { r } else { p };
        let st = stretches(fixes);
        let km: f64 = st.iter().map(|s| s.windows(2).map(|w| dist_m(&w[0], &w[1])).sum::<f64>()).sum::<f64>() / 1000.0;
        let Some(first) = st.first().and_then(|s| s.first()) else { continue };
        if km < MIN_TRACK_KM {
            continue;
        }
        let offset_s = local_offset(&c.offsets, first.t, first.lon);
        out.push(Day { date: date_text(k), offset_s, stretches: st });
    }
    let older_dropped = out.len().saturating_sub(MAX_DAYS);
    out.drain(..older_dropped);
    Ok(Found { days: out, older_dropped })
}

// ------------------------------------------------------------------ writing the KML

/// "Timeline_2026-11-28.kml": the same day of a newer export replaces the older file.
pub fn file_name(d: &Day) -> String {
    format!("Timeline_{}.kml", d.date)
}

/// The day as a KML document: one `gx:Track` (times and positions) per stretch.
pub fn kml(d: &Day) -> String {
    let first = d.stretches.first().and_then(|s| s.first()).map_or(0.0, |p| p.t);
    let last = d.stretches.last().and_then(|s| s.last()).map_or(0.0, |p| p.t);
    // the range in the name is what the app shows as the walk's hours
    let name = format!("{} {}-{}", d.date, clock(first, d.offset_s), clock(last, d.offset_s));
    let mut s = String::with_capacity(d.stretches.iter().map(|x| x.len()).sum::<usize>() * 70 + 400);
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<kml xmlns=\"http://www.opengis.net/kml/2.2\" xmlns:gx=\"http://www.google.com/kml/ext/2.2\"><Document><Placemark>\n");
    s.push_str(&format!("<name>{name}</name>\n"));
    for st in &d.stretches {
        s.push_str("<gx:Track>\n");
        for p in st {
            s.push_str(&format!("<when>{}</when><gx:coord>{:.6} {:.6} 0</gx:coord>\n", iso(p.t), p.lon, p.lat));
        }
        s.push_str("</gx:Track>\n");
    }
    s.push_str("</Placemark></Document></kml>\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A walk heading east: one fix every `step` seconds from `t0`, 7 m apart.
    fn walk(t0: &str, n: usize, step: f64, lat: f64, lon0: f64) -> Vec<(String, f64, f64)> {
        let base = parse_time(t0).unwrap();
        (0..n).map(|i| (iso(base + i as f64 * step), lat, lon0 + i as f64 * 0.00008)).collect()
    }

    fn raw_signals(fixes: &[(String, f64, f64)], acc: f64) -> String {
        let items: Vec<String> = fixes
            .iter()
            .map(|(t, lat, lon)| format!(r#"{{"position":{{"LatLng":"{lat:.6}°, {lon:.6}°","accuracyMeters":{acc},"source":"GPS","timestamp":"{t}"}}}}"#))
            .collect();
        items.join(",")
    }

    #[test]
    fn small_readers() {
        assert_eq!(latlng("37.7749°, -122.4194°"), Some((-122.4194, 37.7749)));
        assert_eq!(latlng("geo:37.5,-122.5"), Some((-122.5, 37.5)));
        assert_eq!(latlng("geo:37.5,-122.5;u=12"), Some((-122.5, 37.5)));
        assert_eq!(latlng("0°, 0°"), None);
        assert_eq!(latlng("200°, 10°"), None);
        assert_eq!(latlng("nonsense"), None);
        assert_eq!(offset_s("2026-11-28T14:05:00.000-08:00"), Some(-8 * 3600));
        assert_eq!(offset_s("2026-11-28T14:05:00+05:30"), Some(5 * 3600 + 1800));
        assert_eq!(offset_s("2026-11-28T14:05:00Z"), None);
        assert_eq!(date_text(0), "1970-01-01");
        assert_eq!(date_text(20_785), "2026-11-28");
        assert_eq!(iso(1_795_867_205.0), "2026-11-28T12:00:05Z");
        assert_eq!(clock(1_795_867_205.0, -8 * 3600), "04:00");
        assert_eq!(when(&Json::Str("1795867200000".into())), Some(1_795_867_200.0));
        assert_eq!(when(&Json::Num(1_795_867_200_000.0)), Some(1_795_867_200.0));
    }

    #[test]
    fn phone_export_path_points_become_a_timed_day() {
        let doc = r#"{"semanticSegments":[
          {"startTime":"2026-11-28T09:00:00.000-08:00","endTime":"2026-11-28T09:30:00.000-08:00",
           "timelinePath":[
             {"point":"37.7800°, -122.4000°","time":"2026-11-28T09:00:00.000-08:00"},
             {"point":"37.7810°, -122.4010°","time":"2026-11-28T09:05:00.000-08:00"},
             {"point":"37.7820°, -122.4020°","time":"2026-11-28T09:10:00.000-08:00"}]},
          {"startTime":"2026-11-28T10:00:00.000-08:00","endTime":"2026-11-28T10:05:00.000-08:00",
           "visit":{"topCandidate":{"placeLocation":{"latLng":"37.7°, -122.4°"}}}}
        ],"rawSignals":[],"userLocationProfile":{}}"#;
        let f = days(doc).unwrap();
        assert_eq!(f.days.len(), 1);
        let d = &f.days[0];
        assert_eq!(d.date, "2026-11-28");
        assert_eq!(d.stretches.len(), 1);
        assert_eq!(d.stretches[0].len(), 3);
        assert_eq!(d.offset_s, -8 * 3600);
        // and the KML it writes is read back by the app's own KML reader, times intact
        let k = kml(d);
        let t = crate::kml::parse(&k, "x");
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].name, "2026-11-28 09:00-09:10");
        assert_eq!(t[0].segs[0].len(), 3);
        assert_eq!(t[0].times[0].len(), 3);
        assert_eq!(t[0].times[0][1] - t[0].times[0][0], 300.0);
        assert_eq!(crate::kml::name_span_secs(&t[0].name), Some(600.0));
        assert_eq!(file_name(d), "Timeline_2026-11-28.kml");
    }

    #[test]
    fn raw_signals_win_when_plentiful_and_poor_fixes_are_dropped() {
        let good = walk("2026-11-28T17:00:00-08:00", 40, 5.0, 37.78, -122.40);
        let mut bad = walk("2026-11-28T17:10:00-08:00", 10, 5.0, 37.90, -122.40);
        bad.truncate(10);
        let doc = format!(
            r#"{{"semanticSegments":[{{"startTime":"2026-11-28T17:00:00.000-08:00","timelinePath":[
                {{"point":"37.7°, -122.4°","time":"2026-11-28T17:00:00.000-08:00"}},{{"point":"37.71°, -122.4°","time":"2026-11-28T17:09:00.000-08:00"}}]}}],
               "rawSignals":[{},{}]}}"#,
            raw_signals(&good, 12.0),
            raw_signals(&bad, 150.0)
        );
        let f = days(&doc).unwrap();
        assert_eq!(f.days.len(), 1);
        let n: usize = f.days[0].stretches.iter().map(|s| s.len()).sum();
        assert_eq!(n, 40, "the 150 m fixes and the sparse path are both left out");
        assert!(f.days[0].stretches[0][0].lat < 37.79);
    }

    #[test]
    fn takeout_records_split_the_day_where_the_sun_does() {
        // 02:00 UTC on the 29th is 6 pm on the 28th in San Francisco: still the 28th
        let mut items = Vec::new();
        for i in 0..30 {
            let t = parse_time("2026-11-29T02:00:00Z").unwrap() + i as f64 * 10.0;
            items.push(format!(r#"{{"latitudeE7":{},"longitudeE7":{},"timestamp":"{}","accuracy":15}}"#, 377_800_000 + i * 800, -1_224_000_000i64 + i * 900, iso(t)));
        }
        let doc = format!(r#"{{"locations":[{}]}}"#, items.join(","));
        let f = days(&doc).unwrap();
        assert_eq!(f.days.len(), 1);
        assert_eq!(f.days[0].date, "2026-11-28");
        // 18:00 local, by the same rule
        assert!(kml(&f.days[0]).contains("<name>2026-11-28 18:00-18:04</name>"));
    }

    #[test]
    fn older_iphone_list_with_geo_points() {
        let doc = r#"[{"startTime":"2026-11-28T09:00:00.000+09:00","endTime":"2026-11-28T09:20:00.000+09:00",
            "timelinePath":[{"point":"geo:35.6800,139.7600","durationMinutesOffsetFromStartTime":"0"},
                            {"point":"geo:35.6810,139.7610","durationMinutesOffsetFromStartTime":"4"},
                            {"point":"geo:35.6820,139.7620","durationMinutesOffsetFromStartTime":"9"}]}]"#;
        let f = days(doc).unwrap();
        assert_eq!(f.days.len(), 1);
        assert_eq!(f.days[0].offset_s, 9 * 3600);
        assert_eq!(f.days[0].stretches[0][2].t - f.days[0].stretches[0][0].t, 540.0);
    }

    #[test]
    fn takeout_monthly_file_uses_the_simplified_path() {
        let doc = r#"{"timelineObjects":[{"placeVisit":{"location":{"latitudeE7":377000000,"longitudeE7":-1224000000}}},
          {"activitySegment":{"simplifiedRawPath":{"points":[
            {"latE7":1,"latitudeE7":377800000,"longitudeE7":-1224000000,"timestampMs":"1795900000000","accuracyMeters":10},
            {"latitudeE7":377810000,"longitudeE7":-1224010000,"timestampMs":"1795900060000","accuracyMeters":10},
            {"latitudeE7":377820000,"longitudeE7":-1224020000,"timestampMs":"1795900120000","accuracyMeters":10}]}}}]}"#;
        let f = days(doc).unwrap();
        assert_eq!(f.days.len(), 1);
        assert_eq!(f.days[0].stretches[0].len(), 3);
    }

    #[test]
    fn standing_still_leaves_no_scribble_and_quiet_spells_split_stretches() {
        let mut fixes: Vec<(String, f64, f64)> = Vec::new();
        // ten minutes at home, jittering within a few metres
        for i in 0..60 {
            let jitter = ((i * 7) % 5) as f64 * 0.00001;
            fixes.push((iso(parse_time("2026-11-28T08:00:00-08:00").unwrap() + i as f64 * 10.0), 37.78 + jitter, -122.40 + jitter));
        }
        // a walk away
        fixes.extend(walk("2026-11-28T08:10:00-08:00", 30, 5.0, 37.78, -122.40));
        // an hour of silence, then another walk
        fixes.extend(walk("2026-11-28T09:30:00-08:00", 30, 5.0, 37.79, -122.40));
        let doc = format!(r#"{{"rawSignals":[{}]}}"#, raw_signals(&fixes, 10.0));
        let f = days(&doc).unwrap();
        assert_eq!(f.days.len(), 1);
        let st = &f.days[0].stretches;
        assert_eq!(st.len(), 2, "the hour of silence splits the day");
        // 2 ends of the stay + 30 walking fixes (minus the walk's first, which sits in the stay)
        assert!(st[0].len() <= 33, "{}", st[0].len());
        assert_eq!(st[1].len(), 30);
    }

    #[test]
    fn a_day_that_hardly_moved_is_skipped_and_other_files_are_refused() {
        let still: Vec<(String, f64, f64)> = (0..50).map(|i| (iso(parse_time("2026-11-28T12:00:00Z").unwrap() + i as f64 * 60.0), 37.78, -122.40)).collect();
        let doc = format!(r#"{{"rawSignals":[{}]}}"#, raw_signals(&still, 10.0));
        assert_eq!(days(&doc).unwrap().days.len(), 0);
        assert!(days(r#"{"hello":1}"#).is_err());
        assert!(days("not json").is_err());
        assert!(days("\u{feff}{\"rawSignals\":[]}").unwrap().days.is_empty());
    }
}
