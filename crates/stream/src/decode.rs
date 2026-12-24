use anyhow::Result;

use crate::encode::EncodedFrame;

/// Decoded raw BGRA frame ready for display.
pub struct DecodedFrame {
    /// BGRA pixels of a `width` x `height` canvas with the picture centred on it.
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The picture's own size before it was fitted to the canvas; 0 until a picture has decoded.
    pub src_width: u32,
    pub src_height: u32,
}

/// H.264 decoder backed by FFmpeg.
///
/// When the `ffmpeg` feature is disabled, returns empty frames (scaffold).
pub struct Decoder {
    #[cfg(not(feature = "ffmpeg"))]
    width: u32,
    #[cfg(not(feature = "ffmpeg"))]
    height: u32,
    #[cfg(feature = "ffmpeg")]
    inner: FfmpegDecoder,
}

#[cfg(feature = "ffmpeg")]
struct FfmpegDecoder {
    video: ffmpeg_next::decoder::Video,
    scaler: Option<ffmpeg_next::software::scaling::Context>,
    scaler_key: Option<(ffmpeg_next::format::Pixel, u32, u32)>,
    width: u32,
    height: u32,
}

#[cfg(feature = "ffmpeg")]
unsafe impl Send for FfmpegDecoder {}

#[cfg(feature = "ffmpeg")]
impl FfmpegDecoder {
    fn new(width: u32, height: u32) -> Result<Self> {
        use ffmpeg::{codec, decoder};
        use ffmpeg_next as ffmpeg;

        let codec = decoder::find_by_name("h264")
            .ok_or_else(|| anyhow::anyhow!("H.264 decoder not found"))?;

        let video = codec::context::Context::new_with_codec(codec)
            .decoder()
            .open()?
            .video()?;

        Ok(Self {
            video,
            scaler: None,
            scaler_key: None,
            width,
            height,
        })
    }

    fn decode(&mut self, frame: &EncodedFrame) -> Result<DecodedFrame> {
        use ffmpeg::{error, packet, Error};
        use ffmpeg_next as ffmpeg;

        let mut pkt = packet::Packet::copy(&frame.data);
        if frame.keyframe {
            pkt.set_flags(packet::Flags::KEY);
        }

        self.video.send_packet(&pkt)?;

        let mut decoded = ffmpeg::frame::Video::empty();
        match self.video.receive_frame(&mut decoded) {
            Ok(()) => {
                let (src_w, src_h) = (decoded.width(), decoded.height());
                let src_fmt = decoded.format();
                let (fit_w, fit_h) = fit_within(src_w, src_h, self.width, self.height);

                // The picture's size can change mid-stream (a phone rotates), so the
                // scaler is rebuilt whenever its source or target no longer matches.
                let key = (src_fmt, src_w, src_h);
                if self.scaler_key != Some(key) {
                    self.scaler = Some(ffmpeg::software::scaling::Context::get(
                        src_fmt,
                        src_w,
                        src_h,
                        ffmpeg::format::Pixel::BGRA,
                        fit_w,
                        fit_h,
                        ffmpeg::software::scaling::flag::Flags::BILINEAR,
                    )?);
                    self.scaler_key = Some(key);
                }
                let scaler = self.scaler.as_mut().expect("scaler was just built");

                let mut bgra = ffmpeg::frame::Video::new(ffmpeg::format::Pixel::BGRA, fit_w, fit_h);
                scaler.run(&decoded, &mut bgra)?;

                // Centre the picture on a black canvas of the window's size.
                let mut data = vec![0u8; (self.width * self.height * 4) as usize];
                let stride = bgra.stride(0);
                let src = bgra.data(0);
                let x0 = ((self.width - fit_w) / 2) as usize;
                let y0 = ((self.height - fit_h) / 2) as usize;
                for row in 0..fit_h as usize {
                    let from = row * stride;
                    let to = ((y0 + row) * self.width as usize + x0) * 4;
                    let len = fit_w as usize * 4;
                    data[to..to + len].copy_from_slice(&src[from..from + len]);
                }

                Ok(DecodedFrame {
                    data,
                    width: self.width,
                    height: self.height,
                    src_width: src_w,
                    src_height: src_h,
                })
            }
            Err(Error::Other {
                errno: error::EAGAIN,
            }) => {
                let size = (self.width * self.height * 4) as usize;
                Ok(DecodedFrame {
                    data: vec![0u8; size],
                    width: self.width,
                    height: self.height,
                    src_width: 0,
                    src_height: 0,
                })
            }
            Err(e) => anyhow::bail!("decode receive_frame: {e}"),
        }
    }
}

impl Decoder {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        #[cfg(feature = "ffmpeg")]
        {
            ffmpeg_next::init()?;
            let inner = FfmpegDecoder::new(width, height)?;
            tracing::info!("decoder: using libavcodec H.264 decoder");
            Ok(Self { inner })
        }

        #[cfg(not(feature = "ffmpeg"))]
        {
            tracing::info!("decoder: ffmpeg feature disabled, using scaffold (no-op)");
            Ok(Self { width, height })
        }
    }

    pub fn decode(&mut self, frame: &EncodedFrame) -> Result<DecodedFrame> {
        #[cfg(feature = "ffmpeg")]
        {
            self.inner.decode(frame)
        }

        #[cfg(not(feature = "ffmpeg"))]
        {
            let _ = frame;
            let size = (self.width * self.height * 4) as usize;
            Ok(DecodedFrame {
                data: vec![0u8; size],
                width: self.width,
                height: self.height,
                src_width: 0,
                src_height: 0,
            })
        }
    }

    /// Fit the picture into a canvas of this size from now on (the window was resized).
    pub fn set_target(&mut self, width: u32, height: u32) {
        let (width, height) = (width.max(2), height.max(2));
        #[cfg(feature = "ffmpeg")]
        {
            if (self.inner.width, self.inner.height) != (width, height) {
                self.inner.width = width;
                self.inner.height = height;
                self.inner.scaler_key = None; // the output size changed, so rebuild the scaler
            }
        }
        #[cfg(not(feature = "ffmpeg"))]
        {
            self.width = width;
            self.height = height;
        }
    }
}

/// The largest size with `src`'s aspect ratio that fits in `max_w` x `max_h`, with
/// both sides even and at least 2 (the scaler and H.264 both want even sizes).
pub fn fit_within(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (max_w, max_h);
    }
    let scale = (max_w as f64 / src_w as f64).min(max_h as f64 / src_h as f64);
    let even = |v: f64| ((v as u32) / 2 * 2).clamp(2, u32::MAX);
    (
        even(src_w as f64 * scale).min(max_w),
        even(src_h as f64 * scale).min(max_h),
    )
}

#[cfg(test)]
mod fit_tests {
    use super::fit_within;

    #[test]
    fn a_matching_size_is_unchanged() {
        assert_eq!(fit_within(1920, 1080, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn a_portrait_phone_is_letterboxed_not_stretched() {
        let (w, h) = fit_within(820, 1280, 1920, 1080);
        assert_eq!(h, 1080);
        assert_eq!(w, 690); // 820 * 1080 / 1280 = 691.9, rounded down to even
    }

    #[test]
    fn a_small_picture_is_scaled_up_to_fit() {
        assert_eq!(fit_within(960, 540, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn sides_are_even_and_never_zero() {
        let (w, h) = fit_within(3, 1000, 1920, 1080);
        assert!(w >= 2 && w % 2 == 0 && h % 2 == 0);
    }
}
