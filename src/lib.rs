//! streamd: camera frames from Zenoh, encoded as H.264, pushed to MediaMTX.

pub mod clock;
pub mod encoder;
pub mod frame;
pub mod zenoh_config;

pub const FULL_FRAME_KEY: &str = "camera/frame/full";
