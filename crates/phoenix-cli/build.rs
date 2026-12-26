#[path = "../windows_resources.rs"]
mod windows_resources;

fn main() {
    windows_resources::compile("suzaku-cli", "Suzaku CLI");
}
