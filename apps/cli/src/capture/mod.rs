//! Headless agent capture. Inputs are pixels and annotations, never host devices.
mod frames;
mod motion;
mod session;

use cap_export::{
    ExporterBase,
    mp4::{ExportCompression, Mp4ExportSettings},
};
use cap_project::{CursorType, ProjectConfiguration, RecordingMeta, XY};
use clap::{Args, Subcommand};
use motion::validate_event;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Args)]
pub struct Capture {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Receive a complete MP4 byte stream on stdin. EOF seals the source for later rendering.
    Ingest {
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Start an external frame session. No access to the host desktop or inputs.
    Start(session::Start),
    /// Append an externally captured frame.
    Frame(session::Frame),
    /// Record a visual cue, never a physical input.
    Mark(session::Mark),
    /// Seal a frame session and return its manifest.
    Stop(session::Stop),
    /// Composite agent annotations with the native renderer, without launching the editor.
    Render {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, default_value_t=60, value_parser=clap::value_parser!(u32).range(1..=120))]
        fps: u32,
    },
}

impl Capture {
    pub async fn run(self, json_output: bool) -> Result<(), String> {
        let result = match self.command {
            Command::Ingest { output } => ingest(&output),
            Command::Start(a) => a.run(),
            Command::Frame(a) => a.run(),
            Command::Mark(a) => a.run(),
            Command::Stop(a) => a.run(),
            Command::Render {
                manifest,
                output,
                fps,
            } => render(&manifest, &output, fps).await,
        };
        match result {
            Ok(value) => crate::write_json(&value),
            Err(e) => {
                if json_output {
                    let _ = crate::write_json(&json!({"error":e}));
                }
                Err(e)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: String,
    coordinates: String,
    source: Source,
    #[serde(default)]
    events: Vec<Value>,
    #[serde(default)]
    style: Style,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum Source {
    Video {
        path: PathBuf,
        cursor: Pointer,
    },
    Frames {
        frames: Vec<Value>,
        #[serde(rename = "durationMs")]
        duration_ms: f64,
        cursor: Pointer,
    },
}

#[derive(Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "camelCase")]
enum Pointer {
    Absent,
    Embedded,
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Style {
    cursor_size: u32,
    cursor_family: CursorType,
    smooth: f64,
    ripple: bool,
    motion_blur: f32,
}
impl Default for Style {
    fn default() -> Self {
        Self {
            cursor_size: 100,
            cursor_family: CursorType::Auto,
            smooth: 0.7,
            ripple: false,
            motion_blur: 0.2,
        }
    }
}

struct Media {
    width: u32,
    height: u32,
    fps: u32,
    duration_ms: f64,
    audio: bool,
}
fn probe(path: &Path) -> Result<Media, String> {
    ffmpeg::init().map_err(err)?;
    let input = ffmpeg::format::input(path).map_err(err)?;
    let video = input
        .streams()
        .best(ffmpeg::media::Type::Video)
        .ok_or("No video stream")?;
    let decoder = ffmpeg::codec::context::Context::from_parameters(video.parameters())
        .map_err(err)?
        .decoder()
        .video()
        .map_err(err)?;
    let (width, height) = (decoder.width(), decoder.height());
    let duration_ms = if video.duration() > 0 {
        video.duration() as f64 * f64::from(video.time_base()) * 1000.
    } else {
        input.duration() as f64 / 1000.
    };
    let rate = f64::from(video.rate());
    if width == 0
        || height == 0
        || width % 2 != 0
        || height % 2 != 0
        || !duration_ms.is_finite()
        || duration_ms <= 0.
    {
        return Err("Expected decodable media with even dimensions and a positive duration".into());
    }
    Ok(Media {
        width,
        height,
        duration_ms,
        fps: if rate.is_finite() && rate > 0. {
            rate.round().clamp(1., 240.) as u32
        } else {
            30
        },
        audio: input.streams().best(ffmpeg::media::Type::Audio).is_some(),
    })
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn output_parent(output: &Path) -> Result<&Path, String> {
    if !output
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
        || output.try_exists().map_err(err)?
    {
        return Err("Specify a new .mp4 output; existing files are never replaced".into());
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(parent)
}

// Test the container before opening it with a demuxer. A playlist renamed
// to .mp4 must never trigger external asset or network loading.
fn check_mp4(path: &Path) -> Result<(), String> {
    let mut header = [0u8; 12];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(err)?;
    if &header[4..8] != b"ftyp" {
        return Err("Expected an MP4 ftyp header".into());
    }
    Ok(())
}

fn ingest(output: &Path) -> Result<Value, String> {
    let parent = output_parent(output)?;
    if io::stdin().is_terminal() {
        return Err("Pipe MP4 bytes to capture ingest".into());
    }
    let mut stage = tempfile::Builder::new()
        .prefix(".cap-stream-")
        .suffix(".mp4")
        .tempfile_in(parent)
        .map_err(err)?;
    let size = io::copy(&mut io::stdin().lock(), stage.as_file_mut()).map_err(err)?;
    stage.as_file().sync_all().map_err(err)?;
    check_mp4(stage.path())?;
    let m = probe(stage.path())?;
    stage.persist_noclobber(output).map_err(err)?;
    Ok(
        json!({"path":output,"bytes":size,"durationMs":m.duration_ms,"width":m.width,"height":m.height,"audio":m.audio,"hostInputCapture":false}),
    )
}

fn stage_video(input: &Path, dest: &Path) -> Result<(), String> {
    let path = input.canonicalize().map_err(err)?;
    if !path.is_file()
        || !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
    {
        return Err("Source must be a local MP4 file".into());
    }
    check_mp4(&path)?;
    // The renderer opens the video read-only. A link avoids a second media copy.
    if fs::hard_link(&path, dest).is_err() {
        fs::copy(&path, dest).map_err(err)?;
    }
    Ok(())
}

fn metadata(root: &Path, media: &Media) -> Result<(), String> {
    let mut cursors: Value =
        serde_json::from_str(include_str!("../../skill/cap-demo/assets/cursors.json"))
            .map_err(err)?;
    cursors["3"] = json!({"imagePath":"content/cursors/text.png","hotspot":{"x":0.5,"y":0.5},"shape":"MacOS|TahoeIBeam"});
    // Native vector cursor assets are resolved by shape, independent of the host OS.
    let segment = json!({"display":{"path":"display.mp4","fps":media.fps,"start_time":0.0}});
    let mut meta: RecordingMeta = serde_json::from_value(json!({
        "pretty_name":"Agent capture","segments":[segment],"cursors":cursors,
        "status":{"status":"Complete"}
    }))
    .map_err(err)?;
    meta.project_path = root.to_path_buf();
    meta.save_for_project().map_err(err)
}

async fn render(manifest: &Path, output: &Path, fps: u32) -> Result<Value, String> {
    let path = manifest.canonicalize().map_err(err)?;
    let base = path.parent().ok_or("Missing manifest parent")?;
    let spec: Manifest = serde_json::from_slice(&fs::read(&path).map_err(err)?).map_err(err)?;
    if spec.schema != "capmotion.capture/1" || spec.coordinates != "sourceNormalized" {
        return Err("Expected capmotion.capture/1 with sourceNormalized coordinates".into());
    }
    let style = spec.style;
    if !(0.0..=1.0).contains(&style.smooth)
        || !(0.0..=1.0).contains(&style.motion_blur)
        || !(25..=400).contains(&style.cursor_size)
    {
        return Err("Expected smooth and motionBlur in 0..1 and cursorSize in 25..400".into());
    }
    let pointer = match &spec.source {
        Source::Video { cursor, .. } | Source::Frames { cursor, .. } => *cursor,
    };
    for event in &spec.events {
        validate_event(event)?;
        if pointer == Pointer::Embedded
            && !matches!(event["kind"].as_str(), Some("focus" | "zoomOut"))
        {
            return Err(
                "Cursor already embedded. Supply a clean source or use only focus/zoomOut.".into(),
            );
        }
    }
    let parent = output_parent(output)?;
    let temp = tempfile::Builder::new()
        .prefix(".cap-capture-")
        .suffix(".cap")
        .tempdir_in(parent)
        .map_err(err)?;
    let root = temp.path().canonicalize().map_err(err)?;
    let display = root.join("display.mp4");
    match spec.source {
        Source::Video { path, .. } => {
            stage_video(&base.join(path), &display)?;
        }
        Source::Frames {
            frames,
            duration_ms,
            ..
        } => {
            frames::encode(base, &frames, duration_ms, fps, &display)?;
        }
    };
    let media = probe(&display)?;
    let (events, zooms, receipt) = motion::compile(
        &spec.events,
        media.duration_ms,
        media.width,
        media.height,
        style.smooth,
    )?;
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(&display).map_err(err)?, &mut hash).map_err(err)?;
    let source_hash = format!("{:x}", hash.finalize());
    metadata(&root, &media)?;
    let mut config = ProjectConfiguration::default();
    config.background.padding = 0.;
    config.background.rounding = 0.;
    config.background.shadow = 0.;
    config.background.advanced_shadow = None;
    config.background.border = None;
    config.cursor.set_cursor_type(style.cursor_family);
    config.cursor.size = style.cursor_size;
    config.cursor.ripple.enabled = style.ripple;
    config.cursor.raw = true;
    config.cursor.hide = events.moves.is_empty();
    config.cursor.hide_when_idle = false;
    config.cursor.motion_blur = style.motion_blur;
    config.screen_motion_blur = style.motion_blur;
    let timeline = json!({
        "segments": [{"recordingSegment": 0, "timescale": 1.0, "start": 0.0, "end": media.duration_ms / 1000.}],
        "zoomSegments": zooms
    });
    config.timeline = Some(serde_json::from_value(timeline).map_err(err)?);
    let staged = root.join("render.mp4");
    let mut exporter = ExporterBase::builder(root.clone())
        .with_config(config)
        .with_output_path(staged)
        .build()
        .await
        .map_err(err)?;
    let moves = events.moves.len();
    let clicks = events.clicks.len() / 2;
    exporter.set_segment_cursor(0, events).map_err(err)?;
    let settings = Mp4ExportSettings {
        fps,
        resolution_base: XY {
            x: media.width,
            y: media.height,
        },
        compression: ExportCompression::Maximum,
        custom_bpp: None,
        force_ffmpeg_decoder: false,
        optimize_filesize: false,
    };
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = cancelled.clone();
    let listener = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.store(true, Ordering::Relaxed);
        }
    });
    let flag = cancelled.clone();
    let exported = settings
        .export(exporter, move |_| !flag.load(Ordering::Relaxed))
        .await;
    listener.abort();
    if cancelled.load(Ordering::Relaxed) {
        return Err("Render cancelled".into());
    }
    // The visual timeline is always 1:1. Preserve the original audio packets
    // instead of treating a muxed MP4 as a separate Studio audio recording.
    // This also removes the exporter's silent AAC track for silent sources.
    let rendered = exported.map_err(err)?;
    let produced = root.join("final.mp4");
    cap_enc_ffmpeg::remux::merge_video_audio(&rendered, &display, &produced).map_err(err)?;
    let result = probe(&produced)?;
    if (media.duration_ms - result.duration_ms).abs() > 2000. / fps as f64 + 1.
        || (media.audio != result.audio)
        || (result.width, result.height) != (media.width, media.height)
    {
        return Err(format!(
            "Output mismatch: {}x{}, {}ms, audio={}",
            result.width, result.height, result.duration_ms, result.audio
        ));
    }
    // Atomic create-if-absent, even if another process won the race during export.
    fs::hard_link(&produced, output).map_err(err)?;
    Ok(json!({
        "schema":"capmotion.capture-receipt/1", "output":output, "sourceSha256":source_hash,
        "width":result.width, "height":result.height, "durationMs":result.duration_ms,
        "fps":fps, "audio":result.audio, "hostInputCapture":false,
        "cursorSamples":moves, "clicks":clicks, "zoomSegments":zooms, "events":receipt
    }))
}
