use std::path::Path;
use std::sync::Mutex;

use image::{RgbaImage, imageops};
use ort::session::Session;
use ort::value::Tensor;
use phoenix_ai::tagger::{LocalTagger, PackTagger, TagPackManifest, TaggerBackend};
use phoenix_core::{PhoenixError, Result};
use phoenix_media::decode::{DecodedImage, DefaultImageDecoder, ImageDecoder};

use super::{Install, MODEL, MODEL_ID, VOCAB, err};

const EDGE: usize = 448;
const LABEL_COUNT: usize = 10_861;

pub(super) struct Backend(Mutex<Session>);

impl Install {
    pub fn open(
        &self,
        general: f32,
        character: f32,
    ) -> std::result::Result<impl LocalTagger, String> {
        MODEL.verify(&self.model)?;
        VOCAB.verify(&self.model)?;
        self.open_verified(general, character)
    }

    pub(super) fn open_verified(
        &self,
        general: f32,
        character: f32,
    ) -> std::result::Result<PackTagger<Backend>, String> {
        let library = self.platform.library.verify(&self.runtime)?;
        if !library.is_absolute() {
            return Err("The ONNX runtime needs an absolute path".into());
        }
        ort::init_from(&library)
            .map_err(|e| format!("Could not load ONNX Runtime. {e}"))?
            .with_name("suzaku-wd3")
            .commit();
        let model_path = self.model.join(MODEL.name);
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(4));
        let session = (|| -> ort::Result<Session> {
            Session::builder()?
                .with_intra_threads(threads)?
                .with_inter_threads(1)?
                .commit_from_file(&model_path)
        })()
        .map_err(|e| format!("Could not load WD3. {e}"))?;
        let pack = PackTagger::from_manifest(
            Backend(Mutex::new(session)),
            TagPackManifest {
                model_id: MODEL_ID.to_string(),
                model_path,
                tags_csv_path: self.model.join(VOCAB.name),
                input_size: EDGE as u32,
                general_threshold: general,
                character_threshold: character,
                rating_indices: vec![0, 1, 2, 3],
            },
        )
        .map_err(err)?;
        if pack.vocab().len() != LABEL_COUNT {
            return Err("WD3 vocabulary does not match the model".into());
        }
        Ok(pack)
    }
}

fn model_error(e: impl std::fmt::Display) -> PhoenixError {
    PhoenixError::InvalidInput(format!("WD3 could not score the image. {e}"))
}

impl Backend {
    pub(super) fn test_input(&self) -> Result<Vec<f32>> {
        self.score(vec![255.0; EDGE * EDGE * 3])
    }

    fn score(&self, pixels: Vec<f32>) -> Result<Vec<f32>> {
        let mut session = self.0.lock().map_err(model_error)?;
        let input = Tensor::from_array(([1, EDGE, EDGE, 3], pixels)).map_err(model_error)?;
        let output = session.run(ort::inputs![input]).map_err(model_error)?;
        let value = output
            .values()
            .next()
            .ok_or_else(|| model_error("Missing output"))?;
        let (shape, scores) = value.try_extract_tensor::<f32>().map_err(model_error)?;
        if **shape != [1, LABEL_COUNT as i64] || scores.iter().any(|s| !(0.0..=1.0).contains(s)) {
            return Err(model_error("Unexpected score vector"));
        }
        Ok(scores.to_vec())
    }
}

impl TaggerBackend for Backend {
    fn score_image(&self, path: &Path, size: u32) -> Result<Vec<f32>> {
        let decoded = DefaultImageDecoder.decode_file(path)?;
        self.score(preprocess(decoded, size)?)
    }
}

/// The pack expects NHWC, unscaled BGR samples on white. Composite before
/// resizing to avoid transparent pixels bleeding into neighbouring colours.
/// Center the fitted raster instead of allocating a full-size square panorama.
fn preprocess(mut decoded: DecodedImage, edge: u32) -> Result<Vec<f32>> {
    let longest = decoded.width.max(decoded.height);
    if decoded.width == 0 || decoded.height == 0 || edge == 0 {
        return Err(model_error("Empty image"));
    }
    for pixel in decoded.rgba.as_chunks_mut::<4>().0 {
        let a = u32::from(pixel[3]);
        if a != 255 {
            for c in &mut pixel[..3] {
                *c = ((u32::from(*c) * a + 255 * (255 - a) + 127) / 255) as u8;
            }
            pixel[3] = 255;
        }
    }
    let src = RgbaImage::from_raw(decoded.width, decoded.height, decoded.rgba)
        .ok_or_else(|| model_error("Invalid image dimensions"))?;
    let dimension = |n| {
        (f64::from(n) * f64::from(edge) / f64::from(longest))
            .round()
            .max(1.0) as u32
    };
    let (w, h) = (dimension(src.width()), dimension(src.height()));
    let scaled = imageops::resize(&src, w, h, imageops::FilterType::CatmullRom);
    let (x0, y0) = ((edge - w) / 2, (edge - h) / 2);
    let mut bgr = vec![255.0; (edge * edge * 3) as usize];
    for (x, y, px) in scaled.enumerate_pixels() {
        let i = (3 * ((y0 + y) * edge + x0 + x)) as usize;
        bgr[i..i + 3].copy_from_slice(&[f32::from(px[2]), f32::from(px[1]), f32::from(px[0])]);
    }
    Ok(bgr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_and_padded_pixels_are_white_and_tensor_is_bgr() {
        let img = DecodedImage {
            width: 4,
            height: 1,
            rgba: vec![255, 0, 0, 255, 10, 20, 30, 0, 0, 255, 0, 128, 9, 7, 5, 255],
        };
        let data = preprocess(img, 4).unwrap();
        assert_eq!(data.len(), 48);
        assert_eq!(data[0..12], [255.0; 12]);
        assert_eq!(
            data[12..24],
            [0., 0., 255., 255., 255., 255., 127., 255., 127., 5., 7., 9.]
        );
        assert_eq!(data[24..], [255.0; 24]);
    }
}
