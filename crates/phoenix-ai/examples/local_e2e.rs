//! Manual end-to-end check (not part of the test suite): installs the pinned llama.cpp runtime,
//! downloads the smallest catalogue model, runs it and chats through `ProviderClient`.
//! `cargo run -p phoenix-ai --example local_e2e -- <work-dir>`
use std::path::PathBuf;
use std::time::Duration;

use phoenix_ai::client::ProviderClient;
use phoenix_ai::llama_runtime::{
    Backend, InstallOutcome, LlamaServer, ServerConfig, check_server_binary, install_runtime,
    pick_free_port, plan_for_this_machine,
};
use phoenix_ai::llm::ChatMessage;
use phoenix_ai::local_models::{
    DownloadControl, DownloadOutcome, catalog_find, download_file, validate_local_model,
};
use phoenix_ai::providers;
use phoenix_ai::wire::ChatOptions;

fn main() {
    let work = PathBuf::from(std::env::args().nth(1).expect("work dir"));
    let control = DownloadControl::new();
    let plan = plan_for_this_machine(Backend::Cpu).unwrap();
    println!(
        "runtime plan: {:?} ({} bytes)",
        plan.archives.iter().map(|a| a.name).collect::<Vec<_>>(),
        plan.download_bytes()
    );
    let InstallOutcome::Installed(server) =
        install_runtime(&plan, &work.join("runtimes"), &control).unwrap()
    else {
        panic!("not installed")
    };
    println!("llama-server: {}", server.display());
    println!("version: {}", check_server_binary(&server).unwrap());

    let m = catalog_find("qwen3-1.7b").unwrap();
    let dest = m.model_path(&work.join("models"));
    let out = download_file(
        &m.url(&m.model),
        &dest,
        m.model.size,
        m.model.sha256,
        &control,
    )
    .unwrap();
    assert!(matches!(out, DownloadOutcome::Completed(_)));
    println!(
        "downloaded + sha256 verified: {} ({} bytes)",
        dest.display(),
        std::fs::metadata(&dest).unwrap().len()
    );
    let files = validate_local_model(&dest, None).unwrap();
    println!("gguf: arch={:?} name={:?}", files.architecture, files.name);

    let cfg = ServerConfig::new(server, dest, None, pick_free_port().unwrap());
    let s = LlamaServer::start(&cfg, &work.join("logs/llama-server.log"), None).unwrap();
    s.wait_ready(Duration::from_secs(300)).unwrap();
    println!("ready at {}", s.base_url());
    let client = ProviderClient::new(providers::find("llamacpp").unwrap(), &s.base_url(), None);
    let models = client.list_models().unwrap();
    println!(
        "models: {:?}",
        models.iter().map(|m| &m.id).collect::<Vec<_>>()
    );
    let reply = client
        .complete_with_tools(
            s.alias(),
            &[ChatMessage::new("user", "Say hello in three words.")],
            &[],
            ChatOptions {
                max_tokens: Some(600),
                temperature: Some(0.2),
                ..Default::default()
            },
        )
        .unwrap();
    println!("reply: {}", reply.content.trim());
    let report = client.test_connection(Some(s.alias())).unwrap();
    println!("test_connection: {}", report.summary);
    let detected =
        phoenix_ai::client::probe_local_server(providers::find("llamacpp").unwrap(), &s.base_url())
            .unwrap();
    println!("detected: {} {}", detected.name, detected.models.len());
    s.stop();
}
