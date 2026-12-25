use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::error::{PhoenixError, Result};
use crate::model::{ContentRating, FolderId, MAX_RATING, MediaKind, TagId, normalize_ext};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TagPredicate {
    Has(TagId),
    Not(TagId),
    AnyOf(Vec<TagId>),
    AllOf(Vec<TagId>),
    Untagged,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    pub folder_id: Option<FolderId>,
    pub include_subfolders: bool,
    pub tags: Vec<TagPredicate>,
    pub kinds: Vec<MediaKind>,
    pub extensions: Vec<String>,
    pub oklab_bins: Vec<u8>,
    pub min_rating: Option<u8>,
    pub content_ratings: Vec<ContentRating>,
    pub favourite_only: bool,
    pub unseen_only: bool,
    pub include_trashed: bool,
    pub text_query: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SortKey {
    #[default]
    CreatedAt,
    ModifiedAt,
    Name,
    SizeBytes,
    Rating,
    Random(u64),
    ManualFolderOrder,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SortDir {
    Asc,
    #[default]
    Desc,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub filter: Filter,
    pub sort_key: SortKey,
    pub sort_dir: SortDir,
}

/// A search string split into structured operators and residual free text, with tag and
/// folder references still by *name* (resolving names to ids is up to each consumer, because
/// the desktop catalog, the CLI and the daemon each own a different tag vocabulary view).
///
/// Grammar (whitespace separated, `"..."` groups a value with spaces; keys are
/// case-insensitive):
///
/// | Token | Meaning |
/// |---|---|
/// | `tag:<name>`, `#<name>` | item has the tag |
/// | `-tag:<name>`, `-#<name>` | item does not have the tag |
/// | `ext:<fmt>` | file extension (any, case-insensitive; repeat for OR) |
/// | `kind:video\|image\|gif\|animated\|animated_image\|other\|font\|3d\|model` | media kind or format category (repeat for OR) |
/// | `rating:>=N`, `rating:>N`, `rating:<=N`, `rating:<N`, `rating:=N` | star bounds, `0..=5` |
/// | `rating:N` | at least `N` stars (same as `>=N`) |
/// | `is:fav` / `is:favorite` / `is:favourite`, `is:unseen`, `is:untagged`, `is:unsorted` | flags |
/// | `fav:true\|false`, `unseen:true\|false` | flags (CLI spelling) |
/// | `shape:portrait|landscape|square` | compare nonzero dimensions |
/// | `after:YYYY-MM-DD`, `before:YYYY-MM-DD` | local midnight, inclusive start, exclusive end |
/// | `last:Nd` | rolling N × 24 hours |
/// | `folder:<name>` | inside the named folder |
/// | `sort:newest\|oldest\|size\|rating\|name\|random` | ordering |
///
/// Everything else is free text for full-text / substring search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    /// Tag names every match must carry.
    pub include_tags: Vec<String>,
    /// Tag names no match may carry.
    pub exclude_tags: Vec<String>,
    /// Normalized extensions (lowercase, no dot); a match has any of them.
    pub extensions: Vec<String>,
    /// Media kinds; a match has any of them.
    pub kinds: Vec<MediaKind>,
    /// Inclusive lower star bound.
    pub min_rating: Option<u8>,
    /// Inclusive upper star bound. [`Filter`] has no slot for it, so consumers that map onto a
    /// [`Query`] must apply it themselves or reject the query.
    pub max_rating: Option<u8>,
    pub favourite_only: bool,
    pub unseen_only: bool,
    pub untagged_only: bool,
    /// Items filed in no folder. Like [`Self::max_rating`], not expressible as a [`Filter`].
    pub unsorted_only: bool,
    /// Folder name the matches must live in.
    pub folder: Option<String>,
    pub shape: Option<Shape>,
    pub after_ms: Option<i64>,
    pub last_days: Option<i64>,
    pub before_ms: Option<i64>,
    pub sort: Option<(SortKey, SortDir)>,
    /// Residual free text. When no operator was recognised this is the trimmed input verbatim,
    /// so a plain search behaves exactly as before the DSL existed.
    pub text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Shape {
    Portrait,
    Landscape,
    Square,
}

impl Shape {
    pub fn matches(self, width: u32, height: u32) -> bool {
        width > 0
            && height > 0
            && match self {
                Self::Portrait => width < height,
                Self::Landscape => width > height,
                Self::Square => width == height,
            }
    }
}

/// One recognised operator token.
enum Term {
    IncludeTag(String),
    ExcludeTag(String),
    Ext(String),
    Exts(&'static [&'static str]),
    Kind(MediaKind),
    Rating { min: Option<u8>, max: Option<u8> },
    Favourite(bool),
    Unseen(bool),
    Untagged,
    Unsorted,
    Folder(String),
    Shape(Shape),
    After(i64),
    Last(i64),
    Before(i64),
    Sort(SortKey, SortDir),
}

fn invalid(msg: impl Into<String>) -> PhoenixError {
    PhoenixError::InvalidInput(msg.into())
}

impl ParsedQuery {
    /// Strict parse: an unknown `key:` or a bad operator value is an error (CLI behaviour).
    pub fn parse(input: &str) -> Result<Self> {
        Self::parse_with(input, true)
    }

    /// Lenient parse for interactive search boxes: any token that is not a valid operator
    /// (`16:9`, `https://…`, `rating:9`) stays free text instead of failing the search.
    pub fn parse_lenient(input: &str) -> Self {
        // `parse_with(.., false)` never returns an error.
        Self::parse_with(input, false).unwrap_or_default()
    }

    fn parse_with(input: &str, strict: bool) -> Result<Self> {
        let mut parsed = Self::default();
        let mut text_parts: Vec<String> = Vec::new();
        let mut any_operator = false;
        for token in tokenize(input) {
            match parse_term(&token, input) {
                Ok(Some(term)) => match parsed.apply(term) {
                    Ok(()) => any_operator = true,
                    Err(e) if strict => return Err(e),
                    Err(_) => text_parts.push(token),
                },
                Ok(None) => text_parts.push(token),
                Err(e) if strict => return Err(e),
                Err(_) => text_parts.push(token),
            }
        }
        // Strict (CLI) mode always rebuilds the text from tokens (quotes dropped), exactly as the
        // CLI always did; lenient mode keeps an operator-free search verbatim so the desktop
        // search box behaves as it did before the DSL.
        parsed.text = if any_operator || strict {
            (!text_parts.is_empty()).then(|| text_parts.join(" "))
        } else {
            let trimmed = input.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        Ok(parsed)
    }

    fn apply(&mut self, term: Term) -> Result<()> {
        match term {
            Term::IncludeTag(name) => push_unique(&mut self.include_tags, name),
            Term::ExcludeTag(name) => push_unique(&mut self.exclude_tags, name),
            Term::Ext(ext) => push_unique(&mut self.extensions, ext),
            Term::Exts(exts) => {
                for ext in exts {
                    push_unique(&mut self.extensions, (*ext).to_string());
                }
            }
            Term::Kind(kind) => {
                if !self.kinds.contains(&kind) {
                    self.kinds.push(kind);
                }
            }
            Term::Rating { min, max } => {
                if let Some(min) = min {
                    self.min_rating = Some(self.min_rating.map_or(min, |cur| cur.max(min)));
                }
                if let Some(max) = max {
                    self.max_rating = Some(self.max_rating.map_or(max, |cur| cur.min(max)));
                }
            }
            Term::Favourite(on) => self.favourite_only = on,
            Term::Unseen(on) => self.unseen_only = on,
            Term::Untagged => self.untagged_only = true,
            Term::Unsorted => self.unsorted_only = true,
            Term::Shape(shape) => self.shape = Some(shape),
            Term::Last(days) => self.last_days = Some(self.last_days.map_or(days, |d| d.min(days))),
            Term::After(ms) => self.after_ms = Some(self.after_ms.map_or(ms, |v| v.max(ms))),
            Term::Before(ms) => self.before_ms = Some(self.before_ms.map_or(ms, |v| v.min(ms))),
            Term::Folder(name) => match &self.folder {
                Some(current) if *current != name => {
                    return Err(invalid("conflicting folder constraints"));
                }
                _ => self.folder = Some(name),
            },
            Term::Sort(key, dir) => {
                if self.sort.is_some() {
                    return Err(invalid("duplicate sort token"));
                }
                self.sort = Some((key, dir));
            }
        }
        Ok(())
    }

    /// True when at least one structured operator (anything besides free text) was parsed.
    pub fn has_operators(&self) -> bool {
        let text_only = Self {
            text: self.text.clone(),
            ..Self::default()
        };
        *self != text_only
    }

    /// True when the query uses constraints a [`Filter`] cannot express
    /// ([`Self::max_rating`], [`Self::unsorted_only`]).
    pub fn needs_post_filter(&self) -> bool {
        self.max_rating.is_some()
            || self.unsorted_only
            || self.shape.is_some()
            || self.after_ms.is_some()
            || self.last_days.is_some()
            || self.before_ms.is_some()
    }

    /// The stored extensions an `ext:` filter matches, lowercase: each requested extension
    /// and, for `jpg` / `jpeg`, the other spelling. Compare with `lower(items.ext)`, so `JPG`
    /// files match too. Every consumer (the desktop grid, the daemon behind the phone) uses this
    /// one list so a search means the same everywhere.
    pub fn extension_matches(&self) -> Vec<String> {
        let mut matches: Vec<String> = Vec::new();
        for ext in &self.extensions {
            let twin = match ext.as_str() {
                "jpg" => Some("jpeg"),
                "jpeg" => Some("jpg"),
                _ => None,
            };
            for candidate in std::iter::once(ext.as_str()).chain(twin) {
                if !matches.iter().any(|known| known == candidate) {
                    matches.push(candidate.to_string());
                }
            }
        }
        matches
    }

    pub fn effective_after_ms(&self) -> Option<i64> {
        match self.last_days {
            Some(days) => Some(
                self.after_ms
                    .unwrap_or(i64::MIN)
                    .max(chrono::Utc::now().timestamp_millis() - days * 86_400_000),
            ),
            None => self.after_ms,
        }
    }

    pub fn date_matches(&self, ms: i64) -> bool {
        self.effective_after_ms().is_none_or(|v| ms >= v) && self.before_ms.is_none_or(|v| ms < v)
    }

    /// Whether `rating` satisfies both star bounds.
    pub fn rating_matches(&self, rating: u8) -> bool {
        self.min_rating.is_none_or(|min| rating >= min)
            && self.max_rating.is_none_or(|max| rating <= max)
    }

    /// Maps the parse onto a [`Query`], resolving tag and folder names exactly against the
    /// given lookups (an unknown name is an error). [`Self::max_rating`] and
    /// [`Self::unsorted_only`] are **not** carried over: check [`Self::needs_post_filter`] and
    /// apply or reject them.
    pub fn to_query(
        &self,
        tag_lookup: &HashMap<String, TagId>,
        folder_lookup: &HashMap<String, FolderId>,
    ) -> Result<Query> {
        let mut query = Query::default();
        let tag = |name: &String| {
            tag_lookup
                .get(name)
                .copied()
                .ok_or_else(|| invalid(format!("unknown tag: {name}")))
        };
        for name in &self.include_tags {
            query.filter.tags.push(TagPredicate::Has(tag(name)?));
        }
        for name in &self.exclude_tags {
            query.filter.tags.push(TagPredicate::Not(tag(name)?));
        }
        if self.untagged_only {
            query.filter.tags.push(TagPredicate::Untagged);
        }
        query.filter.extensions = self.extensions.clone();
        query.filter.kinds = self.kinds.clone();
        query.filter.min_rating = self.min_rating;
        query.filter.favourite_only = self.favourite_only;
        query.filter.unseen_only = self.unseen_only;
        if let Some(name) = &self.folder {
            let id = *folder_lookup
                .get(name)
                .ok_or_else(|| invalid(format!("unknown folder: {name}")))?;
            query.filter.folder_id = Some(id);
        }
        if let Some((key, dir)) = self.sort {
            query.sort_key = key;
            query.sort_dir = dir;
        }
        query.filter.text_query = self.text.clone();
        Ok(query)
    }
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// Parses the Suzaku query DSL (see [`ParsedQuery`]) strictly into a [`Query`], resolving tag
/// and folder names exactly. Errors on unknown keys, bad values, unknown names, and on the
/// constraints a [`Query`] cannot carry (`rating:<=N` / `rating:<N` / `rating:=N`,
/// `is:unsorted`); callers that can post-filter those use [`ParsedQuery`] directly.
pub fn parse_query_dsl(
    input: &str,
    tag_lookup: &HashMap<String, TagId>,
    folder_lookup: &HashMap<String, FolderId>,
) -> Result<Query> {
    let parsed = ParsedQuery::parse(input)?;
    if parsed.max_rating.is_some() {
        return Err(invalid(
            "an upper rating bound is not supported here; use rating:>=N",
        ));
    }
    if parsed.unsorted_only {
        return Err(invalid("is:unsorted is not supported here"));
    }
    if parsed.needs_post_filter() {
        return Err(invalid("shape and date filters require a catalog"));
    }
    parsed.to_query(tag_lookup, folder_lookup)
}

/// Parses one token: `Ok(None)` for plain free text, `Err` for a recognised-but-invalid
/// operator (strict mode fails on it, lenient mode keeps it as text).
fn parse_term(token: &str, whole_input: &str) -> Result<Option<Term>> {
    // `#name` / `-#name` first, so a tag such as `#character:rem` is not split at the colon.
    if let Some(name) = token.strip_prefix("-#") {
        return Ok((!name.is_empty()).then(|| Term::ExcludeTag(name.to_string())));
    }
    if let Some(name) = token.strip_prefix('#') {
        return Ok((!name.is_empty()).then(|| Term::IncludeTag(name.to_string())));
    }
    let Some((raw_key, raw_value)) = token.split_once(':') else {
        return Ok(None);
    };
    let key = raw_key.to_ascii_lowercase();
    let value = raw_value.trim();
    if !matches!(
        key.as_str(),
        "tag"
            | "-tag"
            | "ext"
            | "kind"
            | "rating"
            | "fav"
            | "unseen"
            | "is"
            | "folder"
            | "sort"
            | "shape"
            | "last"
            | "after"
            | "before"
    ) {
        return Err(invalid(format!("unknown query token: {raw_key}")));
    }
    if value.is_empty() {
        return Err(invalid(format!("empty value for query key `{raw_key}`")));
    }
    let term = match key.as_str() {
        "tag" => Term::IncludeTag(value.to_string()),
        "-tag" => Term::ExcludeTag(value.to_string()),
        "ext" => {
            let ext = normalize_ext(value);
            if ext.is_empty() {
                return Err(invalid("empty extension"));
            }
            Term::Ext(ext)
        }
        "kind" => match value.to_ascii_lowercase().as_str() {
            "video" => Term::Kind(MediaKind::Video),
            "image" => Term::Kind(MediaKind::Image),
            "gif" | "animated" | "animated_image" => Term::Kind(MediaKind::AnimatedImage),
            "other" => Term::Kind(MediaKind::Other),
            "font" | "fonts" => Term::Exts(crate::ingest::FONT_EXTENSIONS),
            "3d" | "model" | "models" => Term::Exts(crate::ingest::MODEL_3D_EXTENSIONS),
            other => return Err(invalid(format!("unknown media kind: {other}"))),
        },
        "rating" => parse_rating(value)?,
        "fav" => Term::Favourite(parse_bool(value, "fav")?),
        "unseen" => Term::Unseen(parse_bool(value, "unseen")?),
        "is" => match value.to_ascii_lowercase().as_str() {
            "fav" | "favorite" | "favourite" | "favorited" | "favourited" => Term::Favourite(true),
            "unseen" => Term::Unseen(true),
            "untagged" => Term::Untagged,
            "unsorted" => Term::Unsorted,
            other => return Err(invalid(format!("unknown is: flag: {other}"))),
        },
        "shape" => Term::Shape(match value.to_ascii_lowercase().as_str() {
            "portrait" => Shape::Portrait,
            "landscape" => Shape::Landscape,
            "square" => Shape::Square,
            _ => return Err(invalid("invalid shape")),
        }),
        "last" => {
            let value = value.to_ascii_lowercase();
            let days = value
                .strip_suffix('d')
                .filter(|s| {
                    !s.starts_with('0') && s.len() <= 4 && s.bytes().all(|c| c.is_ascii_digit())
                })
                .and_then(|s| s.parse::<i64>().ok())
                .ok_or_else(|| invalid("expected 1d through 9999d"))?;
            Term::Last(days)
        }
        "after" | "before" => {
            let ms = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .filter(|date| date.to_string() == value && value.len() == 10)
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
                .ok_or_else(|| invalid("expected a local date YYYY-MM-DD"))?
                .timestamp_millis();
            if key == "after" {
                Term::After(ms)
            } else {
                Term::Before(ms)
            }
        }
        "folder" => Term::Folder(value.to_string()),
        "sort" => {
            let (key, dir) = match value.to_ascii_lowercase().as_str() {
                "newest" => (SortKey::CreatedAt, SortDir::Desc),
                "oldest" => (SortKey::CreatedAt, SortDir::Asc),
                "size" => (SortKey::SizeBytes, SortDir::Desc),
                "rating" => (SortKey::Rating, SortDir::Desc),
                "name" => (SortKey::Name, SortDir::Asc),
                "random" => (SortKey::Random(query_seed(whole_input)), SortDir::Desc),
                other => return Err(invalid(format!("unknown sort key: {other}"))),
            };
            Term::Sort(key, dir)
        }
        _ => unreachable!("key checked above"),
    };
    Ok(Some(term))
}

/// `rating:` value: `>=N`, `>N`, `<=N`, `<N`, `=N`, or bare `N` (at least `N`).
fn parse_rating(value: &str) -> Result<Term> {
    let (op, digits) = [">=", "<=", ">", "<", "="]
        .iter()
        .find_map(|op| value.strip_prefix(op).map(|rest| (*op, rest)))
        .unwrap_or(("", value));
    let n: u8 = digits
        .trim()
        .parse()
        .map_err(|_| invalid(format!("invalid rating: {value}")))?;
    if n > MAX_RATING {
        return Err(invalid(format!("rating {n} out of range 0..={MAX_RATING}")));
    }
    let unsatisfiable = || invalid(format!("rating filter {value} is unsatisfiable"));
    Ok(match op {
        ">" => Term::Rating {
            min: Some(
                n.checked_add(1)
                    .filter(|m| *m <= MAX_RATING)
                    .ok_or_else(unsatisfiable)?,
            ),
            max: None,
        },
        "<" => Term::Rating {
            min: None,
            max: Some(n.checked_sub(1).ok_or_else(unsatisfiable)?),
        },
        "<=" => Term::Rating {
            min: None,
            max: Some(n),
        },
        "=" => Term::Rating {
            min: Some(n),
            max: Some(n),
        },
        // `>=N` and bare `N`.
        _ => Term::Rating {
            min: Some(n),
            max: None,
        },
    })
}

fn parse_bool(value: &str, key: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(invalid(format!("invalid {key} value: {value}"))),
    }
}

/// Splits on whitespace while treating `"..."` as a single segment (quotes dropped).
fn tokenize(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    for ch in input.chars() {
        if ch == '"' {
            in_quote = !in_quote;
        } else if ch.is_whitespace() && !in_quote {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Deterministic seed so `sort:random` is stable for the same query string.
fn query_seed(input: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    input.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookups() -> (HashMap<String, TagId>, HashMap<String, FolderId>) {
        let tags = HashMap::from([
            ("cat".to_string(), TagId(1)),
            ("maid".to_string(), TagId(2)),
            ("white cat".to_string(), TagId(3)),
            ("character:rem".to_string(), TagId(4)),
        ]);
        let folders = HashMap::from([("Root".to_string(), FolderId(3))]);
        (tags, folders)
    }

    #[test]
    fn parses_every_operator_and_keeps_residual_text() {
        let p = ParsedQuery::parse(
            "tag:vermilion -tag:blur ext:WEBP rating:>=4 is:fav cosplay #maid -#wip \
             is:unseen is:untagged is:unsorted kind:video folder:\"My Sets\" sort:name 白猫",
        )
        .unwrap();
        assert_eq!(p.include_tags, vec!["vermilion", "maid"]);
        assert_eq!(p.exclude_tags, vec!["blur", "wip"]);
        assert_eq!(p.extensions, vec!["webp"]);
        assert_eq!(p.extension_matches(), vec!["webp"]);
        assert_eq!(p.kinds, vec![MediaKind::Video]);
        assert_eq!((p.min_rating, p.max_rating), (Some(4), None));
        assert!(p.favourite_only && p.unseen_only && p.untagged_only && p.unsorted_only);
        assert_eq!(p.folder.as_deref(), Some("My Sets"));
        assert_eq!(p.sort, Some((SortKey::Name, SortDir::Asc)));
        assert_eq!(p.text.as_deref(), Some("cosplay 白猫"));
        assert!(p.has_operators());
        assert!(p.needs_post_filter());
    }

    #[test]
    fn rating_operators_set_inclusive_bounds() {
        let r = |s: &str| {
            let p = ParsedQuery::parse(s).unwrap();
            (p.min_rating, p.max_rating)
        };
        assert_eq!(r("rating:>=3"), (Some(3), None));
        assert_eq!(r("rating:>3"), (Some(4), None));
        assert_eq!(r("rating:<=2"), (None, Some(2)));
        assert_eq!(r("rating:<2"), (None, Some(1)));
        assert_eq!(r("rating:=5"), (Some(5), Some(5)));
        assert_eq!(r("rating:3"), (Some(3), None), "bare N means at least N");
        assert_eq!(
            r("rating:>=2 rating:>=4 rating:<=5 rating:<=4"),
            (Some(4), Some(4))
        );
        let p = ParsedQuery::parse("rating:>=2 rating:<=3").unwrap();
        assert!(!p.rating_matches(1) && p.rating_matches(2) && p.rating_matches(3));
        assert!(!p.rating_matches(4));
        for bad in [
            "rating:9",
            "rating:>5",
            "rating:<0",
            "rating:abc",
            "rating:",
        ] {
            assert!(ParsedQuery::parse(bad).is_err(), "{bad} must fail strictly");
        }
    }

    #[test]
    fn hash_tags_keep_colons_and_quoted_values_keep_spaces() {
        let p = ParsedQuery::parse("#character:rem tag:\"white cat\" -#a:b").unwrap();
        assert_eq!(p.include_tags, vec!["character:rem", "white cat"]);
        assert_eq!(p.exclude_tags, vec!["a:b"]);
        assert_eq!(p.text, None);
        // A lone `#` is just text.
        let p = ParsedQuery::parse_lenient("# hello");
        assert!(!p.has_operators());
        assert_eq!(p.text.as_deref(), Some("# hello"));
    }

    #[test]
    fn plain_text_is_kept_verbatim() {
        let p = ParsedQuery::parse_lenient("  \"white  cat\"  maid ");
        assert!(!p.has_operators());
        assert_eq!(p.text.as_deref(), Some("\"white  cat\"  maid"));
        assert_eq!(ParsedQuery::parse_lenient("   ").text, None);
        // Strict (CLI) parsing joins tokens with quotes dropped, as the CLI always did.
        let strict = ParsedQuery::parse("  \"white  cat\"  maid ").unwrap();
        assert_eq!(strict.text.as_deref(), Some("white  cat maid"));
    }

    #[test]
    fn lenient_parse_keeps_bad_operators_as_text() {
        let p = ParsedQuery::parse_lenient("ratio 16:9 https://example.com rating:9 tag:cat");
        assert_eq!(p.include_tags, vec!["cat"]);
        assert_eq!(p.min_rating, None);
        assert_eq!(
            p.text.as_deref(),
            Some("ratio 16:9 https://example.com rating:9")
        );
        let p = ParsedQuery::parse_lenient("16:9");
        assert!(!p.has_operators());
        assert_eq!(p.text.as_deref(), Some("16:9"));
        assert!(ParsedQuery::parse("16:9").is_err());
        assert!(ParsedQuery::parse("is:bogus").is_err());
        assert!(ParsedQuery::parse_lenient("is:bogus").text.is_some());
    }

    #[test]
    fn ext_matches_both_jpeg_spellings_and_nothing_else_is_widened() {
        let p = ParsedQuery::parse("ext:JPG ext:png ext:jpeg ext:.gif").unwrap();
        assert_eq!(p.extension_matches(), ["jpg", "jpeg", "png", "gif"]);
        assert!(ParsedQuery::default().extension_matches().is_empty());
    }

    #[test]
    fn is_flag_aliases_and_case_insensitive_keys() {
        for flag in [
            "is:fav",
            "is:favorite",
            "is:favourite",
            "IS:FAV",
            "fav:true",
        ] {
            assert!(ParsedQuery::parse(flag).unwrap().favourite_only, "{flag}");
        }
        assert!(!ParsedQuery::parse("fav:false").unwrap().favourite_only);
        let p = ParsedQuery::parse("Tag:cat EXT:.PNG").unwrap();
        assert_eq!(p.include_tags, vec!["cat"]);
        assert_eq!(p.extensions, vec!["png"]);
    }

    #[test]
    fn to_query_resolves_names_and_parse_query_dsl_matches_cli_semantics() {
        let (tags, folders) = lookups();
        let query = parse_query_dsl(
            "tag:cat -tag:maid folder:Root ext:PNG kind:video rating:>=3 fav:true unseen:false sort:name",
            &tags,
            &folders,
        )
        .unwrap();
        assert_eq!(
            query.filter.tags,
            vec![TagPredicate::Has(TagId(1)), TagPredicate::Not(TagId(2))]
        );
        assert_eq!(query.filter.folder_id, Some(FolderId(3)));
        assert_eq!(query.filter.extensions, vec!["png"]);
        assert_eq!(query.filter.kinds, vec![MediaKind::Video]);
        assert_eq!(query.filter.min_rating, Some(3));
        assert!(query.filter.favourite_only);
        assert!(!query.filter.unseen_only);
        assert_eq!(
            (query.sort_key, query.sort_dir),
            (SortKey::Name, SortDir::Asc)
        );
        assert_eq!(query.filter.text_query, None);

        let untagged = parse_query_dsl("is:untagged", &tags, &folders).unwrap();
        assert_eq!(untagged.filter.tags, vec![TagPredicate::Untagged]);

        let free = parse_query_dsl("白猫 メイドさん", &tags, &folders).unwrap();
        assert_eq!(free.filter.text_query.as_deref(), Some("白猫 メイドさん"));

        let default_sort = parse_query_dsl("sort:newest", &tags, &folders).unwrap();
        assert_eq!(
            (default_sort.sort_key, default_sort.sort_dir),
            (SortKey::CreatedAt, SortDir::Desc)
        );
        let random = parse_query_dsl("sort:random", &tags, &folders).unwrap();
        assert!(matches!(random.sort_key, SortKey::Random(_)));

        let other_and_gif =
            ParsedQuery::parse("kind:other kind:animated kind:animated_image").unwrap();
        assert_eq!(
            other_and_gif.kinds,
            vec![MediaKind::Other, MediaKind::AnimatedImage]
        );
    }

    #[test]
    fn parse_query_dsl_rejects_unknowns_and_unexpressible_constraints() {
        let (tags, folders) = lookups();
        for bad in [
            "tag:nope",
            "rating:9",
            "kind:audio",
            "sort:bogus",
            "folder:",
            "folder:Nope",
            "folder:Root folder:Other",
            "sort:name sort:size",
            "bogus:1",
            "rating:<=3",
            "is:unsorted",
        ] {
            assert!(
                matches!(
                    parse_query_dsl(bad, &tags, &folders),
                    Err(PhoenixError::InvalidInput(_))
                ),
                "{bad} must be rejected"
            );
        }
    }

    #[test]
    fn local_calendar_bounds_shape_and_rolling_windows() {
        let q = ParsedQuery::parse("shape:portrait after:2024-02-29 before:2024-03-01").unwrap();
        assert!(q.shape.unwrap().matches(400, 600));
        assert!(!q.shape.unwrap().matches(0, 600));
        assert!(q.date_matches(q.after_ms.unwrap()));
        assert!(!q.date_matches(q.before_ms.unwrap()));
        let now = chrono::Utc::now().timestamp_millis();
        let start = ParsedQuery::parse("last:7d")
            .unwrap()
            .effective_after_ms()
            .unwrap();
        assert!((start + 7 * 86_400_000 - now).abs() < 1000);
        for token in [
            "shape:wide",
            "after:2026-02-29",
            "last:0d",
            "last:10000d",
            "before:2026-2-10",
        ] {
            assert!(ParsedQuery::parse(token).is_err());
            assert_eq!(
                ParsedQuery::parse_lenient(token).text.as_deref(),
                Some(token)
            );
        }
    }

    #[test]
    fn kind_font_expands_to_font_extensions() {
        let q = ParsedQuery::parse("kind:font").unwrap();
        assert!(q.kinds.is_empty());
        assert_eq!(
            q.extensions,
            crate::ingest::FONT_EXTENSIONS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn kind_3d_and_model_expand_to_3d_model_extensions() {
        let expected: Vec<String> = crate::ingest::MODEL_3D_EXTENSIONS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        for token in ["kind:3d", "kind:3D", "kind:model", "kind:models"] {
            let q = ParsedQuery::parse(token).unwrap();
            assert!(q.kinds.is_empty(), "{token}");
            assert_eq!(q.extensions, expected, "{token}");
        }
    }
}
