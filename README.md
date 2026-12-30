# streamd

Subscribes to camerad's NV12 frames on Zenoh (`camera/frame/full`), encodes
H.264 with x264, and pushes the stream to MediaMTX over RTSP. Reconnects with
backoff if MediaMTX restarts.

## Options

Each flag can also be set by its environment variable.

| Flag | Environment | Default |
|---|---|---|
| `--namespace` | `STREAMD_NAMESPACE` | none |
| `--key` | `STREAMD_KEY` | `camera/frame/full` |
| `--rtsp-url` | `STREAMD_RTSP_URL` | `rtsp://127.0.0.1:8554/camera` |
| `--bitrate` (kbit/s) | `STREAMD_BITRATE` | `4000` |

## Building

```sh
cargo fetch   # outside nix develop on macOS, which breaks git
nix develop
cargo test
cargo run --release
```

## Without a camera

```sh
mediamtx &
cargo run --release --example test_pattern -- --width 1640 --height 1232 &
cargo run --release
open -a VLC rtsp://127.0.0.1:8554/camera
```
