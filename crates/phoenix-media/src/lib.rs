//! Media decoding, tiered thumbnail packs (`T0` ThumbHash, `T1` 256px sharded pack,
//! `T2` 1024px LRU), BLAKE3 + perceptual hashing, OKLab palette extraction, and video
//! pipeline (D4, D22, D24, D25).

pub mod custom_thumb;
pub mod decode;
pub mod exif_meta;
pub mod font;
pub mod funscript;
pub mod hash;
pub mod heif;
pub mod image_copy;
pub mod ingest;
pub mod macos_overlay;
pub mod model3d;
pub mod open_with;
pub mod palette;
pub mod psd;
pub mod raw;
pub mod similarity;
pub mod svg;
pub mod thumb_store;
pub mod tray_host;
pub mod video;
pub mod win_fullscreen;
pub mod win_overlay;
