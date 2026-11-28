//! A tidied copy of a GPS stretch, for showing next to the original (which is never changed).
//! Phones between tall buildings jump around: a fix lands 30 m off, the next is back on the
//! street. Two simple steps take most of that out:
//!
//! 0. With times: a fix that would need an impossible speed to reach (a phone standing still that
//!    drifts 150 m off and snaps back) is dropped.
//! 1. A point that sticks out sideways and comes straight back (a spike) is dropped.
//! 2. What is left is averaged with the few points on each side of it.
//!
//! The first and last points stay exactly where they were, and every kept point keeps its time, so
//! the cleaned track can be replayed like the original.

use crate::camera::{dot, normalize, scale, sub, V3};

const EARTH_M: f64 = 6_371_000.0;
/// A detour shorter than this is ordinary GPS noise, not a spike.
const SPIKE_MIN_M: f64 = 10.0;
/// A point is averaged with up to this many neighbours each way (per pass)...
const SMOOTH_STEPS: usize = 3;
/// ...but never with any further than this many metres along the path, so that widely spaced
/// fixes (driving) do not get their corners cut.
const SMOOTH_MAX_M: f64 = 40.0;
const PASSES: usize = 2;
/// A fix further from the last good one than this speed allows (plus a little slack for ordinary
/// error) is rejected. The speed is two and a half times the local typical speed, but at least this (m/s).
const GATE_FLOOR_MS: f64 = 4.0;
const GATE_MULT: f64 = 2.5;
const GATE_SLACK_M: f64 = 12.0;
/// Steps either side that the typical speed is taken over.
const GATE_WINDOW: usize = 20;
/// After this many rejections in a row the next fix is believed (the walker really did move).
const GATE_MAX_REJECTS: usize = 6;
/// A last fix that arrives after a silence this long (seconds) and far from the one before it has
/// nothing to back it up: indoors the phone often reports one wild position when it wakes up.
const END_GAP_S: f64 = 30.0;
const END_JUMP_M: f64 = 25.0;
/// ...and "long" is at least this many times the usual time between fixes, so a slow logging
/// interval (a fix a minute) does not make every last fix look suspicious.
const GAP_INTERVALS: f64 = 4.0;

/// The usual time between fixes (median), in seconds; 0 when there are fewer than two.
pub fn typical_interval(times: &[f64]) -> f64 {
    let mut d: Vec<f64> = times.windows(2).map(|w| (w[1] - w[0]).max(0.0)).collect();
    if d.is_empty() {
        return 0.0;
    }
    d.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    d[d.len() / 2]
}

/// Straight-line distance between two points on the globe, in metres (accurate for tiny steps).
pub fn dist_m(a: V3, b: V3) -> f64 {
    let d = sub(a, b);
    let chord = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    2.0 * (chord * 0.5).clamp(0.0, 1.0).asin() * EARTH_M
}

/// Indices of the fixes that are physically believable, judged from the times (see `GATE_*`).
fn speed_gate(pts: &[V3], times: &[f64]) -> Vec<usize> {
    let n = pts.len();
    let all: Vec<usize> = (0..n).collect();
    if n < 5 || times.len() != n {
        return all;
    }
    let speeds: Vec<f64> = (0..n - 1).map(|i| dist_m(pts[i], pts[i + 1]) / (times[i + 1] - times[i]).max(1.0)).collect();
    let vmax = |i: usize| {
        let lo = i.saturating_sub(GATE_WINDOW);
        let hi = (i + GATE_WINDOW).min(speeds.len());
        let mut w: Vec<f64> = speeds[lo..hi.max(lo)].to_vec();
        if w.is_empty() {
            return GATE_FLOOR_MS;
        }
        w.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        (GATE_MULT * w[w.len() / 2]).max(GATE_FLOOR_MS)
    };
    let mut keep = vec![0];
    let (mut anchor, mut rejects) = (0, 0);
    for i in 1..n {
        let dt = (times[i] - times[anchor]).max(1.0);
        if dist_m(pts[anchor], pts[i]) <= vmax(i) * dt + GATE_SLACK_M || rejects >= GATE_MAX_REJECTS {
            keep.push(i);
            anchor = i;
            rejects = 0;
        } else {
            rejects += 1;
        }
    }
    if keep.len() >= 4 {
        let (last, before) = (keep[keep.len() - 1], keep[keep.len() - 2]);
        if times[last] - times[before] > END_GAP_S.max(GAP_INTERVALS * typical_interval(times)) && dist_m(pts[last], pts[before]) > END_JUMP_M {
            keep.pop();
        }
    }
    if keep.len() < 3 {
        return all;
    }
    keep
}

/// Drops the points that jump out and straight back; returns the indices of the kept points.
fn despike(pts: &[V3]) -> Vec<usize> {
    let n = pts.len();
    let mut keep: Vec<usize> = Vec::with_capacity(n);
    for i in 0..n {
        if i == 0 || i + 1 == n {
            keep.push(i);
            continue;
        }
        let prev = pts[*keep.last().unwrap_or(&0)];
        let detour = dist_m(prev, pts[i]) + dist_m(pts[i], pts[i + 1]);
        let direct = dist_m(prev, pts[i + 1]);
        // an interior angle under about 60 degrees, with legs long enough to matter
        if detour > SPIKE_MIN_M && detour > 2.0 * direct + 6.0 {
            continue;
        }
        keep.push(i);
    }
    keep
}

/// One pass of triangular averaging along the path.
fn smooth(pts: &[V3]) -> Vec<V3> {
    let n = pts.len();
    if n < 3 {
        return pts.to_vec();
    }
    let mut along = vec![0.0; n];
    for i in 1..n {
        along[i] = along[i - 1] + dist_m(pts[i - 1], pts[i]);
    }
    let mut out = Vec::with_capacity(n);
    out.push(pts[0]);
    let (mut lo, mut hi) = (0usize, 0usize);
    for i in 1..n - 1 {
        while i - lo > SMOOTH_STEPS || along[i] - along[lo] > SMOOTH_MAX_M {
            lo += 1;
        }
        hi = hi.max(i);
        while hi + 1 < n && hi + 1 - i <= SMOOTH_STEPS && along[hi + 1] - along[i] <= SMOOTH_MAX_M {
            hi += 1;
        }
        while hi > i && (hi - i > SMOOTH_STEPS || along[hi] - along[i] > SMOOTH_MAX_M) {
            hi -= 1;
        }
        let mut sum = [0.0; 3];
        let mut wsum = 0.0;
        for j in lo..=hi {
            let w = 1.0 - (j as f64 - i as f64).abs() / (SMOOTH_STEPS as f64 + 1.0);
            let q = scale(pts[j], w);
            for k in 0..3 {
                sum[k] += q[k];
            }
            wsum += w;
        }
        out.push(if wsum > 0.0 { normalize(sum) } else { pts[i] });
    }
    out.push(pts[n - 1]);
    out
}

/// The tidied points and their times (empty when `times` was empty).
pub fn clean(pts: &[V3], times: &[f64]) -> (Vec<V3>, Vec<f64>) {
    if pts.len() < 3 {
        return (pts.to_vec(), times.to_vec());
    }
    let timed = times.len() == pts.len();
    let believable = speed_gate(pts, times);
    let pts_g: Vec<V3> = believable.iter().map(|&i| pts[i]).collect();
    let keep = despike(&pts_g);
    let kept: Vec<V3> = keep.iter().map(|&i| pts_g[i]).collect();
    let kept_t: Vec<f64> = if timed { keep.iter().map(|&i| times[believable[i]]).collect() } else { Vec::new() };
    let mut out = kept;
    for _ in 0..PASSES {
        out = smooth(&out);
    }
    // keep the first/last exactly (smoothing never moves them, this just guards the contract)
    debug_assert!(dot(out[0], pts[0]) > 0.999_999);
    (out, kept_t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::lonlat_to_vec;

    /// A point `east` metres east and `north` metres north of a spot in San Francisco.
    fn at(east: f64, north: f64) -> V3 {
        let (lon0, lat0) = (-122.40_f64, 37.78_f64);
        let lat = lat0 + north / 111_195.0;
        let lon = lon0 + east / (111_195.0 * lat0.to_radians().cos());
        lonlat_to_vec(lon.to_radians(), lat.to_radians())
    }

    fn length(p: &[V3]) -> f64 {
        p.windows(2).map(|w| dist_m(w[0], w[1])).sum()
    }

    #[test]
    fn a_spike_is_dropped_and_a_straight_walk_stays_straight() {
        // 100 m walk east with one fix thrown 40 m north
        let mut pts: Vec<V3> = (0..=20).map(|i| at(i as f64 * 5.0, 0.0)).collect();
        pts[10] = at(50.0, 40.0);
        let times: Vec<f64> = (0..=20).map(|i| i as f64 * 4.0).collect();
        let (c, t) = clean(&pts, &times);
        assert_eq!(c.len(), t.len());
        assert_eq!(c.len(), 20, "the spike is gone, its time with it");
        assert!(!t.contains(&40.0));
        // every kept point lies within a metre of the true line (north = 0)
        for (p, _) in c.iter().zip(&t) {
            let d = (0..=100).map(|e| dist_m(*p, at(e as f64, 0.0))).fold(f64::INFINITY, f64::min);
            assert!(d < 1.0, "{d} m off the line");
        }
    }

    #[test]
    fn noise_is_reduced_and_the_ends_stay_put() {
        // a 300 m walk north, a fix every 3 m, each thrown up to 10 m sideways (fixed pseudo-random)
        let mut seed = 12345u32;
        let mut noise = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f64 / (1u32 << 24) as f64 - 0.5) * 20.0
        };
        let pts: Vec<V3> = (0..=100).map(|i| at(noise(), i as f64 * 3.0)).collect();
        let (c, _) = clean(&pts, &[]);
        assert!(dist_m(c[0], pts[0]) < 1e-6 && dist_m(*c.last().unwrap(), *pts.last().unwrap()) < 1e-6);
        // sideways distance from the true line (east = 0) away from the ends
        let side = |p: &V3| (0..=3000).map(|n| dist_m(*p, at(0.0, n as f64 / 10.0))).fold(f64::INFINITY, f64::min);
        let rms = |v: &[V3]| (v.iter().map(|p| side(p).powi(2)).sum::<f64>() / v.len() as f64).sqrt();
        let before = rms(&pts[20..80]);
        let after = rms(&c[c.len() / 5..c.len() * 4 / 5]);
        assert!(after < before * 0.6, "{after} vs {before}");
    }

    #[test]
    fn a_proper_corner_survives() {
        // walk 60 m east then 60 m north: a real 90 degree street corner, one point per 3 m
        let mut pts: Vec<V3> = (0..=20).map(|i| at(i as f64 * 3.0, 0.0)).collect();
        pts.extend((1..=20).map(|i| at(60.0, i as f64 * 3.0)));
        let (c, _) = clean(&pts, &[]);
        assert_eq!(c.len(), pts.len(), "nothing dropped at a corner");
        let corner = c.iter().map(|p| dist_m(*p, at(60.0, 0.0))).fold(f64::INFINITY, f64::min);
        assert!(corner < 8.0, "{corner}");
        assert!(length(&c) > 100.0, "{}", length(&c));
    }

    #[test]
    fn short_inputs_pass_through() {
        let (c, t) = clean(&[at(0.0, 0.0), at(1.0, 1.0)], &[1.0, 2.0]);
        assert_eq!((c.len(), t), (2, vec![1.0, 2.0]));
        assert!(clean(&[], &[]).0.is_empty());
    }

    #[test]
    fn a_phone_standing_still_that_drifts_away_and_snaps_back_is_cleaned() {
        // 5 s fixes: standing still, then six fixes drifting 150 m north, then back
        let mut pts: Vec<V3> = (0..10).map(|i| at(0.0 + (i % 2) as f64, 0.0)).collect();
        for k in 1..=4 {
            pts.push(at(0.0, k as f64 * 40.0));
        }
        pts.extend((0..10).map(|i| at(1.0 + (i % 2) as f64, 0.0)));
        let times: Vec<f64> = (0..pts.len()).map(|i| i as f64 * 5.0).collect();
        let (c, t) = clean(&pts, &times);
        assert_eq!(c.len(), t.len());
        let far = c.iter().map(|p| dist_m(*p, at(0.0, 0.0))).fold(0.0, f64::max);
        assert!(far < 15.0, "{far} m: the excursion is gone");
    }

    #[test]
    fn a_fast_vehicle_is_not_gated() {
        // 15 m/s, a fix every 5 s, for two minutes
        let pts: Vec<V3> = (0..25).map(|i| at(i as f64 * 75.0, 0.0)).collect();
        let times: Vec<f64> = (0..25).map(|i| i as f64 * 5.0).collect();
        assert_eq!(speed_gate(&pts, &times).len(), 25);
    }

    #[test]
    fn a_real_jump_after_a_long_gap_is_believed() {
        // a 5 minute gap (phone in a bag), then 400 m further: nobody is rejected
        let mut pts: Vec<V3> = (0..10).map(|i| at(i as f64 * 5.0, 0.0)).collect();
        pts.extend((0..10).map(|i| at(450.0 + i as f64 * 5.0, 0.0)));
        let times: Vec<f64> = (0..20).map(|i| if i < 10 { i as f64 * 5.0 } else { 350.0 + (i - 10) as f64 * 5.0 }).collect();
        assert_eq!(speed_gate(&pts, &times).len(), 20);
    }

    #[test]
    fn without_times_nothing_is_gated() {
        let pts: Vec<V3> = (0..8).map(|i| at(i as f64 * 500.0, 0.0)).collect();
        assert_eq!(speed_gate(&pts, &[]).len(), 8);
    }

    /// 22 real fixes (5 s apart) of a walker standing still at a spot in San Francisco: from 14:06:59
    /// the phone drifted 150 m north in 35 s and came back (positions in metres from a nearby spot).
    #[test]
    fn the_real_drift_and_bounce_is_removed() {
        let xy = [
            (-781.0, -1180.0), (-781.0, -1182.0), (-781.0, -1183.0), (-781.0, -1184.0), (-777.0, -1172.0), (-773.0, -1170.0), (-797.0, -1185.0), (-786.0, -1186.0), (-787.0, -1187.0), (-785.0, -1187.0),
            (-781.0, -1177.0), (-796.0, -1146.0), (-822.0, -1092.0), (-841.0, -1029.0), (-776.0, -1186.0), (-761.0, -1201.0), (-761.0, -1209.0), (-763.0, -1213.0), (-766.0, -1219.0), (-773.0, -1223.0),
            (-778.0, -1226.0), (-783.0, -1230.0),
        ];
        let secs = [0.0, 5.0, 10.0, 15.0, 23.0, 28.0, 33.0, 38.0, 43.0, 48.0, 53.0, 58.0, 63.0, 75.0, 83.0, 88.0, 93.0, 98.0, 103.0, 108.0, 113.0, 118.0];
        let pts: Vec<V3> = xy.iter().map(|&(x, y)| at(x, y)).collect();
        let kept = speed_gate(&pts, &secs);
        for bad in [11usize, 12, 13] {
            assert!(!kept.contains(&bad), "fix {bad} should be rejected");
        }
        assert!(kept.contains(&14), "the fix that is back on the walk is kept");
        let (c, _) = clean(&pts, &secs);
        let far = c.iter().map(|p| dist_m(*p, at(-785.0, -1185.0))).fold(0.0, f64::max);
        assert!(far < 50.0, "{far} m from where the walker was");
    }

    #[test]
    fn a_wild_last_fix_after_a_long_silence_is_dropped_but_a_confirmed_one_is_not() {
        // a walk that ends at the door of a building; two minutes later the phone reports one spot 80 m off
        let mut pts: Vec<V3> = (0..12).map(|i| at(0.0, i as f64 * 7.0)).collect();
        let mut times: Vec<f64> = (0..12).map(|i| i as f64 * 5.0).collect();
        pts.push(at(-45.0, 77.0 + 66.0));
        times.push(55.0 + 112.0);
        assert_eq!(speed_gate(&pts, &times).len(), 12, "the lone fix after the gap is dropped");
        // the same, but the phone then keeps reporting from the new place: it is believed
        for k in 1..4 {
            pts.push(at(-45.0, 143.0 + k as f64 * 6.0));
            times.push(167.0 + k as f64 * 5.0);
        }
        assert_eq!(speed_gate(&pts, &times).len(), 16);
    }

    #[test]
    fn a_last_fix_a_minute_after_the_one_before_is_normal_when_that_is_the_rhythm() {
        // a fix a minute while walking 80 m a minute
        let pts: Vec<V3> = (0..10).map(|i| at(0.0, i as f64 * 80.0)).collect();
        let times: Vec<f64> = (0..10).map(|i| i as f64 * 60.0).collect();
        assert_eq!(speed_gate(&pts, &times).len(), 10);
        assert!((typical_interval(&times) - 60.0).abs() < 1e-9);
    }
}
