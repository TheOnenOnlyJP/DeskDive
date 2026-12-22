use std::sync::Arc;

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{RgbImage, RgbaImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde_json::Value;

use crate::{control::ResultMsg, models::ModelError};

/// HTTP Brain image settings. Aggregate and Realtime set their own limits.
#[derive(Clone, Debug)]
pub struct Vision {
    pub vision_max_edge: u32,
    pub image_detail: String,
}

impl Default for Vision {
    fn default() -> Self {
        Self {
            vision_max_edge: 1280,
            image_detail: "auto".into(),
        }
    }
}

impl From<&crate::config::ProviderConfig> for Vision {
    fn from(provider: &crate::config::ProviderConfig) -> Self {
        let defaults = Self::default();
        Self {
            vision_max_edge: provider.vision_max_edge.unwrap_or(defaults.vision_max_edge),
            image_detail: provider
                .vision_detail
                .clone()
                .unwrap_or(defaults.image_detail),
        }
    }
}

impl Vision {
    pub(in crate::models) fn validate(self) -> Result<Self, ModelError> {
        if self.vision_max_edge == 0
            || !matches!(
                self.image_detail.as_str(),
                "auto" | "high" | "low" | "original"
            )
        {
            return Err(ModelError::Config(
                "Invalid brain viewport size or image detail".into(),
            ));
        }
        Ok(self)
    }
}

/// An encoded image and how it was made.
#[derive(Debug)]
pub(in crate::models) struct Encoded {
    pub base64: String,
    pub size: (u32, u32),
    pub source: (u32, u32),
    /// Reductions, including those that were needed to fit the byte limit.
    pub resize_passes: u32,
    pub jpeg_bytes: usize,
}

/// Encode off the async executor, preserving aspect ratio without upscaling.
pub async fn jpeg(frame: Arc<RgbaImage>, limit: u32) -> Result<String, ModelError> {
    encode(frame, limit, usize::MAX)
        .await
        .map(|encoded| encoded.base64)
}

pub(in crate::models) async fn realtime_jpeg(
    frame: Arc<RgbaImage>,
    limit: u32,
) -> Result<Encoded, ModelError> {
    encode(frame, limit, 256 * 1024).await
}

fn fit_dimensions(width: u32, height: u32, limit: u32) -> (u32, u32) {
    let ratio = (f64::from(limit) / f64::from(width)).min(f64::from(limit) / f64::from(height));
    let new_w = ((f64::from(width) * ratio).round() as u32).max(1);
    let new_h = ((f64::from(height) * ratio).round() as u32).max(1);
    (new_w, new_h)
}

fn rgba_to_rgb(frame: &RgbaImage) -> RgbImage {
    let mut rgb = Vec::with_capacity(frame.width() as usize * frame.height() as usize * 3);
    for px in frame.as_raw().as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    RgbImage::from_raw(frame.width(), frame.height(), rgb)
        .expect("rgb buffer length matches image dimensions")
}

async fn encode(
    frame: Arc<RgbaImage>,
    limit: u32,
    max_bytes: usize,
) -> Result<Encoded, ModelError> {
    tokio::task::spawn_blocking(move || {
        let (width, height) = frame.dimensions();
        if width == 0 || height == 0 {
            return Err(ModelError::Protocol("Empty screen capture".into()));
        }
        let mut resize_passes = 0;
        let mut rgb = if width.max(height) > limit {
            resize_passes += 1;
            let (new_w, new_h) = fit_dimensions(width, height, limit);
            let resized =
                image::imageops::resize(frame.as_ref(), new_w, new_h, FilterType::Triangle);
            rgba_to_rgb(&resized)
        } else {
            rgba_to_rgb(frame.as_ref())
        };
        let mut bytes = Vec::with_capacity(64 * 1024);
        loop {
            bytes.clear();
            JpegEncoder::new_with_quality(&mut bytes, 85)
                .encode_image(&rgb)
                .map_err(|_| ModelError::Protocol("Cannot encode screen capture".into()))?;
            if bytes.len().div_ceil(3) * 4 <= max_bytes {
                return Ok(Encoded {
                    base64: STANDARD.encode(&bytes),
                    size: rgb.dimensions(),
                    source: (width, height),
                    resize_passes,
                    jpeg_bytes: bytes.len(),
                });
            }
            resize_passes += 1;
            rgb = image::imageops::resize(
                &rgb,
                (rgb.width() * 3 / 4).max(1),
                (rgb.height() * 3 / 4).max(1),
                FilterType::Triangle,
            );
        }
    })
    .await
    .map_err(|_| ModelError::Unavailable("Image encoder".into()))?
}

pub fn tool_result(result: ResultMsg) -> Value {
    result.wire_payload()
}

pub(in crate::models) fn pcm(encoded: &str) -> Result<crate::models::Pcm, ModelError> {
    use super::transport::invalid_response;
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid_response())?;
    if !bytes.len().is_multiple_of(2) {
        return Err(invalid_response());
    }
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|s| i16::from_le_bytes(*s))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;

    #[tokio::test]
    async fn reported_size_is_the_size_of_the_encoded_jpeg() {
        // Noise does not compress, so the byte limit forces more reductions.
        let mut seed = 1u32;
        let noise = RgbaImage::from_fn(1600, 900, |_, _| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgba(seed.to_le_bytes())
        });
        let encoded = realtime_jpeg(Arc::new(noise), 1024).await.unwrap();
        let bytes = STANDARD.decode(&encoded.base64).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), encoded.size);
        assert_eq!(encoded.jpeg_bytes, bytes.len());
        assert_eq!(encoded.source, (1600, 900));
        assert!(encoded.resize_passes > 1 && encoded.size.0 < 1024);
    }

    #[tokio::test]
    async fn jpeg_encoding_matches_dynamic_image_reference_for_shared_frames() {
        for ((w, h), limit) in [
            ((1920, 1080), 1024),
            ((1080, 1920), 1024),
            ((1366, 768), 1024),
            ((640, 480), 1024),
            ((1, 500), 100),
        ] {
            let raw = RgbaImage::from_fn(w, h, |x, y| {
                image::Rgba([
                    ((x.wrapping_mul(17) ^ y.wrapping_mul(31)) & 0xff) as u8,
                    ((x.wrapping_add(y).wrapping_mul(13)) & 0xff) as u8,
                    ((y.wrapping_mul(7)) & 0xff) as u8,
                    255,
                ])
            });
            let shared = Arc::new(raw);
            let _keep_shared = Arc::clone(&shared);

            let actual = jpeg(Arc::clone(&shared), limit).await.unwrap();

            let dyn_img = DynamicImage::ImageRgba8(Arc::unwrap_or_clone(shared));
            let dyn_img = if dyn_img.width().max(dyn_img.height()) > limit {
                dyn_img.resize(limit, limit, FilterType::Triangle)
            } else {
                dyn_img
            };
            let rgb = dyn_img.into_rgb8();
            let mut ref_bytes = Vec::new();
            JpegEncoder::new_with_quality(&mut ref_bytes, 85)
                .encode_image(&rgb)
                .unwrap();
            let expected = STANDARD.encode(ref_bytes);

            assert_eq!(actual, expected, "JPEG mismatch for {w}x{h} limit={limit}");
        }
    }
}
