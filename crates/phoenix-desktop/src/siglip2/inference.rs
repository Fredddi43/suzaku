//! ONNX Runtime vision & text inference for quantized SigLIP2 (`siglip2-base-patch16-224-ONNX`).
//!
//! Vision preprocessing resizes to `224×224` RGB (bilinear `FilterType::Triangle`), rescales to
//! `[0, 1]`, normalizes `(v - 0.5) / 0.5` (`v * 2.0 - 1.0`), and lays out NCHW `[1, 3, 224, 224]`.
//! Text preprocessing uses [`SentencePieceTokenizer`] to emit `[1, 64]` `i64` `input_ids` (and
//! `attention_mask` when the ONNX graph declares it). Both outputs are L2-normalized.

use std::borrow::Cow;
use std::path::Path;
use std::sync::Mutex;

use image::{RgbImage, imageops};
use ort::session::{Session, SessionInputValue, SessionOutputs};
use ort::value::Tensor;
use phoenix_core::{PhoenixError, Result};
use phoenix_media::decode::{DefaultImageDecoder, ImageDecoder};

use super::tokenizer::{MAX_SEQ_LEN, SentencePieceTokenizer};
use super::{EMBEDDING_DIM, Install, TEXT_MODEL, TOKENIZER, VISION_MODEL};
use crate::wd3::{err, runtime};

const VISION_EDGE: u32 = 224;
const VISION_PIXELS: usize = (VISION_EDGE as usize) * (VISION_EDGE as usize);

/// Common embedding backend interface so backfill, semantic search, and tests can swap in
/// deterministic fake embedders without loading 380 MB ONNX models during unit tests.
pub trait Siglip2Embedder: Send + Sync {
    fn dimension(&self) -> usize;
    fn embed_image_path(&self, path: &Path) -> Result<Vec<f32>>;
    fn embed_image_rgba(&self, width: u32, height: u32, rgba: &[u8]) -> Result<Vec<f32>>;
    fn embed_text(&self, text: &str) -> Result<Vec<f32>>;
}

pub struct OnnxSiglip2Engine {
    vision: Mutex<Session>,
    text: Mutex<Session>,
    tokenizer: SentencePieceTokenizer,
    dim: usize,
}

impl Install {
    /// Verifies SHA256 of all pinned SigLIP2 files and the shared ONNX Runtime library, then
    /// opens both ONNX sessions and the pure-Rust SentencePiece tokenizer.
    pub fn open(&self) -> std::result::Result<OnnxSiglip2Engine, String> {
        VISION_MODEL.verify(&self.model)?;
        TEXT_MODEL.verify(&self.model)?;
        TOKENIZER.verify(&self.model)?;
        self.open_verified()
    }

    pub(super) fn open_verified(&self) -> std::result::Result<OnnxSiglip2Engine, String> {
        runtime::init_ort_verified(&self.runtime, self.platform, "suzaku-siglip2")?;
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(4));
        let load_session = |path: &Path, label: &str| -> std::result::Result<Session, String> {
            (|| -> ort::Result<Session> {
                Session::builder()?
                    .with_intra_threads(threads)?
                    .with_inter_threads(1)?
                    .commit_from_file(path)
            })()
            .map_err(|e| format!("Could not load SigLIP2 {label} model. {e}"))
        };
        let vision = load_session(&self.model.join(VISION_MODEL.name), "vision")?;
        let text = load_session(&self.model.join(TEXT_MODEL.name), "text")?;
        let tokenizer =
            SentencePieceTokenizer::from_file(&self.model.join(TOKENIZER.name)).map_err(err)?;
        Ok(OnnxSiglip2Engine {
            vision: Mutex::new(vision),
            text: Mutex::new(text),
            tokenizer,
            dim: EMBEDDING_DIM,
        })
    }
}

impl OnnxSiglip2Engine {
    /// Runs a synthetic `224×224` image + `"sunset"` text pass and verifies both yield finite,
    /// non-zero, L2-normalized vectors of matching dimension before writing `siglip2-ready`.
    pub fn self_test(&self) -> Result<usize> {
        let mut rgba = vec![0u8; VISION_PIXELS * 4];
        for y in 0..VISION_EDGE {
            for x in 0..VISION_EDGE {
                let idx = ((y * VISION_EDGE + x) * 4) as usize;
                rgba[idx] = ((x * 255) / VISION_EDGE) as u8;
                rgba[idx + 1] = ((y * 255) / VISION_EDGE) as u8;
                rgba[idx + 2] = 180;
                rgba[idx + 3] = 255;
            }
        }
        let img_vec = self.embed_image_rgba(VISION_EDGE, VISION_EDGE, &rgba)?;
        let txt_vec = self.embed_text("sunset")?;
        validate_self_test_pair(&img_vec, &txt_vec)?;
        Ok(img_vec.len())
    }
}

impl Siglip2Embedder for OnnxSiglip2Engine {
    fn dimension(&self) -> usize {
        self.dim
    }

    fn embed_image_path(&self, path: &Path) -> Result<Vec<f32>> {
        let decoded = DefaultImageDecoder.decode_file(path)?;
        self.embed_image_rgba(decoded.width, decoded.height, &decoded.rgba)
    }

    fn embed_image_rgba(&self, width: u32, height: u32, rgba: &[u8]) -> Result<Vec<f32>> {
        let tensor_data = preprocess_vision_rgba(width, height, rgba)?;
        let mut session = self.vision.lock().map_err(model_error)?;
        let input_name: Cow<'static, str> = session
            .inputs()
            .iter()
            .find(|i| i.name() == "pixel_values")
            .or_else(|| session.inputs().first())
            .map(|i| Cow::Owned(i.name().to_string()))
            .unwrap_or(Cow::Borrowed("pixel_values"));
        let input = Tensor::from_array((
            [1usize, 3, VISION_EDGE as usize, VISION_EDGE as usize],
            tensor_data,
        ))
        .map_err(model_error)?;
        let inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> = vec![(input_name, input.into())];
        let outputs = session.run(inputs).map_err(model_error)?;
        extract_normalized_embedding(
            &outputs,
            &["pooler_output", "image_embeds", "image_embeddings"],
        )
    }

    fn embed_text(&self, text: &str) -> Result<Vec<f32>> {
        let encoded = self.tokenizer.encode_siglip2(text);
        let mut session = self.text.lock().map_err(model_error)?;
        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|i| i.name().to_string())
            .collect();

        let mut inputs: Vec<(Cow<'_, str>, SessionInputValue<'_>)> =
            Vec::with_capacity(input_names.len().max(1));
        if input_names.is_empty() {
            let ids = Tensor::from_array(([1usize, MAX_SEQ_LEN], encoded.input_ids.to_vec()))
                .map_err(model_error)?;
            inputs.push((Cow::Borrowed("input_ids"), ids.into()));
        } else {
            let mut fed_ids = false;
            for name in &input_names {
                if name == "input_ids"
                    || (!fed_ids && name != "attention_mask" && name != "position_ids")
                {
                    let ids =
                        Tensor::from_array(([1usize, MAX_SEQ_LEN], encoded.input_ids.to_vec()))
                            .map_err(model_error)?;
                    inputs.push((Cow::Owned(name.clone()), ids.into()));
                    fed_ids = true;
                } else if name == "attention_mask" {
                    let mask = Tensor::from_array((
                        [1usize, MAX_SEQ_LEN],
                        encoded.attention_mask.to_vec(),
                    ))
                    .map_err(model_error)?;
                    inputs.push((Cow::Owned(name.clone()), mask.into()));
                } else if name == "position_ids" {
                    let pos: Vec<i64> = (0..MAX_SEQ_LEN as i64).collect();
                    let pos_tensor =
                        Tensor::from_array(([1usize, MAX_SEQ_LEN], pos)).map_err(model_error)?;
                    inputs.push((Cow::Owned(name.clone()), pos_tensor.into()));
                }
            }
            if !fed_ids {
                let ids = Tensor::from_array(([1usize, MAX_SEQ_LEN], encoded.input_ids.to_vec()))
                    .map_err(model_error)?;
                inputs.push((Cow::Borrowed("input_ids"), ids.into()));
            }
        }

        let outputs = session.run(inputs).map_err(model_error)?;
        extract_normalized_embedding(
            &outputs,
            &["pooler_output", "text_embeds", "text_embeddings"],
        )
    }
}

fn model_error(e: impl std::fmt::Display) -> PhoenixError {
    PhoenixError::InvalidInput(format!("SigLIP2 inference error: {e}"))
}

/// Resizes an RGBA image to `224×224` RGB using bilinear (`FilterType::Triangle`) filtering
/// (compositing transparent pixels cleanly over white), rescales `/ 255.0`, normalizes
/// `(v - 0.5) / 0.5` (`v * 2.0 - 1.0`), and packs into NCHW `[1, 3, 224, 224]` `f32`.
pub(crate) fn preprocess_vision_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<f32>> {
    if width == 0 || height == 0 {
        return Err(model_error("Empty image"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| model_error("Image dimensions overflow"))?;
    if rgba.len() != expected {
        return Err(model_error("RGBA buffer length does not match dimensions"));
    }
    let mut rgb_bytes = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for px in rgba.as_chunks::<4>().0 {
        let a = u32::from(px[3]);
        if a == 255 {
            rgb_bytes.extend_from_slice(&px[..3]);
        } else {
            for &c in &px[..3] {
                let blended = ((u32::from(c) * a + 255 * (255 - a) + 127) / 255) as u8;
                rgb_bytes.push(blended);
            }
        }
    }
    let src = RgbImage::from_raw(width, height, rgb_bytes)
        .ok_or_else(|| model_error("Invalid RGB image dimensions"))?;
    let resized = if width == VISION_EDGE && height == VISION_EDGE {
        src
    } else {
        imageops::resize(
            &src,
            VISION_EDGE,
            VISION_EDGE,
            imageops::FilterType::Triangle,
        )
    };
    let mut nchw = vec![0.0f32; 3 * VISION_PIXELS];
    let (r_plane, rest) = nchw.split_at_mut(VISION_PIXELS);
    let (g_plane, b_plane) = rest.split_at_mut(VISION_PIXELS);
    for (idx, px) in resized.pixels().enumerate() {
        r_plane[idx] = (f32::from(px[0]) / 255.0) * 2.0 - 1.0;
        g_plane[idx] = (f32::from(px[1]) / 255.0) * 2.0 - 1.0;
        b_plane[idx] = (f32::from(px[2]) / 255.0) * 2.0 - 1.0;
    }
    Ok(nchw)
}

fn extract_normalized_embedding(
    outputs: &SessionOutputs<'_>,
    preferred_names: &[&str],
) -> Result<Vec<f32>> {
    // 1. Prefer explicitly named pooled / projected embedding tensors.
    for &name in preferred_names {
        if let Some(val) = outputs.get(name)
            && let Ok(vec) = extract_2d_embedding(val)
        {
            return l2_normalize(vec);
        }
    }
    // 2. Otherwise inspect outputs dynamically for the first 2D `[1, D]` f32 tensor.
    for (_, val) in outputs.iter() {
        if let Ok(vec) = extract_2d_embedding(&val) {
            return l2_normalize(vec);
        }
    }
    Err(model_error(
        "Model produced no 2D [1, D] f32 embedding output",
    ))
}

fn extract_2d_embedding(val: &ort::value::DynValue) -> Result<Vec<f32>> {
    let (shape, data) = val.try_extract_tensor::<f32>().map_err(model_error)?;
    if shape.len() == 2 && shape[0] == 1 && shape[1] > 0 && data.len() == shape[1] as usize {
        Ok(data.to_vec())
    } else {
        Err(model_error(format!(
            "Unexpected embedding tensor shape {:?}",
            &**shape
        )))
    }
}

pub(crate) fn l2_normalize(mut vec: Vec<f32>) -> Result<Vec<f32>> {
    if vec.is_empty() {
        return Err(model_error("Empty embedding vector"));
    }
    let mut norm_sq = 0.0f64;
    for &v in &vec {
        if !v.is_finite() {
            return Err(model_error("Non-finite value in embedding vector"));
        }
        norm_sq += f64::from(v) * f64::from(v);
    }
    if !norm_sq.is_finite() || norm_sq <= 0.0 {
        return Err(model_error("Zero-norm embedding vector"));
    }
    let inv = 1.0 / norm_sq.sqrt();
    for v in &mut vec {
        *v = (f64::from(*v) * inv) as f32;
    }
    Ok(vec)
}

pub(crate) fn validate_self_test_pair(img_vec: &[f32], txt_vec: &[f32]) -> Result<()> {
    if img_vec.is_empty() || img_vec.len() != txt_vec.len() {
        return Err(model_error(format!(
            "Self-test dimension mismatch: vision={} text={}",
            img_vec.len(),
            txt_vec.len()
        )));
    }
    for (label, v) in [("vision", img_vec), ("text", txt_vec)] {
        let norm_sq: f64 = v
            .iter()
            .map(|&x| {
                if x.is_finite() {
                    f64::from(x) * f64::from(x)
                } else {
                    f64::NAN
                }
            })
            .sum();
        if !norm_sq.is_finite() || (norm_sq.sqrt() - 1.0).abs() > 1e-3 {
            return Err(model_error(format!(
                "Self-test {label} vector is not unit-normalized (norm={})",
                norm_sq.sqrt()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vision_preprocess_outputs_nchw_normalized_to_minus_one_plus_one() {
        // Solid red 4x4 RGBA image -> R=+1.0, G=-1.0, B=-1.0 across all 224x224 pixels.
        let mut rgba = Vec::with_capacity(4 * 4 * 4);
        for _ in 0..16 {
            rgba.extend_from_slice(&[255, 0, 0, 255]);
        }
        let nchw = preprocess_vision_rgba(4, 4, &rgba).unwrap();
        assert_eq!(nchw.len(), 3 * VISION_PIXELS);
        assert!(
            nchw[..VISION_PIXELS]
                .iter()
                .all(|&v| (v - 1.0).abs() < 1e-5)
        );
        assert!(
            nchw[VISION_PIXELS..2 * VISION_PIXELS]
                .iter()
                .all(|&v| (v + 1.0).abs() < 1e-5)
        );
        assert!(
            nchw[2 * VISION_PIXELS..]
                .iter()
                .all(|&v| (v + 1.0).abs() < 1e-5)
        );

        // Transparent pixels composite over white -> all channels +1.0.
        let transparent = vec![0u8; 4 * 4 * 4];
        let white = preprocess_vision_rgba(4, 4, &transparent).unwrap();
        assert!(white.iter().all(|&v| (v - 1.0).abs() < 1e-5));

        assert!(preprocess_vision_rgba(0, 4, &[]).is_err());
        assert!(preprocess_vision_rgba(2, 2, &[0u8; 4]).is_err());
    }

    #[test]
    fn l2_normalize_and_self_test_validation() {
        let a = l2_normalize(vec![3.0, 4.0]).unwrap();
        assert!((a[0] - 0.6).abs() < 1e-6);
        assert!((a[1] - 0.8).abs() < 1e-6);
        let b = l2_normalize(vec![1.0, 0.0]).unwrap();
        validate_self_test_pair(&a, &b).unwrap();

        assert!(l2_normalize(vec![0.0, 0.0]).is_err());
        assert!(l2_normalize(vec![f32::NAN, 1.0]).is_err());
        assert!(validate_self_test_pair(&a, &[1.0, 0.0, 0.0]).is_err());
        assert!(validate_self_test_pair(&a, &[2.0, 0.0]).is_err());
    }
}
