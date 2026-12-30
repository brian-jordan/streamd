//! Needs x264enc and h264parse (`nix develop`).

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;

use streamd::clock;
use streamd::encoder::{Encoder, H264Settings, Pushed};
use streamd::frame::FrameFormat;

#[test]
fn encodes_padded_frames_as_h264() {
    gst::init().unwrap();
    let caps = gst::Caps::builder("video/x-h264")
        .field("stream-format", "byte-stream")
        .field("alignment", "au")
        .build();
    let sink = AppSink::builder().caps(&caps).sync(false).build();
    let format = FrameFormat {
        width: 320,
        height: 240,
        stride: 384,
        frame_rate: 30,
    };
    let settings = H264Settings {
        bitrate_kbps: 500,
        keyframe_interval_s: 1,
        speed_preset: "ultrafast".into(),
    };
    let mut encoder = Encoder::new(format, &settings, sink.clone().upcast()).unwrap();

    let pixels = vec![0x80u8; format.size()];
    for _ in 0..5 {
        let pushed = encoder.push(clock::monotonic_ns(), &pixels).unwrap();
        assert_eq!(pushed, Pushed::Queued);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    encoder.check_bus().unwrap();

    let sample = sink
        .try_pull_sample(gst::ClockTime::from_seconds(5))
        .expect("no encoded frame");
    let s = sample.caps().unwrap().structure(0).unwrap().to_owned();
    assert_eq!(s.get::<i32>("width").unwrap(), 320);
    assert_eq!(s.get::<String>("profile").unwrap(), "constrained-baseline");

    // First frame: SPS (7), PPS (8), IDR (5).
    let map = sample.buffer().unwrap().map_readable().unwrap();
    let nal_types: Vec<u8> = map
        .windows(4)
        .filter(|w| w[..3] == [0, 0, 1])
        .map(|w| w[3] & 0x1f)
        .collect();
    assert!(
        [7, 8, 5].iter().all(|t| nal_types.contains(t)),
        "{nal_types:?}"
    );
    assert!(encoder.take_output().frames > 0);
}
