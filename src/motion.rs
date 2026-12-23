use crate::model::{ClipMotion, MotionEasing, MotionKeyframe};

const EPSILON: f64 = 0.001;
const FPS: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionValue {
    pub scale: f64,
    pub pan_x: f64,
    pub pan_y: f64,
    pub rotation: f64,
    pub opacity: f64,
}

impl Default for MotionValue {
    fn default() -> Self {
        Self {
            scale: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            rotation: 0.0,
            opacity: 1.0,
        }
    }
}

impl MotionValue {
    pub fn from_keyframe(keyframe: &MotionKeyframe) -> Self {
        Self {
            scale: keyframe.scale,
            pan_x: keyframe.pan_x,
            pan_y: keyframe.pan_y,
            rotation: keyframe.rotation,
            opacity: keyframe.opacity,
        }
    }

    pub fn clamped(self) -> Self {
        Self {
            scale: self.scale.clamp(1.0, 2.0),
            pan_x: self.pan_x.clamp(-1.0, 1.0),
            pan_y: self.pan_y.clamp(-1.0, 1.0),
            rotation: self.rotation.clamp(-180.0, 180.0),
            opacity: self.opacity.clamp(0.0, 1.0),
        }
    }

    pub fn is_identity(self) -> bool {
        self.has_scale_pan_identity()
            && self.rotation.abs() < EPSILON
            && (self.opacity - 1.0).abs() < EPSILON
    }

    pub fn has_scale_pan_identity(self) -> bool {
        (self.scale - 1.0).abs() < EPSILON
            && self.pan_x.abs() < EPSILON
            && self.pan_y.abs() < EPSILON
    }
}

impl ClipMotion {
    pub fn is_empty(&self) -> bool {
        self.keyframes.is_empty()
    }

    /// Resets origin and easing when no keyframes remain so save/load round-trips
    /// stay identical in memory and on disk.
    pub fn reset_if_empty(&mut self) {
        if self.keyframes.is_empty() {
            self.origin = 0.0;
            self.easing = MotionEasing::Linear;
        }
    }

    pub fn sorted_keyframes(&self) -> Vec<&MotionKeyframe> {
        let mut keyframes: Vec<&MotionKeyframe> = self
            .keyframes
            .iter()
            .filter(|keyframe| {
                keyframe.time.is_finite()
                    && keyframe.scale.is_finite()
                    && keyframe.pan_x.is_finite()
                    && keyframe.pan_y.is_finite()
                    && keyframe.rotation.is_finite()
                    && keyframe.opacity.is_finite()
            })
            .collect();
        keyframes.sort_by(|a, b| a.time.total_cmp(&b.time));
        keyframes
    }

    /// Samples the curve at local seconds. `origin` maps the clip's current
    /// in-point onto the stable keyframe curve.
    pub fn sample(&self, time: f64) -> MotionValue {
        let time = time + self.origin;
        let keyframes = self.sorted_keyframes();
        let Some(first) = keyframes.first() else {
            return MotionValue::default();
        };
        if time <= first.time {
            return MotionValue::from_keyframe(first).clamped();
        }
        let Some(last) = keyframes.last() else {
            return MotionValue::default();
        };
        if time >= last.time {
            return MotionValue::from_keyframe(last).clamped();
        }

        for pair in keyframes.windows(2) {
            let a = pair[0];
            let b = pair[1];
            if time <= b.time {
                let span = b.time - a.time;
                if span <= EPSILON {
                    return MotionValue::from_keyframe(b).clamped();
                }
                let t = ease((time - a.time) / span, self.easing);
                let start = MotionValue::from_keyframe(a);
                let end = MotionValue::from_keyframe(b);
                return MotionValue {
                    scale: start.scale + (end.scale - start.scale) * t,
                    pan_x: start.pan_x + (end.pan_x - start.pan_x) * t,
                    pan_y: start.pan_y + (end.pan_y - start.pan_y) * t,
                    rotation: start.rotation + (end.rotation - start.rotation) * t,
                    opacity: start.opacity + (end.opacity - start.opacity) * t,
                }
                .clamped();
            }
        }
        MotionValue::from_keyframe(last).clamped()
    }

    pub fn set_keyframe(&mut self, local_time: f64, value: MotionValue) {
        let local_time = if local_time.is_finite() {
            local_time.max(0.0)
        } else {
            0.0
        };
        let time = local_time + self.origin;
        let value = value.clamped();
        if let Some(existing) = self
            .keyframes
            .iter_mut()
            .find(|keyframe| (keyframe.time - time).abs() <= EPSILON)
        {
            existing.scale = value.scale;
            existing.pan_x = value.pan_x;
            existing.pan_y = value.pan_y;
            existing.rotation = value.rotation;
            existing.opacity = value.opacity;
        } else {
            self.keyframes.push(MotionKeyframe {
                time,
                scale: value.scale,
                pan_x: value.pan_x,
                pan_y: value.pan_y,
                rotation: value.rotation,
                opacity: value.opacity,
            });
        }
        self.sort_and_dedupe();
    }

    pub fn sort_and_dedupe(&mut self) {
        self.keyframes
            .retain(|keyframe| keyframe.time.is_finite() && keyframe.time >= 0.0);
        self.keyframes.sort_by(|a, b| a.time.total_cmp(&b.time));
        let mut deduped: Vec<MotionKeyframe> = Vec::with_capacity(self.keyframes.len());
        for keyframe in self.keyframes.drain(..) {
            if deduped
                .last()
                .map(|last| (keyframe.time - last.time).abs() <= EPSILON)
                .unwrap_or(false)
            {
                if let Some(last) = deduped.last_mut() {
                    *last = keyframe;
                }
            } else {
                deduped.push(keyframe);
            }
        }
        self.keyframes = deduped;
    }

    /// Splits the clip at local `at` without changing the curve. The right side
    /// advances its origin so both pieces sample the original motion exactly.
    pub fn split(&self, at: f64) -> (ClipMotion, ClipMotion) {
        if self.is_empty() {
            return (ClipMotion::default(), ClipMotion::default());
        }
        let mut right = self.clone();
        right.origin += at.max(0.0);
        (self.clone(), right)
    }

    /// Advances or rewinds the curve origin when the clip's in-point changes.
    pub fn trim_start(&self, delta: f64, _new_duration: f64) -> ClipMotion {
        if self.is_empty() {
            return ClipMotion::default();
        }
        let mut result = self.clone();
        result.origin = (result.origin + delta).max(0.0);
        result
    }

    /// Trimming the end does not need to rewrite or discard curve data. Keeping
    /// later keyframes also lets the user extend the clip again without losing
    /// the original animation.
    pub fn trim_end(&self, _new_duration: f64) -> ClipMotion {
        if self.is_empty() {
            return ClipMotion::default();
        }
        self.clone()
    }

    /// Returns the unclipped consecutive keyframe spans (in clip-local seconds,
    /// where `start` may be negative and `end` may exceed `duration`) that
    /// overlap `[0, duration]`. Preserving the original `(start, end)` bounds
    /// lets FFmpeg evaluate non-linear easing identically across splits, trims,
    /// and preview windows instead of re-easing over a truncated span.
    fn visible_spans(&self, duration: f64) -> Vec<(f64, f64, MotionValue, MotionValue)> {
        let duration = duration.max(0.01);
        let keyframes = self.sorted_keyframes();
        if keyframes.is_empty() {
            return Vec::new();
        }
        let mut spans = Vec::new();
        let first_local = keyframes[0].time - self.origin;
        if first_local > EPSILON && first_local < duration {
            let v0 = MotionValue::from_keyframe(keyframes[0]).clamped();
            spans.push((0.0, first_local, v0, v0));
        }
        for pair in keyframes.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let seg_start = a.time - self.origin;
            let seg_end = b.time - self.origin;
            if seg_end <= EPSILON || seg_start >= duration - EPSILON {
                continue;
            }
            if seg_end - seg_start <= EPSILON {
                continue;
            }
            spans.push((
                seg_start,
                seg_end,
                MotionValue::from_keyframe(a).clamped(),
                MotionValue::from_keyframe(b).clamped(),
            ));
        }
        spans
    }

    fn sampled_values(&self, duration: f64) -> Vec<MotionValue> {
        let duration = duration.max(0.01);
        let mut values = vec![self.sample(0.0), self.sample(duration)];
        for keyframe in self.sorted_keyframes() {
            let local_time = keyframe.time - self.origin;
            if local_time > EPSILON && local_time < duration - EPSILON {
                values.push(MotionValue::from_keyframe(keyframe).clamped());
            }
        }
        values
    }

    /// Returns the `zoompan` expressions for scale, horizontal pan, and
    /// vertical pan. `None` means the clip should not receive a zoom pass.
    pub fn zoompan_expressions(&self, duration: f64) -> Option<(String, String, String)> {
        if self.is_empty() {
            return None;
        }
        let duration = duration.max(0.01);
        let values = self.sampled_values(duration);
        if values.iter().all(|value| value.has_scale_pan_identity()) {
            return None;
        }
        let spans = self.visible_spans(duration);
        let tail = self.sample(duration);

        Some((
            piecewise_spans_frames(&spans, tail, |value| value.scale, self.easing, "on"),
            format!(
                "iw/2-(iw/zoom/2)+({})*iw*0.12",
                piecewise_spans_frames(&spans, tail, |value| value.pan_x, self.easing, "on")
            ),
            format!(
                "ih/2-(ih/zoom/2)+({})*ih*0.12",
                piecewise_spans_frames(&spans, tail, |value| value.pan_y, self.easing, "on")
            ),
        ))
    }

    /// Returns a radians expression for ffmpeg's `rotate` filter.
    pub fn rotation_expression(&self, duration: f64) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let duration = duration.max(0.01);
        let values = self.sampled_values(duration);
        if values.iter().all(|value| value.rotation.abs() < EPSILON) {
            return None;
        }
        let spans = self.visible_spans(duration);
        let tail = self.sample(duration);
        Some(piecewise_spans_seconds(
            &spans,
            tail,
            |value| value.rotation.to_radians(),
            self.easing,
            "t",
        ))
    }

    /// If opacity is non-1.0 and constant across the clip, returns that single
    /// alpha value so the renderer can use a fast SIMD `colorchannelmixer`.
    pub fn constant_opacity(&self, duration: f64) -> Option<f64> {
        if self.is_empty() {
            return None;
        }
        let values = self.sampled_values(duration.max(0.01));
        let first = values.first()?.opacity;
        if (first - 1.0).abs() < EPSILON {
            return None;
        }
        if values
            .iter()
            .all(|value| (value.opacity - first).abs() < EPSILON)
        {
            Some(first)
        } else {
            None
        }
    }

    /// Returns a 0..1 expression for the alpha channel in an RGBA pass.
    pub fn opacity_expression(&self, duration: f64) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let duration = duration.max(0.01);
        let values = self.sampled_values(duration);
        if values
            .iter()
            .all(|value| (value.opacity - 1.0).abs() < EPSILON)
        {
            return None;
        }
        let spans = self.visible_spans(duration);
        let tail = self.sample(duration);
        Some(piecewise_spans_seconds(
            &spans,
            tail,
            |value| value.opacity,
            self.easing,
            "T",
        ))
    }
}

fn ease(t: f64, easing: MotionEasing) -> f64 {
    let t = t.clamp(0.0, 1.0);
    match easing {
        MotionEasing::Linear => t,
        MotionEasing::EaseIn => t * t,
        MotionEasing::EaseOut => 1.0 - (1.0 - t) * (1.0 - t),
        MotionEasing::EaseInOut => {
            if t < 0.5 {
                2.0 * t * t
            } else {
                1.0 - (-2.0 * t + 2.0).powi(2) / 2.0
            }
        }
    }
}

fn eased_progress(u: &str, easing: MotionEasing) -> String {
    match easing {
        MotionEasing::Linear => u.to_string(),
        MotionEasing::EaseIn => format!("pow({u},2)"),
        MotionEasing::EaseOut => format!("(1-pow(1-{u},2))"),
        MotionEasing::EaseInOut => {
            format!("if(lt({u},0.5),2*pow({u},2),1-pow(-2*{u}+2,2)/2)")
        }
    }
}

/// One interpolated span: the expression applies while the variable is below
/// `end`, and at or above the previous span's `end`.
struct Segment {
    end: String,
    expr: String,
}

/// Joins spans into a balanced `if(lt(var,end), left, right)` tree. A linear
/// chain nests one level per keyframe, and ffmpeg's expression parser rejects
/// anything nested about 100 deep, which made clips with roughly 90 or more
/// keyframes unrenderable. The balanced form nests only log2(n) levels.
fn segment_tree(segments: &[Segment], tail: String, variable: &str) -> String {
    fn balanced(segments: &[Segment], variable: &str) -> String {
        if segments.len() == 1 {
            return segments[0].expr.clone();
        }
        let mid = segments.len() / 2;
        format!(
            "if(lt({variable},{}),{},{})",
            segments[mid - 1].end,
            balanced(&segments[..mid], variable),
            balanced(&segments[mid..], variable)
        )
    }
    match segments.last() {
        None => tail,
        Some(last) => format!(
            "if(lt({variable},{}),{},{tail})",
            last.end,
            balanced(segments, variable)
        ),
    }
}

fn piecewise_spans_frames(
    spans: &[(f64, f64, MotionValue, MotionValue)],
    tail: MotionValue,
    property: impl Fn(&MotionValue) -> f64,
    easing: MotionEasing,
    variable: &str,
) -> String {
    let tail_str = format!("{:.6}", property(&tail));
    if spans.is_empty() {
        return tail_str;
    }
    let mut segments = Vec::with_capacity(spans.len());
    for (seg_start, seg_end, start_value, end_value) in spans {
        let start_frame = (seg_start * FPS).round() as i64;
        let end_frame = (seg_end * FPS).round() as i64;
        let span = end_frame - start_frame;
        if span <= 0 {
            continue;
        }
        let start = property(start_value);
        let end = property(end_value);
        let expr = if (end - start).abs() < 1e-9 {
            format!("{start:.6}")
        } else {
            let offset = if start_frame < 0 {
                format!("({variable}+{})", -start_frame)
            } else {
                format!("({variable}-{start_frame})")
            };
            let u = format!("({offset}/{span})");
            let eased = eased_progress(&u, easing);
            format!("{start:.6}+({end:.6}-{start:.6})*{eased}")
        };
        segments.push(Segment {
            end: end_frame.to_string(),
            expr,
        });
    }
    segment_tree(&segments, tail_str, variable)
}

fn piecewise_spans_seconds(
    spans: &[(f64, f64, MotionValue, MotionValue)],
    tail: MotionValue,
    property: impl Fn(&MotionValue) -> f64,
    easing: MotionEasing,
    variable: &str,
) -> String {
    let tail_str = format!("{:.6}", property(&tail));
    if spans.is_empty() {
        return tail_str;
    }
    let mut segments = Vec::with_capacity(spans.len());
    for (seg_start, seg_end, start_value, end_value) in spans {
        let span = seg_end - seg_start;
        if span <= 0.0 {
            continue;
        }
        let start = property(start_value);
        let end = property(end_value);
        let expr = if (end - start).abs() < 1e-9 {
            format!("{start:.6}")
        } else {
            let offset = if *seg_start < 0.0 {
                format!("({variable}+{:.6})", -seg_start)
            } else {
                format!("({variable}-{seg_start:.6})")
            };
            let u = format!("({offset}/{span:.6})");
            let eased = eased_progress(&u, easing);
            format!("{start:.6}+({end:.6}-{start:.6})*{eased}")
        };
        segments.push(Segment {
            end: format!("{seg_end:.6}"),
            expr,
        });
    }
    segment_tree(&segments, tail_str, variable)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion() -> ClipMotion {
        ClipMotion {
            keyframes: vec![
                MotionKeyframe {
                    time: 0.0,
                    scale: 1.0,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    rotation: 0.0,
                    opacity: 1.0,
                },
                MotionKeyframe {
                    time: 2.0,
                    scale: 2.0,
                    pan_x: 1.0,
                    pan_y: -1.0,
                    rotation: 90.0,
                    opacity: 0.0,
                },
            ],
            easing: MotionEasing::EaseInOut,
            origin: 0.0,
        }
    }

    fn assert_motion_eq(a: MotionValue, b: MotionValue) {
        assert!((a.scale - b.scale).abs() < 1e-6, "{a:?} != {b:?}");
        assert!((a.pan_x - b.pan_x).abs() < 1e-6, "{a:?} != {b:?}");
        assert!((a.pan_y - b.pan_y).abs() < 1e-6, "{a:?} != {b:?}");
        assert!((a.rotation - b.rotation).abs() < 1e-6, "{a:?} != {b:?}");
        assert!((a.opacity - b.opacity).abs() < 1e-6, "{a:?} != {b:?}");
    }

    #[test]
    fn samples_between_keyframes() {
        let value = motion().sample(1.0);
        assert!((value.scale - 1.5).abs() < 1e-6);
        assert!((value.pan_x - 0.5).abs() < 1e-6);
        assert!((value.pan_y + 0.5).abs() < 1e-6);
        assert!((value.rotation - 45.0).abs() < 1e-6);
        assert!((value.opacity - 0.5).abs() < 1e-6);
    }

    #[test]
    fn split_preserves_the_sampled_curve() {
        let original = motion();
        let at = 0.9;
        let (left, right) = original.split(at);
        for time in [0.0, 0.2, 0.5, 0.89, 0.9, 1.2, 1.7, 1.99] {
            let expected = original.sample(time);
            let actual = if time <= at {
                left.sample(time)
            } else {
                right.sample(time - at)
            };
            assert_motion_eq(expected, actual);
        }
    }

    #[test]
    fn trim_start_preserves_the_sampled_curve() {
        let original = motion();
        let delta = 0.55;
        let trimmed = original.trim_start(delta, 1.45);
        for local in [0.0, 0.2, 0.7, 1.0, 1.4] {
            assert_motion_eq(original.sample(local + delta), trimmed.sample(local));
        }
    }

    #[test]
    fn trim_end_preserves_the_sampled_curve() {
        let original = motion();
        let trimmed = original.trim_end(1.2);
        for local in [0.0, 0.2, 0.7, 1.0, 1.19] {
            assert_motion_eq(original.sample(local), trimmed.sample(local));
        }
    }

    #[test]
    fn expressions_are_generated_for_each_transform() {
        let motion = motion();
        let (scale, pan_x, pan_y) = motion.zoompan_expressions(2.0).expect("scale/pan motion");
        assert!(scale.contains("if(lt(on,"));
        assert!(pan_x.contains("iw/zoom"));
        assert!(pan_y.contains("ih/zoom"));
        let rotation = motion.rotation_expression(2.0).expect("rotation motion");
        assert!(rotation.contains("if(lt(t,"));
        let opacity = motion.opacity_expression(2.0).expect("opacity motion");
        assert!(opacity.contains("if(lt(T,"));
    }

    #[test]
    fn identity_motion_has_no_expression() {
        let identity = ClipMotion {
            keyframes: vec![MotionKeyframe {
                time: 0.0,
                scale: 1.0,
                pan_x: 0.0,
                pan_y: 0.0,
                rotation: 0.0,
                opacity: 1.0,
            }],
            easing: MotionEasing::Linear,
            origin: 0.0,
        };
        assert!(identity.zoompan_expressions(2.0).is_none());
        assert!(identity.rotation_expression(2.0).is_none());
        assert!(identity.opacity_expression(2.0).is_none());
    }

    /// Deepest `(` nesting in an expression.
    fn nesting_depth(expression: &str) -> usize {
        let mut depth = 0usize;
        let mut deepest = 0usize;
        for character in expression.chars() {
            match character {
                '(' => {
                    depth += 1;
                    deepest = deepest.max(depth);
                }
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        deepest
    }

    fn many_keyframes(count: usize) -> ClipMotion {
        ClipMotion {
            keyframes: (0..count)
                .map(|index| MotionKeyframe {
                    time: index as f64 * 0.04,
                    scale: 1.0 + (index % 5) as f64 * 0.1,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    rotation: (index % 9) as f64 * 5.0,
                    opacity: 1.0 - (index % 4) as f64 * 0.1,
                })
                .collect(),
            easing: MotionEasing::EaseInOut,
            origin: 0.0,
        }
    }

    #[test]
    fn expression_nesting_stays_logarithmic_in_keyframe_count() {
        // ffmpeg rejects expressions nested around 100 levels deep.
        let motion = many_keyframes(512);
        let duration = 511.0 * 0.04;
        let (scale, pan_x, _) = motion.zoompan_expressions(duration).expect("scale");
        let rotation = motion.rotation_expression(duration).expect("rotation");
        let opacity = motion.opacity_expression(duration).expect("opacity");
        for expression in [&scale, &pan_x, &rotation, &opacity] {
            assert!(
                nesting_depth(expression) < 40,
                "nesting depth {}",
                nesting_depth(expression)
            );
        }
    }

    /// Evaluates the balanced tree the way ffmpeg would, to prove it picks the
    /// same span a linear scan does.
    #[test]
    fn balanced_tree_selects_the_same_segment_as_a_linear_scan() {
        let segments: Vec<Segment> = (0..11)
            .map(|index| Segment {
                end: format!("{}", (index + 1) * 10),
                expr: format!("S{index}"),
            })
            .collect();
        let tree = segment_tree(&segments, "TAIL".to_string(), "v");
        let evaluate = |expression: &str, value: i64| -> String {
            // Tiny interpreter for `if(lt(v,N),A,B)` / bare tokens.
            fn parse(text: &str, value: i64) -> String {
                if let Some(rest) = text.strip_prefix("if(lt(v,") {
                    let close = rest.find(')').expect("threshold");
                    let threshold: i64 = rest[..close].parse().expect("number");
                    let body = &rest[close + 2..rest.len() - 1];
                    let mut depth = 0i32;
                    let mut split = 0usize;
                    for (position, character) in body.char_indices() {
                        match character {
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            ',' if depth == 0 => {
                                split = position;
                                break;
                            }
                            _ => {}
                        }
                    }
                    let (yes, no) = (&body[..split], &body[split + 1..]);
                    parse(if value < threshold { yes } else { no }, value)
                } else {
                    text.to_string()
                }
            }
            parse(expression, value)
        };
        for value in 0..130 {
            let expected = segments
                .iter()
                .find(|segment| value < segment.end.parse::<i64>().unwrap())
                .map(|segment| segment.expr.clone())
                .unwrap_or_else(|| "TAIL".to_string());
            assert_eq!(evaluate(&tree, value), expected, "value {value}");
        }
    }

    #[test]
    fn keyframes_on_the_same_output_frame_do_not_drop_later_spans() {
        let mut motion = ClipMotion {
            keyframes: vec![
                MotionKeyframe {
                    time: 0.0,
                    scale: 1.0,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    rotation: 0.0,
                    opacity: 1.0,
                },
                MotionKeyframe {
                    time: 1.0,
                    scale: 1.5,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    rotation: 0.0,
                    opacity: 1.0,
                },
                // Rounds to the same 30 fps frame as the keyframe above.
                MotionKeyframe {
                    time: 1.012,
                    scale: 1.6,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    rotation: 0.0,
                    opacity: 1.0,
                },
                MotionKeyframe {
                    time: 2.0,
                    scale: 2.0,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    rotation: 0.0,
                    opacity: 1.0,
                },
            ],
            easing: MotionEasing::Linear,
            origin: 0.0,
        };
        motion.sort_and_dedupe();
        let (scale, _, _) = motion.zoompan_expressions(2.0).expect("scale");
        assert!(scale.contains("2.000000"), "later span lost: {scale}");
    }

    #[test]
    fn split_preserves_non_linear_easing_in_generated_expressions() {
        // 10s clip with EaseIn from scale 1.0 to 2.0. At t=7.5s (local 2.5s of
        // right half split at 5.0s), true EaseIn is 1.0 + 0.75^2 = 1.5625.
        // A broken truncated-span expression re-eases from 1.25 to 2.0 and
        // references 1.250000 instead of preserving the original 0..10s curve!
        let original = ClipMotion {
            keyframes: vec![
                MotionKeyframe {
                    time: 0.0,
                    scale: 1.0,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    rotation: 0.0,
                    opacity: 1.0,
                },
                MotionKeyframe {
                    time: 10.0,
                    scale: 2.0,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    rotation: 0.0,
                    opacity: 1.0,
                },
            ],
            easing: MotionEasing::EaseIn,
            origin: 0.0,
        };
        let (_left, right) = original.split(5.0);
        let (scale, _, _) = right.zoompan_expressions(5.0).expect("scale");
        assert!(
            !scale.contains("1.250000"),
            "split right half must keep original eased span, not re-ease from 1.25: {scale}"
        );
        assert!(
            scale.contains("1.000000") && scale.contains("2.000000"),
            "split right half must evaluate against original 1.0..2.0 span: {scale}"
        );
    }
}
