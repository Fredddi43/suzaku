//! Built-in AI tagging (ONNX tagger packs), SigLIP2 embeddings + HNSW search,
//! VLM / sidebar LLM client, ChangeSet planner, and idle backfill scheduler
//! (D10, D11, D12, D14, D18, D26; planned Wave 2 implementations).

pub mod client;
pub mod downloader;
pub mod embeddings;
pub mod llama_runtime;
pub mod llm;
pub mod local_models;
pub mod ocr;
pub mod planner;
pub mod process_guard;
pub mod providers;
pub mod scheduler;
pub mod stream;
pub mod tagger;
pub mod tools_fallback;
pub mod wire;
