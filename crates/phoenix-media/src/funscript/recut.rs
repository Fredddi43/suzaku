//! Bidirectional compilation stitching, single-clip slicing, 1:1 trim/FPS calibration,
//! partial compilation merging, and 1D weighted interval scheduling.

use super::{Action, Chapter, Funscript, Metadata, SuzakuProvenance, SuzakuSegment};

/// Maximum smooth ease ramp duration (ms) when transitioning between neutral and a stitched segment.
pub const MAX_RAMP_MS: u64 = 400;
/// Unscripted spans longer than this receive neutral hold/ramp points so devices never slam.
pub const MIN_NEUTRAL_GAP_MS: u64 = 500;
/// Neutral parking position (0..=100).
pub const NEUTRAL_POS: f32 = 50.0;

/// One source script segment mapped onto a compilation timeline.
#[derive(Debug, Clone)]
pub struct StitchSource {
    pub script: Funscript,
    /// Placement on the compilation video timeline (ms).
    pub comp_start_ms: u64,
    pub comp_end_ms: u64,
    /// Slice window inside `script` (ms).
    pub clip_in_ms: u64,
    pub clip_out_ms: u64,
    /// Time rate multiplier (`1.0` = identical speed).
    pub rate: f64,
    /// BLAKE3 hex hash of the source pool script (or sidecar identifier).
    pub source_hash: String,
    /// Human-readable label for chapters & provenance.
    pub source_name: String,
}

/// Stitches one or more single scripts onto a compilation timeline (supporting partial
/// compilations where only a subset of segments are matched so far).
///
/// - Bakes `script.inverted` for every segment so output `inverted` is uniformly `false`.
/// - Inserts smooth `<= 400 ms` ease ramps to/from neutral (`50.0`) across unscripted spans `> 500 ms`.
/// - Embeds `metadata.chapters` and `metadata.suzaku` provenance (`kind = "stitched"`).
pub fn stitch_compilation(
    sources: &[StitchSource],
    comp_duration_ms: u64,
    title: Option<String>,
) -> Option<Funscript> {
    if sources.is_empty() {
        return None;
    }
    let mut ordered: Vec<&StitchSource> = sources
        .iter()
        .filter(|s| s.comp_end_ms > s.comp_start_ms && s.clip_out_ms > s.clip_in_ms)
        .collect();
    if ordered.is_empty() {
        return None;
    }
    ordered.sort_by_key(|s| (s.comp_start_ms, s.comp_end_ms));

    // Resolve any minor boundary overlap by trimming the later segment's start.
    let mut actions: Vec<Action> = Vec::new();
    let mut chapters: Vec<Chapter> = Vec::new();
    let mut segments: Vec<SuzakuSegment> = Vec::new();
    let mut cursor_end_ms: u64 = 0;

    for src in ordered {
        let rate = if src.rate.is_finite() && src.rate > 0.1 {
            src.rate
        } else {
            1.0
        };
        let mut comp_start = src.comp_start_ms;
        let comp_end = src.comp_end_ms;
        let mut clip_in = src.clip_in_ms;
        let clip_out = src.clip_out_ms;
        if comp_start < cursor_end_ms {
            let delta = cursor_end_ms - comp_start;
            comp_start = cursor_end_ms;
            clip_in = clip_in.saturating_add((delta as f64 / rate).round() as u64);
        }
        if comp_end <= comp_start || clip_out <= clip_in {
            continue;
        }

        let baked = src.script.baked(src.script.inverted);
        let first_pos = baked.position_at(clip_in as i64).unwrap_or(NEUTRAL_POS);
        let last_pos = baked.position_at(clip_out as i64).unwrap_or(NEUTRAL_POS);

        // Insert smooth neutral ramp/hold before this segment if there is an unscripted gap > 500ms.
        let gap = comp_start.saturating_sub(cursor_end_ms);
        if gap > MIN_NEUTRAL_GAP_MS {
            let ramp = MAX_RAMP_MS.min(gap / 2);
            if actions.is_empty() {
                // Leading unscripted span: park at neutral at 0 and hold until ramp-in.
                push_action(&mut actions, 0, NEUTRAL_POS);
                let hold_end = comp_start.saturating_sub(ramp);
                if hold_end > 0 {
                    push_action(&mut actions, hold_end, NEUTRAL_POS);
                }
            } else {
                // Inter-segment unscripted span: ease to neutral, hold, then ease into next segment.
                let ramp_out_end = cursor_end_ms.saturating_add(ramp);
                let ramp_in_start = comp_start.saturating_sub(ramp);
                push_action(&mut actions, ramp_out_end, NEUTRAL_POS);
                if ramp_in_start > ramp_out_end {
                    push_action(&mut actions, ramp_in_start, NEUTRAL_POS);
                }
            }
        }

        // Start boundary point.
        push_action(&mut actions, comp_start, first_pos);

        // Interior points strictly inside (clip_in, clip_out).
        for act in &baked.actions {
            if act.at <= clip_in {
                continue;
            }
            if act.at >= clip_out {
                break;
            }
            let mapped = comp_start
                .saturating_add(((act.at - clip_in) as f64 * rate).round().max(0.0) as u64)
                .min(comp_end);
            push_action(&mut actions, mapped, act.pos);
        }

        // End boundary point.
        push_action(&mut actions, comp_end, last_pos);

        chapters.push(Chapter {
            start_ms: comp_start,
            end_ms: comp_end,
            name: src.source_name.clone(),
        });
        segments.push(SuzakuSegment {
            start_ms: comp_start,
            end_ms: comp_end,
            clip_in_ms: clip_in,
            clip_out_ms: clip_out,
            source_hash: src.source_hash.clone(),
            source_name: src.source_name.clone(),
        });
        cursor_end_ms = comp_end;
    }

    if actions.is_empty() {
        return None;
    }

    // Trailing unscripted span: ease back to neutral so hardware parks safely.
    if comp_duration_ms > cursor_end_ms.saturating_add(MIN_NEUTRAL_GAP_MS) {
        let gap = comp_duration_ms - cursor_end_ms;
        let ramp = MAX_RAMP_MS.min(gap / 2);
        push_action(
            &mut actions,
            cursor_end_ms.saturating_add(ramp),
            NEUTRAL_POS,
        );
    }

    let final_dur_ms = comp_duration_ms.max(cursor_end_ms);
    Some(Funscript {
        actions,
        inverted: false,
        range: 100,
        version: Some("1.0".to_string()),
        metadata: Metadata {
            title,
            creator: None,
            description: Some("Stitched automatically by Suzaku".to_string()),
            duration_s: (final_dur_ms > 0).then(|| final_dur_ms as f64 / 1000.0),
            chapters,
            suzaku: Some(SuzakuProvenance {
                kind: "stitched".to_string(),
                segments,
            }),
        },
    })
}

/// Reverse-slices a single video's script out of a compilation script covering
/// `[comp_start_ms, comp_end_ms]`. Returns `None` if fewer than 50% of the span has real action
/// activity (e.g., an unscripted neutral gap inside a partial compilation).
#[allow(clippy::too_many_arguments)]
pub fn slice_single(
    comp: &Funscript,
    comp_start_ms: u64,
    comp_end_ms: u64,
    clip_in_ms: u64,
    rate: f64,
    source_hash: &str,
    source_name: &str,
    title: Option<String>,
) -> Option<Funscript> {
    if comp_end_ms <= comp_start_ms {
        return None;
    }
    let rate = if rate.is_finite() && rate > 0.1 {
        rate
    } else {
        1.0
    };
    let span_ms = comp_end_ms - comp_start_ms;
    let baked = comp.baked(comp.inverted);

    // Measure how much of [comp_start_ms, comp_end_ms] has real motion (non-flat segments).
    let mut active_ms = 0u64;
    let mut interior_count = 0usize;
    for pair in baked.actions.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b.at <= comp_start_ms || a.at >= comp_end_ms {
            continue;
        }
        let lo = a.at.max(comp_start_ms);
        let hi = b.at.min(comp_end_ms);
        if hi > lo && (b.pos - a.pos).abs() >= 1.0 && (b.at - a.at) <= 4_000 {
            active_ms = active_ms.saturating_add(hi - lo);
        }
    }
    for act in &baked.actions {
        if act.at >= comp_start_ms && act.at <= comp_end_ms {
            interior_count += 1;
        }
    }
    if interior_count < 2 || (active_ms as f64 / span_ms as f64) < 0.50 {
        return None;
    }

    let first_pos = baked.position_at(comp_start_ms as i64)?;
    let last_pos = baked.position_at(comp_end_ms as i64)?;
    let clip_out_ms = clip_in_ms.saturating_add((span_ms as f64 / rate).round() as u64);

    let mut actions = Vec::new();
    push_action(&mut actions, clip_in_ms, first_pos);
    for act in &baked.actions {
        if act.at <= comp_start_ms {
            continue;
        }
        if act.at >= comp_end_ms {
            break;
        }
        let mapped = clip_in_ms
            .saturating_add(((act.at - comp_start_ms) as f64 / rate).round().max(0.0) as u64)
            .min(clip_out_ms);
        push_action(&mut actions, mapped, act.pos);
    }
    push_action(&mut actions, clip_out_ms, last_pos);

    let chapters: Vec<Chapter> = comp
        .metadata
        .chapters
        .iter()
        .filter_map(|ch| {
            let lo = ch.start_ms.max(comp_start_ms);
            let hi = ch.end_ms.min(comp_end_ms);
            (hi > lo).then(|| Chapter {
                start_ms: clip_in_ms + ((lo - comp_start_ms) as f64 / rate).round() as u64,
                end_ms: clip_in_ms + ((hi - comp_start_ms) as f64 / rate).round() as u64,
                name: ch.name.clone(),
            })
        })
        .collect();

    Some(Funscript {
        actions,
        inverted: false,
        range: comp.range,
        version: Some("1.0".to_string()),
        metadata: Metadata {
            title,
            creator: comp.metadata.creator.clone(),
            description: Some(format!("Sliced from {source_name} by Suzaku")),
            duration_s: Some(clip_out_ms as f64 / 1000.0),
            chapters,
            suzaku: Some(SuzakuProvenance {
                kind: "sliced".to_string(),
                segments: vec![SuzakuSegment {
                    start_ms: clip_in_ms,
                    end_ms: clip_out_ms,
                    clip_in_ms: comp_start_ms,
                    clip_out_ms: comp_end_ms,
                    source_hash: source_hash.to_string(),
                    source_name: source_name.to_string(),
                }],
            }),
        },
    })
}

/// Applies a calibrated `(offset_ms, rate)` transform for a 1:1 trimmed or FPS-drifted video.
pub fn calibrate_1to1(
    script: &Funscript,
    offset_ms: i64,
    rate: f64,
    target_duration_ms: u64,
    source_hash: &str,
    source_name: &str,
) -> Option<Funscript> {
    let rate = if rate.is_finite() && rate > 0.1 {
        rate
    } else {
        1.0
    };
    let baked = script.baked(script.inverted);
    let mut actions = Vec::with_capacity(baked.actions.len() + 2);

    // If shifted left (negative offset_ms), interpolate the boundary at t = 0.
    if offset_ms < 0 {
        let src_zero = ((-offset_ms) as f64 / rate).round() as i64;
        if let Some(p0) = baked.position_at(src_zero) {
            push_action(&mut actions, 0, p0);
        }
    }

    for act in &baked.actions {
        let mapped = (act.at as f64 * rate).round() as i64 + offset_ms;
        if mapped < 0 {
            continue;
        }
        let mapped_u = mapped as u64;
        if target_duration_ms > 0 && mapped_u > target_duration_ms {
            let src_end = ((target_duration_ms as i64 - offset_ms) as f64 / rate).round() as i64;
            if let Some(pend) = baked.position_at(src_end) {
                push_action(&mut actions, target_duration_ms, pend);
            }
            break;
        }
        push_action(&mut actions, mapped_u, act.pos);
    }

    if actions.is_empty() {
        return None;
    }
    let dur = target_duration_ms.max(actions.last().map_or(0, |a| a.at));
    Some(Funscript {
        actions,
        inverted: false,
        range: script.range,
        version: Some("1.0".to_string()),
        metadata: Metadata {
            title: script.metadata.title.clone(),
            creator: script.metadata.creator.clone(),
            description: script.metadata.description.clone(),
            duration_s: (dur > 0).then(|| dur as f64 / 1000.0),
            chapters: script.metadata.chapters.clone(),
            suzaku: Some(SuzakuProvenance {
                kind: "calibrated".to_string(),
                segments: vec![SuzakuSegment {
                    start_ms: 0,
                    end_ms: dur,
                    clip_in_ms: (-offset_ms).max(0) as u64,
                    clip_out_ms: script.duration_ms(),
                    source_hash: source_hash.to_string(),
                    source_name: source_name.to_string(),
                }],
            }),
        },
    })
}

/// Non-destructively merges newly matched segments into an existing stitched compilation's
/// `metadata.suzaku.segments` (reloading prior segments via `load_source`).
pub fn merge_stitched_sources(
    existing_segments: &[SuzakuSegment],
    incoming: Vec<StitchSource>,
    mut load_source: impl FnMut(&str) -> Option<Funscript>,
) -> Vec<StitchSource> {
    let mut merged: Vec<StitchSource> = incoming;
    for prev in existing_segments {
        let overlaps_incoming = merged.iter().any(|inc| {
            let ov_start = inc.comp_start_ms.max(prev.start_ms);
            let ov_end = inc.comp_end_ms.min(prev.end_ms);
            ov_end > ov_start + 500
        });
        if overlaps_incoming {
            continue;
        }
        if let Some(script) = load_source(&prev.source_hash) {
            let comp_span = prev.end_ms.saturating_sub(prev.start_ms);
            let clip_span = prev.clip_out_ms.saturating_sub(prev.clip_in_ms);
            let rate = if clip_span > 0 {
                comp_span as f64 / clip_span as f64
            } else {
                1.0
            };
            merged.push(StitchSource {
                script,
                comp_start_ms: prev.start_ms,
                comp_end_ms: prev.end_ms,
                clip_in_ms: prev.clip_in_ms,
                clip_out_ms: prev.clip_out_ms,
                rate,
                source_hash: prev.source_hash.clone(),
                source_name: prev.source_name.clone(),
            });
        }
    }
    merged.sort_by_key(|s| (s.comp_start_ms, s.comp_end_ms));
    merged
}

fn push_action(actions: &mut Vec<Action>, at: u64, pos: f32) {
    let pos = pos.clamp(0.0, 100.0);
    if let Some(last) = actions.last_mut()
        && last.at == at
    {
        last.pos = pos;
        return;
    }
    actions.push(Action { at, pos });
}

/// Candidate interval for 1D Weighted Interval Scheduling.
#[derive(Debug, Clone, Copy)]
pub struct WeightedInterval {
    pub index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub weight: f64,
}

/// Classic O(N log N) Dynamic Programming weighted interval scheduling: returns the indices
/// (`WeightedInterval::index`) of the maximum-weight subset of mutually non-overlapping intervals.
pub fn select_non_overlapping(intervals: &[WeightedInterval], min_gap_ms: u64) -> Vec<usize> {
    if intervals.is_empty() {
        return Vec::new();
    }
    let mut sorted: Vec<WeightedInterval> = intervals
        .iter()
        .copied()
        .filter(|iv| iv.end_ms > iv.start_ms && iv.weight > 0.0)
        .collect();
    if sorted.is_empty() {
        return Vec::new();
    }
    sorted.sort_by_key(|iv| (iv.end_ms, iv.start_ms));
    let n = sorted.len();
    // p[i] = index (1-based) of rightmost interval finishing <= sorted[i].start_ms - min_gap_ms.
    let mut pred = vec![0usize; n];
    for i in 0..n {
        let limit = sorted[i].start_ms.saturating_sub(min_gap_ms);
        let pos = sorted[..i].partition_point(|iv| iv.end_ms <= limit);
        pred[i] = pos;
    }
    let mut dp = vec![0.0f64; n + 1];
    let mut take = vec![false; n];
    for i in 0..n {
        let incl = sorted[i].weight + dp[pred[i]];
        let excl = dp[i];
        if incl > excl {
            dp[i + 1] = incl;
            take[i] = true;
        } else {
            dp[i + 1] = excl;
        }
    }
    let mut chosen = Vec::new();
    let mut cur = n;
    while cur > 0 {
        if take[cur - 1] {
            chosen.push(sorted[cur - 1].index);
            cur = pred[cur - 1];
        } else {
            cur -= 1;
        }
    }
    chosen.reverse();
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wave_script(duration_ms: u64, inverted: bool) -> Funscript {
        let mut actions = Vec::new();
        let mut t = 0;
        let mut up = true;
        while t <= duration_ms {
            actions.push(Action {
                at: t,
                pos: if up { 10.0 } else { 90.0 },
            });
            up = !up;
            t += 250;
        }
        Funscript {
            actions,
            inverted,
            range: 100,
            version: Some("1.0".into()),
            metadata: Metadata::default(),
        }
    }

    #[test]
    fn partial_stitch_adds_neutral_ramps_bakes_inversion_and_merges_later_segments() {
        let s1 = wave_script(4_000, true);
        let s2 = wave_script(4_000, false);

        // Initially only segment 2 (at 10s..14s) is matched in a 20s compilation.
        let partial = stitch_compilation(
            &[StitchSource {
                script: s2.clone(),
                comp_start_ms: 10_000,
                comp_end_ms: 14_000,
                clip_in_ms: 0,
                clip_out_ms: 4_000,
                rate: 1.0,
                source_hash: "h2".into(),
                source_name: "Part 2".into(),
            }],
            20_000,
            Some("Comp".into()),
        )
        .unwrap();
        assert!(!partial.inverted);
        // Parked at neutral at 0 and 9600ms (400ms ramp before 10000ms).
        assert_eq!(partial.actions[0], Action { at: 0, pos: 50.0 });
        assert_eq!(
            partial.actions[1],
            Action {
                at: 9_600,
                pos: 50.0
            }
        );
        let prov = partial.metadata.suzaku.as_ref().unwrap();
        assert_eq!(prov.kind, "stitched");
        assert_eq!(prov.segments.len(), 1);

        // Later, segment 1 arrives (at 2s..6s); merge non-destructively and re-stitch.
        let merged = merge_stitched_sources(
            &prov.segments,
            vec![StitchSource {
                script: s1.clone(),
                comp_start_ms: 2_000,
                comp_end_ms: 6_000,
                clip_in_ms: 0,
                clip_out_ms: 4_000,
                rate: 1.0,
                source_hash: "h1".into(),
                source_name: "Part 1".into(),
            }],
            |h| (h == "h2").then(|| s2.clone()),
        );
        assert_eq!(merged.len(), 2);
        let full = stitch_compilation(&merged, 20_000, Some("Comp".into())).unwrap();
        assert_eq!(full.metadata.suzaku.as_ref().unwrap().segments.len(), 2);
        // s1 was inverted (pos 10 -> baked 90 at clip_in = 0 -> comp_start = 2000).
        let p_2000 = full.position_at(2_000).unwrap();
        assert!(
            (p_2000 - 90.0).abs() < 0.01,
            "expected baked 90, got {p_2000}"
        );
    }

    #[test]
    fn reverse_slice_extracts_active_segment_and_rejects_neutral_gap() {
        let s1 = wave_script(4_000, false);
        let comp = stitch_compilation(
            &[StitchSource {
                script: s1,
                comp_start_ms: 10_000,
                comp_end_ms: 14_000,
                clip_in_ms: 0,
                clip_out_ms: 4_000,
                rate: 1.0,
                source_hash: "h1".into(),
                source_name: "Part 1".into(),
            }],
            20_000,
            Some("Comp".into()),
        )
        .unwrap();

        // Neutral gap [0..8000] should be rejected.
        assert!(slice_single(&comp, 0, 8_000, 0, 1.0, "hc", "Comp", None).is_none());

        // Active span [10000..14000] should slice cleanly back to [0..4000].
        let sliced = slice_single(
            &comp,
            10_000,
            14_000,
            0,
            1.0,
            "hc",
            "Comp",
            Some("Single".into()),
        )
        .unwrap();
        assert_eq!(sliced.duration_ms(), 4_000);
        assert_eq!(sliced.metadata.suzaku.as_ref().unwrap().kind, "sliced");
    }

    #[test]
    fn weighted_interval_dp_picks_optimal_non_overlapping_subset() {
        let ivs = [
            WeightedInterval {
                index: 0,
                start_ms: 0,
                end_ms: 10_000,
                weight: 0.6,
            },
            WeightedInterval {
                index: 1,
                start_ms: 10_000,
                end_ms: 20_000,
                weight: 0.6,
            },
            WeightedInterval {
                index: 2,
                start_ms: 5_000,
                end_ms: 15_000,
                weight: 0.9,
            },
        ];
        // 0.6 + 0.6 = 1.2 beats single 0.9.
        assert_eq!(select_non_overlapping(&ivs, 0), vec![0, 1]);
    }
}
