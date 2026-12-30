use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use tracing::{info, warn};
use zenoh::Wait;
use zenoh::handlers::RingChannel;

use streamd::FULL_FRAME_KEY;
use streamd::encoder::{Encoder, H264Settings, Output, Pushed, rtsp_sink};
use streamd::frame::{self, FrameFormat};

const FRAME_TIMEOUT: Duration = Duration::from_secs(1);

/// Seconds between keyframes.
const KEYFRAME_INTERVAL: u32 = 2;

/// Slower x264 presets improve quality at the cost of CPU.
const SPEED_PRESET: &str = "ultrafast";

/// Reconnect backoff.
const MIN_RETRY: Duration = Duration::from_millis(500);
const MAX_RETRY: Duration = Duration::from_secs(10);

/// Error-free run time that resets the backoff.
const HEALTHY_AFTER: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Encodes camera frames from Zenoh as H.264 and pushes them to MediaMTX"
)]
struct Args {
    /// Zenoh namespace.
    #[arg(long, env = "STREAMD_NAMESPACE")]
    namespace: Option<String>,

    /// Key carrying NV12 frames with FrameMetadata.
    #[arg(long, env = "STREAMD_KEY", default_value = FULL_FRAME_KEY)]
    key: String,

    /// MediaMTX URL to publish to.
    #[arg(
        long,
        env = "STREAMD_RTSP_URL",
        default_value = "rtsp://127.0.0.1:8554/camera"
    )]
    rtsp_url: String,

    /// Bitrate in kbit/s.
    #[arg(long, env = "STREAMD_BITRATE", default_value_t = 4000)]
    bitrate: u32,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();

    let running = Arc::new(AtomicBool::new(true));
    {
        let running = running.clone();
        ctrlc::set_handler(move || running.store(false, Ordering::Relaxed))
            .context("installing signal handler")?;
    }

    let mut stream = Stream::new(
        args.rtsp_url.clone(),
        H264Settings {
            bitrate_kbps: args.bitrate,
            keyframe_interval_s: KEYFRAME_INTERVAL,
            speed_preset: SPEED_PRESET.into(),
        },
    );

    let mut config = zenoh::Config::default();
    if let Some(namespace) = &args.namespace {
        config
            .insert_json5("namespace", &format!("{namespace:?}"))
            .map_err(|e| anyhow!("setting Zenoh namespace {namespace:?}: {e}"))?;
    }
    let session = zenoh::open(config)
        .wait()
        .map_err(|e| anyhow!("opening Zenoh session: {e}"))?;
    // Newest frame only.
    let subscriber = session
        .declare_subscriber(args.key.clone())
        .with(RingChannel::new(1))
        .wait()
        .map_err(|e| anyhow!("subscribing to {}: {e}", args.key))?;
    info!(
        key = args.key,
        namespace = args.namespace.as_deref().unwrap_or(""),
        rtsp_url = args.rtsp_url,
        bitrate_kbps = args.bitrate,
        "subscribed"
    );

    let mut stats = Stats::new();
    let mut bad_frame = Warnings::default();
    while running.load(Ordering::Relaxed) {
        let sample = match subscriber.recv_timeout(FRAME_TIMEOUT) {
            Ok(Some(sample)) => sample,
            Ok(None) => {
                warn!(timeout = ?FRAME_TIMEOUT, key = args.key, "no frame from camerad");
                stream.check();
                continue;
            }
            Err(e) => return Err(anyhow!("receiving frames: {e}")),
        };
        if stats.due() {
            stats.log(stream.take_output());
        }

        let checked = frame::metadata(&sample).and_then(|metadata| {
            let format = FrameFormat::from_metadata(&metadata)?;
            Ok((metadata, format))
        });
        let (metadata, format) = match checked {
            Ok(checked) => checked,
            Err(e) => {
                drop(sample);
                stats.invalid += 1;
                bad_frame.warn(format!("{e:#}"));
                continue;
            }
        };
        stats.add_sequence(metadata.session_id, metadata.sequence);

        if !stream.is_ready(format) {
            // Release the frame before the slow encoder start.
            drop(sample);
            stats.not_streaming += 1;
            stream.connect(format);
            continue;
        }
        let pushed = stream.push(metadata.capture_time_ns, &sample.payload().to_bytes());
        drop(sample);
        match pushed {
            Some(Pushed::Queued) => stats.queued += 1,
            Some(Pushed::Stale) => stats.stale += 1,
            None => stats.not_streaming += 1,
        }
        stream.check();
    }

    info!("shutting down");
    drop(stream);
    drop(subscriber);
    session
        .close()
        .wait()
        .map_err(|e| anyhow!("closing Zenoh session: {e}"))?;
    Ok(())
}

/// The stream to MediaMTX, rebuilt with backoff when it fails.
struct Stream {
    url: String,
    settings: H264Settings,
    encoder: Option<Encoder>,
    /// Set until the encoder has run for `HEALTHY_AFTER`.
    started: Option<Instant>,
    retry_at: Instant,
    retry_wait: Duration,
}

impl Stream {
    fn new(url: String, settings: H264Settings) -> Self {
        Self {
            url,
            settings,
            encoder: None,
            started: None,
            retry_at: Instant::now(),
            retry_wait: MIN_RETRY,
        }
    }

    /// Stops the encoder if the format changed.
    fn is_ready(&mut self, format: FrameFormat) -> bool {
        match &self.encoder {
            Some(encoder) if encoder.format() == format => true,
            Some(encoder) => {
                info!(
                    old = ?encoder.format(),
                    new = ?format,
                    "frame format changed, restarting the stream"
                );
                self.encoder = None;
                self.started = None;
                false
            }
            None => false,
        }
    }

    fn connect(&mut self, format: FrameFormat) {
        if self.encoder.is_some() || Instant::now() < self.retry_at {
            return;
        }
        info!(
            url = self.url,
            width = format.width,
            height = format.height,
            stride = format.stride,
            frame_rate = format.frame_rate,
            "connecting to MediaMTX"
        );
        let started =
            rtsp_sink(&self.url).and_then(|sink| Encoder::new(format, &self.settings, sink));
        match started {
            Ok(encoder) => {
                self.encoder = Some(encoder);
                self.started = Some(Instant::now());
            }
            Err(e) => self.fail(e),
        }
    }

    /// None if the stream failed.
    fn push(&mut self, capture_time_ns: u64, pixels: &[u8]) -> Option<Pushed> {
        let encoder = self.encoder.as_mut()?;
        match encoder.push(capture_time_ns, pixels) {
            Ok(pushed) => Some(pushed),
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    fn take_output(&self) -> Output {
        self.encoder
            .as_ref()
            .map(Encoder::take_output)
            .unwrap_or_default()
    }

    fn check(&mut self) {
        let Some(encoder) = &self.encoder else {
            return;
        };
        if let Err(e) = encoder.check_bus() {
            self.fail(e);
            return;
        }
        if self.started.is_some_and(|t| t.elapsed() >= HEALTHY_AFTER) {
            info!(url = self.url, "streaming to MediaMTX");
            self.started = None;
            self.retry_wait = MIN_RETRY;
        }
    }

    fn fail(&mut self, error: anyhow::Error) {
        warn!(
            error = format!("{error:#}"),
            url = self.url,
            retry_in = ?self.retry_wait,
            "stream to MediaMTX failed"
        );
        self.encoder = None;
        self.started = None;
        self.retry_at = Instant::now() + self.retry_wait;
        self.retry_wait = (self.retry_wait * 2).min(MAX_RETRY);
    }
}

/// Logs a warning only when it changes.
#[derive(Default)]
struct Warnings {
    last: Option<String>,
}

impl Warnings {
    fn warn(&mut self, message: String) {
        if self.last.as_ref() != Some(&message) {
            warn!(error = message, "skipping frame");
            self.last = Some(message);
        }
    }
}

struct Stats {
    since: Instant,
    /// Handed to the encoder.
    queued: u64,
    /// Gaps in `sequence`.
    missed: u64,
    not_streaming: u64,
    stale: u64,
    invalid: u64,
    last: Option<(u64, u64)>,
}

impl Stats {
    const INTERVAL: Duration = Duration::from_secs(5);

    fn new() -> Self {
        Self {
            since: Instant::now(),
            queued: 0,
            missed: 0,
            not_streaming: 0,
            stale: 0,
            invalid: 0,
            last: None,
        }
    }

    fn add_sequence(&mut self, session_id: u64, sequence: u64) {
        match self.last {
            Some((last_session, last_sequence)) if last_session == session_id => {
                self.missed += sequence.saturating_sub(last_sequence + 1);
            }
            _ => info!(session_id = format!("{session_id:016x}"), "camerad session"),
        }
        self.last = Some((session_id, sequence));
    }

    fn due(&self) -> bool {
        self.since.elapsed() >= Self::INTERVAL
    }

    /// `fps` and latency are from x264's output, so they fall if it can't keep up.
    fn log(&mut self, output: Output) {
        let elapsed = self.since.elapsed().as_secs_f64();
        info!(
            fps = format!("{:.1}", output.frames as f64 / elapsed),
            encoded = output.frames,
            queued = self.queued,
            missed = self.missed,
            not_streaming = self.not_streaming,
            stale = self.stale,
            invalid = self.invalid,
            mean_latency_ms = format!("{:.1}", ms(output.total_latency_ns / output.frames.max(1))),
            max_latency_ms = format!("{:.1}", ms(output.max_latency_ns)),
            "frames"
        );
        *self = Self {
            last: self.last,
            ..Self::new()
        };
    }
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}
