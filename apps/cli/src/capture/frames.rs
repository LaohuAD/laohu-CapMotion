//! Encode local screenshot states without interacting with the originating application.
use image::{ImageFormat, ImageReader, RgbImage};
use serde::Deserialize;
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Frame {
    path: PathBuf,
    at_ms: f64,
    reveal: Option<Reveal>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Reveal {
    rect: [f64; 4],
    steps: Vec<f64>,
    duration_ms: f64,
}

impl Reveal {
    fn bounds(&self, (width, height): (u32, u32)) -> [usize; 4] {
        let [x, y, w, h] = self.rect;
        let px = |v: f64, size: u32| (v * f64::from(size)).round() as usize;
        [
            px(x, width),
            px(y, height),
            px(x + w, width),
            px(y + h, height),
        ]
    }

    fn validate(&self, size: (u32, u32), available_ms: f64) -> Result<(), String> {
        let [x, y, w, h] = self.rect;
        let [left, top, right, bottom] = self.bounds(size);
        if !(x >= 0. && y >= 0. && w > 0. && h > 0. && x + w <= 1. && y + h <= 1.)
            || left >= right
            || top >= bottom
        {
            return Err("reveal.rect must cover pixels within the normalized source image".into());
        }
        if !(self.duration_ms > 0. && self.duration_ms <= available_ms) {
            return Err(
                "reveal.durationMs must be positive and fit before the next state or end".into(),
            );
        }
        if self.steps.last() != Some(&1.)
            || self.steps[0] <= 0.
            || self.steps.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("reveal.steps must increase strictly from above 0 to 1".into());
        }
        Ok(())
    }

    // Reuse the previous state as scratch space. The hidden suffix stays untouched
    // as the boundary advances. Every other pixel comes from the current state.
    fn paint(&self, canvas: &mut RgbImage, current: &RgbImage, elapsed_ms: f64) {
        let [left, top, right, bottom] = self.bounds(current.dimensions());
        let count = (elapsed_ms / self.duration_ms * self.steps.len() as f64).floor() as usize;
        let fraction = if count == 0 {
            0.
        } else {
            self.steps[count.min(self.steps.len()) - 1]
        };
        let edge = left + ((right - left) as f64 * fraction).round() as usize;
        let stride = current.width() as usize * 3;
        for (y, (dst, src)) in canvas
            .chunks_exact_mut(stride)
            .zip(current.chunks_exact(stride))
            .enumerate()
        {
            if (top..bottom).contains(&y) {
                dst[..edge * 3].copy_from_slice(&src[..edge * 3]);
                dst[right * 3..].copy_from_slice(&src[right * 3..]);
            } else {
                dst.copy_from_slice(src);
            }
        }
    }
}

fn tick(ms: f64, fps: u32) -> u64 {
    (ms * f64::from(fps) / 1000.).ceil() as u64
}

fn prepare(
    base: &Path,
    values: &[Value],
    duration_ms: f64,
    fps: u32,
) -> Result<(Vec<Frame>, (u32, u32)), String> {
    if values.is_empty() {
        return Err("source.frames must contain at least one screenshot".into());
    }
    if fps == 0
        || !duration_ms.is_finite()
        || duration_ms <= 0.
        || tick(duration_ms, fps) == u64::MAX
    {
        return Err("invalid frame sequence durationMs or fps".into());
    }
    let mut frames = Vec::with_capacity(values.len());
    let mut size = (0, 0);
    let mut previous_ms = -1.;
    for (i, value) in values.iter().enumerate() {
        let mut frame = Frame::deserialize(value).map_err(|_| {
            format!(
                "frames[{i}]: expected path, atMs and optional reveal {{rect, steps, durationMs}}"
            )
        })?;
        if (i == 0 && frame.at_ms != 0.) || frame.at_ms <= previous_ms || frame.at_ms >= duration_ms
        {
            return Err(format!(
                "frames[{i}].atMs must start at 0, strictly increase and precede durationMs"
            ));
        }
        previous_ms = frame.at_ms;
        frame.path = base.join(&frame.path);
        if !frame.path.is_file()
            || !matches!(
                ImageFormat::from_path(&frame.path),
                Ok(ImageFormat::Png | ImageFormat::Jpeg)
            )
        {
            return Err(format!(
                "frames[{i}].path must reference a local PNG or JPEG file"
            ));
        }
        let dimensions = ImageReader::open(&frame.path)
            .map_err(|e| format!("frames[{i}]: cannot open image: {e}"))?
            .into_dimensions()
            .map_err(|e| format!("frames[{i}]: invalid image: {e}"))?;
        if i == 0 {
            size = dimensions;
            if size.0 == 0 || size.1 == 0 || size.0 % 2 != 0 || size.1 % 2 != 0 {
                return Err(
                    "frames must have positive even width and height for H.264 yuv420p".into(),
                );
            }
        } else if size != dimensions {
            return Err(format!(
                "frames[{i}]: expected dimensions {}x{}",
                size.0, size.1
            ));
        }
        frames.push(frame);
    }
    for (i, frame) in frames.iter().enumerate() {
        if let Some(reveal) = &frame.reveal {
            if i == 0 {
                return Err("frames[0].reveal requires a previous clean screenshot".into());
            }
            let end = frames.get(i + 1).map_or(duration_ms, |next| next.at_ms);
            reveal
                .validate(size, end - frame.at_ms)
                .map_err(|e| format!("frames[{i}]: {e}"))?;
            if tick(end, fps) - tick(frame.at_ms, fps) < 2 {
                return Err(format!(
                    "frames[{i}].reveal needs at least two output frames"
                ));
            }
        }
    }
    Ok((frames, size))
}

fn stream(
    mut writer: impl Write,
    frames: &[Frame],
    size: (u32, u32),
    duration_ms: f64,
    fps: u32,
) -> Result<(), String> {
    let mut previous = None;
    for (i, frame) in frames.iter().enumerate() {
        let current = image::open(&frame.path)
            .map_err(|e| format!("frames[{i}]: cannot decode image: {e}"))?
            .into_rgb8();
        if current.dimensions() != size {
            return Err(format!("frames[{i}]: dimensions changed during encoding"));
        }
        let next = frames.get(i + 1);
        let end = tick(next.map_or(duration_ms, |f| f.at_ms), fps);
        for t in tick(frame.at_ms, fps)..end {
            let elapsed = t as f64 * 1000. / f64::from(fps) - frame.at_ms;
            // Always land on the actual screenshot, even when the next state
            // starts exactly at the end of the reveal.
            let pixels = match (&frame.reveal, &mut previous) {
                (Some(effect), Some(canvas)) if elapsed < effect.duration_ms && t + 1 < end => {
                    effect.paint(canvas, &current, elapsed);
                    &*canvas
                }
                _ => &current,
            };
            writer
                .write_all(pixels.as_raw())
                .map_err(|e| format!("FFmpeg frame pipe: {e}"))?;
        }
        previous = next.and_then(|f| f.reveal.as_ref()).map(|_| current);
    }
    Ok(())
}

pub(super) fn encode(
    base: &Path,
    frames: &[Value],
    duration_ms: f64,
    fps: u32,
    out: &Path,
) -> Result<(), String> {
    let (frames, size) = prepare(base, frames, duration_ms, fps)?;
    let out = std::path::absolute(out).map_err(|e| format!("invalid output path: {e}"))?;
    if out.exists() {
        return Err("frame output already exists".into());
    }
    let mut command =
        Command::new(std::env::var_os("FFMPEG_BIN").unwrap_or_else(|| "ffmpeg".into()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW.0);
    }
    let mut child = command
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-n",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-video_size",
        ])
        .arg(format!("{}x{}", size.0, size.1))
        .arg("-framerate")
        .arg(fps.to_string())
        .args([
            "-i", "pipe:0", "-an", "-c:v", "libx264", "-preset", "veryfast", "-crf", "16",
            "-pix_fmt", "yuv420p", "-f", "mp4",
        ])
        .arg(out)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start FFmpeg (set FFMPEG_BIN or PATH): {e}"))?;
    let result = stream(
        child.stdin.take().expect("piped stdin"),
        &frames,
        size,
        duration_ms,
        fps,
    );
    let status = child
        .wait()
        .map_err(|e| format!("cannot wait for FFmpeg: {e}"))?;
    result?;
    if !status.success() {
        return Err(format!("FFmpeg H.264 encoding failed ({status})"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;
    use serde_json::json;

    #[test]
    fn holds_states_and_reveals_only_the_measured_region() {
        let dir = tempfile::tempdir().unwrap();
        for (name, value) in [("clean.png", 11), ("filled.png", 87)] {
            RgbImage::from_pixel(8, 4, Rgb([value; 3]))
                .save(dir.path().join(name))
                .unwrap();
        }
        let values = [
            json!({"path":"clean.png","atMs":0}),
            json!({"path":"filled.png","atMs":200,"reveal":{
                "rect":[0.25,0.25,0.5,0.5],"steps":[0.25,1.0],"durationMs":400
            }}),
        ];
        let (frames, size) = prepare(dir.path(), &values, 600., 10).unwrap();
        let mut bytes = Vec::new();
        stream(&mut bytes, &frames, size, 600., 10).unwrap();
        assert_eq!(bytes.len(), 6 * 8 * 4 * 3);
        let pixel = |t: usize, x: usize, y: usize| bytes[((t * 4 + y) * 8 + x) * 3];
        assert_eq!(pixel(1, 0, 0), 11);
        assert_eq!(pixel(2, 0, 0), 87);
        assert_eq!(pixel(2, 2, 1), 11);
        assert_eq!(pixel(4, 2, 1), 87);
        assert_eq!(pixel(4, 3, 1), 11);
        assert_eq!(pixel(4, 6, 2), 87);
        assert_eq!(pixel(4, 4, 3), 87);
        assert!(bytes[5 * 8 * 4 * 3..].iter().all(|b| *b == 87));
    }

    #[test]
    fn rejects_bad_timing_and_geometry_before_starting_ffmpeg() {
        let dir = tempfile::tempdir().unwrap();
        for (name, w) in [("a.jpg", 8), ("b.png", 4), ("odd.png", 7)] {
            RgbImage::new(w, 4).save(dir.path().join(name)).unwrap();
        }
        let a = json!({"path":"a.jpg","atMs":0});
        let valid = |items: &[Value]| prepare(dir.path(), items, 1000., 30).is_ok();
        assert!(valid(std::slice::from_ref(&a)));
        assert!(!valid(&[]));
        assert!(!valid(&[json!({"path":"odd.png","atMs":0})]));
        assert!(!valid(&[json!({"path":"a.jpg","atMs":1})]));
        assert!(!valid(&[a.clone(), json!({"path":"b.png","atMs":100})]));
        for at in [-1, 0, 1000] {
            assert!(!valid(&[a.clone(), json!({"path":"a.jpg","atMs":at})]));
        }
        let mut b = json!({"path":"a.jpg","atMs":100,"reveal":{
            "rect":[0,0,1,1],"steps":[0.25,1],"durationMs":900
        }});
        assert!(valid(&[a.clone(), b.clone()]));
        for (key, value) in [
            ("rect", json!([0.1, 0, 1, 1])),
            ("rect", json!([0, 0, 0.001, 1])),
            ("durationMs", json!(901)),
            ("durationMs", json!(0)),
            ("steps", json!([])),
            ("steps", json!([0.25, 0.25, 1])),
            ("steps", json!([0.5])),
            ("text", json!("unexpected")),
        ] {
            let mut bad = b.clone();
            bad["reveal"][key] = value;
            assert!(!valid(&[a.clone(), bad]));
        }
        b["atMs"] = json!(0);
        assert!(!valid(&[b]));
    }
}
