//! Compile source-relative visual marks. No host input, wall clock, or randomness.
use cap_project::{CursorClickEvent, CursorEvents, CursorMoveEvent, ZoomMode, ZoomSegment};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

type Rect = [f64; 4];
type Point = (f64, f64);

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum Kind {
    Click,
    RightClick,
    DoubleClick,
    Drag,
    Move,
    Type,
    Focus,
    ZoomOut,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Mark<'a> {
    id: &'a str,
    kind: Kind,
    origin: &'a str,
    target: Option<Rect>,
    at_ms: Option<f64>,
    up_ms: Option<f64>,
    result_at_ms: Option<f64>,
    result_target: Option<Rect>,
    camera: Option<&'a str>,
    zoom: Option<f64>,
    cursor: Option<&'a str>,
    end_ms: Option<f64>,
    to: Option<Rect>,
}

fn center([x, y, w, h]: Rect) -> Point {
    (x + w / 2., y + h / 2.)
}

struct Timing {
    at: f64,
    up: Option<f64>,
    inferred: Vec<&'static str>,
}

impl Mark<'_> {
    fn timing(&self, duration: f64) -> Result<Timing, &'static str> {
        use Kind::*;
        if self.id.trim().is_empty() || self.id.len() > 128 || self.id.chars().any(char::is_control)
        {
            return Err("invalid event id");
        }
        if !matches!(self.origin, "illustrated" | "measured" | "annotated") {
            return Err("invalid origin");
        }
        if self.target.is_none() && self.kind != ZoomOut {
            return Err("target required");
        }
        for [x, y, w, h] in [self.target, self.to, self.result_target]
            .into_iter()
            .flatten()
        {
            if x < 0. || y < 0. || w <= 0. || h <= 0. || x + w > 1. || y + h > 1. {
                return Err("expected sourceNormalized [x,y,width,height] inside the image");
            }
        }
        if !matches!(self.cursor, None | Some("arrow" | "hand" | "text"))
            || (matches!(self.kind, Focus | ZoomOut) && self.cursor.is_some())
        {
            return Err("invalid cursor for event");
        }
        if self.zoom.is_some_and(|z| !(1.0..=8.0).contains(&z)) {
            return Err("zoom must be in 1..=8");
        }
        if self
            .camera
            .is_some_and(|c| c != "showActionThenResult" || self.result_target.is_none())
            || (self.result_target.is_some() && self.result_at_ms.is_none())
        {
            return Err("showActionThenResult requires resultAtMs and resultTarget");
        }
        if matches!(self.kind, Move | ZoomOut)
            && (self.zoom.is_some() || self.result_at_ms.is_some() || self.camera.is_some())
        {
            return Err("move and zoomOut cannot request zoom or a result");
        }
        if (self.kind == Drag) != self.to.is_some() {
            return Err("only drag requires a destination box (to)");
        }
        if [self.at_ms, self.up_ms, self.end_ms, self.result_at_ms]
            .into_iter()
            .flatten()
            .any(|t| !(0.0..=duration).contains(&t))
        {
            return Err("event time outside source duration");
        }
        let mut inferred = vec![];
        let at = match (self.at_ms, self.result_at_ms) {
            (Some(t), _) => t,
            (None, Some(result))
                if self.origin == "illustrated" && matches!(self.kind, Click | RightClick) =>
            {
                inferred.push("atMs");
                let deadline = self.up_ms.unwrap_or(result);
                (deadline - if self.up_ms.is_some() { 90. } else { 140. }).max(0.)
            }
            _ => return Err("atMs required"),
        };
        if at >= duration
            || self.result_at_ms.is_some_and(|r| r <= at || r >= duration)
            || self
                .end_ms
                .is_some_and(|end| end <= self.result_at_ms.unwrap_or(at))
        {
            return Err("expected atMs before resultAtMs and endMs within the source");
        }
        let up = match self.kind {
            Click | RightClick | DoubleClick => {
                let hold = if self.kind == DoubleClick { 245. } else { 90. };
                Some(self.up_ms.unwrap_or_else(|| {
                    inferred.push("upMs");
                    (at + hold).min(self.result_at_ms.or(self.end_ms).unwrap_or(duration))
                }))
            }
            Drag => Some(
                self.up_ms
                    .or(self.end_ms)
                    .ok_or("drag requires upMs or endMs")?,
            ),
            _ if self.up_ms.is_some() => return Err("upMs requires a press"),
            _ => None,
        };
        if let Some(up) = up {
            if up <= at
                || up > self.result_at_ms.unwrap_or(duration)
                || up > self.end_ms.unwrap_or(duration)
            {
                return Err("expected atMs < upMs <= resultAtMs and endMs");
            }
            if self.kind == DoubleClick {
                inferred.push("intermediateClicks");
            }
        }
        Ok(Timing { at, up, inferred })
    }
}

fn sample(cursor: &mut CursorEvents, time_ms: f64, (x, y): Point, shape: &str) {
    if cursor.moves.last().is_some_and(|m| m.time_ms == time_ms) {
        cursor.moves.pop();
    }
    cursor.moves.push(CursorMoveEvent {
        active_modifiers: vec![],
        cursor_id: shape.into(),
        time_ms,
        x,
        y,
    });
}

// Sample moving spans only. The raw renderer holds between stationary anchors.
fn travel(
    cursor: &mut CursorEvents,
    end: f64,
    to: Point,
    shape: &str,
    smooth: f64,
) -> Result<(), &'static str> {
    if let Some(m) = cursor.moves.last()
        && (m.x, m.y) != to
    {
        let (start, x, y) = (m.time_ms, m.x, m.y);
        let count = ((end - start) * 0.06).ceil() as usize;
        if count > 1_000_000usize.saturating_sub(cursor.moves.len()) {
            return Err("too many cursor samples");
        }
        for step in 1..count {
            let t = step as f64 / count as f64;
            // Blend linear and minimum-jerk motion without shifting either endpoint.
            let eased = t * t * t * (10. + t * (6. * t - 15.));
            let u = t + (eased - t) * smooth;
            sample(
                cursor,
                start + (end - start) * t,
                (x + (to.0 - x) * u, y + (to.1 - y) * u),
                shape,
            );
        }
    }
    sample(cursor, end, to, shape);
    Ok(())
}

fn clear_input(
    cursor: &mut CursorEvents,
    target: Rect,
    deadline: f64,
    height: u32,
    smooth: f64,
) -> Result<(), &'static str> {
    let Some(last) = cursor.moves.last() else {
        return Ok(());
    };
    let start = last.time_ms + 100.;
    let end = start + 220.;
    if end > deadline {
        return Ok(());
    }
    let [_, y, _, h] = target;
    let gap = 24. / f64::from(height);
    let outside = if y + h + gap <= 1. {
        y + h + gap
    } else if y >= gap {
        y - gap
    } else {
        return Ok(());
    };
    let point = center(target);
    let shape = last.cursor_id.clone();
    sample(cursor, start, point, &shape);
    travel(cursor, end, (point.0, outside), "0", smooth)
}

fn pointer(
    cursor: &mut CursorEvents,
    mark: &Mark<'_>,
    timing: &Timing,
    target: Rect,
    size: Point,
    smooth: f64,
    warnings: &mut Vec<&'static str>,
) -> Result<(), &'static str> {
    let at = timing.at;
    let point = center(target);
    let shape = match mark.cursor {
        Some("hand") => "2",
        Some("text") => "3",
        None if mark.kind == Kind::Type => "3",
        _ => "0",
    };
    let last = cursor.moves.last();
    if last.is_some_and(|m| m.time_ms >= at) {
        return Err("overlapping pointer actions");
    }
    let (prior, from) = last.map_or((0., (0.5, 0.56)), |m| (m.time_ms, (m.x, m.y)));
    let distance = ((point.0 - from.0) * size.0).hypot((point.1 - from.1) * size.1);
    let extent = (target[2] * size.0).min(target[3] * size.1).max(1.);
    let desired = (125. + 85. * (1. + distance / extent).log2()).min(680.);
    let hover = if timing.up.is_some() {
        (0.2 * (at - prior)).min(85.)
    } else {
        0.
    };
    let arrival = at - hover;
    let start = (arrival - desired).max(prior);
    let fraction = ((arrival - start) / desired).clamp(0., 1.);
    if distance > extent && fraction < 0.65 {
        warnings.push("shortApproach");
    }
    if last.is_none() {
        // Pull the initial position toward the target for a short opening shot.
        sample(
            cursor,
            start,
            (
                point.0 + fraction * (from.0 - point.0),
                point.1 + fraction * (from.1 - point.1),
            ),
            "0",
        );
    } else if start > prior {
        sample(cursor, start, from, "0");
    }
    travel(cursor, arrival, point, "0", smooth)?;
    sample(cursor, arrival, point, shape);
    let Some(up) = timing.up else {
        return Ok(());
    };
    let number = u8::from(mark.kind == Kind::RightClick);
    let press = |cursor: &mut CursorEvents, time_ms, down, position| {
        sample(cursor, time_ms, position, shape);
        cursor.clicks.push(CursorClickEvent {
            active_modifiers: vec![],
            cursor_num: number,
            cursor_id: shape.into(),
            time_ms,
            down,
        });
    };
    press(cursor, at, true, point);
    if mark.kind == Kind::DoubleClick {
        press(cursor, at + (up - at) * 0.3, false, point);
        press(cursor, at + (up - at) * 0.7, true, point);
    }
    if let Some(to) = mark.to {
        travel(cursor, up, center(to), shape, smooth)?;
    }
    press(cursor, up, false, mark.to.map_or(point, center));
    let minimum = if mark.kind == Kind::DoubleClick {
        120.
    } else {
        35.
    };
    if up - at < minimum {
        warnings.push("shortPress");
    }
    Ok(())
}

// ZoomMode::Manual stores a fraction of the available camera travel, not
// the desired screen-space center. Keep a margin around large result panels.
fn shot(zooms: &mut Vec<ZoomSegment>, start: f64, end: f64, target: Rect, requested: f64) {
    let amount = requested.min(0.9 / target[2].max(target[3])).max(1.);
    if amount <= 1. || end <= start {
        return;
    }
    let (x, y) = center(target);
    let aim = |v: f64| ((v * amount - 0.5) / (amount - 1.)).clamp(0., 1.) as f32;
    let mode = ZoomMode::Manual {
        x: aim(x),
        y: aim(y),
    };
    if let Some(last) = zooms.last_mut()
        && last.end >= start / 1000.
        && (last.amount - amount).abs() < 0.001
        && let ZoomMode::Manual { x: px, y: py } = last.mode
        && (px - aim(x)).hypot(py - aim(y)) < 0.04
    {
        last.end = end / 1000.;
        return;
    }
    zooms.push(ZoomSegment {
        start: start / 1000.,
        end: end / 1000.,
        amount,
        mode,
        glide_direction: Default::default(),
        glide_speed: 0.5,
        instant_animation: false,
        edge_snap_ratio: 0.,
    });
}

fn camera(
    zooms: &mut Vec<ZoomSegment>,
    mark: &Mark<'_>,
    timing: &Timing,
    duration: f64,
    previous: &mut f64,
    warnings: &mut Vec<&'static str>,
) {
    if !matches!(mark.kind, Kind::Focus | Kind::ZoomOut)
        && mark.zoom.is_none()
        && mark.result_target.is_none()
    {
        return;
    }
    let at = timing.at;
    let start = if matches!(mark.kind, Kind::Focus | Kind::ZoomOut) {
        at
    } else {
        (at - 480.).max(*previous).min(at)
    };
    // A later camera cue supersedes any scheduled hold or pending result shot.
    while zooms.last().is_some_and(|s| s.start >= start / 1000.) {
        zooms.pop();
    }
    if let Some(last) = zooms.last_mut() {
        last.end = last.end.min(start / 1000.);
    }
    *previous = timing.up.unwrap_or(at);
    let Some(target) = mark.target.filter(|_| mark.kind != Kind::ZoomOut) else {
        return;
    };
    let anchor = mark.result_at_ms.unwrap_or(*previous);
    let end = mark
        .end_ms
        .unwrap_or_else(|| (anchor + 1450.).min(duration));
    let amount = mark.zoom.unwrap_or(1.8);
    if let Some(result) = mark.result_target {
        shot(zooms, start, anchor, target, amount);
        shot(zooms, anchor, end, result, amount);
        *previous = anchor;
    } else {
        shot(zooms, start, end, target, amount);
    }
    if end - anchor < 300. {
        warnings.push("shortCameraHold");
    }
}

// Do not echo a rejected object, field name, or value into logs.
fn parse_event(value: &Value) -> Result<Mark<'_>, &'static str> {
    if value
        .as_object()
        .is_none_or(|obj| obj.values().any(Value::is_null))
    {
        return Err("expected an event object without null fields");
    }
    Mark::deserialize(value)
        .map_err(|_| "invalid event fields, kind or types; supply geometry and timing only")
}

pub(super) fn validate_event(event: &Value) -> Result<(), String> {
    event_time(event).map(|_| ())
}

pub(super) fn event_time(event: &Value) -> Result<f64, String> {
    Ok(parse_event(event)?.timing(f64::MAX)?.at)
}

pub(super) fn compile(
    events: &[Value],
    duration_ms: f64,
    width: u32,
    height: u32,
    smooth: f64,
) -> Result<(CursorEvents, Vec<ZoomSegment>, Vec<Value>), String> {
    if !duration_ms.is_finite()
        || duration_ms <= 0.
        || width == 0
        || height == 0
        || !(0.0..=1.0).contains(&smooth)
    {
        return Err("expected positive source dimensions and duration, smooth in 0..=1".into());
    }
    let mut ids = HashSet::new();
    let mut cursor = CursorEvents::default();
    let mut zooms = vec![];
    let mut receipts = vec![];
    let mut previous = 0.;
    let mut previous_camera = 0.;
    let mut input = None;
    for (index, value) in events.iter().enumerate() {
        let error = |reason: &str| format!("events[{index}]: {reason}");
        let mark = parse_event(value).map_err(error)?;
        if !ids.insert(mark.id) {
            return Err(error("duplicate id"));
        }
        let timing = mark.timing(duration_ms).map_err(error)?;
        if timing.at < previous {
            return Err(error("events must be in time order"));
        }
        previous = timing.at;
        let mut warnings = vec![];
        if let Some(target) = mark.target
            && !matches!(mark.kind, Kind::Focus | Kind::ZoomOut)
        {
            // Allow time to approach the next target. Camera-only marks
            // don't move the pointer and shouldn't prevent clearing text.
            if let Some(field) = input.take() {
                clear_input(&mut cursor, field, timing.at - 300., height, smooth).map_err(error)?;
            }
            pointer(
                &mut cursor,
                &mark,
                &timing,
                target,
                (width.into(), height.into()),
                smooth,
                &mut warnings,
            )
            .map_err(error)?;
            if mark.kind == Kind::Type {
                input = Some(target);
            }
        }
        camera(
            &mut zooms,
            &mark,
            &timing,
            duration_ms,
            &mut previous_camera,
            &mut warnings,
        );
        let mut receipt =
            json!({"id":mark.id,"kind":mark.kind,"origin":mark.origin,"atMs":timing.at});
        if let Some(up) = timing.up {
            receipt["upMs"] = json!(up);
        }
        if let Some(result) = mark.result_at_ms {
            receipt["resultAtMs"] = json!(result);
        }
        if !timing.inferred.is_empty() {
            receipt["inferred"] = json!(timing.inferred);
        }
        if !warnings.is_empty() {
            receipt["warnings"] = json!(warnings);
        }
        receipts.push(receipt);
    }
    if let Some(field) = input {
        clear_input(&mut cursor, field, duration_ms, height, smooth)?;
    }
    Ok((cursor, zooms, receipts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Value {
        json!({
            "id":"open-settings", "kind":"click", "origin":"illustrated",
            "target":[0.90,0.06,0.05,0.06], "resultAtMs":1200,
            "resultTarget":[0.26,0.16,0.48,0.68], "camera":"showActionThenResult"
        })
    }

    fn run(events: &[Value]) -> (CursorEvents, Vec<ZoomSegment>, Vec<Value>) {
        compile(events, 4000., 1920, 1080, 0.7).unwrap()
    }

    fn position(cursor: &CursorEvents, at: f64) -> &CursorMoveEvent {
        cursor.moves.iter().find(|m| m.time_ms == at).unwrap()
    }

    #[test]
    fn settings_example_hits_before_result_and_returns_to_overview() {
        let (cursor, shots, receipts) = run(&[settings()]);
        assert_eq!(cursor.clicks.len(), 2);
        for (click, expected) in cursor.clicks.iter().zip([1060., 1150.]) {
            assert_eq!(click.time_ms, expected);
            assert_eq!(click.down, expected == 1060.);
            let m = position(&cursor, expected);
            assert!((m.x - 0.925).abs() < 1e-10 && (m.y - 0.09).abs() < 1e-10);
        }
        assert_eq!(receipts[0]["inferred"], json!(["atMs", "upMs"]));
        assert_eq!(shots.len(), 2);
        assert!(shots[0].start < 1.06);
        assert_eq!((shots[0].end, shots[1].start), (1.2, 1.2));
        assert!(shots[1].amount * 0.68 <= 0.901 && shots[1].end < 4.);
        assert!(cursor.moves.windows(2).all(|m| m[0].time_ms < m[1].time_ms));
        let (other, _, _) = run(&[settings()]);
        assert_eq!(cursor.moves, other.moves);
        let (linear, _, _) = compile(&[settings()], 4000., 1920, 1080, 0.).unwrap();
        assert_ne!(linear.moves, cursor.moves);
        assert_eq!(linear.clicks, cursor.clicks);
    }

    #[test]
    fn measured_times_are_not_retimed_and_drag_moves_while_pressed() {
        let mut event = settings();
        event["atMs"] = json!(555.5);
        event["upMs"] = json!(639.5);
        event["origin"] = json!("measured");
        event["cursor"] = json!("hand");
        let drag = json!({"id":"drag","kind":"drag","atMs":1800,"endMs":2200,
            "origin":"annotated","target":[0.1,0.2,0.1,0.1],"to":[0.6,0.7,0.1,0.1]});
        let (cursor, _, receipts) = run(&[event, drag]);
        assert!(receipts[0].get("inferred").is_none());
        assert_eq!(position(&cursor, 555.5).cursor_id, "2");
        assert_eq!(
            cursor.clicks.iter().map(|c| c.time_ms).collect::<Vec<_>>(),
            [555.5, 639.5, 1800., 2200.]
        );
        assert_eq!(position(&cursor, 1800.).y, 0.25);
        assert_eq!(position(&cursor, 2200.).y, 0.75);
        assert!(
            cursor
                .moves
                .iter()
                .any(|m| m.time_ms > 1800. && m.time_ms < 2200. && m.y > 0.25 && m.y < 0.75)
        );
    }

    #[test]
    fn type_vacates_text_unless_next_mark_is_imminent() {
        for y in [0.1, 0.9] {
            let field = json!({"id":"field","kind":"type","origin":"illustrated","target":[0.2,y,0.4,0.1],"atMs":400});
            let (cursor, shots, _) = run(std::slice::from_ref(&field));
            assert!(cursor.clicks.is_empty() && shots.is_empty());
            assert_eq!(position(&cursor, 500.).cursor_id, "3");
            let outside = position(&cursor, 720.);
            assert!(outside.y > y + 0.1 || outside.y < y);
            assert_eq!(outside.cursor_id, "0");
            let next = json!({"id":"next","kind":"move","origin":"annotated","target":[0.5,0.2,0.1,0.1],"atMs":600});
            let (cursor, _, _) = run(&[field, next]);
            assert_eq!(cursor.moves.last().unwrap().time_ms, 600.);
            assert!(cursor.moves.windows(2).all(|m| m[0].time_ms < m[1].time_ms));
        }
    }

    #[test]
    fn camera_only_cues_do_not_generate_a_second_pointer() {
        let focus = json!({"id":"view","kind":"focus","origin":"annotated","target":[0.3,0.4,0.2,0.2],"atMs":500});
        let out = json!({"id":"out","kind":"zoomOut","origin":"annotated","atMs":950});
        let (cursor, shots, _) = run(&[focus, out]);
        assert!(cursor.moves.is_empty() && cursor.clicks.is_empty());
        assert_eq!(shots.len(), 1);
        assert_eq!((shots[0].start, shots[0].end), (0.5, 0.95));
        let (cursor, shots, receipts) = run(&[]);
        assert!(
            cursor.moves.is_empty()
                && cursor.clicks.is_empty()
                && shots.is_empty()
                && receipts.is_empty()
        );
    }

    #[test]
    fn right_and_double_presses_have_a_position_at_every_edge() {
        let marks = ["rightClick", "doubleClick"].map(|kind| {
            json!({"id":kind,"kind":kind,"origin":"annotated",
            "target":[0.25,0.3,0.1,0.1],"atMs":if kind=="rightClick" { 0 } else { 400 }})
        });
        let (cursor, _, _) = run(&marks);
        assert_eq!(cursor.clicks.len(), 6);
        for (index, click) in cursor.clicks.iter().enumerate() {
            assert_eq!(click.down, index % 2 == 0);
            assert_eq!(click.cursor_num, u8::from(index < 2));
            assert_eq!(position(&cursor, click.time_ms).x, 0.3);
        }
    }

    #[test]
    fn session_and_render_reject_malformed_marks_without_echoing_content() {
        assert!(validate_event(&settings()).is_ok());
        for (name, value) in [
            ("target", json!([0.9, 0.8, 0.11, 0.2])),
            ("to", json!([0.1, 0.2, 0.3, 0.4])),
            ("target", json!([0., 0., 0.1])),
            ("origin", json!("measured")),
            ("atMs", json!(1300)),
            ("resultAtMs", json!(-1)),
            ("upMs", json!(1300)),
            ("camera", Value::Null),
            ("cursor", json!("secret")),
            ("text", json!("secret")),
        ] {
            let mut mark = settings();
            mark[name] = value;
            assert!(!validate_event(&mark).unwrap_err().contains("secret"));
            assert!(
                !compile(&[mark], 4000., 1920, 1080, 0.7)
                    .unwrap_err()
                    .contains("secret")
            );
        }
        assert!(compile(&[settings()], 1200., 1920, 1080, 0.7).is_err());
        assert!(compile(&[settings(), settings()], 4000., 1920, 1080, 0.7).is_err());
        assert!(compile(&[], 4000., 1920, 1080, f64::NAN).is_err());
    }
}
