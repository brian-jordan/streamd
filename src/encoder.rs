//! H.264 encoding on the CPU: appsrc ! x264enc ! h264parse ! sink.

use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppLeakyType, AppSrc};
use gstreamer_video::{VideoCapsBuilder, VideoFormat, VideoInfo};
use tracing::debug;

use crate::clock;
use crate::frame::{FrameFormat, PlaneLayout};

/// Frames queued for the encoder; older ones are dropped.
const QUEUED_FRAMES: u64 = 2;

#[derive(Clone, Debug)]
pub struct H264Settings {
    pub bitrate_kbps: u32,
    pub keyframe_interval_s: u32,
    pub speed_preset: String,
}

/// TCP, so a MediaMTX restart surfaces as a pipeline error.
pub fn rtsp_sink(url: &str) -> Result<gst::Element> {
    gst::init().context("initializing GStreamer")?;
    let sink = gst::ElementFactory::make("rtspclientsink")
        .property("location", url)
        .build()
        .context("creating rtspclientsink (is gst-rtsp-server installed?)")?;
    sink.set_property_from_str("protocols", "tcp");
    Ok(sink)
}

pub struct Encoder {
    pipeline: gst::Pipeline,
    appsrc: AppSrc,
    pool: gst::BufferPool,
    format: FrameFormat,
    planes: [PlaneLayout; 2],
    /// First frame's (capture time, PTS).
    anchor: Arc<OnceLock<(u64, gst::ClockTime)>>,
    last_pts: Option<gst::ClockTime>,
    output: Arc<Mutex<Output>>,
}

/// Frames out of x264. Latency is from capture to x264 output.
#[derive(Clone, Copy, Debug, Default)]
pub struct Output {
    pub frames: u64,
    pub total_latency_ns: u64,
    pub max_latency_ns: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Pushed {
    Queued,
    /// Out of order.
    Stale,
}

impl Encoder {
    pub fn new(format: FrameFormat, settings: &H264Settings, sink: gst::Element) -> Result<Self> {
        gst::init().context("initializing GStreamer")?;

        let FrameFormat {
            width,
            height,
            frame_rate,
            ..
        } = format;
        let H264Settings {
            bitrate_kbps,
            keyframe_interval_s,
            ref speed_preset,
        } = *settings;
        let keyframe_interval = frame_rate.saturating_mul(keyframe_interval_s).max(1);

        debug!(
            "pipeline: gst-launch-1.0 videotestsrc is-live=true \
             ! 'video/x-raw,format=NV12,width={width},height={height},framerate={frame_rate}/1' \
             ! x264enc tune=zerolatency speed-preset={speed_preset} bitrate={bitrate_kbps} \
             key-int-max={keyframe_interval} bframes=0 \
             ! 'video/x-h264,profile=constrained-baseline' ! h264parse config-interval=-1 \
             ! rtspclientsink protocols=tcp location=<url>"
        );

        let raw_caps = VideoCapsBuilder::new()
            .format(VideoFormat::Nv12)
            .width(to_i32(width)?)
            .height(to_i32(height)?)
            .framerate(gst::Fraction::new(to_i32(frame_rate)?, 1))
            .build();
        let info = VideoInfo::from_caps(&raw_caps).context("describing NV12 frames")?;
        let planes = [0, 1].map(|i| PlaneLayout {
            offset: info.offset()[i],
            stride: info.stride()[i] as usize,
        });

        let appsrc = AppSrc::builder()
            .caps(&raw_caps)
            .format(gst::Format::Time)
            .is_live(true)
            .max_buffers(QUEUED_FRAMES)
            .leaky_type(AppLeakyType::Downstream)
            .block(false)
            .build();

        let make = |factory: &str| {
            gst::ElementFactory::make(factory)
                .build()
                .with_context(|| format!("creating {factory}"))
        };
        let encoder = make("x264enc")?;
        encoder.set_property_from_str("tune", "zerolatency");
        encoder.set_property_from_str("speed-preset", speed_preset);
        encoder.set_property("bitrate", bitrate_kbps);
        encoder.set_property("key-int-max", keyframe_interval);
        encoder.set_property("bframes", 0u32);
        // MediaMTX passes this H.264 through to WebRTC viewers, and browsers only
        // guarantee constrained baseline.
        let h264_caps = gst::Caps::builder("video/x-h264")
            .field("profile", "constrained-baseline")
            .build();
        let parse = make("h264parse")?;
        // SPS/PPS on every keyframe, so viewers can join mid-stream.
        parse.set_property("config-interval", -1i32);

        let pipeline = gst::Pipeline::new();
        pipeline.add_many([appsrc.upcast_ref(), &encoder, &parse, &sink])?;
        appsrc.link(&encoder).context("linking appsrc to x264enc")?;
        encoder
            .link_filtered(&parse, &h264_caps)
            .context("x264enc cannot produce constrained-baseline H.264")?;
        parse.link(&sink).context("linking h264parse to the sink")?;

        let anchor = Arc::new(OnceLock::<(u64, gst::ClockTime)>::new());
        let output = Arc::new(Mutex::new(Output::default()));
        {
            let (anchor, output) = (anchor.clone(), output.clone());
            encoder
                .static_pad("src")
                .context("x264enc has no src pad")?
                .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                    // x264enc may offset PTS, so compare running times.
                    let running_time = info.buffer().and_then(|b| b.pts()).and_then(|pts| {
                        pad.sticky_event::<gst::event::Segment>(0)?
                            .segment()
                            .downcast_ref::<gst::ClockTime>()?
                            .to_running_time(pts)
                    });
                    if let (Some(pts), Some(&(first_capture_ns, first_pts))) =
                        (running_time, anchor.get())
                    {
                        let capture_ns =
                            first_capture_ns + pts.saturating_sub(first_pts).nseconds();
                        let latency_ns = clock::monotonic_ns().saturating_sub(capture_ns);
                        let mut output = output.lock().unwrap();
                        output.frames += 1;
                        output.total_latency_ns += latency_ns;
                        output.max_latency_ns = output.max_latency_ns.max(latency_ns);
                    }
                    gst::PadProbeReturn::Ok
                });
        }

        let pool = gst::BufferPool::new();
        let mut config = pool.config();
        config.set_params(Some(&raw_caps), info.size() as u32, QUEUED_FRAMES as u32, 0);
        pool.set_config(config)
            .context("configuring the frame buffer pool")?;
        pool.set_active(true)
            .context("activating the frame buffer pool")?;

        let encoder = Self {
            pipeline,
            appsrc,
            pool,
            format,
            planes,
            anchor,
            last_pts: None,
            output,
        };
        encoder.start()?;
        Ok(encoder)
    }

    /// Doesn't wait: a live pipeline finishes starting on the first frame.
    fn start(&self) -> Result<()> {
        let starting = self
            .pipeline
            .set_state(gst::State::Playing)
            .context("starting the encoder pipeline");
        self.check_bus()?;
        starting?;
        Ok(())
    }

    pub fn format(&self) -> FrameFormat {
        self.format
    }

    /// Copies `pixels`, which may be released on return.
    pub fn push(&mut self, capture_time_ns: u64, pixels: &[u8]) -> Result<Pushed> {
        let Some(pts) = self.pts(capture_time_ns) else {
            return Ok(Pushed::Stale);
        };
        if self.last_pts.is_some_and(|last| pts <= last) {
            return Ok(Pushed::Stale);
        }

        let mut buffer = self
            .pool
            .acquire_buffer(None)
            .map_err(|e| anyhow!("getting a frame buffer: {e:?}"))?;
        {
            let buffer = buffer.make_mut();
            buffer.set_pts(pts);
            let mut map = buffer
                .map_writable()
                .map_err(|_| anyhow!("mapping a frame buffer"))?;
            self.format.copy_to(pixels, &mut map, self.planes)?;
        }
        self.appsrc
            .push_buffer(buffer)
            .map_err(|e| anyhow!("queuing frame for the encoder: {e:?}"))?;
        self.last_pts = Some(pts);
        Ok(Pushed::Queued)
    }

    /// The first frame gets the current running time; later ones are offset by
    /// capture time. GStreamer's clock isn't CLOCK_MONOTONIC on every platform.
    fn pts(&mut self, capture_time_ns: u64) -> Option<gst::ClockTime> {
        let &(first_capture_ns, first_pts) = match self.anchor.get() {
            Some(anchor) => anchor,
            None => {
                let now = self.pipeline.current_running_time()?;
                self.anchor.get_or_init(|| (capture_time_ns, now))
            }
        };
        let since_first = capture_time_ns.checked_sub(first_capture_ns)?;
        Some(first_pts + gst::ClockTime::from_nseconds(since_first))
    }

    /// Output since the last call.
    pub fn take_output(&self) -> Output {
        std::mem::take(&mut *self.output.lock().unwrap())
    }

    pub fn check_bus(&self) -> Result<()> {
        let Some(bus) = self.pipeline.bus() else {
            return Ok(());
        };
        while let Some(message) =
            bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])
        {
            match message.view() {
                gst::MessageView::Error(err) => bail!(
                    "encoder pipeline error from {}: {} ({})",
                    err.src().map(|s| s.path_string()).unwrap_or_default(),
                    err.error(),
                    err.debug().unwrap_or_default()
                ),
                gst::MessageView::Eos(_) => bail!("encoder pipeline ended"),
                _ => {}
            }
        }
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
        let _ = self.pool.set_active(false);
    }
}

fn to_i32(value: u32) -> Result<i32> {
    i32::try_from(value).with_context(|| format!("{value} is too large"))
}
