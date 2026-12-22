//! Stitching a camera's live frames into a panorama.

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use protocol::{Side, rig};
use turbojpeg::{Compressor, Subsamp, YuvImage};

use crate::geometry::StitchConfig;
use crate::gpu::{Gpu, Output, OverlayImage, Stitcher, YuvPlanes};
use crate::overlay::PlacedImage;

/// Frame rate sent to stream servers: the cameras'. Frames missing are
/// filled in with the one before.
pub const FPS: u32 = rig::FPS;
/// Of the stitched panoramas, which are compressed again to be restreamed.
const JPEG_QUALITY: i32 = 90;

pub struct LiveStitcher {
    stitcher: Stitcher,
    preview_size: (u32, u32),
    compressor: Compressor,
    /// The overlay drawn now, so it's only uploaded when it changes.
    overlay: Option<Arc<PlacedImage>>,
}

impl LiveStitcher {
    /// Stitches `preview_size` previews into `size` panoramas.
    pub fn new(config: &StitchConfig, preview_size: (u32, u32), size: (u32, u32)) -> Result<Self> {
        let stitcher = Stitcher::new(&Gpu::shared()?, preview_size, size, Output::Jpeg, config)?;
        let mut compressor = Compressor::new()?;
        compressor.set_quality(JPEG_QUALITY)?;
        compressor.set_subsamp(Subsamp::Sub2x2)?;
        Ok(LiveStitcher {
            stitcher,
            preview_size,
            compressor,
            overlay: None,
        })
    }

    pub fn configure(&mut self, config: &StitchConfig) -> Result<()> {
        self.stitcher.configure(config)
    }

    pub fn preview_size(&self) -> (u32, u32) {
        self.preview_size
    }

    pub fn output_size(&self) -> (u32, u32) {
        self.stitcher.output_size()
    }

    /// Stitches a pair of previews into a JPEG with `overlay` drawn on top.
    pub fn stitch(
        &mut self,
        frame: &StereoYuv,
        overlay: Option<&Arc<PlacedImage>>,
    ) -> Result<Bytes> {
        ensure!(
            frame.preview_size() == self.preview_size,
            "the previews are {:?}, not the {:?} being stitched",
            frame.preview_size(),
            self.preview_size
        );
        let unchanged = match (overlay, &self.overlay) {
            (Some(new), Some(current)) => Arc::ptr_eq(new, current),
            (None, None) => true,
            _ => false,
        };
        if !unchanged {
            self.overlay = overlay.cloned();
            self.stitcher
                .set_overlay(overlay.map(|overlay| OverlayImage {
                    image: &overlay.image,
                    position: overlay.position,
                }));
        }
        let (width, height) = self.stitcher.output_size();
        let stitched = self.stitcher.stitch(frame.planes())?;
        let jpeg = self
            .compressor
            .compress_yuv_to_vec(YuvImage {
                pixels: stitched,
                width: width as usize,
                align: 1,
                height: height as usize,
                subsamp: Subsamp::Sub2x2,
            })
            .context("compressing the panorama")?;
        Ok(jpeg.into())
    }
}

/// A pair of full-range YUV420P frames, the left one stacked on top of the
/// right one. That makes it one ordinary [`StereoYuv::stacked_size`]
/// YUV420P frame for ffmpeg, while each camera's planes are still
/// contiguous.
pub struct StereoYuv {
    preview_size: (u32, u32),
    data: Vec<u8>,
}

impl StereoYuv {
    pub fn new(preview_size: (u32, u32)) -> Self {
        let luma = (preview_size.0 * preview_size.1) as usize;
        StereoYuv { preview_size, data: vec![0; luma * 3] }
    }

    pub fn preview_size(&self) -> (u32, u32) {
        self.preview_size
    }

    pub fn stacked_size(&self) -> (u32, u32) {
        (self.preview_size.0, self.preview_size.1 * 2)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Luma bytes of one camera.
    fn luma(&self) -> usize {
        (self.preview_size.0 * self.preview_size.1) as usize
    }

    /// Each camera's Y, U and V planes, indexed by [`Side::index`], to
    /// write.
    pub fn planes_mut(&mut self) -> [[&mut [u8]; 3]; 2] {
        let luma = self.luma();
        let (y, chroma) = self.data.split_at_mut(luma * 2);
        let (u, v) = chroma.split_at_mut(luma / 2);
        let (left_y, right_y) = y.split_at_mut(luma);
        let (left_u, right_u) = u.split_at_mut(luma / 4);
        let (left_v, right_v) = v.split_at_mut(luma / 4);
        [[left_y, left_u, left_v], [right_y, right_u, right_v]]
    }

    /// Each camera's planes.
    pub fn planes(&self) -> [YuvPlanes<'_>; 2] {
        let luma = self.luma();
        Side::BOTH.map(|side| {
            let [y, u, v] = [0, 1, 2].map(|plane| {
                let length = if plane == 0 { luma } else { luma / 4 };
                let start = plane_start(luma, plane) + side.index() * length;
                &self.data[start..start + length]
            });
            YuvPlanes { y, u, v }
        })
    }
}

/// Offset of the stacked frame's Y, U or V plane, for previews with `luma`
/// bytes of luma each.
fn plane_start(luma: usize, plane: usize) -> usize {
    [0, luma * 2, luma * 5 / 2][plane]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_cameras_planes_are_stacked_left_over_right() {
        let size = (64, 36);
        let luma = 64 * 36;
        let mut frame = StereoYuv::new(size);
        assert_eq!(frame.stacked_size(), (64, 72));
        for (side, planes) in frame.planes_mut().into_iter().enumerate() {
            for (plane, samples) in planes.into_iter().enumerate() {
                samples.fill((10 * side + plane) as u8);
            }
        }
        let bytes = frame.bytes();
        assert_eq!(bytes.len(), luma * 3);
        let runs = [(0, luma), (10, luma), (1, luma / 4), (11, luma / 4), (2, luma / 4), (12, luma / 4)];
        let mut at = 0;
        for (value, length) in runs {
            assert!(bytes[at..at + length].iter().all(|&byte| byte == value));
            at += length;
        }
        for (side, planes) in frame.planes().into_iter().enumerate() {
            assert_eq!((planes.y[0], planes.u[0], planes.v[0]), (10 * side as u8, 10 * side as u8 + 1, 10 * side as u8 + 2));
        }
    }
}
