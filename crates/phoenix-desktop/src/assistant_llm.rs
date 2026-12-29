//! The model-backed assistant: when a chat model is picked in Settings → AI Models → Task models,
//! typed prompts go to that model; with none picked the assistant keeps its built-in local
//! behaviour (see `assistant.rs`).
//!
//! * **Streaming.** The reply arrives piece by piece into a live card; Stop cancels the request
//!   and keeps what had arrived.
//! * **Tools.** The assistant's existing library actions are the model's tools: look at the view
//!   state, search, navigate, find untagged items or duplicates, summarize formats, and *propose*
//!   rating / favourite / seen changes as a ChangeSet the user approves with Apply (the model
//!   never edits anything itself). Providers and models with native function calling use it; the
//!   rest use a structured-JSON protocol (`phoenix_ai::tools_fallback`), and a model that rejects
//!   tools at run time is retried that way once.
//! * **History.** Per thread: the visible messages of the active thread are the conversation
//!   (the last 20, capped by size); tool steps within one answer are kept for that answer only.
//! * **Privacy.** The chat model is sent text, item ids and metadata (names, counts, ratings),
//!   never image bytes. The composer says which host receives them. Images only ever go through
//!   the vision task (`ai_vision`), after a confirmation when the account is remote.
//!
//! The model call runs on a worker thread; tools run on the UI thread (they read and change live
//! state), driven by [`DesktopState::drain_assistant_events`]. With no event loop to wake (tests,
//! `--snap`) every step runs inline, which is how the engine is tested against loopback servers.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use phoenix_ai::client::{ChatError, ChatErrorKind, ProviderClient, StreamOutcome};
use phoenix_ai::llm::{ChatMessage, ToolCall, ToolDefinition};
use phoenix_ai::providers::ProviderSpec;
use phoenix_ai::tools_fallback::{
    fallback_instructions, parse_fallback_reply, supports_native_tools,
};
use phoenix_ai::wire::ChatOptions;
use phoenix_core::{ChangeOp, ChangeSet, ChangeSetId, ChangeSetState};
use serde_json::{Value, json};

use crate::ai_keys::resolve_key;
use crate::ai_settings::{AiTask, provider_host, provider_is_remote};
use crate::app_control::{AppAction, apply_app_action};
use crate::state::{AssistantMessage, DesktopState};

/// Tool steps a single answer may take before the assistant stops and says so.
const MAX_ROUNDS: u32 = 4;
/// Visible messages sent as history.
const HISTORY_MESSAGES: usize = 20;
/// Characters of history sent (oldest messages are dropped first).
const HISTORY_CHARS: usize = 12_000;
/// Longest reply asked for.
const MAX_REPLY_TOKENS: u32 = 1024;

const SYSTEM_PROMPT: &str = "You are the assistant inside Suzaku, a desktop media library manager. \
You help the user find, understand and organise items in their library. Be brief and concrete. \
You only see item ids and metadata (names, counts, ratings, folders); you never see image content \
unless a tool says so. Use the tools to look at the library. You cannot change anything yourself: \
to rate, favourite or mark items seen, call the matching propose_ tool, which shows the user a \
change they can apply or reject, and say that it is waiting for their approval. Never claim a \
change has been made.";

/// Worker-shared state of the running answer.
#[derive(Default)]
struct LlmShared {
    /// Last generation handed out: an answer abandoned mid-flight can never be mistaken for the next.
    generation: u64,
    active: Option<ActiveTurn>,
    events: VecDeque<RoundEvent>,
}

struct ActiveTurn {
    generation: u64,
    /// Fixed at send time, before any tool results or conversation history are included.
    /// A frozen demo card never contacts a provider.
    target: Option<ChatTarget>,
    /// The thread the answer belongs to; switching threads cancels it.
    thread_id: String,
    /// Text streamed so far in the current round.
    text: String,
    /// "Thinking…" / "Running find_untagged_items…" for the live card.
    status: String,
    cancel: Arc<AtomicBool>,
    /// The conversation sent to the model (system prompt first).
    history: Vec<ChatMessage>,
    rounds: u32,
    /// Use the structured-JSON tool protocol instead of native function calling.
    fallback: bool,
    model: String,
}

struct RoundEvent {
    generation: u64,
    result: Result<StreamOutcome, ChatError>,
}

/// State the worker and the UI share. Cloning shares it.
#[derive(Clone, Default)]
pub struct AssistantRuntime(Arc<Mutex<LlmShared>>);

impl AssistantRuntime {
    fn lock(&self) -> MutexGuard<'_, LlmShared> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What the live card shows.
pub struct StreamView {
    pub text: String,
    pub status: String,
    pub model: String,
}

/// The model an answer would go to.
#[derive(Clone)]
pub struct ChatTarget {
    pub provider_id: String,
    pub provider_name: String,
    pub spec: &'static ProviderSpec,
    pub base_url: String,
    pub key_env: String,
    pub model: String,
    pub host: String,
    pub remote: bool,
}

// ── Tools ────────────────────────────────────────────────────────────────────────────────

fn tool(name: &str, description: &str, parameters: Value) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        parameters,
    }
}

/// The tools the model may call. Read-only except the `propose_` tools, which only create a
/// ChangeSet card the user must Apply.
pub fn assistant_tools() -> Vec<ToolDefinition> {
    let none = json!({"type": "object", "properties": {}});
    vec![
        tool(
            "get_app_state",
            "The current view: library name, item counts, open folder, search text, filters and the selected items (ids, names, ratings).",
            none.clone(),
        ),
        tool(
            "find_untagged_items",
            "Show the items that have no tag in the grid and report how many.",
            none.clone(),
        ),
        tool(
            "find_duplicates",
            "Open the duplicates view and report how many duplicate groups the library has.",
            none.clone(),
        ),
        tool(
            "summarize_formats",
            "Count the file formats of the items in the current view.",
            none.clone(),
        ),
        tool(
            "search",
            "Put text in the search box to filter the grid. An empty query clears it.",
            json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}),
        ),
        tool(
            "navigate",
            "Open a library view: all, recent, unsorted, untagged, trash, duplicates, tags, back, forward, folder:<id or name>, smart:<id or name>.",
            json!({"type":"object","properties":{"target":{"type":"string"}},"required":["target"]}),
        ),
        tool(
            "clear_filters",
            "Clear the search text and every filter.",
            none.clone(),
        ),
        tool(
            "propose_rating",
            "Propose rating the selected items 1-5 stars. The user must approve it.",
            json!({"type":"object","properties":{"rating":{"type":"integer","minimum":1,"maximum":5}},"required":["rating"]}),
        ),
        tool(
            "propose_favourite",
            "Propose marking the selected items as favourites (or removing the mark). The user must approve it.",
            json!({"type":"object","properties":{"favourite":{"type":"boolean"}},"required":["favourite"]}),
        ),
        tool(
            "propose_seen",
            "Propose marking the selected items seen or unseen. The user must approve it.",
            json!({"type":"object","properties":{"seen":{"type":"boolean"}},"required":["seen"]}),
        ),
        tool(
            "describe_image",
            "Describe the selected image with the user's vision model. If that model is not on this computer the user is asked to confirm first; the result appears in the inspector.",
            none,
        ),
    ]
}

/// What a tool call did.
struct ToolRun {
    /// The text the model gets back.
    text: String,
    proposal: Option<ChangeSet>,
}

fn args_object(call: &ToolCall) -> Result<&serde_json::Map<String, Value>, String> {
    call.arguments
        .as_object()
        .ok_or_else(|| format!("the arguments of {} were not a JSON object", call.name))
}

/// The compact, metadata-only view state handed to the model.
fn compact_state(s: &DesktopState) -> Value {
    let locked_folders = s.locked_folder_ids_set();
    let locked_set: std::collections::HashSet<phoenix_core::FolderId> =
        locked_folders.iter().copied().collect();
    let mut selected: Vec<_> = s.multi_selection.iter().copied().collect();
    if selected.is_empty() {
        selected.extend(s.selected_item);
    }
    selected.sort_by_key(|id| id.0);
    if !locked_set.is_empty() {
        if let Some(ref lib) = s.live_library {
            match lib.locked_item_ids_among(&selected, &locked_set) {
                Ok(locked_items) => selected.retain(|id| !locked_items.contains(id)),
                Err(_) => selected.clear(),
            }
        } else {
            selected.retain(|id| {
                s.store
                    .get_by_id(*id)
                    .is_some_and(|it| !it.folders.iter().any(|f| locked_set.contains(f)))
            });
        }
    }
    let items: Vec<Value> = selected
        .iter()
        .take(10)
        .map(|id| match s.store.get_by_id(*id) {
            Some(it) => json!({"id": id.0, "name": it.name, "ext": it.ext, "rating": it.rating, "favourite": it.favourite}),
            None => json!({"id": id.0}),
        })
        .collect();
    let total_items = if !locked_folders.is_empty() {
        if let Some(ref lib) = s.live_library {
            lib.library_counts_excluding(&locked_folders).total_items
        } else {
            s.total_items
        }
    } else {
        s.total_items
    };
    let active_folder_locked = s.active_folder.is_some_and(|id| s.is_folder_locked(id));
    let folder = s.active_folder.and_then(|id| s.folder(id)).map(|f| {
        let item_count = if active_folder_locked {
            0
        } else {
            f.item_count
        };
        json!({"id": f.id.0, "name": f.name, "items": item_count})
    });
    let items_in_view = if active_folder_locked {
        0
    } else {
        s.matching_items()
    };
    json!({
        "library": s.library_name,
        "total_items": total_items,
        "items_in_view": items_in_view,
        "view": format!("{:?}", s.active_view),
        "folder": folder,
        "search": s.search_query,
        "untagged_only": s.untagged_only,
        "selected_count": selected.len(),
        "selected": items,
    })
}

fn flag_proposal(
    s: &DesktopState,
    favourite: Option<bool>,
    seen: Option<bool>,
) -> (String, Option<ChangeSet>) {
    let mut ids: Vec<_> = s.multi_selection.iter().copied().collect();
    if ids.is_empty() {
        ids.extend(s.selected_item);
    }
    ids.sort_by_key(|id| id.0);
    if ids.is_empty() {
        return (
            "Select one or more items first, then ask again.".to_string(),
            None,
        );
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let (what, ops): (String, Vec<ChangeOp>) = match (favourite, seen) {
        (Some(f), _) => (
            if f { "Favourite" } else { "Unfavourite" }.to_string(),
            ids.iter()
                .map(|&item_id| ChangeOp::SetFavourite {
                    item_id,
                    favourite: f,
                })
                .collect(),
        ),
        (_, Some(v)) => (
            if v { "Mark seen" } else { "Mark unseen" }.to_string(),
            ids.iter()
                .map(|&item_id| ChangeOp::SetSeen { item_id, seen: v })
                .collect(),
        ),
        _ => return ("Nothing to propose.".to_string(), None),
    };
    let proposal = ChangeSet {
        id: ChangeSetId(9000 + s.assistant_messages.len() as u64),
        summary: format!(
            "{what} {}",
            crate::assistant::count_phrase(ids.len() as u32, "item")
        ),
        actor: "assistant".to_string(),
        created_at_ms: now,
        state: ChangeSetState::Proposed,
        ops,
    };
    (
        format!("Ready to apply: {}.", proposal.summary),
        Some(proposal),
    )
}

fn execute_tool(s: &mut DesktopState, call: &ToolCall) -> ToolRun {
    let say = |text: String| ToolRun {
        text,
        proposal: None,
    };
    let propose = |(text, proposal): (String, Option<ChangeSet>)| ToolRun {
        text: match &proposal {
            Some(_) => format!(
                "{text} It is shown to the user as a proposal and is NOT applied until they approve it."
            ),
            None => text,
        },
        proposal,
    };
    match call.name.as_str() {
        "get_app_state" => say(compact_state(s).to_string()),
        "find_untagged_items" => {
            say(crate::assistant::local_answer(s, Some("Find untagged items")).0)
        }
        "find_duplicates" => say(crate::assistant::local_answer(s, Some("Find duplicates")).0),
        "summarize_formats" => say(crate::assistant::format_summary(s)),
        "clear_filters" => say(apply_app_action(s, AppAction::ClearFilters).message),
        "search" => match args_object(call)
            .map(|a| a.get("query").and_then(Value::as_str).map(str::to_string))
        {
            Ok(Some(query)) => say(apply_app_action(
                s,
                AppAction::SetSearch {
                    query: query.chars().take(200).collect(),
                },
            )
            .message),
            Ok(None) => say("error: search needs a \"query\" string".to_string()),
            Err(e) => say(format!("error: {e}")),
        },
        "navigate" => match args_object(call)
            .map(|a| a.get("target").and_then(Value::as_str).map(str::to_string))
        {
            Ok(Some(target)) => say(apply_app_action(
                s,
                AppAction::Navigate {
                    target: target.chars().take(200).collect(),
                },
            )
            .message),
            Ok(None) => say("error: navigate needs a \"target\" string".to_string()),
            Err(e) => say(format!("error: {e}")),
        },
        "propose_rating" => {
            match args_object(call).map(|a| a.get("rating").and_then(Value::as_u64)) {
                Ok(Some(r)) if (1..=5).contains(&r) => {
                    propose(crate::assistant::rating_proposal(s, r as u8))
                }
                Ok(_) => say("error: rating must be a whole number from 1 to 5".to_string()),
                Err(e) => say(format!("error: {e}")),
            }
        }
        "propose_favourite" => match args_object(call)
            .map(|a| a.get("favourite").and_then(Value::as_bool))
        {
            Ok(Some(f)) => propose(flag_proposal(s, Some(f), None)),
            Ok(None) => say("error: propose_favourite needs a boolean \"favourite\"".to_string()),
            Err(e) => say(format!("error: {e}")),
        },
        "propose_seen" => match args_object(call).map(|a| a.get("seen").and_then(Value::as_bool)) {
            Ok(Some(v)) => propose(flag_proposal(s, None, Some(v))),
            Ok(None) => say("error: propose_seen needs a boolean \"seen\"".to_string()),
            Err(e) => say(format!("error: {e}")),
        },
        "describe_image" => match s.selected_item {
            Some(id) => say(crate::ai_vision::request_caption(
                s,
                id,
                crate::ai_vision::CaptionSource::Assistant,
            )),
            None => say("error: no image is selected".to_string()),
        },
        other => say(format!("error: there is no tool called {other}")),
    }
}

// ── History ──────────────────────────────────────────────────────────────────────────────

/// The conversation so far as the model sees it: a system prompt, then the visible messages of
/// the active thread (newest last), trimmed to a size budget.
fn history_from_thread(messages: &[AssistantMessage]) -> Vec<ChatMessage> {
    let mut kept: Vec<ChatMessage> = Vec::new();
    let mut budget = HISTORY_CHARS;
    for m in messages.iter().rev().take(HISTORY_MESSAGES) {
        let role = match m.role.as_str() {
            "user" => "user",
            "assistant" => "assistant",
            _ => continue,
        };
        let text = m.content.trim();
        if text.is_empty() {
            continue;
        }
        let cost = text.chars().count();
        if cost > budget && !kept.is_empty() {
            break;
        }
        budget = budget.saturating_sub(cost);
        kept.push(ChatMessage::new(
            role,
            text.chars().take(HISTORY_CHARS).collect::<String>(),
        ));
    }
    kept.reverse();
    // Providers require the conversation to start with a user turn.
    while kept.first().is_some_and(|m| m.role != "user") {
        kept.remove(0);
    }
    let mut out = vec![ChatMessage::new("system", SYSTEM_PROMPT)];
    out.extend(kept);
    out
}

/// The same conversation for a model with no native tools: tool-call turns become JSON replies
/// and tool results become user messages.
fn fallback_history(history: &[ChatMessage]) -> Vec<ChatMessage> {
    let tools = assistant_tools();
    let mut out: Vec<ChatMessage> = Vec::new();
    for m in history {
        match m.role.as_str() {
            "system" => {
                let mut sys = m.clone();
                sys.content = format!("{}\n\n{}", m.content, fallback_instructions(&tools));
                out.push(sys);
            }
            "assistant" if !m.tool_calls.is_empty() => {
                let call = &m.tool_calls[0];
                out.push(ChatMessage::new(
                    "assistant",
                    json!({"reply": m.content, "call": {"name": call.name, "arguments": call.arguments}}).to_string(),
                ));
            }
            "tool" => {
                let name = history
                    .iter()
                    .flat_map(|h| h.tool_calls.iter())
                    .find(|c| Some(&c.id) == m.tool_call_id.as_ref())
                    .map_or("a tool", |c| c.name.as_str());
                out.push(ChatMessage::new(
                    "user",
                    format!("Result of {name}: {}", m.content),
                ));
            }
            _ => out.push(m.clone()),
        }
    }
    out
}

// ── Starting, running and finishing an answer ────────────────────────────────────────────

impl DesktopState {
    /// The model an answer would go to, `None` when no chat model is picked (the assistant then
    /// keeps its built-in local behaviour).
    pub fn assistant_chat_target(&self) -> Option<ChatTarget> {
        let pick = self.prefs.ai_models.default_language.as_ref()?;
        let provider = self.ai_provider(&pick.provider)?;
        Some(ChatTarget {
            provider_id: provider.id.clone(),
            provider_name: provider.name.clone(),
            spec: provider.spec(),
            base_url: provider.base_url.clone(),
            key_env: provider.api_key_env.clone(),
            model: pick.model.clone(),
            host: provider_host(provider),
            remote: provider_is_remote(provider),
        })
    }

    /// Whether an answer is being produced.
    pub fn assistant_busy(&self) -> bool {
        self.assistant_rt.lock().active.is_some()
    }

    /// What the live card shows, `None` when no answer is running.
    pub fn assistant_stream_view(&self) -> Option<StreamView> {
        self.assistant_rt
            .lock()
            .active
            .as_ref()
            .map(|a| StreamView {
                text: a.text.clone(),
                status: a.status.clone(),
                model: a.model.clone(),
            })
    }

    /// Stops the running answer (Stop button, or a thread switch). What had streamed in is kept.
    pub fn cancel_assistant_turn(&mut self) {
        if let Some(a) = self.assistant_rt.lock().active.as_ref() {
            a.cancel.store(true, Ordering::Relaxed);
        }
        // A worker that has not started yet (or none, inline) never reports back.
        self.drain_assistant_events();
    }

    /// A frozen mid-answer state for `--snap` scenes: the live card with `text` so far.
    pub fn demo_streaming_turn(&mut self, model: &str, text: &str) {
        let mut shared = self.assistant_rt.lock();
        shared.active = Some(ActiveTurn {
            generation: 1,
            target: None,
            thread_id: "demo".to_string(),
            text: text.to_string(),
            status: "Thinking…".to_string(),
            cancel: Arc::new(AtomicBool::new(false)),
            history: Vec::new(),
            rounds: 0,
            fallback: false,
            model: model.to_string(),
        });
    }

    /// Drops the running answer without a trace (the user left the thread): the worker is told to
    /// stop and whatever it was producing is discarded.
    pub fn abandon_assistant_turn(&mut self) {
        let mut shared = self.assistant_rt.lock();
        if let Some(a) = shared.active.take() {
            a.cancel.store(true, Ordering::Relaxed);
        }
        shared.events.clear();
    }

    /// Sends the active thread (whose last visible message is the user's prompt) to the chat
    /// model. The caller has checked [`Self::assistant_chat_target`].
    pub fn start_assistant_turn(&mut self) {
        let Some(target) = self.assistant_chat_target() else {
            return;
        };
        if self.assistant_busy() {
            return;
        }
        let thread_id = self
            .assistant_threads
            .get(self.active_assistant_thread)
            .map_or_else(String::new, |t| t.id.clone());
        let model_info = self
            .ai_task_models(&target.provider_id, AiTask::Chat)
            .into_iter()
            .find(|m| m.id == target.model);
        let fallback = !supports_native_tools(target.spec, model_info.as_ref());
        {
            let mut shared = self.assistant_rt.lock();
            shared.generation += 1;
            let generation = shared.generation;
            shared.active = Some(ActiveTurn {
                generation,
                target: Some(target.clone()),
                thread_id,
                text: String::new(),
                status: "Thinking…".to_string(),
                cancel: Arc::new(AtomicBool::new(false)),
                history: history_from_thread(&self.assistant_messages),
                rounds: 0,
                fallback,
                model: target.model.clone(),
            });
        }
        self.spawn_assistant_round(target);
    }

    fn spawn_assistant_round(&mut self, target: ChatTarget) {
        let (generation, history, fallback, cancel) = {
            let shared = self.assistant_rt.lock();
            let Some(a) = shared.active.as_ref() else {
                return;
            };
            (
                a.generation,
                a.history.clone(),
                a.fallback,
                Arc::clone(&a.cancel),
            )
        };
        let (rt, waker, store) = (
            self.assistant_rt.clone(),
            self.waker.clone(),
            self.ai_ui.key_store.clone(),
        );
        let job = move || {
            let result = (|| -> Result<StreamOutcome, ChatError> {
                let key = resolve_key(
                    store.as_ref(),
                    &target.provider_id,
                    &target.base_url,
                    &target.key_env,
                )
                .map_err(|e| ChatError::from(phoenix_core::PhoenixError::InvalidInput(e)))?;
                let client = ProviderClient::new(target.spec, &target.base_url, key);
                let messages = if fallback {
                    fallback_history(&history)
                } else {
                    history
                };
                let tools = if fallback {
                    Vec::new()
                } else {
                    assistant_tools()
                };
                let options = ChatOptions {
                    max_tokens: Some(MAX_REPLY_TOKENS),
                    temperature: Some(0.2),
                    ..Default::default()
                };
                client.chat_stream(
                    &target.model,
                    &messages,
                    &tools,
                    options,
                    &cancel,
                    &mut |delta| {
                        // The JSON protocol's raw text is not shown while it streams.
                        if !fallback
                            && let Some(a) = rt
                                .lock()
                                .active
                                .as_mut()
                                .filter(|a| a.generation == generation)
                        {
                            a.text.push_str(delta);
                        }
                        if let Some(w) = &waker {
                            w();
                        }
                    },
                )
            })();
            rt.lock()
                .events
                .push_back(RoundEvent { generation, result });
            if let Some(w) = &waker {
                w();
            }
        };
        if self.waker.is_some() {
            if std::thread::Builder::new()
                .name("suzaku-assistant".into())
                .spawn(job)
                .is_err()
            {
                self.assistant_rt.lock().active = None;
                self.status_toast =
                    Some("Could not start the assistant's background task".to_string());
            }
        } else {
            job();
            self.drain_assistant_events();
        }
    }

    /// Applies finished rounds on the UI thread: runs the tools a round asked for and starts the
    /// next round, or finishes the answer. `true` when something changed.
    pub fn drain_assistant_events(&mut self) -> bool {
        let mut changed = false;
        loop {
            let Some(event) = self.assistant_rt.lock().events.pop_front() else {
                break;
            };
            let current = self
                .assistant_rt
                .lock()
                .active
                .as_ref()
                .map(|a| (a.generation, a.thread_id.clone()));
            let Some((generation, thread_id)) = current else {
                continue;
            };
            if generation != event.generation {
                continue;
            }
            changed = true;
            let active_thread = self
                .assistant_threads
                .get(self.active_assistant_thread)
                .map(|t| t.id.clone());
            if active_thread.as_deref() != Some(thread_id.as_str()) {
                // The user left the thread: the answer has nowhere to land.
                self.assistant_rt.lock().active = None;
                continue;
            }
            self.on_assistant_round(event.result);
        }
        changed
    }

    fn on_assistant_round(&mut self, result: Result<StreamOutcome, ChatError>) {
        let (target, fallback, rounds) = {
            let shared = self.assistant_rt.lock();
            let a = shared
                .active
                .as_ref()
                .expect("a round only finishes an active turn");
            let Some(target) = a.target.clone() else {
                return;
            };
            (target, a.fallback, a.rounds)
        };
        let outcome = match result {
            Ok(o) => o,
            Err(e) if e.kind == ChatErrorKind::ToolsUnsupported && !fallback => {
                // The model refused tools: ask again with the JSON protocol.
                if let Some(a) = self.assistant_rt.lock().active.as_mut() {
                    a.fallback = true;
                    a.text.clear();
                }
                self.spawn_assistant_round(target);
                return;
            }
            Err(e) => {
                let message = e.user_message(&target.provider_name, &target.model);
                self.finish_assistant_turn(format!("⚠ {message}"));
                return;
            }
        };
        let (reply, calls) = if fallback {
            let parsed = parse_fallback_reply(&outcome.message.content);
            (parsed.reply, parsed.call.into_iter().collect::<Vec<_>>())
        } else {
            (
                outcome.message.content.clone(),
                outcome.message.tool_calls.clone(),
            )
        };
        if outcome.cancelled {
            let text = if reply.trim().is_empty() {
                "(stopped)".to_string()
            } else {
                format!("{} … (stopped)", reply.trim_end())
            };
            self.finish_assistant_turn(text);
            return;
        }
        if calls.is_empty() {
            let text = if reply.trim().is_empty() {
                "(The model sent an empty reply.)".to_string()
            } else {
                reply
            };
            self.finish_assistant_turn(text);
            return;
        }
        if rounds + 1 >= MAX_ROUNDS {
            let text = format!(
                "{}\n\n(I stopped after {MAX_ROUNDS} steps; ask again to continue.)",
                reply.trim()
            );
            self.finish_assistant_turn(text.trim().to_string());
            return;
        }
        // Run the tools, show what the model said before them, and ask again with the results.
        if !reply.trim().is_empty() {
            self.assistant_messages.push(AssistantMessage {
                role: "assistant".to_string(),
                content: reply.trim().to_string(),
                proposal: None,
            });
        }
        let mut assistant_turn = ChatMessage::new("assistant", reply.trim());
        assistant_turn.tool_calls = calls.clone();
        let mut results: Vec<ChatMessage> = Vec::new();
        for call in &calls {
            if let Some(a) = self.assistant_rt.lock().active.as_mut() {
                a.status = format!("Running {}…", call.name);
            }
            let run = execute_tool(self, call);
            if let Some(proposal) = run.proposal {
                self.assistant_messages.push(AssistantMessage {
                    role: "assistant".to_string(),
                    content: format!("Ready to apply: {}.", proposal.summary),
                    proposal: Some(proposal),
                });
            }
            let mut tool_msg = ChatMessage::new("tool", run.text);
            tool_msg.tool_call_id = Some(call.id.clone());
            results.push(tool_msg);
        }
        {
            let mut shared = self.assistant_rt.lock();
            let Some(a) = shared.active.as_mut() else {
                return;
            };
            a.history.push(assistant_turn);
            a.history.extend(results);
            a.rounds += 1;
            a.text.clear();
            a.status = "Thinking…".to_string();
        }
        crate::assistant::sync_active_thread(self);
        self.spawn_assistant_round(target);
    }

    fn finish_assistant_turn(&mut self, text: String) {
        self.assistant_rt.lock().active = None;
        self.assistant_messages.push(AssistantMessage {
            role: "assistant".to_string(),
            content: text,
            proposal: None,
        });
        crate::assistant::sync_active_thread(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs_ext::{AiProvider, ModelRef};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    const TOOL_STREAM: &str = include_str!("../../phoenix-ai/fixtures/stream_openai_tools.sse");
    const TEXT_STREAM: &str = include_str!("../../phoenix-ai/fixtures/stream_openai_text.sse");
    const KEY: &str = "sk-test-NOT-A-REAL-KEY";

    /// One canned reply: status, content type, body.
    type Reply = (u16, &'static str, String);

    /// Serves `replies` to successive connections and returns every request it saw.
    fn serve(replies: Vec<Reply>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let join = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, content_type, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut buf = vec![0u8; 65536];
                let mut n = 0;
                loop {
                    let k = stream.read(&mut buf[n..]).unwrap_or(0);
                    n += k;
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let len = text[..split]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if n >= split + 4 + len {
                            break;
                        }
                    }
                    if k == 0 {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&buf[..n]).to_string());
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
            seen
        });
        (format!("http://{addr}/v1"), join)
    }

    fn sse(body: &str) -> Reply {
        (200, "text/event-stream", body.to_string())
    }

    fn json_reply(body: &str) -> Reply {
        (200, "application/json", body.to_string())
    }

    fn state_for(base: &str, kind: &str) -> DesktopState {
        let mut s = DesktopState::default();
        s.prefs.ai_models.providers.push(AiProvider {
            id: "acme".into(),
            name: "Acme".into(),
            base_url: base.into(),
            models: vec!["m1".into()],
            kind: kind.into(),
            ..Default::default()
        });
        s.prefs.ai_models.default_language = Some(ModelRef {
            provider: "acme".into(),
            model: "m1".into(),
        });
        s.ai_ui
            .key_store
            .set(&crate::ai_keys::key_account("acme", base), KEY)
            .unwrap();
        s
    }

    fn ask(s: &mut DesktopState, prompt: &str) {
        s.assistant_messages.push(AssistantMessage {
            role: "user".into(),
            content: prompt.into(),
            proposal: None,
        });
        s.start_assistant_turn();
    }

    fn last_text(s: &DesktopState) -> String {
        s.assistant_messages.last().unwrap().content.clone()
    }

    #[test]
    fn no_chat_model_means_the_local_assistant() {
        let s = DesktopState::default();
        assert!(s.assistant_chat_target().is_none());
        assert!(!s.assistant_busy());
    }

    #[test]
    fn a_plain_answer_streams_into_the_thread() {
        let (base, server) = serve(vec![sse(TEXT_STREAM)]);
        let mut s = state_for(&base, "custom");
        ask(&mut s, "how many untagged?");
        let requests = server.join().unwrap();
        assert_eq!(last_text(&s), "Found 12 untagged items.");
        assert!(!s.assistant_busy());
        let req = &requests[0];
        assert!(
            req.contains(r#""stream":true"#)
                && req.contains(r#""model":"m1""#)
                && req.contains("how many untagged?"),
            "{req}"
        );
        assert!(req.to_ascii_lowercase().contains(&format!(
            "authorization: bearer {}",
            KEY.to_ascii_lowercase()
        )));
        assert!(req.contains("propose_rating"), "tools are offered natively");
        assert_eq!(
            s.assistant_threads[0].messages.last().unwrap().content,
            "Found 12 untagged items.",
            "synced into the thread"
        );
    }

    #[test]
    fn tool_calls_run_and_their_results_go_back_to_the_model() {
        let (base, server) = serve(vec![sse(TOOL_STREAM), sse(TEXT_STREAM)]);
        let mut s = state_for(&base, "custom");
        ask(&mut s, "find untagged and rate the selection 4");
        let requests = server.join().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "one round for the tools, one for the answer"
        );
        let second = &requests[1];
        assert!(
            second.contains(r#""role":"tool""#)
                && second.contains("call_a")
                && second.contains("call_b"),
            "{second}"
        );
        assert!(
            second.contains("Showing") || second.contains("without any tag"),
            "find_untagged result: {second}"
        );
        assert!(
            second.contains("Select one or more items first"),
            "the rating tool reports an empty selection: {second}"
        );
        assert_eq!(last_text(&s), "Found 12 untagged items.");
        let said: Vec<&str> = s
            .assistant_messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert!(
            said.contains(&"Let me look."),
            "text before the tools stays visible: {said:?}"
        );
    }

    #[test]
    fn changing_the_chat_pick_does_not_redirect_tool_results() {
        let (base, server) = serve(vec![sse(TOOL_STREAM), sse(TEXT_STREAM)]);
        let mut s = state_for(&base, "custom");
        s.waker = Some(Arc::new(|| {}));
        ask(&mut s, "find untagged");
        // The worker has captured this turn but the UI hasn't applied its tools yet.
        s.prefs.ai_models.providers[0].base_url = "http://127.0.0.1:9/v1".into();
        s.prefs.ai_models.default_language = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while s.assistant_busy() {
            assert!(std::time::Instant::now() < deadline, "chat did not finish");
            s.drain_assistant_events();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(last_text(&s), "Found 12 untagged items.");
        let requests = server.join().unwrap();
        assert!(requests[1].contains(r#""role":"tool""#));
    }

    #[test]
    fn a_rating_tool_call_creates_a_proposal_the_user_must_apply() {
        let (base, server) = serve(vec![sse(TOOL_STREAM), sse(TEXT_STREAM)]);
        let mut s = state_for(&base, "custom");
        s.selected_item = Some(phoenix_core::ItemId(7));
        ask(&mut s, "rate it");
        let requests = server.join().unwrap();
        let proposal = s
            .assistant_messages
            .iter()
            .find_map(|m| m.proposal.clone())
            .expect("a proposal card");
        assert_eq!(
            proposal.state,
            ChangeSetState::Proposed,
            "never applied by the model"
        );
        assert_eq!(proposal.ops.len(), 1);
        assert!(matches!(
            proposal.ops[0],
            ChangeOp::SetRating { rating: 4, .. }
        ));
        assert!(
            requests[1].contains("NOT applied until they approve"),
            "{}",
            requests[1]
        );
    }

    #[test]
    fn bad_arguments_come_back_to_the_model_as_errors_not_crashes() {
        let mut s = DesktopState::default();
        let call = |name: &str, args: Value| ToolCall {
            id: "x".into(),
            name: name.into(),
            arguments: args,
        };
        assert!(
            execute_tool(&mut s, &call("propose_rating", json!({"rating": 9})))
                .text
                .contains("1 to 5")
        );
        assert!(
            execute_tool(
                &mut s,
                &call("propose_rating", Value::String("{\"rating\":".into()))
            )
            .text
            .contains("not a JSON object")
        );
        assert!(
            execute_tool(&mut s, &call("search", json!({})))
                .text
                .contains("needs a \"query\"")
        );
        assert!(
            execute_tool(&mut s, &call("rm_rf", json!({})))
                .text
                .contains("no tool called")
        );
        assert!(
            execute_tool(&mut s, &call("describe_image", json!({})))
                .text
                .contains("no image is selected")
        );
        assert!(
            execute_tool(
                &mut s,
                &call("propose_favourite", json!({"favourite": true}))
            )
            .proposal
            .is_none(),
            "nothing selected, nothing proposed"
        );
    }

    #[test]
    fn the_model_has_no_tool_that_edits_directly() {
        let names: Vec<String> = assistant_tools().into_iter().map(|t| t.name).collect();
        for forbidden in [
            "mutate_items",
            "trash",
            "delete",
            "update_setting",
            "auto_tag",
            "manage_plugin",
        ] {
            assert!(
                !names.iter().any(|n| n.contains(forbidden)),
                "{forbidden}: {names:?}"
            );
        }
        for n in &names {
            assert!(
                !n.starts_with("propose_")
                    || ["propose_rating", "propose_favourite", "propose_seen"]
                        .contains(&n.as_str())
            );
        }
        let state = compact_state(&DesktopState::default()).to_string();
        assert!(
            !state.contains("path") && !state.contains("password"),
            "{state}"
        );
    }

    #[test]
    fn a_bad_key_is_explained_and_does_not_echo_it() {
        let (base, server) = serve(vec![(
            401,
            "application/json",
            format!(r#"{{"error":{{"message":"Incorrect API key provided: {KEY}"}}}}"#),
        )]);
        let mut s = state_for(&base, "custom");
        ask(&mut s, "hi");
        server.join().unwrap();
        let text = last_text(&s);
        assert!(
            text.starts_with("⚠")
                && text.contains("did not accept the API key")
                && text.contains("Settings → AI Models"),
            "{text}"
        );
        assert!(!text.contains(KEY));
        assert!(!s.assistant_busy(), "the composer is free again");
    }

    #[test]
    fn rate_limits_and_missing_models_are_explained() {
        let (base, server) = serve(vec![(
            429,
            "application/json",
            r#"{"error":{"message":"Rate limit reached"}}"#.into(),
        )]);
        let mut s = state_for(&base, "custom");
        ask(&mut s, "hi");
        server.join().unwrap();
        assert!(
            last_text(&s).contains("too many requests"),
            "{}",
            last_text(&s)
        );

        let (base, server) = serve(vec![(
            404,
            "application/json",
            r#"{"error":{"message":"The model `m1` does not exist"}}"#.into(),
        )]);
        let mut s = state_for(&base, "custom");
        ask(&mut s, "hi");
        server.join().unwrap();
        assert!(
            last_text(&s).contains("does not have a model called “m1”"),
            "{}",
            last_text(&s)
        );
    }

    #[test]
    fn a_missing_key_says_so_before_anything_is_sent() {
        let mut s = state_for("https://api.openai.com/v1", "openai");
        s.ai_ui
            .key_store
            .delete(&crate::ai_keys::key_account(
                "acme",
                "https://api.openai.com/v1",
            ))
            .unwrap();
        ask(&mut s, "hi");
        assert!(
            last_text(&s).contains("needs an API key"),
            "{}",
            last_text(&s)
        );
    }

    #[test]
    fn a_model_that_rejects_tools_is_retried_with_the_json_protocol() {
        let fallback_reply =
            json!({"reply":"Checking.","call":{"name":"find_untagged_items","arguments":{}}})
                .to_string();
        let chunk =
            json!({"choices":[{"delta":{"content": fallback_reply},"finish_reason":"stop"}]});
        let first = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let (base, server) = serve(vec![
            (
                400,
                "application/json",
                r#"{"error":{"message":"this model does not support tools"}}"#.into(),
            ),
            sse(&first),
            sse(TEXT_STREAM),
        ]);
        let mut s = state_for(&base, "custom");
        ask(&mut s, "find untagged");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            !requests[1].contains(r#""tools""#),
            "the retry sends no tools parameter"
        );
        assert!(
            requests[1].contains("ONE JSON object"),
            "but teaches the JSON protocol"
        );
        assert!(
            requests[2].contains("Result of find_untagged_items"),
            "{}",
            requests[2]
        );
        assert_eq!(last_text(&s), "Found 12 untagged items.");
    }

    #[test]
    fn providers_without_tools_start_in_the_json_protocol() {
        let body = json!({"choices":[{"message":{"role":"assistant","content":"{\"reply\":\"Hello!\",\"call\":null}"}}]}).to_string();
        let (base, server) = serve(vec![json_reply(&body)]);
        let mut s = state_for(&base, "perplexity");
        ask(&mut s, "hi");
        let requests = server.join().unwrap();
        assert!(!requests[0].contains(r#""tools""#) && requests[0].contains("ONE JSON object"));
        assert_eq!(last_text(&s), "Hello!");
    }

    #[test]
    fn a_runaway_tool_loop_stops_with_a_note() {
        // Every round asks for another tool call.
        let loop_reply = sse(TOOL_STREAM);
        let (base, server) = serve(vec![
            loop_reply.clone(),
            loop_reply.clone(),
            loop_reply.clone(),
            loop_reply,
        ]);
        let mut s = state_for(&base, "custom");
        ask(&mut s, "loop");
        server.join().unwrap();
        assert!(
            last_text(&s).contains("I stopped after"),
            "{}",
            last_text(&s)
        );
        assert!(!s.assistant_busy());
    }

    #[test]
    fn history_is_the_active_threads_visible_messages_within_a_budget() {
        let msg = |role: &str, text: &str| AssistantMessage {
            role: role.into(),
            content: text.into(),
            proposal: None,
        };
        let h = history_from_thread(&[
            msg("assistant", "stray"),
            msg("user", "one"),
            msg("assistant", "two"),
            msg("tool", "x"),
            msg("user", "three"),
        ]);
        let roles: Vec<&str> = h.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "user"],
            "leading assistant turn and non-chat roles dropped"
        );
        let many: Vec<AssistantMessage> = (0..50)
            .map(|i| {
                msg(
                    if i % 2 == 0 { "user" } else { "assistant" },
                    &format!("m{i}"),
                )
            })
            .collect();
        assert!(history_from_thread(&many).len() <= HISTORY_MESSAGES + 1);
        let huge = vec![
            msg("user", &"x".repeat(9000)),
            msg("assistant", &"y".repeat(9000)),
            msg("user", "latest"),
        ];
        let h = history_from_thread(&huge);
        assert_eq!(h.last().unwrap().content, "latest");
        assert!(
            h.iter().map(|m| m.content.chars().count()).sum::<usize>()
                < HISTORY_CHARS + SYSTEM_PROMPT.len() + 100
        );
    }

    #[test]
    fn a_second_turn_carries_the_first_turns_messages() {
        let (base, server) = serve(vec![sse(TEXT_STREAM), sse(TEXT_STREAM)]);
        let mut s = state_for(&base, "custom");
        ask(&mut s, "first question");
        ask(&mut s, "second question");
        let requests = server.join().unwrap();
        assert!(
            requests[1].contains("first question")
                && requests[1].contains("Found 12 untagged items.")
                && requests[1].contains("second question"),
            "{}",
            requests[1]
        );
    }

    #[test]
    fn switching_threads_drops_an_answer_that_has_nowhere_to_land() {
        let mut s = state_for("http://127.0.0.1:9/v1", "custom");
        crate::assistant::sync_active_thread(&mut s);
        {
            let mut shared = s.assistant_rt.lock();
            shared.active = Some(ActiveTurn {
                generation: 1,
                target: s.assistant_chat_target(),
                thread_id: "some-other-thread".into(),
                text: String::new(),
                status: String::new(),
                cancel: Arc::new(AtomicBool::new(false)),
                history: Vec::new(),
                rounds: 0,
                fallback: false,
                model: "m1".into(),
            });
            shared.events.push_back(RoundEvent {
                generation: 1,
                result: Ok(StreamOutcome {
                    message: ChatMessage::new("assistant", "late"),
                    cancelled: false,
                }),
            });
        }
        let before = s.assistant_messages.len();
        s.drain_assistant_events();
        assert_eq!(s.assistant_messages.len(), before);
        assert!(!s.assistant_busy());
    }

    #[test]
    fn cancelling_keeps_the_partial_text() {
        let mut s = state_for("http://127.0.0.1:9/v1", "custom");
        crate::assistant::sync_active_thread(&mut s);
        let thread = s.assistant_threads[0].id.clone();
        {
            let mut shared = s.assistant_rt.lock();
            shared.active = Some(ActiveTurn {
                generation: 3,
                target: s.assistant_chat_target(),
                thread_id: thread,
                text: "Partial".into(),
                status: String::new(),
                cancel: Arc::new(AtomicBool::new(false)),
                history: Vec::new(),
                rounds: 0,
                fallback: false,
                model: "m1".into(),
            });
            shared.events.push_back(RoundEvent {
                generation: 3,
                result: Ok(StreamOutcome {
                    message: ChatMessage::new("assistant", "Partial"),
                    cancelled: true,
                }),
            });
        }
        s.drain_assistant_events();
        assert_eq!(last_text(&s), "Partial … (stopped)");
        assert!(!s.assistant_busy());
    }

    #[test]
    fn remote_targets_are_flagged_from_their_host() {
        let s = state_for("https://api.openai.com/v1", "openai");
        let t = s.assistant_chat_target().unwrap();
        assert!(t.remote && t.host == "api.openai.com");
        let local = state_for("http://127.0.0.1:8080/v1", "llamacpp");
        assert!(!local.assistant_chat_target().unwrap().remote);
    }
}
