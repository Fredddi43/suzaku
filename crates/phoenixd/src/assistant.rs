//! Deterministic local assistant: `POST /api/assistant/chat`, `POST /api/changeset/apply` and
//! `POST /api/changeset/undo`.
//!
//! The assistant understands a fixed set of library intents (statistics, finding untagged,
//! unseen, duplicate, top-rated or large items, folder breakdown, keyword search) and can
//! *propose* batch edits (tag, rate, favourite, move). Chat never writes: a proposal is held on
//! the server (see [`ProposalStore`]) until the client sends its id to
//! `/api/changeset/apply`, which builds a real [`ChangeSet`] and runs it through the daemon's
//! ChangeSet machinery, so every applied proposal is undoable.
//!
//! Callers that are not trusted (a paired phone, or any caller without the per-run token) get
//! their applied change sets stamped with [`MOBILE_ASSISTANT_ACTOR`], and may undo by numeric id
//! only change sets carrying that actor: desktop, CLI, MCP, autotagger and desktop assistant
//! change sets answer 403. Phone batches (`batch-…` keys) keep their own undo path.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::{Extension, Json, extract::State, http::StatusCode, response::Response};
use phoenix_core::{
    ChangeOp, ChangeSet, ChangeSetId, ChangeSetState, FolderId, ItemId, PhoenixError, Provenance,
    TagId,
};
use phoenix_db::PhoenixDb;
use phoenix_db::folders::FolderRepository;
use phoenix_protocol::RpcResponse;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};

use crate::api::{
    ApiError, Caller, IN_CHUNK, count_matching_items_in, current_session_id, external_id_map,
    folders_json, item_json, load_records, lock_db_writable, now_ms, placeholders,
    query_item_ids_in, read_db, require_writable, resolve_item_ids, run_json, snapshot, sql_err,
    storage,
};
use crate::state::DaemonState;

/// Most items a proposal or result list carries.
const MAX_ITEMS: usize = 500;
/// Items serialized in full next to a chat answer.
const PREVIEW_ITEMS: usize = 24;
/// Proposals kept at once (oldest evicted first).
const MAX_PROPOSALS: usize = 32;
/// How long a proposal stays applicable.
const PROPOSAL_TTL: Duration = Duration::from_secs(60 * 60);
/// Actor recorded on change sets an untrusted caller (a paired phone) applies. Trusted local
/// callers keep `assistant`. Untrusted callers may only undo change sets with this actor.
pub(crate) const MOBILE_ASSISTANT_ACTOR: &str = "mobile-assistant";
/// Actor recorded on change sets a trusted local caller applies through `/api/changeset/apply`.
const ASSISTANT_ACTOR: &str = "assistant";

static PROPOSAL_SEQ: AtomicU64 = AtomicU64::new(0);

/// What an applied proposal will do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalAction {
    Tag { name: String },
    Rate { stars: u8 },
    Favourite { favourite: bool },
    Move { folder: u32, from: Option<u32> },
}

impl ProposalAction {
    fn kind(&self) -> &'static str {
        match self {
            Self::Tag { .. } => "tag",
            Self::Rate { .. } => "rate",
            Self::Favourite { favourite: true } => "favourite",
            Self::Favourite { favourite: false } => "unfavourite",
            Self::Move { .. } => "move",
        }
    }
}

/// A stored, not yet applied assistant proposal.
#[derive(Debug, Clone)]
pub struct Proposal {
    pub id: String,
    pub summary: String,
    pub item_ids: Vec<u32>,
    pub action: ProposalAction,
    created: Instant,
}

/// Bounded, expiring store of proposals.
#[derive(Default)]
pub struct ProposalStore {
    order: VecDeque<String>,
    map: HashMap<String, Proposal>,
}

impl Proposal {
    /// Builds a proposal for store tests.
    #[cfg(test)]
    pub fn for_test(id: String, action: ProposalAction) -> Self {
        Self {
            id,
            summary: String::new(),
            item_ids: Vec::new(),
            action,
            created: Instant::now(),
        }
    }
}

impl ProposalStore {
    pub fn insert(&mut self, proposal: Proposal) {
        self.purge_expired();
        while self.order.len() >= MAX_PROPOSALS {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(proposal.id.clone());
        self.map.insert(proposal.id.clone(), proposal);
    }

    /// Removes and returns an unexpired proposal.
    pub fn take(&mut self, id: &str) -> Option<Proposal> {
        self.purge_expired();
        self.order.retain(|known| known != id);
        self.map.remove(id)
    }

    fn purge_expired(&mut self) {
        let now = Instant::now();
        let expired: Vec<String> = self
            .map
            .iter()
            .filter(|(_, proposal)| now.duration_since(proposal.created) > PROPOSAL_TTL)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            self.map.remove(&id);
            self.order.retain(|known| known != &id);
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

// ---------------------------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------------------------

fn words(message: &str) -> Vec<String> {
    message
        .to_lowercase()
        .split(|ch: char| !(ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '#' | '\'')))
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect()
}

fn has_any(words: &[String], candidates: &[&str]) -> bool {
    words.iter().any(|word| candidates.contains(&word.as_str()))
}

fn contains_phrase(message: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|phrase| message.contains(phrase))
}

/// Text between quotes, if any (`"cats"`, `'cats'`, `“cats”`).
fn quoted(message: &str) -> Option<String> {
    for (open, close) in [('"', '"'), ('\'', '\''), ('“', '”'), ('‘', '’')] {
        if let Some(start) = message.find(open) {
            let rest = &message[start + open.len_utf8()..];
            if let Some(end) = rest.find(close) {
                let text = rest[..end].trim();
                if !text.is_empty() {
                    return Some(text.to_string());
                }
            }
        }
    }
    None
}

/// Text after the last occurrence of any marker, cut at the first stop word.
fn after_marker(message: &str, markers: &[&str], stops: &[&str]) -> Option<String> {
    let lower = message.to_lowercase();
    let (position, marker) = markers
        .iter()
        .filter_map(|marker| lower.rfind(marker).map(|position| (position, *marker)))
        .max_by_key(|(position, _)| *position)?;
    // `lower` and `message` can differ in byte length for exotic characters; fall back safely.
    let rest = message.get(position + marker.len()..)?;
    let mut taken: Vec<&str> = Vec::new();
    for word in rest.split_whitespace() {
        if stops.contains(&word.to_lowercase().as_str()) && !taken.is_empty() {
            break;
        }
        taken.push(word);
    }
    let text = taken
        .join(" ")
        .trim_matches(|ch: char| ch.is_ascii_punctuation() && ch != '#' && ch != '_')
        .trim()
        .to_string();
    (!text.is_empty()).then_some(text)
}

/// Selector parameters shared by read and edit intents (the `item/list` query vocabulary).
#[derive(Debug, Default)]
struct Selector {
    params: HashMap<String, String>,
    description: Vec<String>,
    /// Folder named by "in folder X" (numeric id), used by `move`.
    folder: Option<u32>,
    from_context: bool,
}

fn parse_selector(
    db: &PhoenixDb,
    message: &str,
    tokens: &[String],
    context: &[u32],
) -> Result<Selector, ApiError> {
    let mut selector = Selector::default();
    let lower = message.to_lowercase();
    let set = |selector: &mut Selector, key: &str, value: &str, text: &str| {
        selector.params.insert(key.to_string(), value.to_string());
        selector.description.push(text.to_string());
    };

    if !context.is_empty()
        && has_any(
            tokens,
            &[
                "these",
                "selected",
                "selection",
                "them",
                "those",
                "this",
                "current",
            ],
        )
    {
        selector.from_context = true;
        selector.description.push("the selected items".into());
        return Ok(selector);
    }
    if has_any(tokens, &["untagged"]) || contains_phrase(&lower, &["no tags", "without tags"]) {
        set(&mut selector, "untagged", "true", "untagged");
    }
    if has_any(tokens, &["unseen", "new", "unviewed"])
        || contains_phrase(&lower, &["not seen", "not viewed"])
    {
        set(&mut selector, "unseen", "true", "unseen");
    }
    if has_any(tokens, &["unrated"]) {
        set(&mut selector, "unrated", "true", "unrated");
    }
    if has_any(tokens, &["videos", "video", "movies", "clips"]) {
        set(&mut selector, "kind", "video", "video");
    } else if has_any(tokens, &["gifs", "gif", "animated"]) {
        set(&mut selector, "kind", "animated_image", "animated");
    } else if has_any(tokens, &["images", "image", "photos", "pictures", "pics"]) {
        set(&mut selector, "kind", "image", "image");
    }
    if has_any(
        tokens,
        &["favourites", "favorites", "favourited", "favorited"],
    ) && !has_any(
        tokens,
        &["favourite", "favorite", "unfavourite", "unfavorite"],
    ) {
        set(&mut selector, "favourite", "true", "favourite");
    }
    for token in tokens {
        if let Some(ext) = token.strip_prefix('.')
            && (2..=5).contains(&ext.len())
            && ext.chars().all(|ch| ch.is_ascii_alphanumeric())
        {
            set(&mut selector, "ext", ext, &format!(".{ext}"));
        }
    }
    if has_any(tokens, &["portrait"]) {
        set(&mut selector, "orientation", "portrait", "portrait");
    } else if has_any(tokens, &["landscape"]) {
        set(&mut selector, "orientation", "landscape", "landscape");
    } else if has_any(tokens, &["square"]) {
        set(&mut selector, "orientation", "square", "square");
    }
    if let Some(name) = after_marker(
        message,
        &["in folder ", "from folder ", "inside folder "],
        &["to", "as", "with", "and", "that", "into"],
    ) && let Some((id, label)) = find_folder(db, &name)?
    {
        selector.folder = Some(id);
        set(
            &mut selector,
            "folders",
            &id.to_string(),
            &format!("in folder {label}"),
        );
        selector
            .params
            .insert("includeSubfolders".into(), "true".into());
    }
    if let Some(tag) = after_marker(message, &["tagged "], &["and", "with", "to", "as"])
        && !has_any(tokens, &["untagged"])
    {
        set(&mut selector, "tags", &tag, &format!("tagged {tag}"));
    }
    Ok(selector)
}

/// Finds a folder by (case-insensitive) name; exact matches win over substring matches.
fn find_folder(db: &PhoenixDb, name: &str) -> Result<Option<(u32, String)>, ApiError> {
    let name = name
        .trim()
        .trim_matches(|ch| matches!(ch, '"' | '\'' | '“' | '”'));
    if name.is_empty() {
        return Ok(None);
    }
    let exact: Option<(i64, String)> = db
        .conn()
        .query_row(
            "SELECT id, name FROM folders WHERE name = ?1 COLLATE NOCASE ORDER BY id LIMIT 1",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_err("find folder"))?;
    if let Some((id, label)) = exact {
        return Ok(Some((id as u32, label)));
    }
    let pattern = phoenix_db::search::like_pattern(name);
    let partial: Option<(i64, String)> = db
        .conn()
        .query_row(
            "SELECT id, name FROM folders WHERE name LIKE ?1 ESCAPE '\\'
             ORDER BY length(name), id LIMIT 1",
            [pattern],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_err("find folder"))?;
    Ok(partial.map(|(id, label)| (id as u32, label)))
}

#[derive(Debug)]
enum Intent {
    Stats,
    Duplicates,
    FolderBreakdown,
    List,
}

fn detect_edit(message: &str, tokens: &[String]) -> Option<(ProposalAction, String)> {
    let lower = message.to_lowercase();
    let first = tokens.first().map(String::as_str).unwrap_or_default();

    let rate_verb = matches!(first, "rate" | "rating" | "set")
        || contains_phrase(&lower, &["rate ", "rating of", "set rating", "give "]);
    if rate_verb || tokens.iter().any(|t| t == "stars" || t == "star") {
        let stars = tokens.iter().enumerate().find_map(|(index, token)| {
            let digit = token.parse::<u8>().ok().filter(|n| (0..=5).contains(n))?;
            let next = tokens
                .get(index + 1)
                .map(String::as_str)
                .unwrap_or_default();
            let prev = tokens
                .get(index.wrapping_sub(1))
                .map(String::as_str)
                .unwrap_or_default();
            (matches!(next, "star" | "stars") || matches!(prev, "rating" | "to" | "as"))
                .then_some(digit)
        });
        if rate_verb && let Some(stars) = stars {
            return Some((ProposalAction::Rate { stars }, String::new()));
        }
    }
    if matches!(first, "unfavourite" | "unfavorite" | "unlike")
        || contains_phrase(&lower, &["remove from favourites", "remove from favorites"])
    {
        return Some((
            ProposalAction::Favourite { favourite: false },
            String::new(),
        ));
    }
    if matches!(first, "favourite" | "favorite" | "like")
        || contains_phrase(
            &lower,
            &[
                "mark as favourite",
                "mark as favorite",
                "add to favourites",
                "add to favorites",
            ],
        )
    {
        return Some((ProposalAction::Favourite { favourite: true }, String::new()));
    }
    if matches!(first, "tag" | "label")
        || contains_phrase(&lower, &["add tag", "tag them", "tag these", "tag all"])
    {
        let name = quoted(message).or_else(|| {
            after_marker(
                message,
                &[" as ", " with ", "add tag ", " tag ", "tag "],
                &["to", "and", "in", "from"],
            )
        })?;
        let name = name.trim_start_matches('#').trim().to_string();
        if !name.is_empty() && name.len() <= 80 {
            return Some((ProposalAction::Tag { name: name.clone() }, name));
        }
    }
    if matches!(first, "move" | "put" | "file" | "add")
        && (lower.contains(" to ") || lower.contains(" into "))
    {
        let destination = quoted(message).or_else(|| {
            after_marker(
                message,
                &[
                    " to folder ",
                    " into folder ",
                    " to the folder ",
                    " into ",
                    " to ",
                ],
                &[],
            )
        })?;
        let destination = destination
            .trim_start_matches("folder ")
            .trim_start_matches("the ")
            .trim()
            .to_string();
        if !destination.is_empty() {
            return Some((
                ProposalAction::Move {
                    folder: 0,
                    from: None,
                },
                destination,
            ));
        }
    }
    None
}

fn detect_query(tokens: &[String], lower: &str) -> Intent {
    if has_any(
        tokens,
        &[
            "stats",
            "statistics",
            "summary",
            "overview",
            "summarize",
            "summarise",
        ],
    ) || contains_phrase(
        lower,
        &[
            "how many items",
            "how big",
            "library size",
            "about my library",
        ],
    ) {
        return Intent::Stats;
    }
    if has_any(tokens, &["duplicate", "duplicates", "dupes", "dupe"]) {
        return Intent::Duplicates;
    }
    if contains_phrase(
        lower,
        &[
            "folder breakdown",
            "folders breakdown",
            "biggest folders",
            "largest folders",
            "top folders",
            "per folder",
            "by folder",
        ],
    ) || (has_any(tokens, &["folders"])
        && has_any(tokens, &["breakdown", "overview", "list", "sizes"]))
    {
        return Intent::FolderBreakdown;
    }
    Intent::List
}

fn keyword_from(message: &str, tokens: &[String]) -> Option<String> {
    if let Some(text) = quoted(message) {
        return Some(text);
    }
    let triggered = has_any(
        tokens,
        &[
            "find",
            "search",
            "show",
            "look",
            "list",
            "get",
            "named",
            "called",
            "matching",
            "containing",
        ],
    );
    if !triggered {
        return None;
    }
    const FILLER: &[&str] = &[
        "find",
        "search",
        "for",
        "show",
        "me",
        "all",
        "my",
        "the",
        "a",
        "an",
        "of",
        "with",
        "items",
        "item",
        "files",
        "file",
        "look",
        "list",
        "get",
        "named",
        "called",
        "matching",
        "containing",
        "that",
        "are",
        "is",
        "in",
        "from",
        "folder",
        "untagged",
        "unseen",
        "new",
        "unrated",
        "videos",
        "video",
        "movies",
        "clips",
        "gifs",
        "gif",
        "animated",
        "images",
        "image",
        "photos",
        "pictures",
        "pics",
        "favourites",
        "favorites",
        "top",
        "rated",
        "best",
        "large",
        "largest",
        "biggest",
        "big",
        "newest",
        "latest",
        "recent",
        "random",
        "portrait",
        "landscape",
        "square",
        "tagged",
        "please",
        "and",
        "unviewed",
        "not",
        "seen",
        "stuff",
        "something",
        "up",
    ];
    let remaining: Vec<&String> = tokens
        .iter()
        .filter(|token| !FILLER.contains(&token.as_str()) && !token.starts_with('.'))
        .collect();
    if remaining.is_empty() || remaining.len() > 6 {
        return None;
    }
    Some(
        remaining
            .iter()
            .map(|word| word.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

// ---------------------------------------------------------------------------------------------
// Chat
// ---------------------------------------------------------------------------------------------

/// External ids of the given items that exist, in input order.
fn external_ids(db: &PhoenixDb, ids: &[u32]) -> Result<Vec<String>, ApiError> {
    let mut map = external_id_map(db, ids)?;
    Ok(ids.iter().filter_map(|id| map.remove(id)).collect())
}

fn chat_response(
    db: &PhoenixDb,
    reply: String,
    intent: &str,
    ids: &[u32],
    total: u64,
    stats: Option<Value>,
    proposal: Option<Value>,
) -> Result<Value, ApiError> {
    let ids = &ids[..ids.len().min(MAX_ITEMS)];
    // Only the preview needs full records; every listed id only needs its external id.
    let external = external_id_map(db, ids)?;
    let existing: Vec<u32> = ids
        .iter()
        .copied()
        .filter(|id| external.contains_key(id))
        .collect();
    let preview_ids = &existing[..existing.len().min(PREVIEW_ITEMS)];
    let preview: Vec<Value> = load_records(db, preview_ids)?
        .iter()
        .map(item_json)
        .collect();
    let item_ids: Vec<&String> = existing.iter().filter_map(|id| external.get(id)).collect();
    let mut data = json!({
        "reply": reply,
        "intent": intent,
        "items": preview,
        "itemIds": item_ids,
        "total": total,
    });
    if let Some(stats) = stats {
        data["stats"] = stats;
    }
    if let Some(proposal) = proposal {
        data["proposal"] = proposal;
    }
    Ok(data)
}

/// Library totals in one pass over `items` (plus two table counts). "Untagged" means no
/// confirmed tag; the `NOT EXISTS` probe only runs for active items (`CASE` is lazy).
const LIBRARY_STATS_SQL: &str = "SELECT
        COALESCE(SUM(i.trashed_at_ms IS NULL), 0),
        COALESCE(SUM(i.trashed_at_ms IS NULL AND i.kind = 'image'), 0),
        COALESCE(SUM(i.trashed_at_ms IS NULL AND i.kind = 'animated_image'), 0),
        COALESCE(SUM(i.trashed_at_ms IS NULL AND i.kind = 'video'), 0),
        COALESCE(SUM(i.trashed_at_ms IS NULL AND i.kind = 'other'), 0),
        COALESCE(SUM(i.trashed_at_ms IS NULL AND i.favourite = 1), 0),
        COALESCE(SUM(i.trashed_at_ms IS NULL AND i.seen = 0), 0),
        COALESCE(SUM(i.trashed_at_ms IS NULL AND i.rating = 0), 0),
        COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NULL AND NOT EXISTS (
            SELECT 1 FROM item_tags it WHERE it.item_id = i.id AND it.suggested = 0
        ) THEN 1 ELSE 0 END), 0),
        COALESCE(SUM(i.trashed_at_ms IS NOT NULL), 0),
        (SELECT COUNT(*) FROM folders),
        (SELECT COUNT(*) FROM tags),
        COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NULL THEN i.size_bytes END), 0)
    FROM items i";

fn library_stats(
    state: &DaemonState,
    db: &PhoenixDb,
    session_id: Option<u64>,
) -> Result<Value, ApiError> {
    const KEYS: [&str; 13] = [
        "totalItems",
        "images",
        "animatedImages",
        "videos",
        "other",
        "favourites",
        "unseen",
        "unrated",
        "untagged",
        "trashed",
        "folders",
        "tags",
        "totalBytes",
    ];
    let locked_ids = state
        .locked_folder_ids_for(db, session_id)
        .map_err(storage)?;
    if locked_ids.is_empty() {
        let values = db
            .conn()
            .query_row(LIBRARY_STATS_SQL, [], |row| {
                (0..KEYS.len())
                    .map(|index| row.get::<_, i64>(index))
                    .collect::<rusqlite::Result<Vec<i64>>>()
            })
            .map_err(sql_err("assistant stats"))?;
        return Ok(Value::Object(
            KEYS.iter()
                .zip(values)
                .map(|(key, value)| ((*key).to_string(), json!(value)))
                .collect(),
        ));
    }

    let mut item_sql = String::from(
        "SELECT
            COALESCE(SUM(i.trashed_at_ms IS NULL), 0),
            COALESCE(SUM(i.trashed_at_ms IS NULL AND i.kind = 'image'), 0),
            COALESCE(SUM(i.trashed_at_ms IS NULL AND i.kind = 'animated_image'), 0),
            COALESCE(SUM(i.trashed_at_ms IS NULL AND i.kind = 'video'), 0),
            COALESCE(SUM(i.trashed_at_ms IS NULL AND i.kind = 'other'), 0),
            COALESCE(SUM(i.trashed_at_ms IS NULL AND i.favourite = 1), 0),
            COALESCE(SUM(i.trashed_at_ms IS NULL AND i.seen = 0), 0),
            COALESCE(SUM(i.trashed_at_ms IS NULL AND i.rating = 0), 0),
            COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NULL AND NOT EXISTS (
                SELECT 1 FROM item_tags it WHERE it.item_id = i.id AND it.suggested = 0
            ) THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(i.trashed_at_ms IS NOT NULL), 0),
            COALESCE(SUM(CASE WHEN i.trashed_at_ms IS NULL THEN i.size_bytes END), 0)
        FROM items i WHERE 1 = 1",
    );
    let mut item_args = Vec::new();
    crate::api::append_excluded_folders_clause(&mut item_sql, &mut item_args, "i.id", &locked_ids);
    let item_vals = db
        .conn()
        .query_row(&item_sql, rusqlite::params_from_iter(item_args), |row| {
            (0..11)
                .map(|index| row.get::<_, i64>(index))
                .collect::<rusqlite::Result<Vec<i64>>>()
        })
        .map_err(sql_err("assistant filtered stats"))?;

    let mut folders_sql = String::from("SELECT COUNT(*) FROM folders f WHERE 1 = 1");
    let mut folders_args = Vec::new();
    crate::api::append_excluded_folder_id_clause(
        &mut folders_sql,
        &mut folders_args,
        "f.id",
        &locked_ids,
    );
    let visible_folders: i64 = db
        .conn()
        .query_row(
            &folders_sql,
            rusqlite::params_from_iter(folders_args),
            |row| row.get(0),
        )
        .map_err(sql_err("assistant filtered folders"))?;
    let visible_tags = crate::api::count_visible_tags(db, &locked_ids)?;

    let values = [
        item_vals[0],
        item_vals[1],
        item_vals[2],
        item_vals[3],
        item_vals[4],
        item_vals[5],
        item_vals[6],
        item_vals[7],
        item_vals[8],
        item_vals[9],
        visible_folders,
        visible_tags,
        item_vals[10],
    ];
    Ok(Value::Object(
        KEYS.iter()
            .zip(values)
            .map(|(key, value)| ((*key).to_string(), json!(value)))
            .collect(),
    ))
}

fn human_bytes(bytes: i64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes.max(0) as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", units[unit])
    }
}

fn duplicate_groups(db: &PhoenixDb) -> Result<Vec<Vec<u32>>, ApiError> {
    let mut stmt = db
        .conn()
        .prepare(
            "SELECT GROUP_CONCAT(id) FROM items
             WHERE blake3_hash IS NOT NULL AND trashed_at_ms IS NULL
             GROUP BY blake3_hash HAVING COUNT(*) > 1 ORDER BY MIN(id) LIMIT 200",
        )
        .map_err(sql_err("prepare duplicate groups"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(sql_err("query duplicate groups"))?;
    let mut groups = Vec::new();
    for row in rows {
        let text = row.map_err(sql_err("read duplicate group"))?;
        // `GROUP_CONCAT` order follows whichever index the planner walks; list ids ascending.
        let mut group: Vec<u32> = text
            .split(',')
            .filter_map(|id| id.parse::<u32>().ok())
            .collect();
        group.sort_unstable();
        groups.push(group);
    }
    Ok(groups)
}

pub fn chat_impl(state: &DaemonState, body: &Value) -> Result<Value, ApiError> {
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ApiError::bad_request("message is required"))?;
    if message.len() > 2000 {
        return Err(ApiError::bad_request("message is too long"));
    }
    let context_raw: Vec<String> = match body.get("itemIds") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(|value| match value {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .take(MAX_ITEMS * 4)
            .collect(),
        Some(_) => return Err(ApiError::bad_request("itemIds must be an array")),
    };

    // Chat never writes, so it reads from the WAL reader pool inside one snapshot instead of
    // holding the writer mutex (which would stall every concurrent daemon write).
    let session_id = current_session_id();
    let db = read_db(state)?;
    let _snapshot = snapshot(&db)?;
    let mut context = resolve_item_ids(&db, &context_raw)?;
    if !context.is_empty() {
        let context_items: Vec<ItemId> = context.iter().copied().map(ItemId).collect();
        let locked = state
            .locked_item_ids_among(&db, session_id, &context_items)
            .map_err(storage)?;
        if !locked.is_empty() {
            context.retain(|&id| !locked.contains(&ItemId(id)));
        }
    }
    let lower = message.to_lowercase();
    let tokens = words(message);

    // Edits: propose, never apply.
    if let Some((action, label)) = detect_edit(message, &tokens) {
        let selector = parse_selector(&db, message, &tokens, &context)?;
        return propose(state, &db, action, &label, selector, &context);
    }

    let selector = parse_selector(&db, message, &tokens, &context)?;
    match detect_query(&tokens, &lower) {
        Intent::Stats => {
            let stats = library_stats(state, &db, session_id)?;
            let reply = format!(
                "Your library has {} items ({} images, {} animated, {} videos, {} other), {} in total. {} are favorites, {} unseen, {} untagged and {} unrated; {} are in the trash. There are {} folders and {} tags.",
                stats["totalItems"],
                stats["images"],
                stats["animatedImages"],
                stats["videos"],
                stats["other"],
                human_bytes(stats["totalBytes"].as_i64().unwrap_or(0)),
                stats["favourites"],
                stats["unseen"],
                stats["untagged"],
                stats["unrated"],
                stats["trashed"],
                stats["folders"],
                stats["tags"],
            );
            chat_response(&db, reply, "stats", &[], 0, Some(stats), None)
        }
        Intent::Duplicates => {
            let mut groups = duplicate_groups(&db)?;
            let all_dup_ids: Vec<ItemId> = groups.iter().flatten().copied().map(ItemId).collect();
            if !all_dup_ids.is_empty() {
                let locked = state
                    .locked_item_ids_among(&db, session_id, &all_dup_ids)
                    .map_err(storage)?;
                if !locked.is_empty() {
                    for group in &mut groups {
                        group.retain(|&id| !locked.contains(&ItemId(id)));
                    }
                }
            }
            groups.retain(|group| group.len() >= 2);
            let flat: Vec<u32> = groups.iter().flatten().copied().collect();
            let reply = if groups.is_empty() {
                "No exact duplicates found (items with the same content hash).".to_string()
            } else {
                format!(
                    "Found {} groups of exact duplicates covering {} items. Showing the first ones.",
                    groups.len(),
                    flat.len()
                )
            };
            let shown: Vec<u32> = groups.iter().take(50).flatten().copied().collect();
            let external = external_id_map(&db, &shown)?;
            let external_groups: Vec<Vec<&String>> = groups
                .iter()
                .take(50)
                .map(|group| group.iter().filter_map(|id| external.get(id)).collect())
                .collect();
            let stats = json!({ "groups": external_groups, "groupCount": groups.len() });
            chat_response(
                &db,
                reply,
                "duplicates",
                &flat,
                flat.len() as u64,
                Some(stats),
                None,
            )
        }
        Intent::FolderBreakdown => {
            let folders = db.list_folders().map_err(storage)?;
            let mut rows = folders_json(&folders);
            rows.sort_by_key(|row| {
                std::cmp::Reverse(row["recursiveItemCount"].as_u64().unwrap_or(0))
            });
            rows.truncate(15);
            let lines: Vec<String> = rows
                .iter()
                .map(|row| {
                    format!(
                        "{} ({} items, {} with subfolders)",
                        row["name"].as_str().unwrap_or("?"),
                        row["itemCount"],
                        row["recursiveItemCount"]
                    )
                })
                .collect();
            let reply = if lines.is_empty() {
                "There are no folders yet.".to_string()
            } else {
                format!("Largest folders: {}.", lines.join("; "))
            };
            let stats = json!({
                "folders": rows.iter().map(|row| json!({
                    "id": row["id"], "name": row["name"],
                    "itemCount": row["itemCount"], "recursiveItemCount": row["recursiveItemCount"],
                })).collect::<Vec<_>>()
            });
            chat_response(
                &db,
                reply,
                "folder_breakdown",
                &[],
                rows.len() as u64,
                Some(stats),
                None,
            )
        }
        Intent::List => list_intent(state, &db, message, &tokens, &lower, selector, &context),
    }
}

fn list_intent(
    state: &DaemonState,
    db: &PhoenixDb,
    message: &str,
    tokens: &[String],
    lower: &str,
    selector: Selector,
    context: &[u32],
) -> Result<Value, ApiError> {
    if selector.from_context {
        let ids: Vec<u32> = context.iter().copied().take(MAX_ITEMS).collect();
        return chat_response(
            db,
            format!("Here are the {} selected items.", ids.len()),
            "selection",
            &ids,
            context.len() as u64,
            None,
            None,
        );
    }
    let mut params = selector.params.clone();
    let mut label: Vec<String> = selector.description.clone();
    let mut intent = "find";
    let mut modified = false;
    if contains_phrase(
        lower,
        &[
            "top rated",
            "best rated",
            "highest rated",
            "five star",
            "5 star",
            "top-rated",
        ],
    ) {
        params.insert("minRating".into(), "4".into());
        params.insert("orderBy".into(), "-RATING".into());
        label.insert(0, "top-rated (4+ stars)".into());
        intent = "top_rated";
        modified = true;
    }
    if has_any(
        tokens,
        &["large", "largest", "biggest", "big", "huge", "heavy"],
    ) {
        params.insert("orderBy".into(), "-FILESIZE".into());
        if !params.contains_key("kind") && contains_phrase(lower, &["video"]) {
            params.insert("kind".into(), "video".into());
        }
        label.insert(0, "largest".into());
        intent = if params.get("kind").map(String::as_str) == Some("video") {
            "large_videos"
        } else {
            "large_files"
        };
        modified = true;
    }
    if has_any(tokens, &["newest", "latest", "recent", "recently"]) {
        params.insert("orderBy".into(), "-CREATED".into());
        label.insert(0, "newest".into());
        modified = true;
    }
    if has_any(tokens, &["random", "surprise"]) {
        params.insert("orderBy".into(), "RANDOM".into());
        label.insert(0, "random".into());
        modified = true;
    }
    if params.contains_key("untagged") && intent == "find" {
        intent = "untagged";
    } else if params.contains_key("unseen") && intent == "find" {
        intent = "unseen";
    }
    if let Some(keyword) = keyword_from(message, tokens) {
        label.push(format!("matching “{keyword}”"));
        params.insert("keyword".into(), keyword);
        modified = true;
    }
    if params.is_empty() || (!modified && selector.params.is_empty()) {
        return chat_response(
            db,
            "I can summarize your library (“stats”), find untagged, unseen, duplicate, top-rated or large items, break down folders, search by keyword, and propose batch edits like “tag untagged images as portrait”, “rate these 5 stars”, “favorite unseen videos” or “move these to folder Cosplay”. Nothing changes until you apply a proposal.".into(),
            "help",
            &[],
            0,
            None,
            None,
        );
    }
    let session_id = current_session_id();
    let total = count_matching_items_in(state, db, session_id, &params)?;
    let ids = query_item_ids_in(state, db, session_id, &params, MAX_ITEMS, 0)?;
    let reply = if total == 0 {
        format!("No items match ({}).", label.join(", "))
    } else {
        format!(
            "{total} item{} match ({}). Showing {}.",
            if total == 1 { "" } else { "s" },
            label.join(", "),
            ids.len().min(PREVIEW_ITEMS)
        )
    };
    chat_response(db, reply, intent, &ids, total, None, None)
}

fn next_proposal_id() -> String {
    format!(
        "p-{:x}-{}",
        now_ms(),
        PROPOSAL_SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn propose(
    state: &DaemonState,
    db: &PhoenixDb,
    mut action: ProposalAction,
    label: &str,
    selector: Selector,
    context: &[u32],
) -> Result<Value, ApiError> {
    // Resolve the move destination now, so a typo is reported in chat rather than at apply time.
    let session_id = current_session_id();
    if let ProposalAction::Move { folder, from } = &mut action {
        let (destination, _) = find_folder(db, label)?.ok_or_else(|| {
            ApiError::bad_request(format!("I could not find a folder called “{label}”."))
        })?;
        crate::api::ensure_folder_unlocked(state, db, session_id, FolderId(destination))?;
        *folder = destination;
        *from = selector.folder.filter(|source| *source != destination);
        if let Some(source) = *from {
            crate::api::ensure_folder_unlocked(state, db, session_id, FolderId(source))?;
        }
    }

    let ids: Vec<u32> = if selector.from_context {
        context.iter().copied().take(MAX_ITEMS).collect()
    } else if selector.params.is_empty() {
        return chat_response(
            db,
            "Tell me which items to change: for example “untagged images”, “unseen videos”, “in folder X”, or select items in the app and say “these”.".into(),
            "needs_selection",
            &[],
            0,
            None,
            None,
        );
    } else {
        query_item_ids_in(
            state,
            db,
            current_session_id(),
            &selector.params,
            MAX_ITEMS,
            0,
        )?
    };
    let matched_total = if selector.from_context {
        context.len() as u64
    } else {
        count_matching_items_in(state, db, current_session_id(), &selector.params)?
    };

    // Keep only the items the action would actually change.
    let effective = effective_items(db, &action, &ids)?;
    let target = selector.description.join(", ");
    if effective.is_empty() {
        return chat_response(
            db,
            format!("Nothing to do: none of the {matched_total} matching items would change."),
            "no_change",
            &[],
            matched_total,
            None,
            None,
        );
    }
    let what = match &action {
        ProposalAction::Tag { name } => format!("Tag {} item(s) with “{name}”", effective.len()),
        ProposalAction::Rate { stars } => {
            format!("Rate {} item(s) {stars} star(s)", effective.len())
        }
        ProposalAction::Favourite { favourite: true } => {
            format!("Favorite {} item(s)", effective.len())
        }
        ProposalAction::Favourite { favourite: false } => {
            format!("Remove {} item(s) from favorites", effective.len())
        }
        ProposalAction::Move { folder, .. } => {
            let name: String = db
                .conn()
                .query_row(
                    "SELECT name FROM folders WHERE id = ?1",
                    [i64::from(*folder)],
                    |row| row.get(0),
                )
                .map_err(sql_err("read folder name"))?;
            format!("Put {} item(s) into folder “{name}”", effective.len())
        }
    };
    let summary = if target.is_empty() {
        what
    } else {
        format!("{what} ({target})")
    };
    let proposal = Proposal {
        id: next_proposal_id(),
        summary: summary.clone(),
        item_ids: effective.clone(),
        action: action.clone(),
        created: Instant::now(),
    };
    let item_ids = external_ids(db, &effective)?;
    let json = json!({
        "id": proposal.id,
        "summary": summary,
        "itemIds": item_ids,
        "itemCount": effective.len(),
        "kind": action.kind(),
        "destructive": false,
    });
    state
        .proposals
        .lock()
        .map_err(|_| ApiError::internal("proposal store poisoned"))?
        .insert(proposal);
    let extra = if matched_total > MAX_ITEMS as u64 {
        format!(" Only the first {MAX_ITEMS} of {matched_total} matches are included.")
    } else {
        String::new()
    };
    chat_response(
        db,
        format!(
            "Proposed: {summary}. Apply it to make the change; you can undo it afterwards.{extra}"
        ),
        "proposal",
        &effective,
        matched_total,
        None,
        Some(json),
    )
}

/// Items the action would change (others already satisfy it), in input order. Looked up in one
/// query per chunk of ids. A tag proposal keeps ids it cannot find; the others drop them.
fn effective_items(
    db: &PhoenixDb,
    action: &ProposalAction,
    ids: &[u32],
) -> Result<Vec<u32>, ApiError> {
    // Per action: the SQL (leading parameter `?1`, then the chunk's ids) and whether an item
    // changes given its row. A row is `(id, flag)`; ids without a row are missing.
    let (sql_for, lead): (fn(&str) -> String, rusqlite::types::Value) = match action {
        ProposalAction::Tag { name } => (
            |marks| {
                format!(
                    "SELECT DISTINCT it.item_id, 1 FROM item_tags it JOIN tags t ON t.id = it.tag_id
                     WHERE t.name = ?1 AND it.suggested = 0 AND it.item_id IN ({marks})"
                )
            },
            name.clone().into(),
        ),
        ProposalAction::Rate { stars } => (
            |marks| format!("SELECT id, rating = ?1 FROM items WHERE id IN ({marks})"),
            i64::from(*stars).into(),
        ),
        ProposalAction::Favourite { favourite } => (
            |marks| format!("SELECT id, (favourite != 0) = ?1 FROM items WHERE id IN ({marks})"),
            i64::from(*favourite).into(),
        ),
        ProposalAction::Move { folder, .. } => (
            |marks| {
                format!(
                    "SELECT i.id, EXISTS(SELECT 1 FROM item_folders f
                                         WHERE f.item_id = i.id AND f.folder_id = ?1)
                     FROM items i WHERE i.id IN ({marks})"
                )
            },
            i64::from(*folder).into(),
        ),
    };
    // `flag` is "already satisfied": has the tag, has the rating, has the favourite state, is
    // in the folder.
    let mut satisfied: HashMap<u32, bool> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(IN_CHUNK) {
        let sql = sql_for(&placeholders(1, chunk.len()));
        let mut stmt = db
            .conn()
            .prepare(&sql)
            .map_err(sql_err("prepare effective items"))?;
        let params = std::iter::once(lead.clone()).chain(
            chunk
                .iter()
                .map(|id| rusqlite::types::Value::Integer(i64::from(*id))),
        );
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                Ok((row.get::<_, i64>(0)? as u32, row.get::<_, bool>(1)?))
            })
            .map_err(sql_err("query effective items"))?;
        for row in rows {
            let (id, flag) = row.map_err(sql_err("read effective item row"))?;
            satisfied.insert(id, flag);
        }
    }
    let keep_missing = matches!(action, ProposalAction::Tag { .. });
    Ok(ids
        .iter()
        .copied()
        .filter(|id| match satisfied.get(id) {
            Some(done) => !done,
            None => keep_missing,
        })
        .collect())
}

/// `POST /api/assistant/chat`
pub async fn chat(State(state): State<DaemonState>, Json(body): Json<Value>) -> Response {
    run_json(move || chat_impl(&state, &body)).await
}

// ---------------------------------------------------------------------------------------------
// Apply / undo
// ---------------------------------------------------------------------------------------------

pub(crate) fn new_change_set_id() -> u64 {
    // Milliseconds * 1000 + a sequence digit: unique per process and below 2^53, so JavaScript
    // clients can hold it as a number.
    (now_ms().max(0) as u64) * 1000 + PROPOSAL_SEQ.fetch_add(1, Ordering::Relaxed) % 1000
}

/// The id of the tag a proposal adds. Looked up on a pooled reader; only a tag that does not
/// exist yet takes the writer, for the one `INSERT`.
fn ensure_tag(state: &DaemonState, name: &str) -> Result<u32, ApiError> {
    const SELECT_TAG: &str = "SELECT id FROM tags WHERE name = ?1";
    {
        let db = read_db(state)?;
        let existing = db
            .conn()
            .query_row(SELECT_TAG, [name], |row| row.get(0))
            .optional()
            .map_err(sql_err("read tag id"))?;
        if let Some(id) = existing {
            return Ok(id);
        }
    }
    let db = lock_db_writable(state)?;
    db.conn()
        .execute(
            "INSERT OR IGNORE INTO tags (name, group_id) VALUES (?1, NULL)",
            [name],
        )
        .map_err(sql_err("create tag"))?;
    db.conn()
        .query_row(SELECT_TAG, [name], |row| row.get(0))
        .map_err(sql_err("read tag id"))
}

/// The ids among `ids` that are in `folder`, one query per chunk.
fn items_in_folder(db: &PhoenixDb, folder: u32, ids: &[u32]) -> Result<HashSet<u32>, ApiError> {
    let mut linked = HashSet::new();
    for chunk in ids.chunks(IN_CHUNK) {
        let sql = format!(
            "SELECT item_id FROM item_folders WHERE folder_id = ?1 AND item_id IN ({})",
            placeholders(1, chunk.len())
        );
        let mut stmt = db
            .conn()
            .prepare_cached(&sql)
            .map_err(sql_err("prepare source folder check"))?;
        let params =
            std::iter::once(i64::from(folder)).chain(chunk.iter().map(|id| i64::from(*id)));
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                row.get::<_, i64>(0)
            })
            .map_err(sql_err("check source folder"))?;
        for row in rows {
            linked.insert(row.map_err(sql_err("read source folder row"))? as u32);
        }
    }
    Ok(linked)
}

/// Builds the change set from a read snapshot. `tag_id` is the proposal's tag
/// ([`ensure_tag`]), required for a tag proposal.
fn build_change_set(
    db: &PhoenixDb,
    proposal: &Proposal,
    actor: &str,
    tag_id: Option<u32>,
) -> Result<ChangeSet, ApiError> {
    let timestamp = now_ms();
    let provenance = Provenance {
        source: "assistant".to_string(),
        updated_at_ms: timestamp,
        confidence_bps: None,
    };
    let still_needed = effective_items(db, &proposal.action, &proposal.item_ids)?;
    let mut ops = Vec::with_capacity(still_needed.len());
    match &proposal.action {
        ProposalAction::Tag { .. } => {
            let tag_id = tag_id.ok_or_else(|| ApiError::internal("tag proposal without a tag"))?;
            for id in &still_needed {
                ops.push(ChangeOp::AddTag {
                    item_id: ItemId(*id),
                    tag_id: TagId(tag_id),
                    suggested: false,
                    provenance: provenance.clone(),
                });
            }
        }
        ProposalAction::Rate { stars } => {
            for id in &still_needed {
                ops.push(ChangeOp::SetRating {
                    item_id: ItemId(*id),
                    rating: *stars,
                });
            }
        }
        ProposalAction::Favourite { favourite } => {
            for id in &still_needed {
                ops.push(ChangeOp::SetFavourite {
                    item_id: ItemId(*id),
                    favourite: *favourite,
                });
            }
        }
        ProposalAction::Move { folder, from } => {
            let in_source = match from {
                Some(from) => items_in_folder(db, *from, &still_needed)?,
                None => HashSet::new(),
            };
            for id in &still_needed {
                ops.push(ChangeOp::AddToFolder {
                    item_id: ItemId(*id),
                    folder_id: FolderId(*folder),
                });
                if let Some(from) = from
                    && in_source.contains(id)
                {
                    ops.push(ChangeOp::RemoveFromFolder {
                        item_id: ItemId(*id),
                        folder_id: FolderId(*from),
                    });
                }
            }
        }
    }
    Ok(ChangeSet {
        id: ChangeSetId(new_change_set_id()),
        summary: proposal.summary.clone(),
        actor: actor.to_string(),
        created_at_ms: timestamp,
        state: ChangeSetState::Proposed,
        ops,
    })
}

fn apply_impl(state: &DaemonState, caller: Caller, body: &Value) -> Result<Value, ApiError> {
    require_writable(state)?;
    let proposal_id = body
        .get("proposalId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ApiError::bad_request("proposalId is required"))?
        .to_string();
    let proposal = state
        .proposals
        .lock()
        .map_err(|_| ApiError::internal("proposal store poisoned"))?
        .take(&proposal_id)
        .ok_or_else(|| ApiError::not_found("proposal is unknown or expired"))?;
    let actor = if caller.trusted {
        ASSISTANT_ACTOR
    } else {
        MOBILE_ASSISTANT_ACTOR
    };
    crate::maintenance::maybe_create_pre_ai_backup(state);
    // Pre-checks read a pooled reader snapshot; the writer is taken only to create a missing
    // tag and then by `apply_change_set` itself.
    let tag_id = match &proposal.action {
        ProposalAction::Tag { name } => Some(ensure_tag(state, name)?),
        _ => None,
    };
    let session_id = current_session_id();
    let change_set = {
        let db = read_db(state)?;
        let _snapshot = snapshot(&db)?;
        if let ProposalAction::Move { folder, from } = &proposal.action {
            crate::api::ensure_folder_unlocked(state, &db, session_id, FolderId(*folder))?;
            if let Some(source) = from {
                crate::api::ensure_folder_unlocked(state, &db, session_id, FolderId(*source))?;
            }
        }
        let item_ids: Vec<ItemId> = proposal.item_ids.iter().copied().map(ItemId).collect();
        crate::api::ensure_items_unlocked(state, &db, session_id, &item_ids)?;
        build_change_set(&db, &proposal, actor, tag_id)?
    };
    if change_set.ops.is_empty() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "nothing to apply: the items already match",
        ));
    }
    let id = change_set.id;
    let move_folders = match &proposal.action {
        ProposalAction::Move { folder, from } => Some((FolderId(*folder), from.map(FolderId))),
        _ => None,
    };
    match state.apply_change_set_guarded(change_set, |db, ops| {
        if let Some((target, source)) = move_folders {
            let locked = state.locked_folder_set_for(db, session_id)?;
            if locked.contains(&target) || source.is_some_and(|s| locked.contains(&s)) {
                return Err(phoenix_core::PhoenixError::Unauthorized(
                    crate::api::FORBID_LOCKED_FOLDER.into(),
                ));
            }
        }
        state.ensure_change_ops_unlocked(db, session_id, ops)
    }) {
        Ok(Some(RpcResponse::ChangeSetApplied {
            epoch, applied_ops, ..
        })) => Ok(json!({
            "changeSetId": id.0,
            "proposalId": proposal_id,
            "epoch": epoch,
            "appliedOps": applied_ops,
        })),
        Ok(_) => Err(ApiError::internal("unexpected change-set response")),
        Err(error) => Err(storage(error)),
    }
}

/// `POST /api/changeset/apply` `{ proposalId }`
pub async fn apply(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || apply_impl(&state, caller, &body)).await
}

fn undo_impl(state: &DaemonState, caller: Caller, body: &Value) -> Result<Value, ApiError> {
    require_writable(state)?;
    if let Some(key) = body
        .get("changeSetId")
        .and_then(Value::as_str)
        .filter(|key| key.starts_with("batch-"))
    {
        return crate::api::undo_matching(state, key);
    }
    let id = match body.get("changeSetId") {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
    .ok_or_else(|| ApiError::bad_request("changeSetId is required"))?;
    // A trusted local caller undoes any change set; anyone else only what a phone applied.
    // Enforce session folder locks on every op's item and folder before reverting.
    let required_actor = (!caller.trusted).then_some(MOBILE_ASSISTANT_ACTOR);
    match state.undo_change_set_for_session(ChangeSetId(id), required_actor, current_session_id()) {
        Ok(RpcResponse::ChangeSetUndone {
            epoch, undone_ops, ..
        }) => Ok(json!({
            "changeSetId": id,
            "epoch": epoch,
            "undoneOps": undone_ops,
        })),
        Ok(_) => Err(ApiError::internal("unexpected change-set response")),
        Err(PhoenixError::Unauthorized(message)) => Err(ApiError::forbidden(message)),
        Err(error) => Err(storage(error)),
    }
}

/// `POST /api/changeset/undo` `{ changeSetId }`
pub async fn undo(
    State(state): State<DaemonState>,
    Extension(caller): Extension<Caller>,
    Json(body): Json<Value>,
) -> Response {
    run_json(move || undo_impl(&state, caller, &body)).await
}
