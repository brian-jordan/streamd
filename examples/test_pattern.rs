//! Publishes a test pattern like camerad, for running without a camera.

use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use clap::Parser;
use clover_apis::camera::v1::{FrameMetadata, PixelFormat};
use prost::Message;
use zenoh::Wait;
use zenoh::qos::CongestionControl;
use zenoh::shm::{GarbageCollect, ShmProviderBuilder};

use streamd::{FULL_FRAME_KEY, clock};

#[derive(Debug, Parser)]
struct Args {
    #[arg(long, default_value_t = 1280)]
    width: u32,
    #[arg(long, default_value_t = 720)]
    height: u32,
    /// Defaults to the width.
    #[arg(long)]
    stride: Option<u32>,
    #[arg(long, default_value_t = 30)]
    frame_rate: u32,
    #[arg(long)]
    namespace: Option<String>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let (width, height) = (args.width as usize, args.height as usize);
    let stride = args.stride.unwrap_or(args.width) as usize;
    let size = stride * height * 3 / 2;

    let mut config = zenoh::Config::default();
    if let Some(namespace) = &args.namespace {
        config
            .insert_json5("namespace", &format!("{namespace:?}"))
            .map_err(|e| anyhow!("{e}"))?;
    }
    let session = zenoh::open(config).wait().map_err(|e| anyhow!("{e}"))?;
    let provider = ShmProviderBuilder::default_backend(size * 8)
        .wait()
        .map_err(|e| anyhow!("{e}"))?;
    let publisher = session
        .declare_publisher(FULL_FRAME_KEY)
        .congestion_control(CongestionControl::Drop)
        .wait()
        .map_err(|e| anyhow!("{e}"))?;
    let session_id: u64 = rand::random();
    println!("publishing {width}x{height} (stride {stride}) on {FULL_FRAME_KEY}");

    let period = Duration::from_secs(1) / args.frame_rate.max(1);
    let start = Instant::now();
    for sequence in 0u64.. {
        let Ok(mut buf) = provider.alloc(size).with_policy::<GarbageCollect>().wait() else {
            println!("pool full, skipping frame {sequence}");
            thread::sleep(period);
            continue;
        };
        let capture_time_ns = clock::monotonic_ns();
        draw(&mut buf[..size], width, height, stride, sequence as usize);
        let metadata = FrameMetadata {
            session_id,
            sequence,
            width: args.width,
            height: args.height,
            format: PixelFormat::Nv12 as i32,
            stride: stride as u32,
            capture_time_ns,
            publish_time_ns: clock::monotonic_ns(),
            publish_wall_time_ns: clock::realtime_ns(),
            frame_rate: args.frame_rate,
        };
        publisher
            .put(buf)
            .attachment(metadata.encode_to_vec())
            .wait()
            .map_err(|e| anyhow!("{e}"))?;
        let next = start + period * (sequence as u32 + 1);
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    Ok(())
}

fn draw(frame: &mut [u8], width: usize, height: usize, stride: usize, t: usize) {
    let (y_plane, uv_plane) = frame.split_at_mut(stride * height);
    for row in 0..height {
        let line = &mut y_plane[row * stride..row * stride + width];
        for (col, px) in line.iter_mut().enumerate() {
            *px = ((col + row + t * 4) % 256) as u8;
        }
    }
    for row in 0..height / 2 {
        let line = &mut uv_plane[row * stride..row * stride + width];
        for (i, pair) in line.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            pair[0] = (i * 256 / (width / 2)) as u8;
            pair[1] = (row * 256 / (height / 2)) as u8;
        }
    }
}
