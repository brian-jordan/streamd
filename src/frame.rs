//! Frames from camerad: NV12 pixels with a `FrameMetadata` attachment.

use anyhow::{Context, Result, bail, ensure};
use clover_apis::camera::v1::{FrameMetadata, PixelFormat};
use prost::Message;
use zenoh::sample::Sample;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameFormat {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub frame_rate: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct PlaneLayout {
    pub offset: usize,
    pub stride: usize,
}

impl FrameFormat {
    pub fn from_metadata(metadata: &FrameMetadata) -> Result<Self> {
        let format = metadata.format();
        if format != PixelFormat::Nv12 {
            bail!("frames are {format:?}, streamd only encodes NV12");
        }
        let FrameMetadata {
            width,
            height,
            stride,
            frame_rate,
            ..
        } = *metadata;
        ensure!(
            width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0,
            "NV12 needs a positive, even width and height, got {width}x{height}"
        );
        ensure!(
            stride >= width,
            "stride {stride} is less than the width {width}"
        );
        ensure!(frame_rate > 0, "frame_rate is unset");
        Ok(Self {
            width,
            height,
            stride,
            frame_rate,
        })
    }

    pub fn size(&self) -> usize {
        let (stride, height) = (self.stride as usize, self.height as usize);
        stride * height + stride * (height / 2)
    }

    pub fn copy_to(&self, src: &[u8], dst: &mut [u8], planes: [PlaneLayout; 2]) -> Result<()> {
        ensure!(
            src.len() >= self.size(),
            "frame is {} bytes, a {}x{} NV12 frame with stride {} needs {}",
            src.len(),
            self.width,
            self.height,
            self.stride,
            self.size()
        );
        let stride = self.stride as usize;
        let (height, row_bytes) = (self.height as usize, self.width as usize);
        let (y, uv) = src[..self.size()].split_at(stride * height);
        copy_plane(y, stride, height, row_bytes, dst, planes[0])?;
        copy_plane(uv, stride, height / 2, row_bytes, dst, planes[1])
    }
}

fn copy_plane(
    src: &[u8],
    src_stride: usize,
    rows: usize,
    row_bytes: usize,
    dst: &mut [u8],
    to: PlaneLayout,
) -> Result<()> {
    ensure!(
        to.stride >= row_bytes,
        "destination stride {} is less than a row of {row_bytes} bytes",
        to.stride
    );
    let needed = to.offset + to.stride * (rows - 1) + row_bytes;
    ensure!(
        dst.len() >= needed,
        "destination is {} bytes, needs {needed}",
        dst.len()
    );
    let dst = &mut dst[to.offset..];
    if src_stride == to.stride {
        let len = src_stride * (rows - 1) + row_bytes;
        dst[..len].copy_from_slice(&src[..len]);
    } else {
        for row in 0..rows {
            let (s, d) = (row * src_stride, row * to.stride);
            dst[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
        }
    }
    Ok(())
}

pub fn metadata(sample: &Sample) -> Result<FrameMetadata> {
    let attachment = sample
        .attachment()
        .context("frame has no FrameMetadata attachment")?;
    FrameMetadata::decode(attachment.to_bytes().as_ref()).context("decoding FrameMetadata")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_padded_rows() {
        let format = FrameFormat {
            width: 4,
            height: 2,
            stride: 8,
            frame_rate: 30,
        };
        let src = [
            1, 2, 3, 4, 0xEE, 0xEE, 0xEE, 0xEE, //
            5, 6, 7, 8, 0xEE, 0xEE, 0xEE, 0xEE, //
            9, 10, 11, 12, 0xEE, 0xEE, 0xEE, 0xEE,
        ];
        let plane = |offset, stride| PlaneLayout { offset, stride };

        let mut packed = [0; 12];
        format
            .copy_to(&src, &mut packed, [plane(0, 4), plane(8, 4)])
            .unwrap();
        assert_eq!(packed, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);

        let mut same = [0; 24];
        format
            .copy_to(&src, &mut same, [plane(0, 8), plane(16, 8)])
            .unwrap();
        assert_eq!(same[..4], [1, 2, 3, 4]);
        assert_eq!(same[8..12], [5, 6, 7, 8]);
        assert_eq!(same[16..20], [9, 10, 11, 12]);
    }
}
