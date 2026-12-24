use crate::{
    output_pipeline::{
        AudioFrame, AudioMuxer, BlockingThreadFinish, DiskSpaceMonitor, DiskSpacePollResult,
        HealthSender, Muxer, PipelineHealthEvent, SharedHealthSender, TaskPool, VideoFrame,
        VideoMuxer, emit_health, wait_for_blocking_thread_finish,
    },
    sources::screen_capture,
};
use anyhow::anyhow;
use cap_enc_avfoundation::QueueFrameError;
use cap_media_info::{AudioInfo, VideoInfo};
use cap_timestamp::Timestamp;
use cap_utils::macos_qos::{MacOsQosClass, set_current_thread_qos};
use cidre::arc;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize},
        mpsc::{SyncSender, sync_channel},
    },
    thread::JoinHandle,
    time::Duration,
};
use tracing::*;

const DEFAULT_MP4_MUXER_BUFFER_SIZE: usize = 60;
const DEFAULT_MP4_MUXER_BUFFER_SIZE_INSTANT: usize = 240;
const DEFAULT_MP4_AUDIO_FINISH_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_MP4_AUDIO_FINISH_TIMEOUT_INSTANT: Duration = Duration::from_secs(8);

const DISK_SPACE_MIN_START_BYTES: u64 = 500 * 1024 * 1024;

fn boost_encoder_thread_qos() {
    let result = set_current_thread_qos(MacOsQosClass::UserInitiated);
    if result != 0 {
        warn!(result, "pthread_set_qos_class_self_np failed");
    }
}

// Refuse to start any AVAssetWriter recording (studio, instant, camera)
// without headroom: a writer that dies on a failed async write mid-recording
// loses its moov, so the clean refusal up front is strictly better.
fn check_disk_space_to_start(output_path: &std::path::Path) -> anyhow::Result<()> {
    match cap_utils::disk_space::free_bytes_for_path(output_path) {
        Ok(available) => {
            info!(
                available_mb = available / (1024 * 1024),
                "Disk space check before recording start"
            );
            if available < DISK_SPACE_MIN_START_BYTES {
                return Err(anyhow!(
                    "Insufficient disk space to start recording: {}MB available, {}MB required",
                    available / (1024 * 1024),
                    DISK_SPACE_MIN_START_BYTES / (1024 * 1024)
                ));
            }
        }
        Err(err) => {
            debug!(error = %err, "Disk space preflight probe failed; starting anyway");
        }
    }
    Ok(())
}

fn get_mp4_muxer_buffer_size(instant_mode: bool) -> usize {
    std::env::var("CAP_MP4_MUXER_BUFFER_SIZE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(if instant_mode {
            DEFAULT_MP4_MUXER_BUFFER_SIZE_INSTANT
        } else {
            DEFAULT_MP4_MUXER_BUFFER_SIZE
        })
}

fn get_mp4_audio_finish_timeout(instant_mode: bool) -> Duration {
    if instant_mode {
        DEFAULT_MP4_AUDIO_FINISH_TIMEOUT_INSTANT
    } else {
        DEFAULT_MP4_AUDIO_FINISH_TIMEOUT
    }
}

type SharedFatalError = Arc<Mutex<Option<String>>>;

fn set_fatal_error(fatal_error: &SharedFatalError, message: String) {
    if let Ok(mut slot) = fatal_error.lock() {
        if slot.is_none() {
            error!("{message}");
            *slot = Some(message);
        }
    } else {
        error!("Failed to record fatal encoder error");
    }
}

fn fatal_error_message(fatal_error: &SharedFatalError) -> Option<String> {
    fatal_error
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().cloned())
}

fn wait_for_worker(
    handle: JoinHandle<anyhow::Result<()>>,
    timeout: Duration,
    worker_name: &str,
) -> anyhow::Result<()> {
    match wait_for_blocking_thread_finish(handle, timeout, worker_name) {
        BlockingThreadFinish::Clean => Ok(()),
        BlockingThreadFinish::Failed(error) | BlockingThreadFinish::TimedOut(error) => Err(error),
    }
}

struct ChannelPressureTracker {
    depth: Arc<std::sync::atomic::AtomicUsize>,
    capacity: usize,
    last_warning: std::time::Instant,
}

impl ChannelPressureTracker {
    fn new(capacity: usize) -> (Self, Arc<std::sync::atomic::AtomicUsize>) {
        let depth = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Self {
                depth: depth.clone(),
                capacity,
                last_warning: std::time::Instant::now(),
            },
            depth,
        )
    }

    fn on_send(&mut self) {
        let current = self
            .depth
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(1);
        let threshold = (self.capacity * 4) / 5;
        if current > threshold && self.last_warning.elapsed() >= Duration::from_secs(5) {
            self.last_warning = std::time::Instant::now();
            warn!(
                depth = current,
                capacity = self.capacity,
                fill_pct = format!("{:.0}%", 100.0 * current as f64 / self.capacity as f64),
                "Encoder channel pressure high (>80%)"
            );
        }
    }

    fn on_recv(depth: &AtomicUsize) {
        let _ = depth.fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |value| Some(value.saturating_sub(1)),
        );
    }

    fn on_send_failed(&self) {
        Self::on_recv(&self.depth);
    }
}

struct FrameDropTracker {
    drops_in_window: u32,
    frames_in_window: u32,
    total_drops: u64,
    total_frames: u64,
    last_check: std::time::Instant,
    health_tx: Option<HealthSender>,
    health_emitted: bool,
    source: &'static str,
}

impl FrameDropTracker {
    fn new(health_tx: Option<HealthSender>, source: &'static str) -> Self {
        Self {
            drops_in_window: 0,
            frames_in_window: 0,
            total_drops: 0,
            total_frames: 0,
            last_check: std::time::Instant::now(),
            health_tx,
            health_emitted: false,
            source,
        }
    }

    fn record_frame(&mut self) {
        self.frames_in_window += 1;
        self.total_frames += 1;
        self.check_drop_rate();
    }

    fn record_drop(&mut self) {
        self.drops_in_window += 1;
        self.total_drops += 1;
        self.check_drop_rate();
    }

    fn check_drop_rate(&mut self) {
        if self.last_check.elapsed() >= Duration::from_secs(5) {
            let total_in_window = self.frames_in_window + self.drops_in_window;
            if total_in_window > 0 {
                let drop_rate = 100.0 * self.drops_in_window as f64 / total_in_window as f64;
                if drop_rate > 5.0 {
                    warn!(
                        frames = self.frames_in_window,
                        drops = self.drops_in_window,
                        drop_rate_pct = format!("{:.1}%", drop_rate),
                        total_frames = self.total_frames,
                        total_drops = self.total_drops,
                        "MP4 muxer frame drop rate exceeds 5% threshold"
                    );
                    if !self.health_emitted {
                        if let Some(tx) = &self.health_tx {
                            emit_health(
                                tx,
                                PipelineHealthEvent::FrameDropRateHigh {
                                    source: self.source.to_string(),
                                    rate_pct: drop_rate,
                                },
                            );
                        }
                        self.health_emitted = true;
                    }
                } else if self.drops_in_window > 0 {
                    debug!(
                        frames = self.frames_in_window,
                        drops = self.drops_in_window,
                        drop_rate_pct = format!("{:.1}%", drop_rate),
                        "MP4 muxer frame stats"
                    );
                }
            }
            self.drops_in_window = 0;
            self.frames_in_window = 0;
            self.last_check = std::time::Instant::now();
        }
    }
}

#[derive(Clone)]
pub struct NativeCameraFrame {
    pub sample_buf: arc::R<cidre::cm::SampleBuf>,
    pub timestamp: Timestamp,
}

unsafe impl Send for NativeCameraFrame {}
unsafe impl Sync for NativeCameraFrame {}

impl VideoFrame for NativeCameraFrame {
    fn timestamp(&self) -> Timestamp {
        self.timestamp
    }
}

enum VideoFrameMessage {
    Frame(arc::R<cidre::cm::SampleBuf>, Duration),
    Pause,
    Resume,
}

enum AudioFrameMessage {
    Frame(ffmpeg::frame::Audio, Duration),
}

struct Mp4EncoderState {
    video_tx: SyncSender<Option<VideoFrameMessage>>,
    audio_tx: Option<SyncSender<Option<AudioFrameMessage>>>,
    encoder: Arc<Mutex<cap_enc_avfoundation::MP4Encoder>>,
    encoder_handle: Option<JoinHandle<anyhow::Result<()>>>,
    audio_handle: Option<JoinHandle<anyhow::Result<()>>>,
    video_frame_count: Arc<AtomicU64>,
    audio_frame_count: Arc<AtomicU64>,
    audio_channel_depth: Option<Arc<AtomicUsize>>,
    instant_mode: bool,
}

pub struct AVFoundationMp4Muxer {
    state: Option<Mp4EncoderState>,
    pause_flag: Arc<AtomicBool>,
    frame_drops: FrameDropTracker,
    channel_pressure: Option<ChannelPressureTracker>,
    audio_channel_pressure: Option<ChannelPressureTracker>,
    was_paused: bool,
    fatal_error: SharedFatalError,
    health_tx: SharedHealthSender,
}

#[derive(Default)]
pub struct AVFoundationMp4MuxerConfig {
    pub output_height: Option<u32>,
    pub instant_mode: bool,
    pub ultra_quality: bool,
    pub compatibility_quality: bool,
}

impl Muxer for AVFoundationMp4Muxer {
    type Config = AVFoundationMp4MuxerConfig;

    async fn setup(
        config: Self::Config,
        output_path: PathBuf,
        video_config: Option<VideoInfo>,
        audio_config: Option<AudioInfo>,
        pause_flag: Arc<AtomicBool>,
        _tasks: &mut TaskPool,
    ) -> anyhow::Result<Self> {
        let video_config =
            video_config.ok_or_else(|| anyhow!("Invariant: No video source provided"))?;

        check_disk_space_to_start(&output_path)?;

        let buffer_size = get_mp4_muxer_buffer_size(config.instant_mode);
        debug!(
            buffer_size,
            instant_mode = config.instant_mode,
            "MP4 muxer encoder channel buffer size"
        );

        let (video_tx, video_rx) = sync_channel::<Option<VideoFrameMessage>>(buffer_size);
        let (ready_tx, ready_rx) = sync_channel::<anyhow::Result<()>>(1);

        let encoder = if config.instant_mode {
            cap_enc_avfoundation::MP4Encoder::init_instant_mode(
                output_path.clone(),
                video_config,
                audio_config,
                config.output_height,
            )
        } else if config.ultra_quality {
            cap_enc_avfoundation::MP4Encoder::init_ultra(
                output_path.clone(),
                video_config,
                audio_config,
                config.output_height,
            )
        } else if config.compatibility_quality {
            cap_enc_avfoundation::MP4Encoder::init_compatibility(
                output_path.clone(),
                video_config,
                audio_config,
                config.output_height,
            )
        } else {
            cap_enc_avfoundation::MP4Encoder::init(
                output_path.clone(),
                video_config,
                audio_config,
                config.output_height,
            )
        }
        .map_err(|e| anyhow!("{e}"))?;

        let encoder = Arc::new(Mutex::new(encoder));
        let encoder_clone = encoder.clone();
        let fatal_error = Arc::new(Mutex::new(None));
        let video_fatal_error = fatal_error.clone();
        let disk_check_path = output_path.clone();
        let health_tx = SharedHealthSender::new();
        let video_health_tx = health_tx.clone();
        let is_instant = config.instant_mode;

        let (channel_pressure, channel_depth) = if is_instant {
            let (tracker, depth) = ChannelPressureTracker::new(buffer_size);
            (Some(tracker), Some(depth))
        } else {
            (None, None)
        };
        let (audio_channel_pressure, audio_channel_depth) = if is_instant && audio_config.is_some()
        {
            let (tracker, depth) = ChannelPressureTracker::new(buffer_size);
            (Some(tracker), Some(depth))
        } else {
            (None, None)
        };

        let video_frame_count = Arc::new(AtomicU64::new(0));
        let audio_frame_count = Arc::new(AtomicU64::new(0));
        let video_count_thread = video_frame_count.clone();

        let encoder_handle = std::thread::Builder::new()
            .name("mp4-video-encoder".to_string())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                boost_encoder_thread_qos();
                if ready_tx.send(Ok(())).is_err() {
                    return Err(anyhow!("Failed to send ready signal - receiver dropped"));
                }

                let mut encoder_busy_count = 0u64;
                let mut disk_monitor = DiskSpaceMonitor::new();

                while let Ok(Some(msg)) = video_rx.recv() {
                    if let Some(ref depth) = channel_depth {
                        ChannelPressureTracker::on_recv(depth);
                    }
                    if fatal_error_message(&video_fatal_error).is_some() {
                        break;
                    }

                    // All modes, not just instant: if the disk fills, the
                    // AVAssetWriter dies asynchronously mid-write and the
                    // non-fragmented output loses its moov (unrecoverable).
                    // Stopping while the writer is alive lets finish() write
                    // the moov and preserves the recording up to this point.
                    // DiskSpaceMonitor carries the platform-wide thresholds
                    // (warn 200MB / stop 50MB) and emits DiskSpaceLow /
                    // DiskSpaceExhausted so the user sees the real cause.
                    if let DiskSpacePollResult::Exhausted { bytes_remaining } =
                        disk_monitor.poll(&disk_check_path, &video_health_tx)
                    {
                        let message = format!(
                            "Disk space exhausted ({}MB left), stopping recording to preserve output",
                            bytes_remaining / (1024 * 1024)
                        );
                        set_fatal_error(&video_fatal_error, message.clone());
                        return Err(anyhow!(message));
                    }

                    match msg {
                        VideoFrameMessage::Frame(sample_buf, timestamp) => {
                            let mut retry_count = 0;
                            const MAX_RETRIES: u32 = 100;

                            loop {
                                let queue_result = {
                                    let mut encoder = match encoder_clone.lock() {
                                        Ok(e) => e,
                                        Err(_) => {
                                            let message = "MP4 encoder mutex poisoned".to_string();
                                            set_fatal_error(&video_fatal_error, message.clone());
                                            return Err(anyhow!(message));
                                        }
                                    };
                                    encoder.queue_video_frame(sample_buf.clone(), timestamp)
                                };

                                match queue_result {
                                    Ok(()) => break,
                                    Err(QueueFrameError::NotReadyForMore) => {
                                        retry_count += 1;
                                        if retry_count >= MAX_RETRIES {
                                            encoder_busy_count += 1;
                                            if encoder_busy_count <= 5 || encoder_busy_count.is_multiple_of(100) {
                                                debug!(
                                                    encoder_busy_count,
                                                    "MP4 encoder busy, frame dropped after max retries"
                                                );
                                            }
                                            break;
                                        }
                                        std::thread::sleep(Duration::from_micros(500));
                                    }
                                    Err(QueueFrameError::WriterFailed(err)) => {
                                        let total = video_count_thread
                                            .load(std::sync::atomic::Ordering::Relaxed);
                                        let message = format!(
                                            "Failed to encode video frame: WriterFailed/{err:?} \
                                             (frame #{total}, ts={timestamp:?})"
                                        );
                                        set_fatal_error(&video_fatal_error, message.clone());
                                        return Err(anyhow!(message));
                                    }
                                    Err(QueueFrameError::Failed) => {
                                        let total = video_count_thread
                                            .load(std::sync::atomic::Ordering::Relaxed);
                                        let message = format!(
                                            "Failed to encode video frame: Failed \
                                             (frame #{total}, ts={timestamp:?})"
                                        );
                                        set_fatal_error(&video_fatal_error, message.clone());
                                        return Err(anyhow!(message));
                                    }
                                    Err(QueueFrameError::Finished) => return Ok(()),
                                    Err(e) => {
                                        warn!("Failed to encode video frame: {e}");
                                        break;
                                    }
                                }
                            }

                            video_count_thread.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        VideoFrameMessage::Pause => {
                            match encoder_clone.lock() {
                                Ok(mut encoder) => encoder.pause(),
                                Err(_) => {
                                    let message = "MP4 encoder mutex poisoned".to_string();
                                    set_fatal_error(&video_fatal_error, message.clone());
                                    return Err(anyhow!(message));
                                }
                            }
                        }
                        VideoFrameMessage::Resume => {
                            match encoder_clone.lock() {
                                Ok(mut encoder) => encoder.resume(),
                                Err(_) => {
                                    let message = "MP4 encoder mutex poisoned".to_string();
                                    set_fatal_error(&video_fatal_error, message.clone());
                                    return Err(anyhow!(message));
                                }
                            }
                        }
                    }
                }

                let total_frames = video_count_thread.load(std::sync::atomic::Ordering::Relaxed);
                if total_frames > 0 {
                    debug!(
                        total_frames,
                        encoder_busy_count,
                        busy_pct = format!("{:.1}%", 100.0 * encoder_busy_count as f64 / total_frames as f64),
                        "MP4 video encoder timing summary"
                    );
                }

                Ok(())
            })?;

        ready_rx
            .recv()
            .map_err(|_| anyhow!("MP4 encoder thread ended unexpectedly"))??;

        let (audio_tx, audio_handle) = if audio_config.is_some() {
            let (audio_tx, audio_rx) = sync_channel::<Option<AudioFrameMessage>>(buffer_size);
            let encoder_clone = encoder.clone();
            let audio_fatal_error = fatal_error.clone();
            let (audio_ready_tx, audio_ready_rx) = sync_channel::<anyhow::Result<()>>(1);
            let audio_count_thread = audio_frame_count.clone();
            let audio_channel_depth_thread = audio_channel_depth.clone();

            let audio_handle = std::thread::Builder::new()
                .name("mp4-audio-encoder".to_string())
                .spawn(move || {
                    #[cfg(target_os = "macos")]
                    boost_encoder_thread_qos();
                    if audio_ready_tx.send(Ok(())).is_err() {
                        return Err(anyhow!("Failed to send audio ready signal"));
                    }

                    let mut encoder_busy_count = 0u64;

                    while let Ok(Some(msg)) = audio_rx.recv() {
                        if let Some(ref depth) = audio_channel_depth_thread {
                            ChannelPressureTracker::on_recv(depth);
                        }
                        if fatal_error_message(&audio_fatal_error).is_some() {
                            break;
                        }

                        match msg {
                            AudioFrameMessage::Frame(frame, timestamp) => {
                                let mut retry_count = 0;
                                const MAX_RETRIES: u32 = 50;

                                loop {
                                    let queue_result = {
                                        let mut encoder = match encoder_clone.lock() {
                                            Ok(e) => e,
                                            Err(_) => {
                                                let message =
                                                    "MP4 audio encoder mutex poisoned".to_string();
                                                set_fatal_error(
                                                    &audio_fatal_error,
                                                    message.clone(),
                                                );
                                                return Err(anyhow!(message));
                                            }
                                        };
                                        encoder.queue_audio_frame(&frame, timestamp)
                                    };

                                    match queue_result {
                                        Ok(()) => break,
                                        Err(QueueFrameError::NotReadyForMore) => {
                                            retry_count += 1;
                                            if retry_count >= MAX_RETRIES {
                                                encoder_busy_count += 1;
                                                break;
                                            }
                                            std::thread::sleep(Duration::from_micros(500));
                                        }
                                        Err(QueueFrameError::WriterFailed(err)) => {
                                            let total = audio_count_thread
                                                .load(std::sync::atomic::Ordering::Relaxed);
                                            let message = format!(
                                                "Failed to encode audio frame: WriterFailed/{err:?} \
                                                 (frame #{total}, ts={timestamp:?})"
                                            );
                                            set_fatal_error(&audio_fatal_error, message.clone());
                                            return Err(anyhow!(message));
                                        }
                                        Err(QueueFrameError::Failed) => {
                                            let total = audio_count_thread
                                                .load(std::sync::atomic::Ordering::Relaxed);
                                            let message = format!(
                                                "Failed to encode audio frame: Failed \
                                                 (frame #{total}, ts={timestamp:?})"
                                            );
                                            set_fatal_error(&audio_fatal_error, message.clone());
                                            return Err(anyhow!(message));
                                        }
                                        Err(QueueFrameError::Finished) => return Ok(()),
                                        Err(e) => {
                                            warn!("Failed to encode audio frame: {e}");
                                            break;
                                        }
                                    }
                                }

                                audio_count_thread
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }

                    let total_frames =
                        audio_count_thread.load(std::sync::atomic::Ordering::Relaxed);
                    if total_frames > 0 {
                        debug!(
                            total_frames,
                            encoder_busy_count, "MP4 audio encoder summary"
                        );
                    }

                    Ok(())
                })?;

            audio_ready_rx
                .recv()
                .map_err(|_| anyhow!("MP4 audio encoder thread ended unexpectedly"))??;

            (Some(audio_tx), Some(audio_handle))
        } else {
            (None, None)
        };

        info!(
            path = %output_path.display(),
            "Started non-blocking MP4 encoder"
        );

        Ok(Self {
            state: Some(Mp4EncoderState {
                video_tx,
                audio_tx,
                encoder,
                encoder_handle: Some(encoder_handle),
                audio_handle,
                video_frame_count,
                audio_frame_count,
                audio_channel_depth,
                instant_mode: is_instant,
            }),
            pause_flag,
            frame_drops: FrameDropTracker::new(None, "muxer:macos-mp4"),
            channel_pressure,
            audio_channel_pressure,
            was_paused: false,
            fatal_error,
            health_tx,
        })
    }

    fn stop(&mut self) {
        if let Some(state) = &self.state {
            if let Err(e) = state.video_tx.try_send(None) {
                trace!("MP4 encoder video stop signal deferred or channel closed: {e}");
            }
            if let Some(audio_tx) = &state.audio_tx
                && let Err(e) = audio_tx.try_send(None)
            {
                trace!("MP4 encoder audio stop signal deferred or channel closed: {e}");
            }
        }
    }

    fn set_health_sender(&mut self, tx: HealthSender) {
        self.health_tx.set(tx.clone());
        self.frame_drops.health_tx = Some(tx);
    }

    fn finish(&mut self, timestamp: Duration) -> anyhow::Result<anyhow::Result<()>> {
        let mut finish_error: Option<anyhow::Error> = None;

        if let Some(mut state) = self.state.take() {
            // Disconnect even a full queue before starting the bounded join.
            // Receivers still drain all buffered frames before seeing EOF.
            drop(state.video_tx);
            drop(state.audio_tx);

            let mut video_thread_timed_out = false;
            let mut audio_thread_timed_out = false;
            let mut pending_audio_frames_at_timeout = None;

            if let Some(handle) = state.encoder_handle.take()
                && let Err(e) =
                    wait_for_worker(handle, Duration::from_secs(8), "MP4 encoder video thread")
            {
                warn!("{e:#}");
                video_thread_timed_out = true;
                if finish_error.is_none() {
                    finish_error = Some(e);
                }
            }

            if let Some(handle) = state.audio_handle.take() {
                let audio_finish_timeout = get_mp4_audio_finish_timeout(state.instant_mode);
                match wait_for_blocking_thread_finish(
                    handle,
                    audio_finish_timeout,
                    "MP4 audio encoder thread",
                ) {
                    BlockingThreadFinish::Clean => {}
                    BlockingThreadFinish::Failed(error) => {
                        warn!("{error:#}");
                        if finish_error.is_none() {
                            finish_error = Some(error);
                        }
                    }
                    BlockingThreadFinish::TimedOut(error) => {
                        pending_audio_frames_at_timeout = state
                            .audio_channel_depth
                            .as_ref()
                            .map(|depth| depth.load(std::sync::atomic::Ordering::Relaxed));
                        warn!(
                            audio_finish_timeout_ms = audio_finish_timeout.as_millis() as u64,
                            instant_mode = state.instant_mode,
                            pending_audio_frames_at_timeout = ?pending_audio_frames_at_timeout,
                            "{error:#}; finalizing MP4 to preserve the recording, tail audio may be truncated"
                        );
                        audio_thread_timed_out = true;
                    }
                }
            }

            let video_frames = state
                .video_frame_count
                .load(std::sync::atomic::Ordering::Relaxed);
            let audio_frames = state
                .audio_frame_count
                .load(std::sync::atomic::Ordering::Relaxed);
            info!(
                video_frames,
                audio_frames,
                video_thread_timed_out,
                audio_thread_timed_out,
                pending_audio_frames_at_timeout = ?pending_audio_frames_at_timeout,
                "MP4 encoder finish frame counts"
            );

            if audio_thread_timed_out {
                warn!(
                    audio_frames,
                    instant_mode = state.instant_mode,
                    pending_audio_frames_at_timeout = ?pending_audio_frames_at_timeout,
                    "MP4 encoder finalized after audio worker timeout; recording preserved, tail audio may be truncated"
                );
            }

            match state.encoder.try_lock() {
                Ok(mut encoder) => {
                    if let Err(e) = encoder.finish(Some(timestamp)) {
                        if video_thread_timed_out && video_frames > 0 {
                            warn!(
                                video_frames,
                                "Best-effort encoder finalize failed after thread timeout, \
                                 partial output may still be usable: {e}"
                            );
                        } else {
                            let err = anyhow!("Failed to finish MP4 encoder: {e}");
                            warn!("{err:#}");
                            if finish_error.is_none() {
                                finish_error = Some(err);
                            }
                        }
                    }
                }
                Err(e) => {
                    let err = anyhow!("MP4 encoder unavailable during finish: {e}");
                    error!("{err:#}");
                    if finish_error.is_none() {
                        finish_error = Some(err);
                    }
                }
            }
        }

        if finish_error.is_none()
            && let Some(message) = fatal_error_message(&self.fatal_error)
        {
            finish_error = Some(anyhow!(message));
        }

        if let Some(err) = finish_error {
            return Err(err);
        }

        Ok(Ok(()))
    }
}

impl VideoMuxer for AVFoundationMp4Muxer {
    type VideoFrame = screen_capture::VideoFrame;

    fn send_video_frame(
        &mut self,
        frame: Self::VideoFrame,
        timestamp: Duration,
    ) -> anyhow::Result<()> {
        if let Some(message) = fatal_error_message(&self.fatal_error) {
            return Err(anyhow!(message));
        }

        let is_paused = self.pause_flag.load(std::sync::atomic::Ordering::Relaxed);

        if let Some(state) = &self.state {
            if is_paused != self.was_paused {
                let command = if is_paused {
                    VideoFrameMessage::Pause
                } else {
                    VideoFrameMessage::Resume
                };
                // A full queue must retry on the next frame. Otherwise a lost
                // Resume leaves the writer silently paused for the whole take.
                if state.video_tx.try_send(Some(command)).is_err() {
                    if !is_paused {
                        self.frame_drops.record_drop();
                    }
                    return Ok(());
                }
                self.was_paused = is_paused;
            }

            if is_paused {
                return Ok(());
            }

            if let Some(ref mut pressure) = self.channel_pressure {
                pressure.on_send();
            }

            let send_result = state
                .video_tx
                .try_send(Some(VideoFrameMessage::Frame(frame.sample_buf, timestamp)));

            match send_result {
                Ok(()) => {
                    self.frame_drops.record_frame();
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    if let Some(ref pressure) = self.channel_pressure {
                        pressure.on_send_failed();
                    }
                    self.frame_drops.record_drop();
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    if let Some(ref pressure) = self.channel_pressure {
                        pressure.on_send_failed();
                    }
                    trace!("MP4 encoder video channel disconnected");
                }
            }
        }

        Ok(())
    }
}

impl AudioMuxer for AVFoundationMp4Muxer {
    fn send_audio_frame(&mut self, frame: AudioFrame, timestamp: Duration) -> anyhow::Result<()> {
        if let Some(message) = fatal_error_message(&self.fatal_error) {
            return Err(anyhow!(message));
        }

        if let Some(state) = &self.state
            && let Some(audio_tx) = &state.audio_tx
        {
            let owned_frame = {
                let mut new_frame = ffmpeg::frame::Audio::new(
                    frame.inner.format(),
                    frame.inner.samples(),
                    frame.inner.channel_layout(),
                );
                new_frame.clone_from(&frame.inner);
                new_frame
            };

            if let Some(ref mut pressure) = self.audio_channel_pressure {
                pressure.on_send();
            }

            match audio_tx.try_send(Some(AudioFrameMessage::Frame(owned_frame, timestamp))) {
                Ok(()) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    if let Some(ref pressure) = self.audio_channel_pressure {
                        pressure.on_send_failed();
                    }
                    trace!("MP4 audio encoder buffer full, dropping frame");
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    if let Some(ref pressure) = self.audio_channel_pressure {
                        pressure.on_send_failed();
                    }
                    trace!("MP4 audio encoder channel disconnected");
                }
            }
        }

        Ok(())
    }
}

enum CameraFrameMessage {
    Frame(arc::R<cidre::cm::SampleBuf>, Duration),
    Pause,
    Resume,
}

struct CameraEncoderState {
    video_tx: SyncSender<Option<CameraFrameMessage>>,
    audio_tx: Option<SyncSender<Option<AudioFrameMessage>>>,
    encoder: Arc<Mutex<cap_enc_avfoundation::MP4Encoder>>,
    encoder_handle: Option<JoinHandle<anyhow::Result<()>>>,
    audio_handle: Option<JoinHandle<anyhow::Result<()>>>,
    audio_channel_depth: Option<Arc<AtomicUsize>>,
    instant_mode: bool,
}

pub struct AVFoundationCameraMuxer {
    state: Option<CameraEncoderState>,
    pause_flag: Arc<AtomicBool>,
    frame_drops: FrameDropTracker,
    audio_channel_pressure: Option<ChannelPressureTracker>,
    was_paused: bool,
    fatal_error: SharedFatalError,
    health_tx: SharedHealthSender,
}

#[derive(Default)]
pub struct AVFoundationCameraMuxerConfig {
    pub output_height: Option<u32>,
    pub instant_mode: bool,
    pub compatibility_quality: bool,
}

impl Muxer for AVFoundationCameraMuxer {
    type Config = AVFoundationCameraMuxerConfig;

    async fn setup(
        config: Self::Config,
        output_path: PathBuf,
        video_config: Option<VideoInfo>,
        audio_config: Option<AudioInfo>,
        pause_flag: Arc<AtomicBool>,
        _tasks: &mut TaskPool,
    ) -> anyhow::Result<Self> {
        let video_config =
            video_config.ok_or_else(|| anyhow!("Invariant: No video source provided"))?;

        check_disk_space_to_start(&output_path)?;

        let is_instant = config.instant_mode;
        let buffer_size = get_mp4_muxer_buffer_size(is_instant);
        debug!(
            buffer_size,
            instant_mode = is_instant,
            "Camera MP4 muxer encoder channel buffer size"
        );

        let (video_tx, video_rx) = sync_channel::<Option<CameraFrameMessage>>(buffer_size);
        let (ready_tx, ready_rx) = sync_channel::<anyhow::Result<()>>(1);

        let encoder = if is_instant {
            cap_enc_avfoundation::MP4Encoder::init_instant_mode(
                output_path.clone(),
                video_config,
                audio_config,
                config.output_height,
            )
        } else if config.compatibility_quality {
            cap_enc_avfoundation::MP4Encoder::init_compatibility(
                output_path.clone(),
                video_config,
                audio_config,
                config.output_height,
            )
        } else {
            cap_enc_avfoundation::MP4Encoder::init(
                output_path.clone(),
                video_config,
                audio_config,
                config.output_height,
            )
        }
        .map_err(|e| anyhow!("{e}"))?;

        let encoder = Arc::new(Mutex::new(encoder));
        let encoder_clone = encoder.clone();
        let fatal_error = Arc::new(Mutex::new(None));
        let video_fatal_error = fatal_error.clone();
        let disk_check_path = output_path.clone();
        let health_tx = SharedHealthSender::new();
        let video_health_tx = health_tx.clone();

        let encoder_handle = std::thread::Builder::new()
            .name("mp4-camera-encoder".to_string())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                boost_encoder_thread_qos();
                if ready_tx.send(Ok(())).is_err() {
                    return Err(anyhow!("Failed to send ready signal - receiver dropped"));
                }

                let mut total_frames = 0u64;
                let mut encoder_busy_count = 0u64;
                let mut disk_monitor = DiskSpaceMonitor::new();

                let expected = (video_config.width as usize, video_config.height as usize);
                let mut scaler = None;
                let mut writer_format = None;
                let mut conversion_drops = FrameDropTracker::new(None, "camera:resolution-change");

                while let Ok(Some(msg)) = video_rx.recv() {
                    if fatal_error_message(&video_fatal_error).is_some() {
                        break;
                    }

                    // Same rationale as the screen writer above: stop while
                    // the AVAssetWriter is still alive so the camera file
                    // keeps its moov instead of dying on a failed async write
                    // (finish() runs because the thread exits cleanly with an
                    // error rather than timing out).
                    if let DiskSpacePollResult::Exhausted { bytes_remaining } =
                        disk_monitor.poll(&disk_check_path, &video_health_tx)
                    {
                        let message = format!(
                            "Disk space exhausted ({}MB left), stopping camera recording to preserve output",
                            bytes_remaining / (1024 * 1024)
                        );
                        set_fatal_error(&video_fatal_error, message.clone());
                        return Err(anyhow!(message));
                    }

                    match msg {
                        CameraFrameMessage::Frame(sample_buf, timestamp) => {
                            // Virtual cameras can renegotiate after capture has started.
                            // Keep the writer geometry fixed, and convert only on this
                            // worker, outside the audio/video encoder lock and retry loop.
                            let Some(image) = sample_buf.image_buf() else {
                                conversion_drops.record_drop();
                                continue;
                            };
                            let dimensions = (image.width(), image.height());
                            let format = *writer_format.get_or_insert_with(|| {
                                if dimensions == expected {
                                    image.pixel_format()
                                } else {
                                    cidre::cv::PixelFormat::_420V
                                }
                            });
                            let sample_buf = if dimensions == expected && image.pixel_format() == format {
                                sample_buf
                            } else {
                                if scaler.is_none() {
                                    scaler = screen_capture::FrameScaler::with_format(expected.0, expected.1, format);
                                    if scaler.is_some() {
                                        info!(?dimensions, ?expected, "Converting changed camera input to the original recording format");
                                    }
                                }
                                let Some(converted) = scaler.as_ref().and_then(|s| s.scale_frame(&sample_buf)) else {
                                    if conversion_drops.total_drops == 0 {
                                        warn!("Failed to scale camera frame after a resolution change");
                                    }
                                    conversion_drops.health_tx = video_health_tx.get();
                                    conversion_drops.record_drop();
                                    continue;
                                };
                                converted
                            };
                            conversion_drops.record_frame();
                            let mut retry_count = 0;
                            const MAX_RETRIES: u32 = 100;

                            loop {
                                let queue_result = {
                                    let mut encoder = match encoder_clone.lock() {
                                        Ok(e) => e,
                                        Err(_) => {
                                            let message =
                                                "Camera MP4 encoder mutex poisoned".to_string();
                                            set_fatal_error(&video_fatal_error, message.clone());
                                            return Err(anyhow!(message));
                                        }
                                    };
                                    encoder.queue_video_frame(sample_buf.clone(), timestamp)
                                };

                                match queue_result {
                                    Ok(()) => break,
                                    Err(QueueFrameError::NotReadyForMore) => {
                                        retry_count += 1;
                                        if retry_count >= MAX_RETRIES {
                                            encoder_busy_count += 1;
                                            if encoder_busy_count <= 5 || encoder_busy_count.is_multiple_of(100) {
                                                debug!(
                                                    encoder_busy_count,
                                                    "Camera MP4 encoder busy, frame dropped after max retries"
                                                );
                                            }
                                            break;
                                        }
                                        std::thread::sleep(Duration::from_micros(500));
                                    }
                                    Err(QueueFrameError::WriterFailed(err)) => {
                                        let message = format!(
                                            "Failed to encode camera frame: WriterFailed/{err:?}"
                                        );
                                        set_fatal_error(&video_fatal_error, message.clone());
                                        return Err(anyhow!(message));
                                    }
                                    Err(QueueFrameError::Failed) => {
                                        let message = "Failed to encode camera frame: Failed".to_string();
                                        set_fatal_error(&video_fatal_error, message.clone());
                                        return Err(anyhow!(message));
                                    }
                                    Err(QueueFrameError::Finished) => return Ok(()),
                                    Err(e) => {
                                        warn!("Failed to encode camera frame: {e}");
                                        break;
                                    }
                                }
                            }

                            total_frames += 1;
                        }
                        CameraFrameMessage::Pause => {
                            match encoder_clone.lock() {
                                Ok(mut encoder) => encoder.pause(),
                                Err(_) => {
                                    let message = "Camera MP4 encoder mutex poisoned".to_string();
                                    set_fatal_error(&video_fatal_error, message.clone());
                                    return Err(anyhow!(message));
                                }
                            }
                        }
                        CameraFrameMessage::Resume => {
                            match encoder_clone.lock() {
                                Ok(mut encoder) => encoder.resume(),
                                Err(_) => {
                                    let message = "Camera MP4 encoder mutex poisoned".to_string();
                                    set_fatal_error(&video_fatal_error, message.clone());
                                    return Err(anyhow!(message));
                                }
                            }
                        }
                    }
                }

                if total_frames > 0 {
                    debug!(
                        total_frames,
                        encoder_busy_count,
                        busy_pct = format!("{:.1}%", 100.0 * encoder_busy_count as f64 / total_frames as f64),
                        "Camera MP4 encoder timing summary"
                    );
                }

                Ok(())
            })?;

        ready_rx
            .recv()
            .map_err(|_| anyhow!("Camera MP4 encoder thread ended unexpectedly"))??;

        let (audio_channel_pressure, audio_channel_depth) = if is_instant && audio_config.is_some()
        {
            let (tracker, depth) = ChannelPressureTracker::new(buffer_size);
            (Some(tracker), Some(depth))
        } else {
            (None, None)
        };

        let (audio_tx, audio_handle) = if audio_config.is_some() {
            let (audio_tx, audio_rx) = sync_channel::<Option<AudioFrameMessage>>(buffer_size);
            let encoder_clone = encoder.clone();
            let audio_fatal_error = fatal_error.clone();
            let (audio_ready_tx, audio_ready_rx) = sync_channel::<anyhow::Result<()>>(1);
            let audio_channel_depth_thread = audio_channel_depth.clone();

            let audio_handle = std::thread::Builder::new()
                .name("mp4-camera-audio-encoder".to_string())
                .spawn(move || {
                    #[cfg(target_os = "macos")]
                    boost_encoder_thread_qos();
                    if audio_ready_tx.send(Ok(())).is_err() {
                        return Err(anyhow!("Failed to send camera audio ready signal"));
                    }

                    let mut total_frames = 0u64;
                    let mut encoder_busy_count = 0u64;

                    while let Ok(Some(msg)) = audio_rx.recv() {
                        if let Some(ref depth) = audio_channel_depth_thread {
                            ChannelPressureTracker::on_recv(depth);
                        }
                        if fatal_error_message(&audio_fatal_error).is_some() {
                            break;
                        }

                        match msg {
                            AudioFrameMessage::Frame(frame, timestamp) => {
                                let mut retry_count = 0;
                                const MAX_RETRIES: u32 = 50;

                                loop {
                                    let queue_result = {
                                        let mut encoder = match encoder_clone.lock() {
                                            Ok(e) => e,
                                            Err(_) => {
                                                let message = "Camera MP4 audio encoder mutex poisoned".to_string();
                                                set_fatal_error(&audio_fatal_error, message.clone());
                                                return Err(anyhow!(message));
                                            }
                                        };
                                        encoder.queue_audio_frame(&frame, timestamp)
                                    };

                                    match queue_result {
                                        Ok(()) => break,
                                        Err(QueueFrameError::NotReadyForMore) => {
                                            retry_count += 1;
                                            if retry_count >= MAX_RETRIES {
                                                encoder_busy_count += 1;
                                                break;
                                            }
                                            std::thread::sleep(Duration::from_micros(500));
                                        }
                                        Err(QueueFrameError::WriterFailed(err)) => {
                                            let message = format!(
                                                "Failed to encode camera audio frame: WriterFailed/{err:?} \
                                                 (frame #{total_frames}, ts={timestamp:?})"
                                            );
                                            set_fatal_error(&audio_fatal_error, message.clone());
                                            return Err(anyhow!(message));
                                        }
                                        Err(QueueFrameError::Failed) => {
                                            let message = format!(
                                                "Failed to encode camera audio frame: Failed \
                                                 (frame #{total_frames}, ts={timestamp:?})"
                                            );
                                            set_fatal_error(&audio_fatal_error, message.clone());
                                            return Err(anyhow!(message));
                                        }
                                        Err(QueueFrameError::Finished) => return Ok(()),
                                        Err(e) => {
                                            warn!("Failed to encode camera audio frame: {e}");
                                            break;
                                        }
                                    }
                                }

                                total_frames += 1;
                            }
                        }
                    }

                    if total_frames > 0 {
                        debug!(
                            total_frames,
                            encoder_busy_count, "Camera MP4 audio encoder summary"
                        );
                    }

                    Ok(())
                })?;

            audio_ready_rx
                .recv()
                .map_err(|_| anyhow!("Camera MP4 audio encoder thread ended unexpectedly"))??;

            (Some(audio_tx), Some(audio_handle))
        } else {
            (None, None)
        };

        info!(
            path = %output_path.display(),
            "Started non-blocking camera MP4 encoder"
        );

        Ok(Self {
            state: Some(CameraEncoderState {
                video_tx,
                audio_tx,
                encoder,
                encoder_handle: Some(encoder_handle),
                audio_handle,
                audio_channel_depth,
                instant_mode: is_instant,
            }),
            pause_flag,
            frame_drops: FrameDropTracker::new(None, "muxer:macos-mp4-camera"),
            audio_channel_pressure,
            was_paused: false,
            fatal_error,
            health_tx,
        })
    }

    fn stop(&mut self) {
        if let Some(state) = &self.state {
            if let Err(e) = state.video_tx.try_send(None) {
                trace!("Camera MP4 encoder stop signal deferred or channel closed: {e}");
            }
            if let Some(audio_tx) = &state.audio_tx
                && let Err(e) = audio_tx.try_send(None)
            {
                trace!("Camera MP4 audio encoder stop signal deferred or channel closed: {e}");
            }
        }
    }

    fn set_health_sender(&mut self, tx: HealthSender) {
        self.health_tx.set(tx.clone());
        self.frame_drops.health_tx = Some(tx);
    }

    fn finish(&mut self, timestamp: Duration) -> anyhow::Result<anyhow::Result<()>> {
        let mut finish_error: Option<anyhow::Error> = None;

        if let Some(mut state) = self.state.take() {
            // Disconnect even a full queue before starting the bounded join.
            // Receivers still drain all buffered frames before seeing EOF.
            drop(state.video_tx);
            drop(state.audio_tx);

            let mut can_finish_encoder = true;

            if let Some(handle) = state.encoder_handle.take() {
                match wait_for_blocking_thread_finish(
                    handle,
                    Duration::from_secs(5),
                    "Camera MP4 encoder thread",
                ) {
                    BlockingThreadFinish::Clean => {}
                    // The thread exited with an error: the encoder mutex is
                    // free, so fall through to encoder.finish() below. When
                    // the writer is still alive (disk-exhaustion stop, mutex
                    // poison) finalizing is what preserves the moov —
                    // skipping it here used to leave camera.mp4 headerless
                    // on every encoder thread error. When the writer itself
                    // died (WriterFailed) finish_writing cannot salvage the
                    // file, but the attempt is harmless and surfaces the
                    // writer's NSError.
                    BlockingThreadFinish::Failed(error) => {
                        warn!("{error:#}");
                        if finish_error.is_none() {
                            finish_error = Some(error);
                        }
                    }
                    // The thread is still alive and may hold the encoder
                    // mutex; locking it for finish() could block forever.
                    BlockingThreadFinish::TimedOut(error) => {
                        warn!("{error:#}");
                        can_finish_encoder = false;
                        if finish_error.is_none() {
                            finish_error = Some(error);
                        }
                    }
                }
            }

            if let Some(handle) = state.audio_handle.take() {
                let audio_finish_timeout = get_mp4_audio_finish_timeout(state.instant_mode);
                match wait_for_blocking_thread_finish(
                    handle,
                    audio_finish_timeout,
                    "Camera MP4 audio encoder thread",
                ) {
                    BlockingThreadFinish::Clean => {}
                    BlockingThreadFinish::Failed(error) => {
                        warn!("{error:#}");
                        if finish_error.is_none() {
                            finish_error = Some(error);
                        }
                    }
                    BlockingThreadFinish::TimedOut(error) => {
                        let pending_audio_frames_at_timeout = state
                            .audio_channel_depth
                            .as_ref()
                            .map(|depth| depth.load(std::sync::atomic::Ordering::Relaxed));
                        warn!(
                            audio_finish_timeout_ms = audio_finish_timeout.as_millis() as u64,
                            instant_mode = state.instant_mode,
                            pending_audio_frames_at_timeout = ?pending_audio_frames_at_timeout,
                            "{error:#}; finalizing camera MP4 to preserve the recording, tail audio may be truncated"
                        );
                    }
                }
            }

            if can_finish_encoder {
                match state.encoder.try_lock() {
                    Ok(mut encoder) => {
                        if let Err(e) = encoder.finish(Some(timestamp)) {
                            let err = anyhow!("Failed to finish camera MP4 encoder: {e}");
                            warn!("{err:#}");
                            if finish_error.is_none() {
                                finish_error = Some(err);
                            }
                        }
                    }
                    Err(e) => {
                        let err = anyhow!("Camera MP4 encoder unavailable during finish: {e}");
                        error!("{err:#}");
                        if finish_error.is_none() {
                            finish_error = Some(err);
                        }
                    }
                }
            }
        }

        if finish_error.is_none()
            && let Some(message) = fatal_error_message(&self.fatal_error)
        {
            finish_error = Some(anyhow!(message));
        }

        if let Some(err) = finish_error {
            return Err(err);
        }

        Ok(Ok(()))
    }
}

impl VideoMuxer for AVFoundationCameraMuxer {
    type VideoFrame = NativeCameraFrame;

    fn send_video_frame(
        &mut self,
        frame: Self::VideoFrame,
        timestamp: Duration,
    ) -> anyhow::Result<()> {
        if let Some(message) = fatal_error_message(&self.fatal_error) {
            return Err(anyhow!(message));
        }

        let is_paused = self.pause_flag.load(std::sync::atomic::Ordering::Relaxed);

        if let Some(state) = &self.state {
            if is_paused != self.was_paused {
                let command = if is_paused {
                    CameraFrameMessage::Pause
                } else {
                    CameraFrameMessage::Resume
                };
                // A full queue must retry on the next frame. Otherwise a lost
                // Resume leaves the writer silently paused for the whole take.
                if state.video_tx.try_send(Some(command)).is_err() {
                    if !is_paused {
                        self.frame_drops.record_drop();
                    }
                    return Ok(());
                }
                self.was_paused = is_paused;
            }

            if is_paused {
                return Ok(());
            }

            match state
                .video_tx
                .try_send(Some(CameraFrameMessage::Frame(frame.sample_buf, timestamp)))
            {
                Ok(()) => {
                    self.frame_drops.record_frame();
                }
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    self.frame_drops.record_drop();
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    trace!("Camera MP4 encoder channel disconnected");
                }
            }
        }

        Ok(())
    }
}

impl AudioMuxer for AVFoundationCameraMuxer {
    fn send_audio_frame(&mut self, frame: AudioFrame, timestamp: Duration) -> anyhow::Result<()> {
        if let Some(message) = fatal_error_message(&self.fatal_error) {
            return Err(anyhow!(message));
        }

        if let Some(state) = &self.state
            && let Some(audio_tx) = &state.audio_tx
        {
            let owned_frame = {
                let mut new_frame = ffmpeg::frame::Audio::new(
                    frame.inner.format(),
                    frame.inner.samples(),
                    frame.inner.channel_layout(),
                );
                new_frame.clone_from(&frame.inner);
                new_frame
            };

            if let Some(ref mut pressure) = self.audio_channel_pressure {
                pressure.on_send();
            }

            match audio_tx.try_send(Some(AudioFrameMessage::Frame(owned_frame, timestamp))) {
                Ok(()) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    if let Some(ref pressure) = self.audio_channel_pressure {
                        pressure.on_send_failed();
                    }
                    trace!("Camera MP4 audio encoder buffer full, dropping frame");
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    if let Some(ref pressure) = self.audio_channel_pressure {
                        pressure.on_send_failed();
                    }
                    trace!("Camera MP4 audio encoder channel disconnected");
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn full_camera_queue_retries_resume_and_never_blocks_stop() {
        let dir = tempfile::tempdir().unwrap();
        let info = VideoInfo::from_raw_ffmpeg(ffmpeg::format::Pixel::UYVY422, 1920, 1080, 30);
        let mut muxer = AVFoundationCameraMuxer::setup(
            Default::default(),
            dir.path().join("full.mp4"),
            Some(info),
            None,
            Arc::new(AtomicBool::new(false)),
            &mut TaskPool::default(),
        )
        .await
        .unwrap();
        let (tx, rx) = sync_channel(1);
        tx.send(Some(CameraFrameMessage::Pause)).unwrap();
        muxer.state.as_mut().unwrap().video_tx = tx;
        muxer.was_paused = true;
        let frame = NativeCameraFrame {
            sample_buf: camera_sample(1280, 720, cidre::cv::PixelFormat::_32_BGRA, 0),
            timestamp: Timestamp::Instant(std::time::Instant::now()),
        };
        muxer
            .send_video_frame(frame.clone(), Duration::ZERO)
            .unwrap();
        assert!(
            muxer.was_paused,
            "a full queue must not lose the resume command"
        );
        assert!(matches!(rx.try_recv(), Ok(Some(CameraFrameMessage::Pause))));
        muxer
            .send_video_frame(frame, Duration::from_millis(33))
            .unwrap();
        assert!(!muxer.was_paused);
        // Resume now fills the queue. Stop must still be able to return.
        let (done, stopped) = sync_channel(1);
        let worker = std::thread::spawn(move || {
            muxer.stop();
            let _ = muxer.finish(Duration::ZERO);
            done.send(()).unwrap();
        });
        let result = stopped.recv_timeout(Duration::from_secs(2));
        drop(rx);
        worker.join().unwrap();
        result.expect("stop and finish must not wait for queue space");
    }

    #[tokio::test]
    async fn camera_keeps_frames_when_resolution_changes() {
        check_camera_frames(5..25).await;
    }

    #[tokio::test]
    async fn camera_writes_when_every_frame_is_smaller_than_announced() {
        check_camera_frames(0..30).await;
    }

    fn camera_sample(
        width: usize,
        height: usize,
        format: cidre::cv::PixelFormat,
        index: i64,
    ) -> arc::R<cidre::cm::SampleBuf> {
        use cidre::{cm, cv};
        let buf = cv::PixelBuf::new(width, height, format, None).unwrap();
        let desc = cm::VideoFormatDesc::with_image_buf(&buf).unwrap();
        let timing = cm::SampleTimingInfo {
            duration: cm::Time::new(1, 30),
            pts: cm::Time::new(index, 30),
            dts: cm::Time::invalid(),
        };
        cm::SampleBuf::with_image_buf(&buf, true, None, std::ptr::null(), &desc, &timing).unwrap()
    }

    async fn check_camera_frames(smaller: std::ops::Range<i64>) {
        use cidre::cv;
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("camera.mp4");
        let info = VideoInfo::from_raw_ffmpeg(ffmpeg::format::Pixel::UYVY422, 1920, 1080, 30);
        let mut muxer = AVFoundationCameraMuxer::setup(
            Default::default(),
            output.clone(),
            Some(info),
            None,
            Arc::new(AtomicBool::new(false)),
            &mut TaskPool::default(),
        )
        .await
        .unwrap();

        for i in 0..30 {
            std::thread::sleep(Duration::from_millis(33));
            let (width, height) = if smaller.contains(&i) {
                (1280, 720)
            } else {
                (1920, 1080)
            };
            let format = if width == 1280 {
                cv::PixelFormat::_32_BGRA
            } else {
                cv::PixelFormat::_2VUY
            };
            let sample_buf = camera_sample(width, height, format, i);
            muxer
                .send_video_frame(
                    NativeCameraFrame {
                        sample_buf,
                        timestamp: Timestamp::Instant(std::time::Instant::now()),
                    },
                    Duration::from_secs_f64(i as f64 / 30.0),
                )
                .unwrap();
        }
        muxer.stop();
        muxer.finish(Duration::from_secs(1)).unwrap().unwrap();
        let mut input = ffmpeg::format::input(&output).unwrap();
        let packets: Vec<_> = input.packets().map(|(_, p)| p.pts().unwrap()).collect();
        assert_eq!(packets.len(), 30);
        assert!(packets.windows(2).all(|pair| pair[0] < pair[1]));
    }

    mod mp4_muxer_buffer_size {
        use super::*;

        #[test]
        fn instant_mode_buffer_is_larger_than_normal() {
            let instant = DEFAULT_MP4_MUXER_BUFFER_SIZE_INSTANT;
            let normal = DEFAULT_MP4_MUXER_BUFFER_SIZE;
            assert!(
                instant > normal,
                "Instant mode buffer ({instant}) should be larger than normal mode buffer ({normal})"
            );
        }

        #[test]
        fn instant_mode_default_is_240() {
            assert_eq!(DEFAULT_MP4_MUXER_BUFFER_SIZE_INSTANT, 240);
        }

        #[test]
        fn normal_mode_default_is_60() {
            assert_eq!(DEFAULT_MP4_MUXER_BUFFER_SIZE, 60);
        }

        #[test]
        fn env_override_takes_precedence() {
            unsafe {
                std::env::set_var("CAP_MP4_MUXER_BUFFER_SIZE", "500");
            }
            let normal = get_mp4_muxer_buffer_size(false);
            let instant = get_mp4_muxer_buffer_size(true);
            unsafe {
                std::env::remove_var("CAP_MP4_MUXER_BUFFER_SIZE");
            }
            assert_eq!(normal, 500);
            assert_eq!(instant, 500);
        }

        #[test]
        fn invalid_env_falls_back_to_defaults() {
            unsafe {
                std::env::set_var("CAP_MP4_MUXER_BUFFER_SIZE", "not_a_number");
            }
            let normal = get_mp4_muxer_buffer_size(false);
            let instant = get_mp4_muxer_buffer_size(true);
            unsafe {
                std::env::remove_var("CAP_MP4_MUXER_BUFFER_SIZE");
            }
            assert_eq!(normal, DEFAULT_MP4_MUXER_BUFFER_SIZE);
            assert_eq!(instant, DEFAULT_MP4_MUXER_BUFFER_SIZE_INSTANT);
        }
    }

    mod channel_pressure_tracker {
        use super::*;

        #[test]
        fn pressure_depth_handles_out_of_order_and_failed_sends() {
            let (mut tracker, depth) = ChannelPressureTracker::new(1);

            ChannelPressureTracker::on_recv(&depth);
            assert_eq!(depth.load(std::sync::atomic::Ordering::Relaxed), 0);

            tracker.on_send();
            assert_eq!(depth.load(std::sync::atomic::Ordering::Relaxed), 1);

            tracker.on_send_failed();
            assert_eq!(depth.load(std::sync::atomic::Ordering::Relaxed), 0);

            tracker.on_send();
            assert_eq!(depth.load(std::sync::atomic::Ordering::Relaxed), 1);

            ChannelPressureTracker::on_recv(&depth);
            assert_eq!(depth.load(std::sync::atomic::Ordering::Relaxed), 0);
        }
    }

    mod mp4_audio_finish_timeout {
        use super::*;

        #[test]
        fn instant_mode_waits_longer_for_audio_drain() {
            assert!(get_mp4_audio_finish_timeout(true) > get_mp4_audio_finish_timeout(false));
        }

        #[test]
        fn normal_mode_audio_finish_timeout_is_two_seconds() {
            assert_eq!(
                get_mp4_audio_finish_timeout(false),
                DEFAULT_MP4_AUDIO_FINISH_TIMEOUT
            );
        }

        #[test]
        fn instant_mode_audio_finish_timeout_is_eight_seconds() {
            assert_eq!(
                get_mp4_audio_finish_timeout(true),
                DEFAULT_MP4_AUDIO_FINISH_TIMEOUT_INSTANT
            );
        }
    }
}
