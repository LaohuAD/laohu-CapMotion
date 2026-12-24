//! A file handoff between independent CLI invocations. Only the caller supplies pixels.
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

use clap::Args;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const LOCK: &str = ".capture.lock";
const STATE: &str = ".capture-session.json";
const MANIFEST: &str = "manifest.json";

#[derive(Args, Debug)]
pub(super) struct Start {
    /// New directory in an existing media location.
    #[arg(long)]
    session: PathBuf,
    /// First PNG supplied by the caller. Defines source time zero.
    #[arg(long)]
    frame: PathBuf,
    #[arg(long, default_value = "absent", value_parser = ["absent", "embedded"])]
    cursor: String,
}

#[derive(Args, Debug)]
pub(super) struct Frame {
    #[arg(long)]
    session: PathBuf,
    #[arg(long)]
    frame: PathBuf,
    /// Frame presentation time relative to the first frame. Defaults to receipt time.
    #[arg(long)]
    at_ms: Option<u64>,
}

#[derive(Args, Debug)]
pub(super) struct Mark {
    #[arg(long)]
    session: PathBuf,
    /// Single JSON event. Without atMs the CLI uses receipt time.
    #[arg(long)]
    event: String,
}

#[derive(Args, Debug)]
pub(super) struct Stop {
    #[arg(long)]
    session: PathBuf,
    /// Exclusive end of the last frame, in milliseconds from the first frame.
    #[arg(long)]
    at_ms: Option<u64>,
}

// Cross-process monotonic timestamps. Wall time adjustments must not move a frame.
fn clock_ms() -> Result<u64, String> {
    #[cfg(target_os = "macos")]
    {
        use cap_timestamp::MachAbsoluteTimestamp as Clock;
        Ok(Clock::now().duration_since(Clock::new(0)).as_millis() as u64)
    }
    #[cfg(windows)]
    {
        use cap_timestamp::PerformanceCounterTimestamp as Clock;
        Ok(Clock::now().duration_since(Clock::new(0)).as_millis() as u64)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: ts is writable for the duration of the call.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        Ok(ts.tv_sec as u64 * 1_000 + ts.tv_nsec as u64 / 1_000_000)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct State {
    session_id: String,
    start_ms: u64,
    width: u32,
    height: u32,
    cursor: String,
    frames: Vec<Entry>,
    events: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Entry {
    at_ms: u64,
    sha256: String,
}

// Never accept source paths from the mutable session state.
fn frame_name(index: usize) -> String {
    format!("frame-{index:06}.png")
}

fn regular(path: &Path) -> Result<(), String> {
    if !path
        .symlink_metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?
        .is_file()
    {
        return Err(format!("Expected a regular file at {}", path.display()));
    }
    Ok(())
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    regular(path)?;
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn png(path: &Path) -> Result<(Vec<u8>, u32, u32), String> {
    let bytes = read(path)?;
    // Decode the exact bytes we will persist. Checking only the header accepts broken frames.
    let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)
        .map_err(|e| format!("Invalid PNG frame: {e}"))?;
    if image.width() % 2 != 0 || image.height() % 2 != 0 {
        return Err("PNG width and height must be even for H.264 yuv420p".into());
    }
    Ok((bytes, image.width(), image.height()))
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = File::create_new(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(format!("{}: {e}", path.display()));
    }
    Ok(())
}

fn lock(dir: &Path, start: bool) -> Result<File, String> {
    if !dir.symlink_metadata().map_err(|e| e.to_string())?.is_dir() || dir.to_str().is_none() {
        return Err("Expected a local session directory".into());
    }
    let path = dir.join(LOCK);
    if !start {
        regular(&path)?;
    }
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(start)
        .open(path)
        .map_err(|e| format!("Cannot open session lock: {e}"))?;
    file.try_lock_exclusive()
        .map_err(|e| format!("Cannot lock capture session: {e}"))?;
    Ok(file)
}

struct Session {
    _lock: File,
    dir: PathBuf,
    state: State,
    received_ms: u64,
}

impl Session {
    fn open(dir: PathBuf, stop: bool) -> Result<Self, String> {
        let received_ms = clock_ms()?;
        let lock = lock(&dir, false)?;
        if !stop && dir.join(MANIFEST).symlink_metadata().is_ok() {
            return Err("Capture session is closed".into());
        }
        let state: State = serde_json::from_slice(&read(&dir.join(STATE))?)
            .map_err(|_| "Invalid capture session state")?;
        if Uuid::parse_str(&state.session_id).is_err()
            || !matches!(state.cursor.as_str(), "absent" | "embedded")
            || state.frames.first().map(|f| f.at_ms) != Some(0)
            || state.frames.windows(2).any(|f| f[1].at_ms <= f[0].at_ms)
        {
            return Err("Invalid capture session state".into());
        }
        Ok(Self {
            _lock: lock,
            dir,
            state,
            received_ms,
        })
    }

    fn at(&self, explicit: Option<u64>) -> Result<u64, String> {
        if let Some(at) = explicit {
            return Ok(at);
        }
        self.received_ms
            .checked_sub(self.state.start_ms)
            .ok_or_else(|| "Session clock reset. Supply a source timestamp.".to_string())
    }

    fn save(&self) -> Result<(), String> {
        let temp = self.dir.join(format!(".{}.tmp", Uuid::new_v4()));
        write_new(
            &temp,
            &serde_json::to_vec(&self.state).map_err(|e| e.to_string())?,
        )?;
        if let Err(e) = crate::atomic::replace(&temp, &self.dir.join(STATE)) {
            let _ = fs::remove_file(temp);
            return Err(format!("Cannot save capture session: {e}"));
        }
        Ok(())
    }
}

impl Start {
    pub(super) fn run(self) -> Result<Value, String> {
        let start_ms = clock_ms()?;
        let (bytes, width, height) = png(&self.frame)?;
        let state = State {
            session_id: Uuid::new_v4().to_string(),
            start_ms,
            width,
            height,
            cursor: self.cursor,
            frames: vec![Entry {
                at_ms: 0,
                sha256: format!("{:x}", Sha256::digest(&bytes)),
            }],
            events: vec![],
        };
        let dir = self.session;
        fs::create_dir(&dir).map_err(|e| format!("Capture needs a new session directory: {e}"))?;
        let _lock = lock(&dir, true)?;
        write_new(&dir.join(frame_name(0)), &bytes)?;
        write_new(
            &dir.join(STATE),
            &serde_json::to_vec(&state).map_err(|e| e.to_string())?,
        )?;
        Ok(json!({
            "session": dir, "sessionId": state.session_id, "width": width, "height": height,
            "atMs": 0, "cursor": state.cursor, "clock": "monotonic",
            "source": "externalFrames", "hostInputCapture": false, "ready": true
        }))
    }
}

impl Frame {
    pub(super) fn run(self) -> Result<Value, String> {
        let mut session = Session::open(self.session, false)?;
        let at_ms = session.at(self.at_ms)?;
        let (bytes, width, height) = png(&self.frame)?;
        if (width, height) != (session.state.width, session.state.height) {
            return Err("PNG dimensions differ from the first frame".into());
        }
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        let frames = &mut session.state.frames;
        let (index, duplicate) = match frames.binary_search_by_key(&at_ms, |f| f.at_ms) {
            Ok(i) if self.at_ms.is_some() && frames[i].sha256 == sha256 => (i, true),
            Err(i) if i == frames.len() => {
                let path = session.dir.join(frame_name(i));
                write_new(&path, &bytes)?;
                frames.push(Entry { at_ms, sha256 });
                if let Err(e) = session.save() {
                    let _ = fs::remove_file(path);
                    return Err(e);
                }
                (i, false)
            }
            _ => return Err("Frame times must increase strictly".into()),
        };
        Ok(json!({"sessionId":session.state.session_id, "atMs":at_ms,
            "path":frame_name(index), "duplicate":duplicate}))
    }
}

impl Mark {
    pub(super) fn run(self) -> Result<Value, String> {
        let mut session = Session::open(self.session, false)?;
        let mut event: Value =
            serde_json::from_str(&self.event).map_err(|_| "Invalid event JSON")?;
        let id = event["id"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or("Event needs a non-empty id")?
            .to_owned();
        let existing = session.state.events.iter().find(|old| old["id"] == id);
        // Keep a result-only illustration intact so the same compiler infers its
        // press time for both batch rendering and incremental sessions.
        let infer = event["origin"] == "illustrated"
            && event.get("resultAtMs").is_some()
            && matches!(event["kind"].as_str(), Some("click" | "rightClick"));
        if event.get("atMs").is_none() && !infer {
            event["atMs"] = match existing {
                Some(old) => old["atMs"].clone(),
                None => json!(session.at(None)?),
            };
        }
        super::validate_event(&event)?;
        let at_ms = match event.get("atMs") {
            Some(t) => json!(t.as_u64().ok_or("Expected integer atMs")?),
            None => json!(super::motion::event_time(&event)?),
        };
        let duplicate = existing.is_some();
        if let Some(old) = existing {
            if *old != event {
                return Err("Event id already used with different data".into());
            }
        } else {
            if session.state.cursor == "embedded"
                && !matches!(event["kind"].as_str(), Some("focus" | "zoomOut"))
            {
                return Err("Embedded cursor accepts only focus and zoomOut".into());
            }
            session.state.events.push(event);
            super::motion::compile(
                &session.state.events,
                f64::MAX,
                session.state.width,
                session.state.height,
                0.7,
            )?;
            session.save()?;
        }
        Ok(
            json!({"sessionId":session.state.session_id, "id":id, "atMs":at_ms,
            "duplicate":duplicate, "accepted":true}),
        )
    }
}

impl Stop {
    pub(super) fn run(self) -> Result<Value, String> {
        let session = Session::open(self.session, true)?;
        let path = session.dir.join(MANIFEST);
        let existing: Option<Value> = match path.symlink_metadata() {
            Ok(_) => Some(
                serde_json::from_slice(&read(&path)?).map_err(|_| "Invalid existing manifest")?,
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let duration_ms = session.at(self.at_ms.or_else(|| {
            existing
                .as_ref()?
                .get("source")?
                .get("durationMs")?
                .as_u64()
        }))?;
        let state = &session.state;
        if state.frames.iter().any(|f| f.at_ms >= duration_ms) {
            return Err("Stop must be later than the last frame".into());
        }
        super::motion::compile(
            &state.events,
            duration_ms as f64,
            state.width,
            state.height,
            0.7,
        )?;
        let mut frames = Vec::with_capacity(state.frames.len());
        for (index, entry) in state.frames.iter().enumerate() {
            let name = frame_name(index);
            let bytes = read(&session.dir.join(&name))?;
            if format!("{:x}", Sha256::digest(bytes)) != entry.sha256 {
                return Err(format!("Session frame changed: {name}"));
            }
            frames.push(json!({"path":name,"atMs":entry.at_ms}));
        }
        let manifest = json!({
            "schema":"capmotion.capture/1", "coordinates":"sourceNormalized",
            "events":state.events, "source":{
                "kind":"frames", "cursor":state.cursor, "frames":frames, "durationMs":duration_ms
            }
        });
        if let Some(previous) = existing {
            if previous != manifest {
                return Err("Session already has a different manifest".into());
            }
        } else {
            write_new(
                &path,
                &serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?,
            )?;
        }
        Ok(
            json!({"session":session.dir, "sessionId":state.session_id, "manifest":path,
            "durationMs":duration_ms, "frameCount":frames.len(), "eventCount":state.events.len()}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("session");
        let input = temp.path().join("first.png");
        image::RgbImage::new(64, 32).save(&input).unwrap();
        let ready = Start {
            session: dir.clone(),
            frame: input.clone(),
            cursor: "absent".into(),
        }
        .run()
        .unwrap();
        assert_eq!(ready["width"], 64);
        assert_eq!(ready["height"], 32);
        assert_eq!(ready["hostInputCapture"], false);
        (temp, dir, input)
    }

    fn stop(dir: &Path, at_ms: Option<u64>) -> Result<Value, String> {
        Stop {
            session: dir.into(),
            at_ms,
        }
        .run()
    }

    #[test]
    fn closes_once_preserving_frame_times_and_last_hold() {
        let (_temp, dir, input) = setup();
        let append = |ms| {
            Frame {
                session: dir.clone(),
                frame: input.clone(),
                at_ms: Some(ms),
            }
            .run()
        };
        assert_eq!(append(470).unwrap()["duplicate"], false);
        assert_eq!(append(470).unwrap()["duplicate"], true);
        assert!(append(469).is_err());
        assert!(stop(&dir, Some(470)).is_err());
        assert!(!dir.join(MANIFEST).exists());
        fs::remove_file(&input).unwrap();
        let result = stop(&dir, Some(1800)).unwrap();
        assert_eq!(stop(&dir, None).unwrap(), result);
        assert!(stop(&dir, Some(1801)).is_err());
        let manifest: Value = serde_json::from_slice(&read(&dir.join(MANIFEST)).unwrap()).unwrap();
        assert_eq!(
            manifest["source"],
            json!({"kind":"frames","cursor":"absent",
            "durationMs":1800,"frames":[{"path":frame_name(0),"atMs":0},{"path":frame_name(1),"atMs":470}]})
        );
        assert_eq!(manifest["events"], json!([]));
        assert!(Session::open(dir, false).is_err());
    }

    #[test]
    fn result_only_click_keeps_its_inferred_timing_after_sealing() {
        let (_temp, dir, _) = setup();
        let event = json!({"id":"open","kind":"click","origin":"illustrated","resultAtMs":1200,"target":[0.1,0.2,0.2,0.2]});
        let mark = || {
            Mark {
                session: dir.clone(),
                event: event.to_string(),
            }
            .run()
            .unwrap()
        };
        assert_eq!(mark()["atMs"], 1060.0);
        assert_eq!(mark()["duplicate"], true);
        assert!(stop(&dir, Some(1200)).is_err());
        stop(&dir, Some(1400)).unwrap();
        let data: Value = serde_json::from_slice(&read(&dir.join(MANIFEST)).unwrap()).unwrap();
        assert_eq!(data["events"][0], event);
    }

    #[test]
    fn repeated_mark_preserves_the_original_timestamp_and_rejects_conflicts() {
        let (_temp, dir, _) = setup();
        let mark = |event: Value| {
            Mark {
                session: dir.clone(),
                event: event.to_string(),
            }
            .run()
        };
        let mut event =
            json!({"id":"open","kind":"click","origin":"illustrated","target":[0.1,0.1,0.2,0.2]});
        let first = mark(event.clone()).unwrap();
        let retry = mark(event.clone()).unwrap();
        assert_eq!(retry["duplicate"], true);
        assert_eq!(first["atMs"], retry["atMs"]);
        event["target"] = json!([0.4, 0.4, 0.1, 0.1]);
        assert!(mark(event).is_err());
        let at = first["atMs"].as_u64().unwrap();
        assert!(stop(&dir, Some(at)).is_err());
        assert_eq!(stop(&dir, Some(at + 2000)).unwrap()["eventCount"], 1);
    }

    #[test]
    fn failed_or_competing_writes_leave_owned_files_untouched() {
        let (_temp, dir, input) = setup();
        let append = || {
            Frame {
                session: dir.clone(),
                frame: input.clone(),
                at_ms: Some(100),
            }
            .run()
        };
        let lock = lock(&dir, false).unwrap();
        assert!(append().is_err());
        drop(lock);
        image::RgbImage::new(128, 32).save(&input).unwrap();
        assert!(append().is_err());
        assert!(!dir.join(frame_name(1)).exists());
        image::RgbImage::new(64, 32).save(&input).unwrap();
        let reserved = dir.join(frame_name(1));
        fs::write(&reserved, b"existing").unwrap();
        assert!(append().is_err());
        assert_eq!(fs::read(reserved).unwrap(), b"existing");
        fs::write(dir.join(frame_name(0)), b"tampered").unwrap();
        assert!(stop(&dir, Some(1000)).is_err());
        assert!(!dir.join(MANIFEST).exists());
    }

    #[test]
    fn rejects_injected_paths_in_saved_state() {
        let (_temp, dir, input) = setup();
        let mut state: Value = serde_json::from_slice(&read(&dir.join(STATE)).unwrap()).unwrap();
        state["frames"][0]["path"] = json!("../first.png");
        fs::write(dir.join(STATE), state.to_string()).unwrap();
        assert!(stop(&dir, Some(1000)).is_err());
        assert!(input.exists());
        assert!(!dir.join(MANIFEST).exists());
    }
}
