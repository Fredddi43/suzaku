//! Optional, local prompt review. Metadata can contain an entire executable
//! workflow. We read strings only from known positive conditioning inputs and
//! never split a JSON document, UI workflow, negative prompt or model settings.

mod metadata;

use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

pub const PLUGIN_ID: &str = "comfyui-prompt-extractor";
const MAX_NODES: usize = 4096;
const MAX_TAGS: usize = 128;

pub fn extract(path: &Path) -> Result<Vec<String>, String> {
    let mut tags = Tags::default();
    metadata::read(path, &mut tags).map_err(|e| format!("Could not read image metadata. {e}"))?;
    Ok(tags.items)
}

#[derive(Default)]
struct Tags {
    items: Vec<String>,
    seen: HashSet<String>,
}

impl Tags {
    fn field(&mut self, key: &str, text: &str) {
        if key.eq_ignore_ascii_case("prompt") {
            self.comfy_graph(text);
        } else if key.eq_ignore_ascii_case("parameters") {
            self.positive_text(text);
        }
    }

    fn exif_text(&mut self, value: &str, user_comment: bool) {
        let value = value.trim_matches('\0').trim();
        if let Some((key, rest)) = value.split_once(':')
            && key.trim().eq_ignore_ascii_case("prompt")
        {
            self.comfy_graph(rest);
        } else if user_comment
            && value
                .lines()
                .any(|line| line.trim_start().starts_with("Steps:"))
        {
            // Camera notes and descriptions are not generation prompts.
            self.positive_text(value);
        }
    }

    fn comfy_graph(&mut self, raw: &str) {
        let Ok(Value::Object(graph)) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        if graph.len() > MAX_NODES {
            return;
        }
        let mut pending = Vec::new();
        for node in graph.values() {
            if matches!(
                node["class_type"].as_str(),
                Some(
                    "KSampler"
                        | "KSamplerAdvanced"
                        | "SamplerCustom"
                        | "CFGGuider"
                        | "DualCFGGuider"
                )
            ) {
                if let Some(link) = connection(&node["inputs"]["positive"]) {
                    pending.push(link);
                }
            } else if node["class_type"] == "BasicGuider"
                && let Some(link) = connection(&node["inputs"]["conditioning"])
            {
                pending.push(link);
            }
        }
        let mut visited = HashSet::new();
        while let Some((id, slot)) = pending.pop() {
            if self.items.len() >= MAX_TAGS || visited.len() >= MAX_NODES {
                break;
            }
            if slot != 0 || !visited.insert(id) {
                continue;
            }
            let Some(node) = graph.get(id) else { continue };
            let inputs = &node["inputs"];
            let Some(class) = node["class_type"].as_str() else {
                continue;
            };
            let fields: &[&str] = match class {
                "CLIPTextEncode" | "CLIPTextEncodeSDXLRefiner" => &["text"],
                "CLIPTextEncodeSDXL" => &["text_g", "text_l"],
                "CLIPTextEncodeFlux" => &["clip_l", "t5xxl"],
                "CLIPTextEncodeSD3" => &["clip_g", "clip_l", "t5xxl"],
                _ => &[],
            };
            for &field in fields {
                if let Some(text) = inputs[field].as_str() {
                    self.positive_text(text);
                }
            }
            // Do not follow arbitrary links (especially negative/clip/model).
            let links: &[&str] = match class {
                "ConditioningCombine" => &["conditioning_1", "conditioning_2"],
                "ConditioningConcat" | "ConditioningAverage" => {
                    &["conditioning_from", "conditioning_to"]
                }
                "ControlNetApplyAdvanced"
                | "InpaintModelConditioning"
                | "FluxGuidanceWithNegative" => &["positive"],
                "ControlNetApply"
                | "ConditioningSetArea"
                | "ConditioningSetAreaPercentage"
                | "ConditioningSetMask"
                | "ConditioningSetTimestepRange"
                | "FluxGuidance" => &["conditioning"],
                _ => &[],
            };
            pending.extend(links.iter().filter_map(|field| connection(&inputs[*field])));
        }
    }

    fn positive_text(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() || text.len() > 64 * 1024 {
            return;
        }
        // Settings may contain quoted filenames or JSON. Discard them before
        // checking the positive text. A1111 puts the seed on the settings line.
        let lower = text.to_ascii_lowercase();
        let end = [
            "negative prompt:",
            "steps:",
            "sampler:",
            "cfg scale:",
            "model hash:",
            "size:",
        ]
        .into_iter()
        .filter_map(|stop| lower.find(stop))
        .min()
        .unwrap_or(text.len());
        let positive = &text[..end];
        if positive.contains(['{', '}', '"', '\0'])
            || positive.starts_with("[[")
            || lower.starts_with("workflow:")
        {
            return;
        }
        // Remove networks and embeddings with their arguments *before* splitting.
        let mut plain = String::with_capacity(positive.len());
        let mut network = false;
        for line in positive.lines() {
            if line
                .trim_start()
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("seed:"))
            {
                break;
            }
            for c in line.chars() {
                match c {
                    '<' => network = true,
                    '>' => {
                        network = false;
                        plain.push(' ');
                    }
                    _ if network => {}
                    _ => plain.push(c),
                }
            }
            plain.push('\n');
        }
        for part in plain.split([',', '\n', '\r']) {
            if self.items.len() == MAX_TAGS {
                break;
            }
            let token = part.trim().trim_matches(['(', ')', '[', ']']).trim();
            let token = match token.rsplit_once(':') {
                Some((tag, weight))
                    if part.trim().starts_with('(')
                        && part.trim().ends_with(')')
                        && weight.trim().parse::<f32>().is_ok_and(f32::is_finite) =>
                {
                    tag
                }
                Some(_) => continue,
                None => token,
            };
            let name = token
                .replace('_', " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            if !(2..=48).contains(&name.chars().count())
                || name.split_whitespace().count() > 6
                || !name.chars().any(char::is_alphabetic)
                || !name
                    .chars()
                    .all(|c| c.is_alphanumeric() || " -'+".contains(c))
                || matches!(
                    name.as_str(),
                    "break"
                        | "and"
                        | "inputs"
                        | "class type"
                        | "weight dtype"
                        | "null"
                        | "false"
                        | "true"
                )
            {
                continue;
            }
            if self.seen.insert(name.clone()) {
                self.items.push(name);
            }
        }
    }
}

fn connection(link: &Value) -> Option<(&str, u64)> {
    let [id, slot] = link.as_array()?.as_slice() else {
        return None;
    };
    Some((id.as_str()?, slot.as_u64()?))
}

#[cfg(test)]
mod tests;
