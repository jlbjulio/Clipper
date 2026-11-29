//! Turns each captured BGRA frame into NV12 at the recording's fixed size, on the GPU. A window
//! that is resized or a game that changes the display mode is scaled into the same picture
//! (black bars where the shapes differ), so the encoder keeps running and the clip never
//! splits. Every encoder gets the same BT.709 limited-range conversion.
//!
//! The copy happens inside the capture callback: Windows reuses the frame's texture as soon as
//! the callback returns, so the encoder thread works from one of these owned textures.

use std::mem::ManuallyDrop;
use std::sync::Arc;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_RATIONAL,
};
use windows::core::Interface;

use crate::capture::{Gpu, bgra_texture, copy_picture, nv12_texture, read_back, staging_copy};
use crate::config::Codec;

/// Converted frames waiting for, or being read by, the encoder thread. A capture that finds all
/// of them busy drops its frame instead of waiting.
pub const SLOTS: usize = 3;

/// The largest picture every encoder of `codec` takes: H.264 level 5.1 is 4096 wide on most
/// GPUs, HEVC and AV1 encoders go to 8K.
fn max_size(codec: Codec) -> (u32, u32) {
    match codec {
        Codec::H264 => (4096, 2304),
        Codec::Hevc | Codec::Av1 => (8192, 4320),
    }
}

/// The recording size for a source of `size`: the same, made even and shrunk (shape kept) to
/// what `codec`'s encoders accept, so a 5120x1440 monitor still records in H.264.
pub fn canvas(size: (u32, u32), codec: Codec) -> (u32, u32) {
    let size = (size.0.max(2) & !1, size.1.max(2) & !1);
    let max = max_size(codec);
    if size.0 <= max.0 && size.1 <= max.1 {
        return size;
    }
    let r = fit(size, max);
    ((r.right - r.left) as u32, (r.bottom - r.top) as u32)
}

/// Where a `src` picture goes inside `dst`: as large as fits with its shape kept, centered, on
/// even coordinates as 4:2:0 needs.
pub fn fit(src: (u32, u32), dst: (u32, u32)) -> RECT {
    let (sw, sh, dw, dh) = (src.0 as u64, src.1 as u64, dst.0 as u64, dst.1 as u64);
    let (w, h) = if sw * dh > sh * dw {
        (dw, ((sh * dw / sw) & !1).max(2))
    } else {
        (((sw * dh / sh) & !1).max(2), dh)
    };
    let (x, y) = (((dw - w) / 2) & !1, ((dh - h) / 2) & !1);
    RECT {
        left: x as i32,
        top: y as i32,
        right: (x + w) as i32,
        bottom: (y + h) as i32,
    }
}

/// A video processor set up for one input texture size.
struct Processor {
    input: (u32, u32),
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    outputs: Vec<ID3D11VideoProcessorOutputView>,
}

pub struct Converter {
    gpu: Arc<Gpu>,
    size: (u32, u32),
    slots: Vec<ID3D11Texture2D>,
    /// `None` on Windows' software renderer, which has no video processor: slots then hold the
    /// BGRA picture and the CPU converts it (see `bgra_to_nv12`).
    video: Option<(ID3D11VideoDevice, ID3D11VideoContext1)>,
    processor: Option<Processor>,
    scaled: Vec<u8>,
}

// The device is multithread-protected; the converter is used by one capture callback at a time.
unsafe impl Send for Converter {}

impl Converter {
    pub fn new(gpu: Arc<Gpu>, size: (u32, u32)) -> Result<Self, String> {
        let video = if gpu.software {
            None
        } else {
            let device: ID3D11VideoDevice = gpu.device.cast().map_err(|e| e.to_string())?;
            let ctx: ID3D11VideoContext1 = gpu.ctx.cast().map_err(|e| e.to_string())?;
            Some((device, ctx))
        };
        let slots = (0..SLOTS)
            .map(|_| match video {
                Some(_) => nv12_texture(&gpu, size.0, size.1),
                None => bgra_texture(&gpu, size.0, size.1),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            gpu,
            size,
            slots,
            video,
            processor: None,
            scaled: Vec::new(),
        })
    }

    /// The textures frames are converted into, for the encoder to read.
    pub fn slots(&self) -> Vec<ID3D11Texture2D> {
        self.slots.clone()
    }

    /// Scales the `picture` in the top-left corner of `src` into slot `slot`.
    pub fn convert(
        &mut self,
        src: &ID3D11Texture2D,
        picture: (u32, u32),
        slot: usize,
    ) -> Result<(), String> {
        let Some((device, ctx)) = self.video.clone() else {
            let dst = &self.slots[slot];
            if picture != self.size {
                let src = staging_copy(&self.gpu, src).map_err(|e| e.to_string())?;
                let (pixels, width, height) =
                    read_back(&self.gpu, &src).map_err(|e| e.to_string())?;
                let picture = (picture.0.min(width), picture.1.min(height));
                fit_bgra(&pixels, width, picture, self.size, &mut self.scaled);
                unsafe {
                    self.gpu.ctx.UpdateSubresource(
                        dst,
                        0,
                        None,
                        self.scaled.as_ptr().cast(),
                        self.size.0 * 4,
                        0,
                    );
                }
            } else {
                copy_picture(&self.gpu, dst, 0, src, picture.0, picture.1);
            }
            return Ok(());
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut desc) };
        let input = (desc.Width, desc.Height);
        if self.processor.as_ref().is_none_or(|p| p.input != input) {
            self.processor = Some(self.processor(&device, &ctx, input)?);
        }
        let p = self.processor.as_ref().unwrap();
        let picture = (picture.0.min(input.0), picture.1.min(input.1));
        unsafe {
            let mut view = None;
            let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            device
                .CreateVideoProcessorInputView(src, &p.enumerator, &view_desc, Some(&mut view))
                .map_err(|e| format!("video processor input: {e}"))?;
            let source = RECT {
                left: 0,
                top: 0,
                right: picture.0 as i32,
                bottom: picture.1 as i32,
            };
            ctx.VideoProcessorSetStreamSourceRect(&p.processor, 0, true, Some(&source));
            let dest = fit(picture, self.size);
            ctx.VideoProcessorSetStreamDestRect(&p.processor, 0, true, Some(&dest));
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(view),
                ..Default::default()
            };
            let mut streams = [stream];
            let result = ctx.VideoProcessorBlt(&p.processor, &p.outputs[slot], 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            result.map_err(|e| format!("video processor: {e}"))
        }
    }

    fn processor(
        &self,
        device: &ID3D11VideoDevice,
        ctx: &ID3D11VideoContext1,
        input: (u32, u32),
    ) -> Result<Processor, String> {
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: self.size.0,
            OutputHeight: self.size.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let enumerator = device
                .CreateVideoProcessorEnumerator(&content)
                .map_err(|e| format!("video processor setup: {e}"))?;
            let processor = device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| format!("video processor setup: {e}"))?;
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let outputs = self
                .slots
                .iter()
                .map(|t| {
                    let mut view = None;
                    device
                        .CreateVideoProcessorOutputView(t, &enumerator, &out_desc, Some(&mut view))
                        .map_err(|e| format!("video processor output: {e}"))?;
                    view.ok_or_else(|| "video processor output missing".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?;
            // The desktop is full-range RGB; the video is BT.709 limited range, the HD standard
            // every player assumes for this size.
            ctx.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            ctx.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            ctx.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // No driver "enhancements": the clip shows what the screen showed.
            ctx.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let whole = RECT {
                left: 0,
                top: 0,
                right: self.size.0 as i32,
                bottom: self.size.1 as i32,
            };
            ctx.VideoProcessorSetOutputTargetRect(&processor, true, Some(&whole));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            ctx.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            Ok(Processor {
                input,
                enumerator,
                processor,
                outputs,
            })
        }
    }
}

/// The software renderer lacks a video processor. Fit a resized picture into the canvas with
/// black bars so reused slot pixels never show around a smaller window.
fn fit_bgra(src: &[u8], width: u32, picture: (u32, u32), size: (u32, u32), out: &mut Vec<u8>) {
    out.clear();
    out.resize((size.0 * size.1 * 4) as usize, 0);
    if picture.0 == 0 || picture.1 == 0 {
        return;
    }
    let rect = fit(picture, size);
    let (w, h) = (
        (rect.right - rect.left) as u32,
        (rect.bottom - rect.top) as u32,
    );
    for y in 0..h {
        for x in 0..w {
            let from = ((y * picture.1 / h * width + x * picture.0 / w) * 4) as usize;
            let to = (((y + rect.top as u32) * size.0 + x + rect.left as u32) * 4) as usize;
            out[to..to + 4].copy_from_slice(&src[from..from + 4]);
        }
    }
}

/// BT.709 limited-range NV12 from top-down BGRA rows (`pitch` bytes apart), for the software
/// renderer, which has no video processor. `w` and `h` are even.
pub fn bgra_to_nv12(src: &[u8], pitch: usize, w: usize, h: usize, out: &mut Vec<u8>) {
    out.clear();
    out.resize(w * h * 3 / 2, 0);
    let px = |x: usize, y: usize| {
        let p = &src[y * pitch + x * 4..];
        (p[2] as i32, p[1] as i32, p[0] as i32)
    };
    let (luma, chroma) = out.split_at_mut(w * h);
    for y in 0..h {
        for x in 0..w {
            let (r, g, b) = px(x, y);
            luma[y * w + x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
        }
    }
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let p = px(x + dx, y + dy);
                (r, g, b) = (r + p.0, g + p.1, b + p.2);
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            let at = y / 2 * w + x;
            chroma[at] = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128) as u8;
            chroma[at + 1] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(r: RECT) -> (i32, i32, i32, i32) {
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    #[test]
    fn pictures_keep_their_shape_inside_the_recording() {
        assert_eq!(size(fit((1920, 1080), (1920, 1080))), (0, 0, 1920, 1080));
        // A game switching to 720p fills the 1080p recording.
        assert_eq!(size(fit((1280, 720), (1920, 1080))), (0, 0, 1920, 1080));
        // A 4:3 window gets bars at the sides, an ultrawide one at the top and bottom.
        assert_eq!(size(fit((800, 600), (1920, 1080))), (240, 0, 1440, 1080));
        assert_eq!(size(fit((2560, 1080), (1920, 1080))), (0, 134, 1920, 810));
    }

    #[test]
    fn the_recording_size_is_even_and_within_the_codecs_limits() {
        assert_eq!(canvas((1921, 1081), Codec::H264), (1920, 1080));
        assert_eq!(canvas((5120, 1440), Codec::H264), (4096, 1152));
        assert_eq!(canvas((8192, 2), Codec::H264), (4096, 2));
        assert_eq!(canvas((3840, 2160), Codec::H264), (3840, 2160));
        // A tall 4K portrait monitor fits by height.
        assert_eq!(canvas((2160, 3840), Codec::H264), (1296, 2304));
        // HEVC and AV1 keep a super-ultrawide monitor's full size, up to 8K.
        assert_eq!(canvas((5120, 1440), Codec::Hevc), (5120, 1440));
        assert_eq!(canvas((7680, 2160), Codec::Av1), (7680, 2160));
        assert_eq!(canvas((10240, 2880), Codec::Hevc), (8192, 2304));
    }

    #[test]
    fn cpu_conversion_is_bt709_limited_range() {
        // White, black, pure red and a grey, as 2x2 blocks.
        let colours: [[u8; 4]; 4] = [
            [255, 255, 255, 255],
            [0, 0, 0, 255],
            [0, 0, 255, 255],
            [128, 128, 128, 255],
        ];
        let (w, h) = (8, 2);
        let mut src = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                src[(y * w + x) * 4..][..4].copy_from_slice(&colours[x / 2]);
            }
        }
        let mut out = Vec::new();
        bgra_to_nv12(&src, w * 4, w, h, &mut out);
        let y_at = |block: usize| out[block * 2];
        let uv_at = |block: usize| (out[w * h + block * 2], out[w * h + block * 2 + 1]);
        assert_eq!((y_at(0), uv_at(0)), (235, (128, 128)));
        assert_eq!((y_at(1), uv_at(1)), (16, (128, 128)));
        // BT.709 red: Y 63, Cb 102, Cr 240.
        let (y, (cb, cr)) = (y_at(2), uv_at(2));
        assert!((62..=64).contains(&y) && (101..=103).contains(&cb) && (239..=241).contains(&cr));
        assert_eq!(uv_at(3), (128, 128));
    }

    #[test]
    fn software_fit_clears_bars_and_centers_smaller_picture() {
        // Smaller 4:3 window (8x6) fitted into a 16:9 canvas (16x8) after a bright desktop frame.
        let src = vec![0xAAu8; 8 * 6 * 4];
        let mut out = vec![0xFFu8; 16 * 8 * 4];
        fit_bgra(&src, 8, (8, 6), (16, 8), &mut out);
        let px = |x: usize, y: usize| &out[(y * 16 + x) * 4..][..4];
        // Left and right letterbox bars must be black (no stale desktop 0xFF pixels).
        assert_eq!(px(0, 0), &[0, 0, 0, 0]);
        assert_eq!(px(15, 7), &[0, 0, 0, 0]);
        // Center contains the scaled picture.
        assert_eq!(px(8, 4), &[0xAA, 0xAA, 0xAA, 0xAA]);
    }
}
