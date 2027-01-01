//! Real thumbnail image loader (`rune::Pixels`) and Phosphor-style SVG icons matching
//! `docs/design/browse.html` (D34).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use phoenix_core::ItemEdit;
use rune::{Icon, Pixels};

// ── Phosphor-matching SVG icons ───────────────────────────────────────────────────────────

/// Brand flame mark (`logoSvg` from `docs/design/browse.html`).
pub const PHOENIX_FLAME: Icon = Icon::svg(
    "phoenix-flame",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M8 2.5C5.5 5 4.2 7.2 4.2 9.4a3.8 3.8 0 0 0 7.6 0c0-2.2-1.3-4.4-3.8-6.9Z"/><path d="M8 7.5v5.5"/></svg>"#,
);

pub const SIDEBAR_LEFT: Icon = Icon::svg(
    "sidebar-left",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M9 4v16"/></svg>"#,
);

pub const SIDEBAR_RIGHT: Icon = Icon::svg(
    "sidebar-right",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M15 4v16"/></svg>"#,
);

pub const SEARCH: Icon = Icon::svg(
    "search",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="7"/><path d="M20 20l-4.2-4.2"/></svg>"#,
);

pub const SQUARES_FOUR: Icon = Icon::svg(
    "squares-four",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="4" width="6.5" height="6.5" rx="1.2"/><rect x="13.5" y="4" width="6.5" height="6.5" rx="1.2"/><rect x="4" y="13.5" width="6.5" height="6.5" rx="1.2"/><rect x="13.5" y="13.5" width="6.5" height="6.5" rx="1.2"/></svg>"#,
);

pub const CLOCK_RECENT: Icon = Icon::svg(
    "clock-recent",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4.5 12a7.5 7.5 0 1 0 2.2-5.3L4.5 9"/><path d="M4.5 4.5V9H9"/><path d="M12 8v4.5l3 1.8"/></svg>"#,
);

pub const TRAY: Icon = Icon::svg(
    "tray",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="4" width="16" height="16" rx="2.2"/><path d="M4 14h4.5l1.5 2h4l1.5-2H20"/></svg>"#,
);

pub const STAR_OUTLINE: Icon = Icon::svg(
    "star-outline",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3.4l2.6 5.3 5.9.9-4.3 4.1 1 5.9L12 16.8 6.8 19.6l1-5.9-4.3-4.1 5.9-.9z"/></svg>"#,
);

pub const STAR_FILLED: Icon = Icon::svg(
    "star-filled",
    r#"<svg viewBox="0 0 16 16"><path d="M8 1.6l1.9 3.9 4.3.6-3.1 3 .7 4.2L8 11.3l-3.8 2 .7-4.2-3.1-3 4.3-.6z"/></svg>"#,
);

pub const SHUFFLE: Icon = Icon::svg(
    "shuffle",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3 17h3.2c1.6 0 2.9-.8 3.9-2.2l3.8-5.6c1-1.4 2.3-2.2 3.9-2.2H21"/><path d="M18 4l3 3-3 3"/><path d="M3 7h3.2c1.4 0 2.5.6 3.5 1.8"/><path d="M14.3 15.2c1 1.2 2.1 1.8 3.5 1.8H21"/><path d="M18 14l3 3-3 3"/></svg>"#,
);

pub const CARET_DOWN: Icon = Icon::svg(
    "caret-down",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M4 6l4 4 4-4"/></svg>"#,
);

pub const CARET_RIGHT: Icon = Icon::svg(
    "caret-right",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M6 4l4 4-4 4"/></svg>"#,
);

pub const CARET_LEFT: Icon = Icon::svg(
    "caret-left",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M10 4L6 8l4 4"/></svg>"#,
);

pub const ARROW_LEFT: Icon = Icon::svg(
    "arrow-left",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M19 12H5"/><path d="M11 6l-6 6 6 6"/></svg>"#,
);

pub const ARROW_RIGHT: Icon = Icon::svg(
    "arrow-right",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12h14"/><path d="M13 6l6 6-6 6"/></svg>"#,
);

pub const VOLUME_ON: Icon = Icon::svg(
    "volume-on",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M11 5L6 9H3v6h3l5 4V5z"/><path d="M15.5 8.5a5 5 0 0 1 0 7"/><path d="M18.5 5.8a8.8 8.8 0 0 1 0 12.4"/></svg>"#,
);

pub const VOLUME_OFF: Icon = Icon::svg(
    "volume-off",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M11 5L6 9H3v6h3l5 4V5z"/><path d="M22 9l-6 6"/><path d="M16 9l6 6"/></svg>"#,
);

pub const REPEAT: Icon = Icon::svg(
    "repeat",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M17 2l4 4-4 4"/><path d="M3 11v-1a4 4 0 0 1 4-4h14"/><path d="M7 22l-4-4 4-4"/><path d="M21 13v1a4 4 0 0 1-4 4H3"/></svg>"#,
);

pub const CIRCLE_NOTCH: Icon = Icon::svg(
    "circle-notch",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><path d="M15.5 4.8A8 8 0 1 1 8.5 4.8"/></svg>"#,
);

pub const WARNING_CIRCLE: Icon = Icon::svg(
    "warning-circle",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><circle cx="12" cy="12" r="8.5"/><path d="M12 7.5v5.5"/><path d="M12 16.5h.01" stroke-width="2.4"/></svg>"#,
);

pub const SORT_DESC: Icon = Icon::svg(
    "sort-desc",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 7h10"/><path d="M4 12h7"/><path d="M4 17h5"/><path d="M17 6v12"/><path d="M14 15l3 3 3-3"/></svg>"#,
);

pub const SORT_ASC: Icon = Icon::svg(
    "sort-asc",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 7h10"/><path d="M4 12h7"/><path d="M4 17h5"/><path d="M17 18V6"/><path d="M14 9l3-3 3 3"/></svg>"#,
);

pub const IMAGE_OUTLINE: Icon = Icon::svg(
    "image-outline",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="4.5" width="17" height="15" rx="2.2"/><circle cx="9" cy="10" r="1.4"/><path d="M20.5 15.5l-4.5-4.5-6.5 6.5"/></svg>"#,
);

pub const DOTS_THREE: Icon = Icon::svg(
    "dots-three",
    r#"<svg viewBox="0 0 24 24"><circle cx="6" cy="12" r="1.6"/><circle cx="12" cy="12" r="1.6"/><circle cx="18" cy="12" r="1.6"/></svg>"#,
);

pub const PLAY_FILLED: Icon = Icon::svg(
    "play-filled",
    r#"<svg viewBox="0 0 16 16"><path d="M4.6 2.6v10.8L13.4 8z"/></svg>"#,
);

pub const CHECK: Icon = Icon::svg(
    "check",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M3.2 8.4l3.1 3.1 6.5-6.8"/></svg>"#,
);

pub const X_MARK: Icon = Icon::svg(
    "x-mark",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><path d="M4.2 4.2l7.6 7.6M11.8 4.2l-7.6 7.6"/></svg>"#,
);

pub const EXPAND: Icon = Icon::svg(
    "expand",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M14 4h6v6"/><path d="M10 20H4v-6"/><path d="M20 4l-6.5 6.5"/><path d="M4 20l6.5-6.5"/></svg>"#,
);

pub const COPY: Icon = Icon::svg(
    "copy",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="8.5" y="8.5" width="11" height="11" rx="2"/><path d="M15.5 8.5V6a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v7.5a2 2 0 0 0 2 2h2.5"/></svg>"#,
);

pub const FOLDER_SIMPLE: Icon = Icon::svg(
    "folder-simple",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 7.5a2 2 0 0 1 2-2H9l2 2h7.5a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z"/></svg>"#,
);

pub const EXPORT: Icon = Icon::svg(
    "export",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 15V4"/><path d="M8.5 7.5L12 4l3.5 3.5"/><path d="M5 13v5a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2v-5"/></svg>"#,
);

pub const IMPORT: Icon = Icon::svg(
    "import",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 4v11"/><path d="M8.5 11.5L12 15l3.5-3.5"/><path d="M5 13v5a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2v-5"/></svg>"#,
);

pub const KEYBOARD: Icon = Icon::svg(
    "keyboard",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="2.8" y="6" width="18.4" height="12" rx="2.2"/><path d="M6.5 10h.01M10 10h.01M13.5 10h.01M17 10h.01M6.5 14h.01M17 14h.01M9.5 14.2h5"/></svg>"#,
);

pub const HEART_FILLED: Icon = Icon::svg(
    "heart-filled",
    r#"<svg viewBox="0 0 24 24"><path d="M12 20.5s-7.5-4.7-9.2-9.2C1.6 8 3.6 4.5 7.2 4.5c2 0 3.6 1 4.8 2.6 1.2-1.6 2.8-2.6 4.8-2.6 3.6 0 5.6 3.5 4.4 6.8-1.7 4.5-9.2 9.2-9.2 9.2z"/></svg>"#,
);

pub const HEART_OUTLINE: Icon = Icon::svg(
    "heart-outline",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 20.2s-7.2-4.5-8.9-8.9C2 8.2 3.9 4.8 7.3 4.8c1.9 0 3.5 1 4.7 2.5 1.2-1.5 2.8-2.5 4.7-2.5 3.4 0 5.3 3.4 4.2 6.5-1.7 4.4-8.9 8.9-8.9 8.9z"/></svg>"#,
);

pub const TRASH: Icon = Icon::svg(
    "trash",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4.5 6.5h15"/><path d="M9.5 4h5"/><path d="M6.5 6.5l1 12.5a1.5 1.5 0 0 0 1.5 1.4h6a1.5 1.5 0 0 0 1.5-1.4l1-12.5"/><path d="M10 10.5v6M14 10.5v6"/></svg>"#,
);

pub const PLUS: Icon = Icon::svg(
    "plus",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"><path d="M8 3.2v9.6M3.2 8h9.6"/></svg>"#,
);

pub const MINUS: Icon = Icon::svg(
    "minus",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"><path d="M3.2 8h9.6"/></svg>"#,
);

pub const PAUSE_FILLED: Icon = Icon::svg(
    "pause-filled",
    r#"<svg viewBox="0 0 16 16"><rect x="3.5" y="2.8" width="3.2" height="10.4" rx="1"/><rect x="9.3" y="2.8" width="3.2" height="10.4" rx="1"/></svg>"#,
);

pub const UNDO: Icon = Icon::svg(
    "undo",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 14L4 9l5-5"/><path d="M4 9h10.5a5.5 5.5 0 0 1 0 11H11"/></svg>"#,
);

pub const SUN_MOON: Icon = Icon::svg(
    "sun-moon",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="4.5"/><path d="M12 2.8v2M12 19.2v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2.8 12h2M19.2 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/></svg>"#,
);

pub const SLIDERS: Icon = Icon::svg(
    "sliders",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 7h8M16 7h4"/><circle cx="14" cy="7" r="2"/><path d="M4 17h4M12 17h8"/><circle cx="10" cy="17" r="2"/></svg>"#,
);

pub const CHAT_PANEL: Icon = Icon::svg(
    "chat-panel",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M5 6.5A2.5 2.5 0 0 1 7.5 4h9A2.5 2.5 0 0 1 19 6.5v7a2.5 2.5 0 0 1-2.5 2.5H10l-4.5 3.5V16H7.5A2.5 2.5 0 0 1 5 13.5z"/></svg>"#,
);

pub const EYE_DOT: Icon = Icon::svg(
    "eye-dot",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M2.5 12s3.5-6.5 9.5-6.5S21.5 12 21.5 12s-3.5 6.5-9.5 6.5S2.5 12 2.5 12z"/><circle cx="12" cy="12" r="2.8"/></svg>"#,
);
pub const EYE_OFF: Icon = Icon::svg(
    "eye-off",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3 3l18 18"/><path d="M10.6 10.6a2.8 2.8 0 0 0 3.8 3.8"/><path d="M9.9 5.7A9.7 9.7 0 0 1 12 5.5c6 0 9.5 6.5 9.5 6.5a16.5 16.5 0 0 1-3.3 4.1"/><path d="M6.3 6.3A16.7 16.7 0 0 0 2.5 12s3.5 6.5 9.5 6.5c1.5 0 2.8-.3 4-.9"/></svg>"#,
);
pub const FULLSCREEN_ENTER: Icon = Icon::svg(
    "fullscreen-enter",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5"/></svg>"#,
);
pub const FULLSCREEN_EXIT: Icon = Icon::svg(
    "fullscreen-exit",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 4v5H4M15 4v5h5M9 20v-5H4M15 20v-5h5"/></svg>"#,
);
pub const ROTATE_CW: Icon = Icon::svg(
    "rotate-cw",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M21 12a9 9 0 1 1-2.6-6.4L21 8"/><path d="M21 3v5h-5"/></svg>"#,
);
pub const FLIP_H: Icon = Icon::svg(
    "flip-h",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 4v16"/><path d="M8 7l-5 5 5 5V7z"/><path d="M16 7l5 5-5 5V7z"/></svg>"#,
);
pub const GRID_LAYOUT: Icon = Icon::svg(
    "grid-layout",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="3.5" width="7" height="7" rx="1.4"/><rect x="13.5" y="3.5" width="7" height="7" rx="1.4"/><rect x="3.5" y="13.5" width="7" height="7" rx="1.4"/><rect x="13.5" y="13.5" width="7" height="7" rx="1.4"/></svg>"#,
);
pub const MASONRY_LAYOUT: Icon = Icon::svg(
    "masonry-layout",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="3.5" width="7" height="10" rx="1.4"/><rect x="13.5" y="3.5" width="7" height="6" rx="1.4"/><rect x="3.5" y="16" width="7" height="4.5" rx="1.4"/><rect x="13.5" y="12" width="7" height="8.5" rx="1.4"/></svg>"#,
);
pub const LIST_LAYOUT: Icon = Icon::svg(
    "list-layout",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M8 6h12M8 12h12M8 18h12"/><circle cx="4.5" cy="6" r="1"/><circle cx="4.5" cy="12" r="1"/><circle cx="4.5" cy="18" r="1"/></svg>"#,
);
pub const TAG_ICON: Icon = Icon::svg(
    "tag-icon",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 12V4.5A1 1 0 0 1 4.5 3.5H12l8.5 8.5a1.5 1.5 0 0 1 0 2.1l-6.4 6.4a1.5 1.5 0 0 1-2.1 0L3.5 12z"/><circle cx="8.5" cy="8.5" r="1.3"/></svg>"#,
);
pub const TAG_OFF: Icon = Icon::svg(
    "tag-off",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9.5 3.5H12l8.5 8.5a1.5 1.5 0 0 1 0 2.1l-1.8 1.8"/><path d="M15.4 19.2l-1.3 1.3a1.5 1.5 0 0 1-2.1 0L3.5 12V6.5"/><path d="M3.5 3.5l17 17"/></svg>"#,
);
pub const CARET_UP: Icon = Icon::svg(
    "caret-up",
    r#"<svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"><path d="M4 10l4-4 4 4"/></svg>"#,
);
pub const SMART_FOLDER: Icon = Icon::svg(
    "smart-folder",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 6.5a2 2 0 0 1 2-2h4.2l2 2.2h6.8a2 2 0 0 1 2 2v8.8a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2v-11z"/><circle cx="12" cy="13.5" r="2.2"/></svg>"#,
);
pub const EXTERNAL_LINK: Icon = Icon::svg(
    "external-link",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M14 4h6v6M10 14L20 4"/><path d="M19 14v5a1.5 1.5 0 0 1-1.5 1.5h-12A1.5 1.5 0 0 1 4 19.5v-12A1.5 1.5 0 0 1 5.5 6H10"/></svg>"#,
);
pub const FOLDER_OPEN: Icon = Icon::svg(
    "folder-open",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 7a2 2 0 0 1 2-2h4l2 2h7a2 2 0 0 1 2 2v1.5H5.5l-2 7.5V7z"/><path d="M3.5 18l2-7.5h15l-2 7.5a1.5 1.5 0 0 1-1.4 1H5a1.5 1.5 0 0 1-1.5-1z"/></svg>"#,
);
pub const COMPARE: Icon = Icon::svg(
    "compare",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="4.5" width="7" height="15" rx="1.4"/><rect x="13.5" y="4.5" width="7" height="15" rx="1.4"/></svg>"#,
);
pub const SLIDESHOW: Icon = Icon::svg(
    "slideshow",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4.5" width="18" height="13" rx="2"/><path d="M10 9l5 2-5 2V9zM8 20.5h8"/></svg>"#,
);

// ── Suzaku desktop icons: window chrome, layout toggles, file-format badges ────────────────

pub const WIN_RESTORE: Icon = Icon::svg(
    "win-restore",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="4.5" y="8.5" width="11" height="11" rx="1.5"/><path d="M8.5 8.5V6a1.5 1.5 0 0 1 1.5-1.5h8A1.5 1.5 0 0 1 19.5 6v8a1.5 1.5 0 0 1-1.5 1.5h-2.5"/></svg>"#,
);

pub const WIN_CLOSE: Icon = Icon::svg(
    "win-close",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6 6l12 12M18 6L6 18"/></svg>"#,
);

pub const JUSTIFIED_VIEW: Icon = Icon::svg(
    "justified-view",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="4" width="10" height="7" rx="1.2"/><rect x="15.5" y="4" width="5" height="7" rx="1.2"/><rect x="3.5" y="13.5" width="5" height="7" rx="1.2"/><rect x="10.5" y="13.5" width="10" height="7" rx="1.2"/></svg>"#,
);

pub const CAPTIONS: Icon = Icon::svg(
    "captions",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="4" width="17" height="11" rx="2"/><path d="M6.5 18.5h8M6.5 21h5"/></svg>"#,
);

pub const SUBFOLDERS: Icon = Icon::svg(
    "subfolders",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 6.5a1.5 1.5 0 0 1 1.5-1.5h4l2 2.2H19a1.5 1.5 0 0 1 1.5 1.5v2.3"/><path d="M3.5 6.5V16A1.5 1.5 0 0 0 5 17.5h3"/><rect x="10.5" y="12" width="10" height="7.5" rx="1.4"/></svg>"#,
);

pub const DUPLICATES: Icon = Icon::svg(
    "duplicates",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="8.5" y="8.5" width="11" height="11" rx="2"/><path d="M15.5 8.5V6A1.5 1.5 0 0 0 14 4.5H6A1.5 1.5 0 0 0 4.5 6v8A1.5 1.5 0 0 0 6 15.5h2.5"/></svg>"#,
);

pub const MOBILE_PAIR: Icon = Icon::svg(
    "mobile-pair",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="7" y="3.5" width="10" height="17" rx="2.2"/><path d="M11 17.5h2"/><path d="M4 9.5c-.9 1.4-.9 3.6 0 5M20 9.5c.9 1.4.9 3.6 0 5"/></svg>"#,
);

pub const PIN: Icon = Icon::svg(
    "pin",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 4.5h6l-1 5 3 3.5H7l3-3.5-1-5Z"/><path d="M12 13v6.5"/></svg>"#,
);

pub const FILE_VIDEO: Icon = Icon::svg(
    "file-video",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6.5 3.5h7l4.5 4.5v11A1.5 1.5 0 0 1 16.5 20.5h-10A1.5 1.5 0 0 1 5 19V5a1.5 1.5 0 0 1 1.5-1.5Z"/><path d="M13.5 3.5V8H18"/><path d="M10 11.5l4 2.5-4 2.5v-5Z"/></svg>"#,
);

pub const FILE_AUDIO: Icon = Icon::svg(
    "file-audio",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6.5 3.5h7l4.5 4.5v11A1.5 1.5 0 0 1 16.5 20.5h-10A1.5 1.5 0 0 1 5 19V5a1.5 1.5 0 0 1 1.5-1.5Z"/><path d="M13.5 3.5V8H18"/><path d="M11 17v-5l3-.8V16"/><circle cx="9.8" cy="17" r="1.2"/><circle cx="12.8" cy="16" r="1.2"/></svg>"#,
);

pub const FILE_DOC: Icon = Icon::svg(
    "file-doc",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6.5 3.5h7l4.5 4.5v11A1.5 1.5 0 0 1 16.5 20.5h-10A1.5 1.5 0 0 1 5 19V5a1.5 1.5 0 0 1 1.5-1.5Z"/><path d="M13.5 3.5V8H18"/><path d="M8.5 12h7M8.5 15h7M8.5 18h4"/></svg>"#,
);

pub const FILE_GENERIC: Icon = Icon::svg(
    "file-generic",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6.5 3.5h7l4.5 4.5v11A1.5 1.5 0 0 1 16.5 20.5h-10A1.5 1.5 0 0 1 5 19V5a1.5 1.5 0 0 1 1.5-1.5Z"/><path d="M13.5 3.5V8H18"/></svg>"#,
);

pub const COLOR_WHEEL: Icon = Icon::svg(
    "color-wheel",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><circle cx="12" cy="8" r="1.2"/><circle cx="16" cy="12" r="1.2"/><circle cx="12" cy="16" r="1.2"/><circle cx="8" cy="12" r="1.2"/></svg>"#,
);

pub const REFRESH: Icon = Icon::svg(
    "refresh",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M19.5 12a7.5 7.5 0 0 1-13 5.1"/><path d="M4.5 12a7.5 7.5 0 0 1 13-5.1"/><path d="M17.5 3.5v3.8h-3.8M6.5 20.5v-3.8h3.8"/></svg>"#,
);

pub const SETTINGS_GEAR: Icon = Icon::svg(
    "settings-gear",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3.2"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51h.01a1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>"#,
);

pub const LOUPE_MAGNIFIER: Icon = Icon::svg(
    "loupe-magnifier",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="7.5"/><path d="M20.2 20.2l-4-4"/><path d="M11 7.2v2.1M11 12.7v2.1M7.2 11h2.1M12.7 11h2.1"/></svg>"#,
);

pub const SPARKLE: Icon = Icon::svg(
    "sparkle",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3l1.9 5.6L19.5 10.5l-5.6 1.9L12 18l-1.9-5.6-5.6-1.9 5.6-1.9L12 3z"/><path d="M18.5 16l.8 2.2 2.2.8-2.2.8-.8 2.2-.8-2.2-2.2-.8 2.2-.8.8-2.2z"/></svg>"#,
);

pub const PUZZLE: Icon = Icon::svg(
    "puzzle",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M19.4 13.4a2.2 2.2 0 1 0 0-4.4h-1.4V6.5A1.5 1.5 0 0 0 16.5 5H14V4a2.2 2.2 0 1 0-4.4 0v1H7a1.5 1.5 0 0 0-1.5 1.5v2.6h1.3a2.2 2.2 0 1 1 0 4.4H5.5v3A1.5 1.5 0 0 0 7 18h2.6v1a2.2 2.2 0 1 0 4.4 0v-1h2.5a1.5 1.5 0 0 0 1.5-1.5v-3.1h1.4z"/></svg>"#,
);

pub const BOLT: Icon = Icon::svg(
    "bolt",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M13 2.5L4.8 13.2h6.3L10.3 21.5l8.9-11h-6.2L13 2.5z"/></svg>"#,
);

pub const INFO_CIRCLE: Icon = Icon::svg(
    "info-circle",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><path d="M12 11v5"/><path d="M12 8h.01" stroke-width="2.4"/></svg>"#,
);

pub const MENU: Icon = Icon::svg(
    "menu",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 7h16"/><path d="M4 12h16"/><path d="M4 17h16"/></svg>"#,
);

pub const CURSOR_ARROW: Icon = Icon::svg(
    "cursor-arrow",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6 4l12 7-5.2 1.6L10.5 18z"/></svg>"#,
);

pub const BELL: Icon = Icon::svg(
    "bell",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6 17V11a6 6 0 0 1 12 0v6l1.5 2h-15z"/><path d="M10 21h4"/></svg>"#,
);

pub const LOCK: Icon = Icon::svg(
    "lock",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="11" width="14" height="9" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/></svg>"#,
);

/// The open padlock: the same outline as [`LOCK`] with its shackle lifted off the body.
pub const LOCK_OPEN: Icon = Icon::svg(
    "lock-open",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="11" width="14" height="9" rx="2"/><path d="M8 11V8a4 4 0 0 1 7.6-1.7"/></svg>"#,
);

pub const FOLDER_DOWNLOAD: Icon = Icon::svg(
    "folder-download",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M3.5 7.5a2 2 0 0 1 2-2h4l2 2.2h7a2 2 0 0 1 2 2V17a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z"/><path d="M12 10.5v5"/><path d="M9.6 13.4l2.4 2.4 2.4-2.4"/></svg>"#,
);

/// Dock-layout icon used on every movable panel header (Library, Viewer, Info, Assistant, Subfolders).
pub const DOCK_MOVE: Icon = Icon::svg(
    "dock-move",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M9 4v16"/><path d="M9 14h12"/></svg>"#,
);

pub const CHIP: Icon = Icon::svg(
    "chip",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="6" y="6" width="12" height="12" rx="2"/><rect x="9.5" y="9.5" width="5" height="5" rx="0.8"/><path d="M9 3v3M15 3v3M9 18v3M15 18v3M3 9h3M3 15h3M18 9h3M18 15h3"/></svg>"#,
);

pub const TERMINAL: Icon = Icon::svg(
    "terminal",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4.5" width="18" height="15" rx="2.5"/><path d="M7 10l3 2.5L7 15"/><path d="M12.5 15H17"/></svg>"#,
);

// ── Clean-room web bookmark & custom folder icons ─────────────────────────────────────────

pub const GLOBE: Icon = Icon::svg(
    "globe",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><ellipse cx="12" cy="12" rx="3.8" ry="8.5"/><path d="M3.8 12h16.4"/><path d="M5.2 8.2h13.6"/><path d="M5.2 15.8h13.6"/></svg>"#,
);

pub const FILM_SLATE: Icon = Icon::svg(
    "film-slate",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="5" width="17" height="14" rx="2"/><path d="M7.5 5v14M16.5 5v14M3.5 9.5h4M3.5 14.5h4M16.5 9.5h4M16.5 14.5h4"/></svg>"#,
);

pub const MUSIC_NOTE: Icon = Icon::svg(
    "music-note",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M9 17.5V6.8l10-2.3v10.7"/><circle cx="6.5" cy="17.5" r="2.5"/><circle cx="16.5" cy="15.2" r="2.5"/></svg>"#,
);

pub const PALETTE: Icon = Icon::svg(
    "palette",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3.5a8.5 8.5 0 1 0 0 17h1.4a2.1 2.1 0 0 0 1.5-3.6 1.8 1.8 0 0 1 1.3-3.1H18a2.5 2.5 0 0 0 2.5-2.5A7.8 7.8 0 0 0 12 3.5z"/><circle cx="8" cy="10" r="1"/><circle cx="11.5" cy="7.5" r="1"/><circle cx="15.5" cy="9.5" r="1"/><circle cx="7.5" cy="14" r="1"/></svg>"#,
);

pub const BRUSH: Icon = Icon::svg(
    "brush",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M18.8 4.2a2.2 2.2 0 0 1 0 3.1l-7.2 7.2-3.1-3.1 7.2-7.2a2.2 2.2 0 0 1 3.1 0z"/><path d="M8.5 14.5c-1.8 0-3.2 1.2-3.5 3-.2 1.1-.8 2-1.8 2.3 1.4.7 3.4.7 5-.1 1.5-.8 2.3-2.1 2.3-3.5"/></svg>"#,
);

pub const CAMERA: Icon = Icon::svg(
    "camera",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 8.5A2 2 0 0 1 6 6.5h2.2l1.3-2h5l1.3 2H18a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2z"/><circle cx="12" cy="12.8" r="3.2"/></svg>"#,
);

pub const CODE_BRACKETS: Icon = Icon::svg(
    "code-brackets",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M8.5 8L4 12l4.5 4"/><path d="M15.5 8L20 12l-4.5 4"/><path d="M13.5 5.5l-3 13"/></svg>"#,
);

pub const BOOK_OPEN: Icon = Icon::svg(
    "book-open",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 6.5c-2.2-1.5-5.2-2-8-1.5v12.5c2.8-.5 5.8 0 8 1.5"/><path d="M12 6.5c2.2-1.5 5.2-2 8-1.5v12.5c-2.8-.5-5.8 0-8 1.5"/><path d="M12 6.5V19"/></svg>"#,
);

pub const ARCHIVE_BOX: Icon = Icon::svg(
    "archive-box",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="4.5" width="17" height="4.5" rx="1.2"/><path d="M5 9v9a1.8 1.8 0 0 0 1.8 1.8h10.4A1.8 1.8 0 0 0 19 18V9"/><path d="M10 13.5h4"/></svg>"#,
);

pub const FLAME_ICON: Icon = Icon::svg(
    "flame-icon",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3.2C8.4 7 6.5 10.2 6.5 13.6a5.5 5.5 0 0 0 11 0c0-3.4-1.9-6.6-5.5-10.4z"/><path d="M12 11.2c-1.3 1.5-2 2.6-2 3.8a2 2 0 0 0 4 0c0-1.2-.7-2.3-2-3.8z"/></svg>"#,
);

pub const LEAF: Icon = Icon::svg(
    "leaf",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M5.5 18.5C5.5 10.5 11.5 5 19 5c0 7.5-5.5 13.5-13.5 13.5z"/><path d="M5.5 18.5L13 11"/></svg>"#,
);

pub const BOOKMARK_RIBBON: Icon = Icon::svg(
    "bookmark-ribbon",
    r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M6.5 4.5h11a1 1 0 0 1 1 1v14.8L12 16l-6.5 4.3V5.5a1 1 0 0 1 1-1z"/></svg>"#,
);

/// Embedded 64×64 light and dark Suzaku brand icons used in the sidebar header and About dialog.
static BRAND_ICON_LIGHT_PNG: &[u8] = include_bytes!("../assets/suzaku-icon-64.png");
static BRAND_ICON_DARK_PNG: &[u8] = include_bytes!("../assets/suzaku-icon-dark-64.png");
static BRAND_ICON_LIGHT_PIXELS: OnceLock<Option<Pixels>> = OnceLock::new();
static BRAND_ICON_DARK_PIXELS: OnceLock<Option<Pixels>> = OnceLock::new();

/// Embedded 256×256 light and dark Suzaku app icons for OS window / Dock integration on
/// macOS & Linux (Windows uses the embedded multi-resolution `suzaku.ico` resource `1`).
#[cfg(any(test, not(target_os = "windows")))]
pub const APP_ICON_LIGHT_256_PNG: &[u8] = include_bytes!("../assets/suzaku-icon-256.png");
#[cfg(any(test, not(target_os = "windows")))]
pub const APP_ICON_DARK_256_PNG: &[u8] = include_bytes!("../assets/suzaku-icon-dark-256.png");

fn decode_brand_pixels(bytes: &[u8]) -> Option<Pixels> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(Pixels::from_rgba(w, h, img.into_raw()))
}

pub fn phoenix_brand_pixels(dark: bool) -> Option<Pixels> {
    if dark {
        BRAND_ICON_DARK_PIXELS
            .get_or_init(|| decode_brand_pixels(BRAND_ICON_DARK_PNG))
            .clone()
    } else {
        BRAND_ICON_LIGHT_PIXELS
            .get_or_init(|| decode_brand_pixels(BRAND_ICON_LIGHT_PNG))
            .clone()
    }
}

// ── Decoded-pixel cache, decode queue and failure backoff ─────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CacheKey {
    /// Full-resolution decode (viewer, inspector, histogram).
    File(PathBuf),
    /// Grid / cover tile: the same file downscaled to [`TILE_MAX_EDGE`] on its long edge, so a
    /// 24 MP original never becomes a 96 MB bitmap behind a 180 px card.
    Tile(PathBuf),
    /// Variant crop of a file (matching `docs/design/browse.html` `framings` for Set Detail).
    Variant(PathBuf, u8),
    /// Full-resolution decode with a non-destructive [`ItemEdit`] (crop, rotate, flip) applied.
    Edited(PathBuf, ItemEdit),
    /// Each comparison frame has half the full-size budget, so two large
    /// images can finish in either order without evicting one another.
    Compare(PathBuf, ItemEdit),
    /// Grid / inspector tile of an edited item. Never shares the plain `Tile` key or the on-disk
    /// QOI tile cache (those hold the unedited picture).
    EditedTile(PathBuf, ItemEdit),
    /// Moodboard tile with Rec.709 luminance grayscale applied off the UI thread.
    GrayscaleTile(PathBuf, ItemEdit),
}

/// Split RAM budgets for decoded RGBA buffers so viewing a single 8K full-resolution photo
/// (up to 256 MiB) NEVER evicts cached 512px grid tiles.
pub const PIXEL_CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Entry ceiling for the grid tile cache (8,192 512px tiles).
pub const PIXEL_CACHE_MAX_ENTRIES: usize = 8192;
/// Entry ceiling for the full-resolution viewer cache (adjacent prefetch + recent items).
const FULL_CACHE_MAX_ENTRIES: usize = 48;
/// Long-edge cap for grid / cover tiles decoded from a full-size original.
/// Capped at 512px (sufficient for 256px cards at 2x HiDPI) so 4x more tiles pack into Rune's
/// 1024x1024 GPU atlas pages without atlas thrashing.
pub const TILE_MAX_EDGE: u32 = 512;
/// Long-edge cap for full-resolution decodes (viewer, inspector): 8192 x 8192 RGBA is 256 MiB,
/// fitting inside [`PIXEL_CACHE_MAX_BYTES`] while keeping 5K/6K zooming sharp.
pub const FULL_MAX_EDGE: u32 = 8192;
const COMPARE_MAX_EDGE: u32 = 5792; // Two square RGBA frames fit in 256 MiB.

/// Downscales `img` to at most [`FULL_MAX_EDGE`] on its long edge (aspect kept).
fn cap_full_edge(img: image::DynamicImage) -> image::DynamicImage {
    if img.width().max(img.height()) > FULL_MAX_EDGE {
        img.thumbnail(FULL_MAX_EDGE, FULL_MAX_EDGE)
    } else {
        img
    }
}
/// How long a failed decode is not retried (a thumbnail may still be generating, or a file busy).
const FAILURE_BACKOFF: Duration = Duration::from_secs(5);
const FAILURE_LOG_CAPACITY: usize = 4096;

/// Byte-budgeted LRU over decoded pixel buffers. Eviction removes the least recently used
/// entries one by one; it never clears the whole cache.
struct PixelLru {
    entries: HashMap<CacheKey, LruEntry>,
    /// Recency order: stamp → key. The smallest stamp is the least recently used entry.
    order: BTreeMap<u64, CacheKey>,
    clock: u64,
    frame_start: u64,
    previous_frame_start: u64,
    /// The current full-size request, or the latest comparison pair. Pin
    /// before decoding to cover the gap between completion and first paint.
    viewer_keys: [Option<CacheKey>; 2],
    total_bytes: usize,
    max_bytes: usize,
    max_entries: usize,
}

struct LruEntry {
    pixels: Pixels,
    bytes: usize,
    stamp: u64,
    painted: bool,
}

impl PixelLru {
    fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            clock: 0,
            frame_start: 0,
            previous_frame_start: 0,
            viewer_keys: [None, None],
            total_bytes: 0,
            max_bytes,
            max_entries,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn begin_frame(&mut self) {
        self.previous_frame_start = self.frame_start;
        self.frame_start = self.clock;
    }

    /// Returns the pixels and marks the entry most recently used.
    fn get(&mut self, key: &CacheKey) -> Option<Pixels> {
        self.clock += 1;
        let stamp = self.clock;
        let entry = self.entries.get_mut(key)?;
        self.order.remove(&entry.stamp);
        entry.stamp = stamp;
        entry.painted = true;
        self.order.insert(stamp, key.clone());
        Some(entry.pixels.clone())
    }

    fn request_viewer(&mut self, key: &CacheKey) -> Option<Pixels> {
        if self.viewer_keys[0].as_ref() != Some(key) {
            if self.viewer_keys[1].as_ref() == Some(key) {
                self.viewer_keys.swap(0, 1);
            } else {
                let previous = self.viewer_keys[0].take().filter(|prev| {
                    matches!(key, CacheKey::Compare(..)) && matches!(prev, CacheKey::Compare(..))
                });
                self.viewer_keys = [Some(key.clone()), previous];
            }
        }
        self.get(key)
    }

    fn remove(&mut self, key: &CacheKey, retired: &mut Vec<Pixels>) {
        if let Some(old) = self.entries.remove(key) {
            self.order.remove(&old.stamp);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            retired.push(old.pixels);
        }
    }

    /// Stores `pixels`, evicting the oldest-used entries until the byte and entry budgets hold.
    /// A neighbour may fill spare room but must never displace the viewer,
    /// even if it finishes between the foreground decode and the next paint.
    fn insert(
        &mut self,
        key: CacheKey,
        pixels: Pixels,
        bytes: usize,
        retired: &mut Vec<Pixels>,
    ) -> DecodeOutcome {
        if bytes > self.max_bytes {
            self.remove(&key, retired);
            return DecodeOutcome::TooLarge;
        }
        let mut room = self.max_bytes - bytes;
        let mut slots = self.max_entries;
        for held in self.viewer_keys.iter().flatten().filter(|&k| k != &key) {
            if let Some(frame) = self.entries.get(held) {
                if slots < 2 || frame.bytes > room {
                    return DecodeOutcome::Deferred;
                }
                room -= frame.bytes;
                slots -= 1;
            }
        }
        self.remove(&key, retired);
        while self.total_bytes + bytes > self.max_bytes || self.entries.len() >= self.max_entries {
            // A scroll jump or a burst of neighbouring decodes must not push a
            // painted tile back to a placeholder. Prefer anything outside the
            // last two paints, including unshown prefetches. Keep the hard cap
            // even when a single viewport exceeds it.
            let mut candidates = self
                .order
                .iter()
                .filter(|(_, key)| !self.viewer_keys.iter().flatten().any(|k| k == *key));
            let stamp = candidates
                .clone()
                .find(|(stamp, key)| {
                    **stamp <= self.previous_frame_start || !self.entries[*key].painted
                })
                .or_else(|| candidates.next())
                .map(|(&stamp, _)| stamp);
            let Some(oldest) = stamp.and_then(|stamp| self.order.remove(&stamp)) else {
                break;
            };
            if let Some(old) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
                retired.push(old.pixels);
            }
        }
        self.clock += 1;
        self.order.insert(self.clock, key.clone());
        self.total_bytes += bytes;
        self.entries.insert(
            key,
            LruEntry {
                pixels,
                bytes,
                stamp: self.clock,
                painted: false,
            },
        );
        DecodeOutcome::Cached
    }
}

/// Decodes that failed recently, so a missing or half-written file is retried after a short
/// backoff instead of being cached as "no image" forever (or hammered every frame).
#[derive(Default)]
struct FailureLog {
    failed_at: HashMap<CacheKey, Instant>,
}

impl FailureLog {
    fn note(&mut self, key: CacheKey, now: Instant) {
        if self.failed_at.len() >= FAILURE_LOG_CAPACITY {
            self.failed_at
                .retain(|_, at| now.duration_since(*at) < FAILURE_BACKOFF);
            if self.failed_at.len() >= FAILURE_LOG_CAPACITY {
                self.failed_at.clear();
            }
        }
        self.failed_at.insert(key, now);
    }

    fn backing_off(&mut self, key: &CacheKey, now: Instant) -> bool {
        match self.failed_at.get(key) {
            Some(at) if now.duration_since(*at) < FAILURE_BACKOFF => true,
            Some(_) => {
                self.failed_at.remove(key);
                false
            }
            None => false,
        }
    }
}

static TILE_CACHE: OnceLock<Mutex<PixelLru>> = OnceLock::new();
static FULL_CACHE: OnceLock<Mutex<PixelLru>> = OnceLock::new();
static FAILURES: OnceLock<Mutex<FailureLog>> = OnceLock::new();
static HISTOGRAM_CACHE: OnceLock<Mutex<HashMap<PathBuf, Option<HistogramBins>>>> = OnceLock::new();
type MetadataCacheMap = HashMap<PathBuf, Vec<(String, String)>>;
static METADATA_CACHE: OnceLock<Mutex<MetadataCacheMap>> = OnceLock::new();
static EXIF_CACHE: OnceLock<Mutex<ExifLru>> = OnceLock::new();

const EXIF_CACHE_MAX_ENTRIES: usize = 32_768;

type ExifCacheKey = (PathBuf, u128, u64);

#[derive(Default)]
struct ExifLru {
    entries: HashMap<ExifCacheKey, (u64, Option<phoenix_media::exif_meta::CameraExif>)>,
    /// Latest `(mtime_ns, len)` observed for a path so UI-thread cache peeks never touch disk.
    by_path: HashMap<PathBuf, (u128, u64)>,
    order: std::collections::BTreeMap<u64, ExifCacheKey>,
    clock: u64,
}

impl ExifLru {
    fn get_exact(
        &mut self,
        key: &ExifCacheKey,
    ) -> Option<Option<phoenix_media::exif_meta::CameraExif>> {
        let (stamp, val) = self.entries.get_mut(key)?;
        self.order.remove(stamp);
        self.clock = self.clock.wrapping_add(1);
        *stamp = self.clock;
        let out = val.clone();
        self.order.insert(self.clock, key.clone());
        Some(out)
    }

    fn peek_by_path(&self, path: &Path) -> Option<phoenix_media::exif_meta::CameraExif> {
        let &(mtime, len) = self.by_path.get(path)?;
        self.entries
            .get(&(path.to_path_buf(), mtime, len))
            .and_then(|(_, v)| v.clone())
    }

    fn insert(&mut self, key: ExifCacheKey, value: Option<phoenix_media::exif_meta::CameraExif>) {
        // Drop any stale version for the same path first.
        if let Some((old_mtime, old_len)) = self.by_path.insert(key.0.clone(), (key.1, key.2)) {
            let old_key = (key.0.clone(), old_mtime, old_len);
            if old_key != key
                && let Some((old_stamp, _)) = self.entries.remove(&old_key)
            {
                self.order.remove(&old_stamp);
            }
        }
        if let Some((old_stamp, _)) = self.entries.remove(&key) {
            self.order.remove(&old_stamp);
        }
        while self.entries.len() >= EXIF_CACHE_MAX_ENTRIES {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest_key);
            if self.by_path.get(&oldest_key.0) == Some(&(oldest_key.1, oldest_key.2)) {
                self.by_path.remove(&oldest_key.0);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let stamp = self.clock;
        self.order.insert(stamp, key.clone());
        self.entries.insert(key, (stamp, value));
    }

    fn remove_path(&mut self, path: &Path) {
        if let Some((mtime, len)) = self.by_path.remove(path) {
            let key = (path.to_path_buf(), mtime, len);
            if let Some((stamp, _)) = self.entries.remove(&key) {
                self.order.remove(&stamp);
            }
        }
    }
}

/// High-resolution 64-bin normalized luminance + RGB histogram + telemetry stats for the
/// Eagle-inspired multi-channel Inspector histogram widget.
#[derive(Debug, Clone)]
pub struct HistogramBins {
    pub luma: [f32; 64],
    pub r: [f32; 64],
    pub g: [f32; 64],
    pub b: [f32; 64],
    pub mean: f32,
    pub median: u8,
    pub mode: u8,
    pub std_dev: f32,
    pub pixel_count: u64,
    pub min_val: u8,
    pub max_val: u8,
    pub clipped_pct: f32,
    pub peak_pct: f32,
}

/// Initializes the local NVMe SSD fast QOI tile cache directory (`<data_dir>/fast_tiles`).
#[cfg(not(test))]
pub fn init_disk_tile_cache(dir: PathBuf) {
    crate::fast_tile_cache::init(dir);
}

fn cache_for(key: &CacheKey) -> &'static Mutex<PixelLru> {
    match key {
        CacheKey::Tile(_)
        | CacheKey::Variant(_, _)
        | CacheKey::EditedTile(_, _)
        | CacheKey::GrayscaleTile(_, _) => TILE_CACHE.get_or_init(|| {
            Mutex::new(PixelLru::new(
                PIXEL_CACHE_MAX_BYTES,
                PIXEL_CACHE_MAX_ENTRIES,
            ))
        }),
        CacheKey::File(_) | CacheKey::Edited(_, _) | CacheKey::Compare(..) => FULL_CACHE
            .get_or_init(|| {
                Mutex::new(PixelLru::new(PIXEL_CACHE_MAX_BYTES, FULL_CACHE_MAX_ENTRIES))
            }),
    }
}

fn failures() -> &'static Mutex<FailureLog> {
    FAILURES.get_or_init(|| Mutex::new(FailureLog::default()))
}

/// A paint or prefetch may skip a busy cache, but visible media needs another
/// frame even if the current worker is evicting an entry or recording a failure.
fn poll_lock<'a, T>(
    lock: &'a Mutex<T>,
    retry: Option<&rune::Waker>,
) -> Option<std::sync::MutexGuard<'a, T>> {
    match lock.try_lock() {
        Ok(guard) => Some(guard),
        Err(std::sync::TryLockError::Poisoned(err)) => Some(err.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => {
            if let Some(wake) = retry {
                wake();
            }
            None
        }
    }
}

/// A resident frame must never flash a placeholder merely because a worker
/// is updating LRU order. Only the in-memory index and cheap pixel handles are
/// touched under this lock. Decode, disk I/O and freeing buffers happen outside.
fn cache_get(key: &CacheKey) -> Option<Pixels> {
    cache_for(key)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
}

/// Background probes must not make speculative tiles look visible.
fn cache_peek(key: &CacheKey) -> Option<Pixels> {
    cache_for(key)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .get(key)
        .map(|entry| entry.pixels.clone())
}

pub(crate) fn begin_preview_frame() {
    for cache in [TILE_CACHE.get(), FULL_CACHE.get()].into_iter().flatten() {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin_frame();
    }
}

/// Drops all RAM, backoff, histogram, and local SSD QOI cache entries for `path` (called after
/// an item's custom thumbnail or video poster is replaced on disk).
pub fn invalidate_cached_path(path: &Path) {
    crate::fast_tile_cache::invalidate_tile(path);
    let mut retired = Vec::new();
    for cache in [TILE_CACHE.get(), FULL_CACHE.get()].into_iter().flatten() {
        let mut lru = cache.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<CacheKey> = lru
            .entries
            .keys()
            .filter(|k| match k {
                CacheKey::File(p)
                | CacheKey::Tile(p)
                | CacheKey::Variant(p, _)
                | CacheKey::Edited(p, _)
                | CacheKey::EditedTile(p, _)
                | CacheKey::GrayscaleTile(p, _)
                | CacheKey::Compare(p, _) => p.as_path() == path,
            })
            .cloned()
            .collect();
        for key in keys {
            if let Some(entry) = lru.entries.remove(&key) {
                lru.order.remove(&entry.stamp);
                lru.total_bytes = lru.total_bytes.saturating_sub(entry.bytes);
                retired.push(entry.pixels);
            }
        }
    }
    drop(retired);
    {
        let mut log = failures().lock().unwrap_or_else(|e| e.into_inner());
        log.failed_at.retain(|k, _| match k {
            CacheKey::File(p)
            | CacheKey::Tile(p)
            | CacheKey::Variant(p, _)
            | CacheKey::Edited(p, _)
            | CacheKey::EditedTile(p, _)
            | CacheKey::GrayscaleTile(p, _)
            | CacheKey::Compare(p, _) => p.as_path() != path,
        });
    }
    if let Some(hcache) = HISTOGRAM_CACHE.get() {
        hcache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
    }
    if let Some(ecache) = EXIF_CACHE.get() {
        ecache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_path(path);
    }
}

fn backing_off(key: &CacheKey) -> bool {
    failures()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .backing_off(key, Instant::now())
}

/// What [`record_decode`] did with one decode result.
#[derive(Debug, PartialEq, Eq)]
enum DecodeOutcome {
    /// The pixels are in the cache: repaint.
    Cached,
    /// A speculative frame would evict the viewer. It can be requested
    /// immediately when the user advances, without a failure backoff.
    Deferred,
    /// The buffer decoded but the cache refuses to hold it; recorded as a failure so it is not
    /// re-decoded in a tight loop. Nothing new is on screen, so nothing repaints.
    TooLarge,
    /// The decode failed; recorded for the short backoff.
    Failed,
}

/// Retire evictions only after releasing the index. Dropping a full-resolution
/// frame can unmap hundreds of MiB. Do not nest the failure log and cache locks.
fn record_decode(
    cache: &Mutex<PixelLru>,
    log: &Mutex<FailureLog>,
    key: CacheKey,
    decoded: &(Option<Pixels>, usize),
    now: Instant,
) -> DecodeOutcome {
    let failure = if let (Some(pixels), bytes) = decoded {
        let mut retired = Vec::new();
        let inserted = cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key.clone(),
            pixels.clone(),
            *bytes,
            &mut retired,
        );
        drop(retired);
        if inserted != DecodeOutcome::TooLarge {
            return inserted;
        }
        DecodeOutcome::TooLarge
    } else {
        DecodeOutcome::Failed
    };
    log.lock().unwrap_or_else(|e| e.into_inner()).note(key, now);
    failure
}

/// Only a new resident decode advances the epoch. An otherwise valid
/// neighbour that did not fit can be retried as a foreground request.
fn store_decoded_cached(
    key: CacheKey,
    decoded: (Option<Pixels>, usize),
) -> (Option<Pixels>, DecodeOutcome) {
    let outcome = record_decode(cache_for(&key), failures(), key, &decoded, Instant::now());
    if outcome == DecodeOutcome::Cached {
        DECODE_EPOCH.fetch_add(1, Ordering::Release);
    }
    (decoded.0, outcome)
}

fn store_decoded(key: CacheKey, decoded: (Option<Pixels>, usize)) -> Option<Pixels> {
    store_decoded_cached(key, decoded).0
}

/// Bumped every time decoded pixels land in the cache. The UI's poll hook compares it with the
/// last value it saw and repaints when it advanced, so finished thumbnails and folder covers
/// appear at once instead of waiting for the next scroll, click or hover.
static DECODE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Current decode epoch (see [`DECODE_EPOCH`]).
pub fn decode_epoch() -> u64 {
    DECODE_EPOCH.load(Ordering::Acquire)
}

/// Number of foreground tile/image decode jobs currently queued or executing.
/// Used by low-priority background backfills (EXIF, pHash, palette) to yield disk IOPS and CPU
/// while the user is actively loading thumbnails.
static ACTIVE_DECODE_JOBS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Monotonic epoch baseline for [`LAST_DECODE_ACTIVITY_MS`].
static DECODE_ACTIVITY_ORIGIN: OnceLock<Instant> = OnceLock::new();
/// Milliseconds since [`DECODE_ACTIVITY_ORIGIN`] (+ 1; `0` = never) when a decode job was last
/// queued or completed.
static LAST_DECODE_ACTIVITY_MS: AtomicU64 = AtomicU64::new(0);
/// Cooldown after the last thumbnail decode during which background backfills stay yielded so
/// rapid scroll bursts don't interleave heavy disk scans between frames.
const DECODE_BUSY_COOLDOWN_MS: u64 = 350;

fn note_decode_activity() {
    let origin = DECODE_ACTIVITY_ORIGIN.get_or_init(Instant::now);
    let now_ms = origin.elapsed().as_millis() as u64 + 1;
    LAST_DECODE_ACTIVITY_MS.store(now_ms, Ordering::Release);
}

/// Returns `true` while foreground thumbnail/viewer decodes are queued, running, or recently
/// finished, signaling background backfills to pause briefly so thumbnail loading never starves.
pub(crate) fn is_thumbnail_decode_busy() -> bool {
    if ACTIVE_DECODE_JOBS.load(Ordering::Acquire) > 0 {
        return true;
    }
    let last = LAST_DECODE_ACTIVITY_MS.load(Ordering::Acquire);
    if last == 0 {
        return false;
    }
    let Some(origin) = DECODE_ACTIVITY_ORIGIN.get() else {
        return false;
    };
    let now_ms = origin.elapsed().as_millis() as u64 + 1;
    now_ms.saturating_sub(last) < DECODE_BUSY_COOLDOWN_MS
}

/// Non-blocking cache-only lookup of the full-resolution decode (never touches the disk).
pub fn load_pixels_cached(path: &Path) -> Option<Pixels> {
    cache_get(&CacheKey::File(path.to_path_buf()))
}

/// Non-blocking cache-only lookup of the grid / cover tile (never touches the disk).
pub fn load_tile_cached(path: &Path) -> Option<Pixels> {
    cache_get(&CacheKey::Tile(path.to_path_buf()))
}

/// Cache-only lookup of a thumbnail for display: the grid tile if decoded, else the
/// full-resolution decode (demo libraries load covers at full size).
pub fn load_cover_cached(path: &Path) -> Option<Pixels> {
    load_tile_cached(path).or_else(|| load_pixels_cached(path))
}

/// Number of background image decoder threads (16 workers saturate NVMe / USB 3.0 UASP NCQ
/// queues and multi-core CPUs for near-instant scroll jumps).
const DECODE_WORKERS: usize = 16;
const DECODE_QUEUE_CAPACITY: usize = 512;
/// At most 2 full-resolution decodes run concurrently so multi-megapixel originals cannot stack
/// 4x working buffers at once.
const MAX_CONCURRENT_FULL_DECODES: usize = 2;
/// Minimum interval between UI repaints triggered by bursts of completed tile decodes.
const WAKE_COALESCE_INTERVAL: Duration = Duration::from_millis(16);

struct FullDecodeGate {
    active: Mutex<usize>,
    wake: Condvar,
}

static FULL_DECODE_GATE: OnceLock<FullDecodeGate> = OnceLock::new();

struct FullDecodePermit(&'static FullDecodeGate);

impl Drop for FullDecodePermit {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        self.0.wake.notify_one();
    }
}

fn acquire_full_decode_permit() -> FullDecodePermit {
    let gate = FULL_DECODE_GATE.get_or_init(|| FullDecodeGate {
        active: Mutex::new(0),
        wake: Condvar::new(),
    });
    let mut active = gate.active.lock().unwrap_or_else(|e| e.into_inner());
    while *active >= MAX_CONCURRENT_FULL_DECODES {
        active = gate.wake.wait(active).unwrap_or_else(|e| e.into_inner());
    }
    *active += 1;
    FullDecodePermit(gate)
}

/// Coalesces rapid bursts of decoded thumbnails into at most one UI wake per frame (~60 Hz):
/// fires immediately on the leading edge (zero latency for the first tile!) and batches any
/// further tiles arriving within [`WAKE_COALESCE_INTERVAL`] into one trailing wake.
struct WakeCoalescer {
    state: Mutex<WakeState>,
    wake: Condvar,
}

struct WakeState {
    last_wake: Option<Instant>,
    wakers: Vec<rune::Waker>,
    pending: bool,
}

static WAKE_COALESCER: OnceLock<Arc<WakeCoalescer>> = OnceLock::new();

fn schedule_decode_wake(waker: rune::Waker) {
    let coalescer = WAKE_COALESCER.get_or_init(|| {
        let c = Arc::new(WakeCoalescer {
            state: Mutex::new(WakeState {
                last_wake: None,
                wakers: Vec::new(),
                pending: false,
            }),
            wake: Condvar::new(),
        });
        let bg = Arc::clone(&c);
        let _ = std::thread::Builder::new()
            .name("suzaku-wake-coalesce".into())
            .spawn(move || {
                loop {
                    let wait = {
                        let mut st = bg.state.lock().unwrap_or_else(|e| e.into_inner());
                        while !st.pending {
                            st = bg.wake.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        st.last_wake
                            .map(|at| WAKE_COALESCE_INTERVAL.saturating_sub(at.elapsed()))
                            .unwrap_or(Duration::ZERO)
                    };
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                    let batch = {
                        let mut st = bg.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.pending = false;
                        st.last_wake = Some(Instant::now());
                        std::mem::take(&mut st.wakers)
                    };
                    for w in batch {
                        w();
                    }
                }
            });
        c
    });
    let fire_now = {
        let mut st = coalescer.state.lock().unwrap_or_else(|e| e.into_inner());
        let idle = st
            .last_wake
            .is_none_or(|at| at.elapsed() >= WAKE_COALESCE_INTERVAL);
        if idle && !st.pending {
            st.last_wake = Some(Instant::now());
            true
        } else {
            if !st
                .wakers
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &waker))
            {
                st.wakers.push(waker.clone());
            }
            if !st.pending {
                st.pending = true;
                coalescer.wake.notify_one();
            }
            false
        }
    };
    if fire_now {
        waker();
    }
}

/// A queued decode, stamped with the generation it was requested in.
struct DecodeJob {
    key: CacheKey,
    path: PathBuf,
    tile: bool,
    transform: Option<ItemEdit>,
    generation: u64,
    waker: rune::Waker,
}

/// Pending decodes: a LIFO deque (the newest request, i.e. what is on screen now, decodes
/// first) plus the set of keys queued or in flight so a key is never decoded twice at once.
#[derive(Default)]
struct DecodeState {
    jobs: VecDeque<DecodeJob>,
    pending: HashSet<CacheKey>,
    /// A silent prefetch can become the visible frame during its decode.
    visible_wakes: HashMap<CacheKey, rune::Waker>,
}

impl DecodeState {
    /// Queues `job`, or moves an already queued one to the front of the line and re-stamps it
    /// (it is still wanted: the caller is asking for it right now). Returns `true` when a worker
    /// should be woken. When the queue overflows, the oldest (least recently wanted) job goes.
    fn request(&mut self, job: DecodeJob) -> bool {
        if !self.pending.insert(job.key.clone()) {
            if let Some(pos) = self.jobs.iter().position(|queued| queued.key == job.key)
                && let Some(mut queued) = self.jobs.remove(pos)
            {
                queued.generation = job.generation;
                queued.waker = job.waker;
                self.jobs.push_back(queued);
            } else {
                self.visible_wakes.insert(job.key, job.waker);
            }
            return false;
        }
        self.jobs.push_back(job);
        if self.jobs.len() > DECODE_QUEUE_CAPACITY
            && let Some(dropped) = self.jobs.pop_front()
        {
            self.pending.remove(&dropped.key);
        }
        true
    }

    /// Pops the newest job of `generation`; jobs from any other generation are dropped.
    fn take_next(&mut self, generation: u64) -> Option<DecodeJob> {
        while let Some(job) = self.jobs.pop_back() {
            if job.generation == generation {
                return Some(job);
            }
            self.pending.remove(&job.key);
        }
        None
    }

    /// Drops every queued job (a view switch makes them all stale). In-flight decodes finish.
    fn cancel_queued(&mut self) {
        for job in self.jobs.drain(..) {
            self.pending.remove(&job.key);
        }
    }

    fn finish(&mut self, key: &CacheKey) -> Option<rune::Waker> {
        self.pending.remove(key);
        self.visible_wakes.remove(key)
    }
}

struct DecodeQueue {
    state: Mutex<DecodeState>,
    wake: Condvar,
}

/// Generation of the current view. Decode requests are stamped with it; bumping it drops every
/// queued job from the previous view before it is decoded.
static DECODE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Marks a folder / view switch: queued decodes from the previous view are cancelled before
/// they run, so the new view's requests are not stuck behind thousands of stale ones.
pub fn bump_decode_generation() {
    DECODE_GENERATION.fetch_add(1, Ordering::AcqRel);
    // take_next also checks generations, so a worker holding the queue
    // can safely prune the stale jobs itself.
    if let Some(queue) = DECODE_QUEUE.get()
        && let Some(mut state) = poll_lock(&queue.state, None)
    {
        state.cancel_queued();
    }
}

static DECODE_QUEUE: OnceLock<std::sync::Arc<DecodeQueue>> = OnceLock::new();

fn decode_queue() -> &'static std::sync::Arc<DecodeQueue> {
    DECODE_QUEUE.get_or_init(|| {
        let queue = std::sync::Arc::new(DecodeQueue {
            state: Mutex::new(DecodeState::default()),
            wake: Condvar::new(),
        });
        for idx in 0..DECODE_WORKERS {
            let queue = std::sync::Arc::clone(&queue);
            let _ = std::thread::Builder::new()
                .name(format!("suzaku-thumb-{idx}"))
                .spawn(move || decode_worker(&queue));
        }
        queue
    })
}

fn decode_worker(queue: &DecodeQueue) {
    loop {
        let job = {
            let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = state.take_next(DECODE_GENERATION.load(Ordering::Acquire)) {
                    break job;
                }
                state = queue.wake.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        struct ActiveDecodeGuard;
        impl Drop for ActiveDecodeGuard {
            fn drop(&mut self) {
                ACTIVE_DECODE_JOBS.fetch_sub(1, Ordering::AcqRel);
                note_decode_activity();
            }
        }
        ACTIVE_DECODE_JOBS.fetch_add(1, Ordering::AcqRel);
        note_decode_activity();
        let _active_guard = ActiveDecodeGuard;
        let decoded = if matches!(job.key, CacheKey::GrayscaleTile(..)) {
            let edit = job.transform.unwrap_or_default();
            decode_grayscale_tile_to_pixels(&job.path, edit)
        } else if let Some(edit) = job.transform {
            let _permit = acquire_full_decode_permit();
            if job.tile {
                decode_edited_tile_to_pixels(&job.path, edit)
            } else if matches!(job.key, CacheKey::Compare(..)) {
                decode_edited_with_cap(&job.path, edit, COMPARE_MAX_EDGE)
            } else {
                decode_edited_to_pixels(&job.path, edit)
            }
        } else if job.tile {
            decode_tile_to_pixels(&job.path)
        } else {
            let _permit = acquire_full_decode_permit();
            decode_file_to_pixels(&job.path)
        };
        let outcome = store_decoded_cached(job.key.clone(), decoded).1;
        let visible = queue
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish(&job.key);
        // A visible request can arrive just after admission was deferred but
        // before finish removes the pending key. Wake it to retry immediately.
        if let Some(wake) = visible
            && (outcome == DecodeOutcome::Deferred
                || (outcome == DecodeOutcome::Cached && !Arc::ptr_eq(&wake, &job.waker)))
        {
            schedule_decode_wake(wake);
        }
        if outcome == DecodeOutcome::Cached {
            schedule_decode_wake(job.waker);
        }
    }
}

/// Cache lookup that never blocks on disk: returns cached pixels, or queues a background decode
/// (newest request first) and returns `None`. The waker fires once the pixels are cached.
fn request_async(
    key: CacheKey,
    path: &Path,
    tile: bool,
    transform: Option<ItemEdit>,
    waker: rune::Waker,
) -> Option<Pixels> {
    let pixels = if tile {
        cache_get(&key)
    } else {
        cache_for(&key)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .request_viewer(&key)
    };
    if pixels.is_some() {
        return pixels;
    }
    queue_decode(key, path, tile, transform, waker);
    None
}

fn queue_decode(
    key: CacheKey,
    path: &Path,
    tile: bool,
    transform: Option<ItemEdit>,
    waker: rune::Waker,
) {
    if is_known_non_image_ext(path)
        || poll_lock(failures(), Some(&waker))
            .is_none_or(|mut log| log.backing_off(&key, Instant::now()))
    {
        return;
    }
    let queue = decode_queue();
    let Some(mut state) = poll_lock(&queue.state, Some(&waker)) else {
        return;
    };
    let wake = state.request(DecodeJob {
        key,
        path: path.to_path_buf(),
        tile,
        transform,
        generation: DECODE_GENERATION.load(Ordering::Acquire),
        waker,
    });
    drop(state);
    note_decode_activity();
    if wake {
        queue.wake.notify_one();
    }
}

/// Non-blocking, full-resolution lookup used by the viewer. Returns `Some(pixels)` if cached, or
/// schedules a background decode and wakes Rune via `waker` once ready.
pub fn load_pixels_async(path: &Path, waker: Option<rune::Waker>) -> Option<Pixels> {
    match waker {
        Some(waker) => request_async(CacheKey::File(path.to_path_buf()), path, false, None, waker),
        None => load_pixels(path),
    }
}

/// Background full-resolution prefetch: always inserts at the front of the LIFO decode queue so
/// neighbor preloads NEVER jump ahead of the active on-screen image (which pushes to the back).
/// Callers enqueue closer neighbors (`±1`) before farther ones (`±2`, `±3`) so `pop_back` decodes
/// active frame → `±1` → `±2` → `±3` in exact priority order.
pub fn prefetch_full_pixels_with_priority(path: &Path, _high: bool) {
    let key = CacheKey::File(path.to_path_buf());
    if is_known_non_image_ext(path) || cache_peek(&key).is_some() || backing_off(&key) {
        return;
    }
    let path = path.to_path_buf();
    let queue = decode_queue();
    let generation = DECODE_GENERATION.load(Ordering::Acquire);
    // A neighbour is requested only once when stepping. Wait for the short
    // queue bookkeeping section rather than losing the request on contention.
    let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
    if state.pending.len() >= DECODE_QUEUE_CAPACITY * 3 / 4 || !state.pending.insert(key.clone()) {
        return;
    }
    let job = DecodeJob {
        key,
        path,
        tile: false,
        transform: None,
        generation,
        waker: std::sync::Arc::new(|| {}),
    };
    state.jobs.push_front(job);
    queue.wake.notify_one();
}

/// Only RAM hits are synchronous in an interactive window. The worker checks
/// the local QOI cache before touching the source drive in `decode_tile_to_pixels`.
/// Headless fixtures have no event loop to wake and decode synchronously.
pub fn load_tile_async(path: &Path, waker: Option<rune::Waker>) -> Option<Pixels> {
    match waker {
        Some(waker) => request_async(CacheKey::Tile(path.to_path_buf()), path, true, None, waker),
        None => load_tile(path),
    }
}

/// High-priority eager tile decode push called straight from `ItemStore` hydration workers the
/// millisecond a chunk's thumbnail paths resolve — skips an entire UI frame roundtrip!
pub fn prefetch_tile_eager(path: &Path, waker: rune::Waker) {
    let key = CacheKey::Tile(path.to_path_buf());
    if cache_peek(&key).is_none() {
        queue_decode(key, path, true, None, waker);
    }
}

/// True when `path`'s tile decode recently failed and is in backoff (e.g. file deleted/moved).
pub fn is_tile_backed_off(path: &Path) -> bool {
    poll_lock(failures(), None)
        .is_some_and(|mut log| log.backing_off(&CacheKey::Tile(path.to_path_buf()), Instant::now()))
}

/// Below-the-fold covers use the low-priority end of the same queue. Never
/// displace a visible request to load a neighbouring folder.
pub fn load_tile_background(path: &Path, waker: Option<rune::Waker>) -> Option<Pixels> {
    let Some(waker) = waker else {
        return load_tile(path);
    };
    let key = CacheKey::Tile(path.to_path_buf());
    if let Some(pixels) = cache_peek(&key) {
        return Some(pixels);
    }
    if is_known_non_image_ext(path)
        || poll_lock(failures(), Some(&waker))?.backing_off(&key, Instant::now())
    {
        return None;
    }
    let queue = decode_queue();
    let generation = DECODE_GENERATION.load(Ordering::Acquire);
    let mut state = poll_lock(&queue.state, Some(&waker))?;
    if state.pending.len() >= DECODE_QUEUE_CAPACITY * 3 / 4 || !state.pending.insert(key.clone()) {
        return None;
    }
    state.jobs.push_front(DecodeJob {
        key,
        path: path.to_path_buf(),
        tile: true,
        transform: None,
        generation,
        waker,
    });
    queue.wake.notify_one();
    None
}

/// Non-blocking full-resolution lookup with a non-destructive [`ItemEdit`] applied (crop →
/// rotate → flip). An identity edit is the plain original. The file is never modified.
pub fn load_edited_pixels_async(
    path: &Path,
    edit: ItemEdit,
    waker: Option<rune::Waker>,
) -> Option<Pixels> {
    let edit = edit.normalized();
    if edit.is_identity() {
        return load_pixels_async(path, waker);
    }
    match waker {
        Some(waker) => request_async(
            CacheKey::Edited(path.to_path_buf(), edit),
            path,
            false,
            Some(edit),
            waker,
        ),
        None => load_edited_pixels(path, edit),
    }
}

/// A comparison must be able to hold both photos at the same time.
pub fn load_comparison_async(path: &Path, edit: ItemEdit, waker: rune::Waker) -> Option<Pixels> {
    let edit = edit.normalized();
    request_async(
        CacheKey::Compare(path.to_path_buf(), edit),
        path,
        false,
        Some(edit),
        waker,
    )
}

/// Non-blocking grid / inspector tile of an edited item (long edge capped at
/// [`TILE_MAX_EDGE`]). Decodes off the UI thread; the waker fires once it is cached.
pub fn load_edited_tile_async(
    path: &Path,
    edit: ItemEdit,
    waker: Option<rune::Waker>,
) -> Option<Pixels> {
    let edit = edit.normalized();
    if edit.is_identity() {
        return load_tile_async(path, waker);
    }
    let key = CacheKey::EditedTile(path.to_path_buf(), edit);
    match waker {
        Some(waker) => request_async(key, path, true, Some(edit), waker),
        None => load_edited_tile(path, edit),
    }
}

/// Non-blocking moodboard tile lookup with optional flip/edit and off-UI-thread Rec.709
/// grayscale conversion. Grayscale tiles are cached under [`CacheKey::GrayscaleTile`] and
/// converted on background decode workers so the UI thread never blocks on per-pixel conversion.
pub fn load_board_tile_async(
    path: &Path,
    edit: ItemEdit,
    grayscale: bool,
    waker: Option<rune::Waker>,
) -> Option<Pixels> {
    if !grayscale {
        return load_edited_tile_async(path, edit, waker);
    }
    let edit = edit.normalized();
    let key = CacheKey::GrayscaleTile(path.to_path_buf(), edit);
    match waker {
        Some(waker) => request_async(key, path, true, Some(edit), waker),
        None => load_grayscale_tile(path, edit),
    }
}

/// Synchronous grayscale tile decode (headless snapshots and tests).
pub fn load_grayscale_tile(path: &Path, edit: ItemEdit) -> Option<Pixels> {
    let edit = edit.normalized();
    let key = CacheKey::GrayscaleTile(path.to_path_buf(), edit);
    if let Some(pixels) = cache_get(&key) {
        return Some(pixels);
    }
    if backing_off(&key) {
        return None;
    }
    store_decoded(key, decode_grayscale_tile_to_pixels(path, edit))
}

/// Cache-only lookup of a grayscale tile (never touches disk or queues a decode).
#[cfg(test)]
pub fn load_grayscale_tile_cached(path: &Path, edit: ItemEdit) -> Option<Pixels> {
    cache_get(&CacheKey::GrayscaleTile(
        path.to_path_buf(),
        edit.normalized(),
    ))
}

/// Whether a background decode job for `path` is currently queued or in flight.
#[cfg(test)]
pub fn has_pending_decode_for_path(path: &Path) -> bool {
    let Some(queue) = DECODE_QUEUE.get() else {
        return false;
    };
    let state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
    state.pending.iter().any(|k| match k {
        CacheKey::File(p)
        | CacheKey::Tile(p)
        | CacheKey::Variant(p, _)
        | CacheKey::Edited(p, _)
        | CacheKey::EditedTile(p, _)
        | CacheKey::GrayscaleTile(p, _)
        | CacheKey::Compare(p, _) => p.as_path() == path,
    })
}

/// Lookup of a matching thumbnail without starting a second decode of the original.
pub fn load_edited_tile_cached(path: &Path, edit: ItemEdit) -> Option<Pixels> {
    let edit = edit.normalized();
    if edit.is_identity() {
        return load_tile_cached(path);
    }
    cache_get(&CacheKey::EditedTile(path.to_path_buf(), edit))
}

/// Cache-only lookup of a full-resolution decode with `edit` applied (never touches the disk).
pub fn load_edited_pixels_cached(path: &Path, edit: ItemEdit) -> Option<Pixels> {
    let edit = edit.normalized();
    if edit.is_identity() {
        return load_pixels_cached(path);
    }
    cache_get(&CacheKey::Edited(path.to_path_buf(), edit))
}

/// True when decoding `path` with `edit` applied recently failed (a corrupt or unsupported
/// file): what a caller waiting for [`load_edited_pixels_async`] checks to give up. Fades after
/// the failure backoff, like every failure record.
pub fn edited_pixels_failed(path: &Path, edit: ItemEdit) -> bool {
    let edit = edit.normalized();
    let key = if edit.is_identity() {
        CacheKey::File(path.to_path_buf())
    } else {
        CacheKey::Edited(path.to_path_buf(), edit)
    };
    poll_lock(failures(), None).is_some_and(|mut log| log.backing_off(&key, Instant::now()))
}

/// Synchronous edited tile decode (headless snapshots and tests).
pub fn load_edited_tile(path: &Path, edit: ItemEdit) -> Option<Pixels> {
    let edit = edit.normalized();
    if edit.is_identity() {
        return load_tile(path);
    }
    let key = CacheKey::EditedTile(path.to_path_buf(), edit);
    if let Some(pixels) = cache_get(&key) {
        return Some(pixels);
    }
    if backing_off(&key) {
        return None;
    }
    store_decoded(key, decode_edited_tile_to_pixels(path, edit))
}

/// Synchronous tile decode (headless snapshots and tests).
pub fn load_tile(path: &Path) -> Option<Pixels> {
    let key = CacheKey::Tile(path.to_path_buf());
    if let Some(pixels) = cache_get(&key) {
        return Some(pixels);
    }
    if backing_off(&key) {
        return None;
    }
    store_decoded(key, decode_tile_to_pixels(path))
}

/// Loads an image with a non-destructive [`ItemEdit`] applied (synchronous: headless
/// snapshots, tests and demo libraries).
pub fn load_edited_pixels(path: &Path, edit: ItemEdit) -> Option<Pixels> {
    let edit = edit.normalized();
    if edit.is_identity() {
        return load_pixels(path);
    }
    let key = CacheKey::Edited(path.to_path_buf(), edit);
    if let Some(pixels) = cache_get(&key) {
        return Some(pixels);
    }
    if backing_off(&key) {
        return None;
    }
    store_decoded(key, decode_edited_to_pixels(path, edit))
}

/// Opens `path` the way the viewer does (magic-byte format sniffing, EXIF orientation applied),
/// which is the pixel space crop rectangles are defined in. `None` for non-images.
#[cfg(test)]
pub fn open_image_for_edit(path: &Path) -> Option<image::DynamicImage> {
    open_image_by_magic(path)
}

/// Applies `edit` to a decoded image: crop (in the source's own space), rotate clockwise by
/// `turns` quarter-turns, then flip horizontally. The identity edit returns the image untouched.
pub fn apply_item_edit(img: image::DynamicImage, edit: &ItemEdit) -> image::DynamicImage {
    let edit = edit.normalized();
    let mut img = img;
    if let Some(crop) = edit.crop {
        let (x, y, w, h) = crop.pixel_rect(img.width(), img.height());
        if (x, y, w, h) != (0, 0, img.width(), img.height()) {
            img = img.crop_imm(x, y, w, h);
        }
    }
    match edit.turns % 4 {
        1 => img = img.rotate90(),
        2 => img = img.rotate180(),
        3 => img = img.rotate270(),
        _ => {}
    }
    if edit.flip_h {
        img = img.fliph();
    }
    img
}

fn decode_edited_to_pixels(path: &Path, edit: ItemEdit) -> (Option<Pixels>, usize) {
    decode_edited_with_cap(path, edit, FULL_MAX_EDGE)
}

fn decode_edited_with_cap(path: &Path, edit: ItemEdit, edge: u32) -> (Option<Pixels>, usize) {
    let Some(img) = open_image_by_magic(path) else {
        return (None, 0);
    };
    // Crop first and cap afterwards, so a tight crop of a huge original keeps its detail.
    let img = apply_item_edit(img, &edit);
    let img = if img.width().max(img.height()) > edge {
        img.thumbnail(edge, edge)
    } else {
        img
    };
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    let raw = rgba.into_raw();
    let bytes = raw.len();
    (Some(Pixels::from_rgba(w, h, raw)), bytes)
}

fn decode_edited_tile_to_pixels(path: &Path, edit: ItemEdit) -> (Option<Pixels>, usize) {
    let Some(img) =
        open_image_by_magic(path).or_else(|| fallback_original_image_for_corrupt_thumb(path))
    else {
        return (None, 0);
    };
    let img = apply_item_edit(img, &edit);
    let img = if img.width().max(img.height()) > TILE_MAX_EDGE {
        img.thumbnail(TILE_MAX_EDGE, TILE_MAX_EDGE)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let raw = rgba.into_raw();
    let bytes = raw.len();
    (Some(Pixels::from_rgba(w, h, raw)), bytes)
}

fn rgba_to_grayscale_rec709(pixels: &Pixels) -> (Option<Pixels>, usize) {
    match crate::viewer::edit::convert_pixels_rec709(pixels, usize::MAX, || false) {
        Some((gray, bytes)) => (Some(gray), bytes),
        None => (None, 0),
    }
}

fn decode_grayscale_tile_to_pixels(path: &Path, edit: ItemEdit) -> (Option<Pixels>, usize) {
    let color_key = if edit.is_identity() {
        CacheKey::Tile(path.to_path_buf())
    } else {
        CacheKey::EditedTile(path.to_path_buf(), edit)
    };
    if let Some(cached) = cache_peek(&color_key) {
        return rgba_to_grayscale_rec709(&cached);
    }
    let (decoded, _) = if edit.is_identity() {
        decode_tile_to_pixels(path)
    } else {
        let _permit = acquire_full_decode_permit();
        decode_edited_tile_to_pixels(path, edit)
    };
    match decoded {
        Some(pixels) => rgba_to_grayscale_rec709(&pixels),
        None => (None, 0),
    }
}

/// Non-blocking cache-only lookup for a precomputed histogram (never touches disk on UI thread).
pub fn compute_histogram_cached(path: &Path) -> Option<HistogramBins> {
    let hcache = HISTOGRAM_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let guard = poll_lock(hcache, None)?;
    guard.get(path).cloned().flatten()
}

/// Non-blocking cache-only lookup for embedded PNG/EXIF metadata (never touches disk on UI thread).
pub fn read_embedded_metadata_cached(path: &Path) -> Option<Vec<(String, String)>> {
    let mcache = METADATA_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let guard = poll_lock(mcache, None)?;
    guard.get(path).cloned()
}

/// Non-blocking cache-only lookup for parsed camera EXIF metadata (never touches disk on UI thread).
pub fn read_camera_exif_cached(path: &Path) -> Option<phoenix_media::exif_meta::CameraExif> {
    let ecache = EXIF_CACHE.get_or_init(|| Mutex::new(ExifLru::default()));
    let guard = poll_lock(ecache, None)?;
    guard.peek_by_path(path)
}

fn exif_file_stamp(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((mtime_ns, meta.len()))
}

/// Extracts and caches standard camera EXIF metadata (Make, Model, Lens, ISO, Aperture,
/// Shutter speed, Focal length, DateTimeOriginal) from JPEG, WebP, TIFF, or PNG files.
/// Cache is a bounded 32k-entry LRU keyed by `(path, mtime_ns, len)`.
pub fn read_camera_exif(path: &Path) -> Option<phoenix_media::exif_meta::CameraExif> {
    let (mtime_ns, len) = exif_file_stamp(path)?;
    let key = (path.to_path_buf(), mtime_ns, len);
    let ecache = EXIF_CACHE.get_or_init(|| Mutex::new(ExifLru::default()));
    {
        let mut guard = ecache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_exact(&key) {
            return entry;
        }
    }
    // A read error says nothing about the file's EXIF, so it must not be cached as "none".
    if !phoenix_media::exif_meta::is_readable(path) {
        return None;
    }
    let parsed = phoenix_media::exif_meta::read_camera_exif(path);
    let mut guard = ecache.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(key, parsed.clone());
    parsed
}

/// Computes and caches a 64-bin RGB/luminance histogram + tonal telemetry for the selected image.
pub fn compute_histogram(path: &Path) -> Option<HistogramBins> {
    let hcache = HISTOGRAM_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = hcache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(path) {
            return entry.clone();
        }
    }
    let computed = (|| -> Option<HistogramBins> {
        let img = open_image_by_magic(path)?;
        let (orig_w, orig_h) = (u64::from(img.width()), u64::from(img.height()));
        let small = img.thumbnail(192, 192).to_rgb8();
        let mut l = [0u32; 64];
        let mut r = [0u32; 64];
        let mut g = [0u32; 64];
        let mut b = [0u32; 64];
        let mut luma_256 = [0u32; 256];
        let mut sum: f64 = 0.0;
        let mut sum_sq: f64 = 0.0;
        let mut min_val: u8 = 255;
        let mut max_val: u8 = 0;
        let mut clipped: u64 = 0;
        let mut n: u64 = 0;
        for px in small.pixels() {
            let [pr, pg, pb] = px.0;
            let lum = ((u32::from(pr) * 77 + u32::from(pg) * 150 + u32::from(pb) * 29) >> 8) as u8;
            r[(usize::from(pr) >> 2).min(63)] += 1;
            g[(usize::from(pg) >> 2).min(63)] += 1;
            b[(usize::from(pb) >> 2).min(63)] += 1;
            l[(usize::from(lum) >> 2).min(63)] += 1;
            luma_256[usize::from(lum)] += 1;
            let lf = f64::from(lum);
            sum += lf;
            sum_sq += lf * lf;
            if lum < min_val {
                min_val = lum;
            }
            if lum > max_val {
                max_val = lum;
            }
            if lum == 0 || lum == 255 {
                clipped += 1;
            }
            n += 1;
        }
        if n == 0 {
            return None;
        }
        let n_f = n as f64;
        let mean = (sum / n_f) as f32;
        let var = (sum_sq / n_f - f64::from(mean) * f64::from(mean)).max(0.0);
        let std_dev = var.sqrt() as f32;
        let mut cum: u64 = 0;
        let half = n / 2;
        let mut median: u8 = 0;
        let mut mode: u8 = 0;
        let mut mode_count: u32 = 0;
        for (lvl, &cnt) in luma_256.iter().enumerate() {
            if cnt > mode_count {
                mode_count = cnt;
                mode = lvl as u8;
            }
            if cum <= half && cum + u64::from(cnt) > half {
                median = lvl as u8;
            }
            cum += u64::from(cnt);
        }
        let peak_pct = (f64::from(mode_count) * 100.0 / n_f) as f32;
        let clipped_pct = (clipped as f64 * 100.0 / n_f) as f32;
        let norm = |arr: [u32; 64]| -> [f32; 64] {
            let max = arr.iter().copied().max().unwrap_or(1).max(1) as f32;
            let mut out = [0.0f32; 64];
            for (i, v) in arr.iter().enumerate() {
                out[i] = *v as f32 / max;
            }
            out
        };
        Some(HistogramBins {
            luma: norm(l),
            r: norm(r),
            g: norm(g),
            b: norm(b),
            mean,
            median,
            mode,
            std_dev,
            pixel_count: orig_w.saturating_mul(orig_h),
            min_val,
            max_val,
            clipped_pct,
            peak_pct,
        })
    })();
    let mut guard = hcache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 128 {
        guard.clear();
    }
    guard.insert(path.to_path_buf(), computed.clone());
    computed
}

/// Reads lightweight embedded PNG text chunks (`parameters`, `prompt`, `Software`, `Comment`)
/// and format headers read-only from disk (native equivalent of EXIF / Stable Diffusion Metadata).
pub fn read_embedded_metadata(path: &Path) -> Vec<(String, String)> {
    let mcache = METADATA_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    {
        let guard = mcache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(path) {
            return entry.clone();
        }
    }
    let mut out = Vec::new();
    if let Ok(mut file) = std::fs::File::open(path) {
        use std::io::Read;
        let mut head = vec![0u8; 64 * 1024];
        if let Ok(n) = file.read(&mut head) {
            head.truncate(n);
            if head.starts_with(b"\x89PNG\r\n\x1a\n") {
                out.push(("Container".into(), "PNG".into()));
                let mut pos = 8usize;
                while pos + 12 <= head.len() {
                    let len = u32::from_be_bytes([
                        head[pos],
                        head[pos + 1],
                        head[pos + 2],
                        head[pos + 3],
                    ]) as usize;
                    let kind = &head[pos + 4..pos + 8];
                    let data_start = pos + 8;
                    let data_end = data_start.saturating_add(len);
                    if data_end > head.len() {
                        break;
                    }
                    if kind == b"tEXt"
                        && let Some(nul) = head[data_start..data_end].iter().position(|&b| b == 0)
                    {
                        let key = String::from_utf8_lossy(&head[data_start..data_start + nul])
                            .trim()
                            .to_string();
                        let val = String::from_utf8_lossy(&head[data_start + nul + 1..data_end])
                            .trim()
                            .to_string();
                        if !key.is_empty() && !val.is_empty() {
                            let clipped = if val.chars().count() > 140 {
                                format!("{}…", val.chars().take(140).collect::<String>())
                            } else {
                                val
                            };
                            out.push((key, clipped));
                        }
                    }
                    if kind == b"IDAT" || kind == b"IEND" || out.len() >= 6 {
                        break;
                    }
                    pos = data_end.saturating_add(4);
                }
            } else if head.starts_with(b"RIFF") && head.len() >= 12 && &head[8..12] == b"WEBP" {
                out.push(("Container".into(), "WebP".into()));
            } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
                out.push(("Container".into(), "JPEG".into()));
            }
        }
    }
    let mut guard = mcache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 256 {
        guard.clear();
    }
    guard.insert(path.to_path_buf(), out.clone());
    out
}

/// Resolves the repository's `docs/design/img` directory when running in the workspace
/// (used by the deterministic demo fixture so snapshots render real reference thumbnails).
pub fn design_img_dir() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_img = manifest_dir.join("../../docs/design/img");
    if workspace_img.is_dir() {
        return Some(workspace_img);
    }
    let cwd_img = PathBuf::from("docs/design/img");
    if cwd_img.is_dir() {
        return Some(cwd_img);
    }
    None
}

/// Path to `docs/design/img/c{n:02}.jpg` (`n` in `1..=16`) when available.
pub fn design_sample_path(index_1_based: u32) -> Option<PathBuf> {
    let clamped = ((index_1_based.saturating_sub(1)) % 16) + 1;
    let path = design_img_dir()?.join(format!("c{clamped:02}.jpg"));
    path.is_file().then_some(path)
}

/// Loads and caches an image file from disk into a `rune::Pixels` handle.
pub fn load_pixels(path: &Path) -> Option<Pixels> {
    let key = CacheKey::File(path.to_path_buf());
    if let Some(pixels) = cache_get(&key) {
        return Some(pixels);
    }
    if backing_off(&key) {
        return None;
    }
    store_decoded(key, decode_file_to_pixels(path))
}

/// Loads a framed/cropped variant (`variant` 0..12, mirroring `browse.html:1289-1302`) of an
/// image so the Set Detail demo grid displays distinct poses/crops from `c01.jpg`.
pub fn load_framed_pixels(path: &Path, variant: u8) -> Option<Pixels> {
    let variant = variant % 12;
    if variant == 0 {
        return load_pixels(path);
    }
    let key = CacheKey::Variant(path.to_path_buf(), variant);
    if let Some(pixels) = cache_get(&key) {
        return Some(pixels);
    }
    if backing_off(&key) {
        return None;
    }
    store_decoded(key, decode_variant_to_pixels(path, variant))
}

/// Decodes an image by inspecting its magic bytes rather than its filename extension, and
/// applies EXIF orientation so rotated camera photos display upright.
/// Essential for Eagle libraries, where `*_thumbnail.png` sidecars contain WebP bytes.
fn open_image_by_magic(path: &Path) -> Option<image::DynamicImage> {
    open_image_decoded(path, false).map(|(img, _)| img)
}

/// The colour profile and EXIF block of a decoded file (kept for an edited copy).
#[derive(Debug, Clone, Default)]
pub struct ImageMeta {
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
}

/// [`open_image_by_magic`], also reading the file's ICC profile and EXIF block.
pub fn open_image_for_edit_with_meta(path: &Path) -> Option<(image::DynamicImage, ImageMeta)> {
    open_image_decoded(path, true)
}

/// Decodes a board card image for offscreen export using the exact same decoder as the canvas:
/// applies EXIF orientation, supports HEIC/AVIF/RAW/PSD/SVG/WebP/JPEG/PNG with panic & allocation
/// guards, skips unused ICC/EXIF metadata extraction, and falls back to a sibling original if an
/// Eagle `*_thumbnail.*` sidecar is corrupt.
pub(crate) fn open_board_export_image(path: &Path) -> Option<image::DynamicImage> {
    open_image_by_magic(path).or_else(|| fallback_original_image_for_corrupt_thumb(path))
}

/// Decodes a raster image (JPEG, PNG, WebP, etc.) directly from already-verified in-memory bytes,
/// extracting its ICC profile and EXIF block and applying EXIF orientation without touching disk.
pub fn open_raster_for_edit_with_meta_bytes(
    bytes: &[u8],
) -> Option<(image::DynamicImage, ImageMeta)> {
    std::panic::catch_unwind(|| {
        use image::ImageDecoder as _;
        let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
        reader.limits(limits);
        let mut decoder = reader.into_decoder().ok()?;
        let meta = ImageMeta {
            icc: decoder.icc_profile().ok().flatten(),
            exif: decoder.exif_metadata().ok().flatten(),
        };
        let orientation = decoder
            .orientation()
            .unwrap_or(image::metadata::Orientation::NoTransforms);
        let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
        img.apply_orientation(orientation);
        Some((img, meta))
    })
    .ok()
    .flatten()
}

fn open_image_decoded(path: &Path, with_meta: bool) -> Option<(image::DynamicImage, ImageMeta)> {
    if is_known_non_image_ext(path) {
        return None;
    }
    // A corrupt or exotic file must degrade to "no thumbnail", never take the UI down: guard the
    // decoder against panics and cap the decoded size (huge pixel bombs are rejected up front).
    std::panic::catch_unwind(|| {
        use image::ImageDecoder as _;
        let is_svg = phoenix_media::svg::is_svg_path(path);
        let is_psd = phoenix_media::psd::is_psd_path(path);
        let is_heif = phoenix_media::heif::is_heif_or_avif_path(path);
        let is_raw = phoenix_media::raw::is_raw_path(path);
        let is_font = phoenix_media::font::is_font_path(path);
        let is_model3d = phoenix_media::model3d::is_model3d_path(path);
        if is_svg && let Some(svg) = phoenix_media::svg::decode_svg_file(path, 512, 2048) {
            return Some((svg, ImageMeta::default()));
        }
        if is_psd && let Some(psd) = phoenix_media::psd::decode_psd_file(path, 2048) {
            return Some((psd, ImageMeta::default()));
        }
        if is_heif && let Some(heif) = phoenix_media::heif::decode_heif_or_avif_file_with_meta(path)
        {
            let meta = if with_meta {
                ImageMeta {
                    icc: heif.icc,
                    exif: heif.exif,
                }
            } else {
                ImageMeta::default()
            };
            return Some((heif.image, meta));
        }
        if is_raw
            && let Some(raw) =
                phoenix_media::raw::decode_raw_file(path, phoenix_media::raw::DEFAULT_RAW_MAX_EDGE)
        {
            return Some((raw, ImageMeta::default()));
        }
        if is_font
            && let Some(font) = phoenix_media::font::render_font_specimen_file(
                path,
                phoenix_media::font::DEFAULT_FONT_MAX_EDGE,
                None,
            )
        {
            return Some((font, ImageMeta::default()));
        }
        if is_model3d
            && let Some(model) = phoenix_media::model3d::render_model_preview_image_file(
                path,
                phoenix_media::model3d::MODEL3D_THUMB_MAX_EDGE,
            )
        {
            return Some((model, ImageMeta::default()));
        }
        let decode_raster = || -> Option<(image::DynamicImage, ImageMeta)> {
            let mut reader = image::ImageReader::open(path)
                .ok()?
                .with_guessed_format()
                .ok()?;
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
            reader.limits(limits);
            let mut decoder = reader.into_decoder().ok()?;
            let meta = if with_meta {
                ImageMeta {
                    icc: decoder.icc_profile().ok().flatten(),
                    exif: decoder.exif_metadata().ok().flatten(),
                }
            } else {
                ImageMeta::default()
            };
            let orientation = decoder
                .orientation()
                .unwrap_or(image::metadata::Orientation::NoTransforms);
            let mut img = image::DynamicImage::from_decoder(decoder).ok()?;
            img.apply_orientation(orientation);
            Some((img, meta))
        };
        decode_raster().or_else(|| {
            if !is_heif
                && let Some(heif) = phoenix_media::heif::decode_heif_or_avif_file_with_meta(path)
            {
                let meta = if with_meta {
                    ImageMeta {
                        icc: heif.icc,
                        exif: heif.exif,
                    }
                } else {
                    ImageMeta::default()
                };
                return Some((heif.image, meta));
            }
            (!is_svg)
                .then(|| phoenix_media::svg::decode_svg_file(path, 512, 2048))
                .flatten()
                .or_else(|| {
                    (!is_raw)
                        .then(|| {
                            phoenix_media::raw::decode_raw_file(
                                path,
                                phoenix_media::raw::DEFAULT_RAW_MAX_EDGE,
                            )
                        })
                        .flatten()
                })
                .or_else(|| {
                    (!is_psd)
                        .then(|| phoenix_media::psd::decode_psd_file(path, 2048))
                        .flatten()
                })
                .or_else(|| {
                    (!is_font)
                        .then(|| {
                            phoenix_media::font::render_font_specimen_file(
                                path,
                                phoenix_media::font::DEFAULT_FONT_MAX_EDGE,
                                None,
                            )
                        })
                        .flatten()
                })
                .map(|img| (img, ImageMeta::default()))
        })
    })
    .ok()
    .flatten()
}

/// Upper bound for a single decoder's working memory (~768 MiB) so 45–61 MP 16-bit PNG/TIFF
/// photos still decode cleanly; concurrent full-res decodes are bounded by [`FullDecodeGate`].
const MAX_DECODE_ALLOC_BYTES: u64 = 768 * 1024 * 1024;

/// Extensions that can never be decoded as bitmaps (documents, audio, video, archives); the
/// grid draws a format badge card for these instead.
fn is_known_non_image_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "pdf"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "txt"
            | "md"
            | "rtf"
            | "epub"
            | "mp3"
            | "wav"
            | "flac"
            | "ogg"
            | "m4a"
            | "aac"
            | "opus"
            | "wma"
            | "mp4"
            | "mov"
            | "webm"
            | "mkv"
            | "avi"
            | "m4v"
            | "wmv"
            | "flv"
            | "ts"
            | "mts"
            | "zip"
            | "rar"
            | "7z"
            | "tar"
            | "gz"
            | "bz2"
            | "xz"
            | "iso"
            | "dmg"
            | "ai"
            | "sketch"
            | "fig"
            | "blend"
            | "exe"
            | "dll"
            | "json"
    )
}

/// Decodes an image file downscaled to fit within `max_edge` pixels as straight RGBA8, using the
/// same magic-byte sniffing and EXIF orientation pipeline as grid thumbnails.
pub(crate) fn decode_preview_rgba(path: &Path, max_edge: u32) -> Option<(u32, u32, Vec<u8>)> {
    let img = open_image_by_magic(path)?;
    let resized = if img.width().max(img.height()) > max_edge.max(1) {
        img.thumbnail(max_edge.max(1), max_edge.max(1))
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some((w, h, rgba.into_raw()))
}

fn decode_file_to_pixels(path: &Path) -> (Option<Pixels>, usize) {
    let Some(img) = open_image_by_magic(path) else {
        return (None, 0);
    };
    let rgba = cap_full_edge(img).to_rgba8();
    let (w, h) = rgba.dimensions();
    let raw = rgba.into_raw();
    let bytes = raw.len();
    (Some(Pixels::from_rgba(w, h, raw)), bytes)
}

/// If a corrupt/unreadable Eagle `*_thumbnail.*` sidecar fails to decode, look for a valid
/// sibling original image in the same `.info` directory so the item still displays cleanly.
fn fallback_original_image_for_corrupt_thumb(thumb_path: &Path) -> Option<image::DynamicImage> {
    let stem = thumb_path.file_stem()?.to_str()?;
    if !stem.ends_with("_thumbnail") {
        return None;
    }
    let dir = thumb_path.parent()?;
    let mut candidates: Vec<(u64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.starts_with("._")
            || fname.eq_ignore_ascii_case(".DS_Store")
            || fname.eq_ignore_ascii_case("metadata.json")
        {
            continue;
        }
        let p = entry.path();
        if p == thumb_path
            || p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.ends_with("_thumbnail"))
            || is_known_non_image_ext(&p)
        {
            continue;
        }
        let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
        candidates.push((sz, p));
    }
    // Prefer larger files (originals over tiny sidecars) and return the first that decodes.
    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    candidates
        .into_iter()
        .find_map(|(_, p)| open_image_by_magic(&p))
}

/// Decodes a grid / cover tile:
/// 1. Checks local NVMe SSD QOI cache FIRST (~0.3 ms decode, ZERO USB HDD syscalls!).
/// 2. On miss, decodes from `path` (falling back to a valid sibling original if a `_thumbnail`
///    sidecar is corrupt), downscales to at most [`TILE_MAX_EDGE`], and persists EVERY tile to
///    local NVMe QOI cache so future scroll jumps and restarts never hit a slow external drive.
fn decode_tile_to_pixels(path: &Path) -> (Option<Pixels>, usize) {
    if let Some((w, h, raw)) = crate::fast_tile_cache::read_cached_tile(path) {
        let bytes = raw.len();
        return (Some(Pixels::from_rgba(w, h, raw)), bytes);
    }
    let Some(img) =
        open_image_by_magic(path).or_else(|| fallback_original_image_for_corrupt_thumb(path))
    else {
        return (None, 0);
    };
    let img = if img.width().max(img.height()) > TILE_MAX_EDGE {
        img.thumbnail(TILE_MAX_EDGE, TILE_MAX_EDGE)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let raw = rgba.into_raw();
    crate::fast_tile_cache::write_cached_tile(path, w, h, &raw);
    let bytes = raw.len();
    (Some(Pixels::from_rgba(w, h, raw)), bytes)
}

struct Framing {
    zoom_pct: f32,
    pos_x: f32,
    pos_y: f32,
    flip_x: bool,
}

const FRAMINGS: [Framing; 12] = [
    Framing {
        zoom_pct: 102.0,
        pos_x: 0.50,
        pos_y: 0.10,
        flip_x: false,
    },
    Framing {
        zoom_pct: 145.0,
        pos_x: 0.50,
        pos_y: 0.06,
        flip_x: false,
    },
    Framing {
        zoom_pct: 210.0,
        pos_x: 0.52,
        pos_y: 0.05,
        flip_x: true,
    },
    Framing {
        zoom_pct: 120.0,
        pos_x: 0.46,
        pos_y: 0.18,
        flip_x: false,
    },
    Framing {
        zoom_pct: 175.0,
        pos_x: 0.48,
        pos_y: 0.08,
        flip_x: true,
    },
    Framing {
        zoom_pct: 112.0,
        pos_x: 0.54,
        pos_y: 0.28,
        flip_x: false,
    },
    Framing {
        zoom_pct: 160.0,
        pos_x: 0.50,
        pos_y: 0.14,
        flip_x: false,
    },
    Framing {
        zoom_pct: 235.0,
        pos_x: 0.50,
        pos_y: 0.06,
        flip_x: false,
    },
    Framing {
        zoom_pct: 132.0,
        pos_x: 0.48,
        pos_y: 0.38,
        flip_x: true,
    },
    Framing {
        zoom_pct: 190.0,
        pos_x: 0.52,
        pos_y: 0.12,
        flip_x: false,
    },
    Framing {
        zoom_pct: 108.0,
        pos_x: 0.50,
        pos_y: 0.15,
        flip_x: true,
    },
    Framing {
        zoom_pct: 155.0,
        pos_x: 0.47,
        pos_y: 0.24,
        flip_x: false,
    },
];

fn decode_variant_to_pixels(path: &Path, variant: u8) -> (Option<Pixels>, usize) {
    let Some(mut img) = open_image_by_magic(path) else {
        return (None, 0);
    };
    let fr = &FRAMINGS[(variant as usize) % FRAMINGS.len()];
    if fr.flip_x {
        img = img.fliph();
    }
    let w = img.width();
    let h = img.height();
    if w == 0 || h == 0 {
        return (None, 0);
    }
    let min_w = w.min(32) as f32;
    let min_h = h.min(32) as f32;
    let crop_w = ((w as f32) * (100.0 / fr.zoom_pct))
        .round()
        .clamp(min_w, w as f32) as u32;
    let crop_h = ((h as f32) * (100.0 / fr.zoom_pct))
        .round()
        .clamp(min_h, h as f32) as u32;
    let max_x = w.saturating_sub(crop_w);
    let max_y = h.saturating_sub(crop_h);
    let x = ((max_x as f32) * fr.pos_x).round() as u32;
    let y = ((max_y as f32) * fr.pos_y).round() as u32;
    let cropped = cap_full_edge(img.crop_imm(x, y, crop_w, crop_h)).to_rgba8();
    let (cw, ch) = cropped.dimensions();
    let raw = cropped.into_raw();
    let bytes = raw.len();
    (Some(Pixels::from_rgba(cw, ch, raw)), bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_images_under_32px_never_panic_on_non_zero_variant() {
        let dir =
            std::env::temp_dir().join(format!("phoenix-assets-small-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("tiny-12x18.png");
        let img = image::RgbaImage::from_pixel(12, 18, image::Rgba([200, 120, 80, 255]));
        img.save(&path).expect("save tiny png");

        for variant in 0..12 {
            let pixels = load_framed_pixels(&path, variant);
            assert!(
                pixels.is_some(),
                "variant {variant} must decode a 12x18 image without panicking"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn px(bytes: usize) -> (Pixels, usize) {
        // Tiny real buffer; the cache accounts the declared `bytes`, not the allocation.
        (Pixels::from_rgba(1, 1, vec![0, 0, 0, 255]), bytes)
    }

    fn key(name: &str) -> CacheKey {
        CacheKey::File(PathBuf::from(name))
    }

    fn put(lru: &mut PixelLru, name: &str, bytes: usize) {
        let (pixels, bytes) = px(bytes);
        lru.insert(key(name), pixels, bytes, &mut Vec::new());
    }

    #[test]
    fn large_neighbours_cannot_evict_the_requested_frame_even_before_its_first_paint() {
        let cache = Mutex::new(PixelLru::new(500, 3));
        let log = Mutex::new(FailureLog::default());
        let now = Instant::now();
        let store = |name: &str, bytes| {
            record_decode(&cache, &log, key(name), &(Some(px(bytes).0), bytes), now)
        };
        assert!(
            cache
                .lock()
                .unwrap()
                .request_viewer(&key("active"))
                .is_none()
        );
        assert_eq!(store("active", 500), DecodeOutcome::Cached);
        for _ in 0..4 {
            cache.lock().unwrap().begin_frame();
            assert_eq!(store("next", 200), DecodeOutcome::Deferred);
            assert!(!log.lock().unwrap().backing_off(&key("next"), now));
        }
        let mut lru = cache.lock().unwrap();
        assert!(lru.get(&key("active")).is_some());
        assert!(lru.request_viewer(&key("next")).is_none());
        drop(lru);
        assert_eq!(store("next", 200), DecodeOutcome::Cached);
        for _ in 0..4 {
            cache.lock().unwrap().begin_frame();
        }
        assert_eq!(store("near", 300), DecodeOutcome::Cached);
        assert_eq!(store("far", 300), DecodeOutcome::Cached);
        assert_eq!(store("active", 500), DecodeOutcome::Deferred);
        let mut lru = cache.lock().unwrap();
        assert!(lru.get(&key("next")).is_some());
        assert!(lru.get(&key("far")).is_some());
        assert_eq!(lru.total_bytes, 500);
    }

    #[test]
    fn comparison_holds_both_panes_then_releases_them_for_a_single_photo() {
        let frame = COMPARE_MAX_EDGE as usize * COMPARE_MAX_EDGE as usize * 4;
        let mut cache = PixelLru::new(PIXEL_CACHE_MAX_BYTES, 3);
        let pane = |path: &str| CacheKey::Compare(PathBuf::from(path), ItemEdit::default());
        let left = pane("left");
        let right = pane("right");
        let mut retired = Vec::new();
        assert!(cache.request_viewer(&left).is_none());
        assert!(cache.request_viewer(&right).is_none());
        for key in [&right, &left] {
            assert_eq!(
                cache.insert(key.clone(), px(1).0, frame, &mut retired),
                DecodeOutcome::Cached
            );
        }
        for _ in 0..4 {
            assert!(cache.request_viewer(&left).is_some());
            assert!(cache.request_viewer(&right).is_some());
            cache.begin_frame();
            assert_eq!(
                cache.insert(key("next"), px(1).0, frame, &mut retired),
                DecodeOutcome::Deferred
            );
        }
        cache.request_viewer(&key("full"));
        put(&mut cache, "full", PIXEL_CACHE_MAX_BYTES);
        assert_eq!(cache.len(), 1);
        assert!(cache.get(&key("full")).is_some());
    }

    #[test]
    fn bursts_of_prefetches_do_not_evict_the_painted_viewport() {
        let mut lru = PixelLru::new(600, 3);
        put(&mut lru, "visible", 200);
        lru.begin_frame();
        assert!(lru.get(&key("visible")).is_some());
        lru.begin_frame();
        for i in 0..30 {
            put(&mut lru, &format!("neighbour-{i}"), 200);
        }
        assert!(lru.entries.contains_key(&key("visible")));
        assert_eq!(lru.total_bytes, 600);
        lru.begin_frame();
        put(&mut lru, "new viewport", 200);
        assert!(!lru.entries.contains_key(&key("visible")), "scrolled away");
    }

    #[test]
    fn lru_evicts_the_least_recently_used_entry_and_keeps_hot_ones() {
        let mut lru = PixelLru::new(1_000, 4096);
        for name in ["a", "b", "c", "d", "e"] {
            put(&mut lru, name, 200);
        }
        assert_eq!(lru.len(), 5);
        // `a` is the hottest entry now; the next insert must evict `b`, the oldest untouched.
        assert!(lru.get(&key("a")).is_some());
        put(&mut lru, "f", 200);
        assert_eq!(lru.len(), 5, "one in, one out; never a wholesale clear");
        assert!(lru.get(&key("a")).is_some(), "hot entry survives");
        assert!(lru.get(&key("b")).is_none(), "oldest untouched entry went");
        for name in ["c", "d", "e", "f"] {
            assert!(lru.get(&key(name)).is_some(), "{name} survives");
        }
        assert_eq!(lru.total_bytes, 1_000);
    }

    #[test]
    fn lru_enforces_the_entry_cap_one_at_a_time() {
        let mut lru = PixelLru::new(usize::MAX, 3);
        for name in ["a", "b", "c"] {
            put(&mut lru, name, 1);
        }
        assert!(lru.get(&key("a")).is_some());
        put(&mut lru, "d", 1);
        assert_eq!(lru.len(), 3);
        assert!(lru.get(&key("b")).is_none());
        assert!(lru.get(&key("a")).is_some());
        assert!(lru.get(&key("c")).is_some());
        assert!(lru.get(&key("d")).is_some());
    }

    #[test]
    fn lru_replacing_a_key_adjusts_bytes_and_oversized_buffers_are_not_cached() {
        let mut lru = PixelLru::new(500, 4096);
        put(&mut lru, "a", 300);
        put(&mut lru, "a", 100);
        assert_eq!(lru.total_bytes, 100, "replacement releases the old bytes");
        put(&mut lru, "huge", 501);
        assert!(
            lru.get(&key("huge")).is_none(),
            "cannot ever fit: not cached"
        );
        assert!(
            lru.get(&key("a")).is_some(),
            "and nothing else was evicted for it"
        );
        // A replacement that no longer fits drops the stale entry instead of keeping it.
        put(&mut lru, "a", 900);
        assert!(lru.get(&key("a")).is_none());
        assert_eq!(lru.total_bytes, 0);
    }

    #[test]
    fn an_image_the_cache_refuses_is_logged_and_never_bumps_the_epoch() {
        let lru = Mutex::new(PixelLru::new(500, 4096));
        let log = Mutex::new(FailureLog::default());
        let now = Instant::now();
        let k = key("huge.png");
        let big = px(501);
        assert_eq!(
            record_decode(&lru, &log, k.clone(), &(Some(big.0), big.1), now),
            DecodeOutcome::TooLarge
        );
        assert!(lru.lock().unwrap().get(&k).is_none());
        assert!(
            log.lock().unwrap().backing_off(&k, now),
            "a refused buffer is not decoded again in a loop"
        );
        let small = px(100);
        assert_eq!(
            record_decode(&lru, &log, key("ok.png"), &(Some(small.0), small.1), now),
            DecodeOutcome::Cached
        );
        assert_eq!(
            record_decode(&lru, &log, key("bad.png"), &(None, 0), now),
            DecodeOutcome::Failed
        );
    }

    #[test]
    fn full_resolution_decodes_are_capped_to_the_max_edge() {
        let wide = image::DynamicImage::new_rgb8(FULL_MAX_EDGE * 2, 64);
        let capped = cap_full_edge(wide);
        assert_eq!(capped.width(), FULL_MAX_EDGE);
        assert!(capped.height() >= 1 && capped.height() <= 64);
        let small = cap_full_edge(image::DynamicImage::new_rgb8(100, 50));
        assert_eq!((small.width(), small.height()), (100, 50));
        // The largest allowed buffer always fits the pixel cache budget.
        assert!(FULL_MAX_EDGE as usize * FULL_MAX_EDGE as usize * 4 <= PIXEL_CACHE_MAX_BYTES);
    }

    #[test]
    fn default_budget_is_bounded_for_large_libraries() {
        assert_eq!(PIXEL_CACHE_MAX_BYTES, 256 * 1024 * 1024);
        assert_eq!(PIXEL_CACHE_MAX_ENTRIES, 8192);
        assert_eq!(TILE_MAX_EDGE, 512);
    }

    #[test]
    fn failures_back_off_for_five_seconds_then_retry() {
        let mut log = FailureLog::default();
        let t0 = Instant::now();
        let k = key("busy.png");
        assert!(!log.backing_off(&k, t0), "never failed");
        log.note(k.clone(), t0);
        assert!(log.backing_off(&k, t0 + Duration::from_secs(4)));
        assert!(
            !log.backing_off(&k, t0 + Duration::from_secs(6)),
            "after the backoff the decode is retried"
        );
        assert!(
            !log.backing_off(&k, t0 + Duration::from_secs(7)),
            "and the stale failure record is gone"
        );
    }

    fn job(name: &str, generation: u64) -> DecodeJob {
        DecodeJob {
            key: key(name),
            path: PathBuf::from(name),
            tile: true,
            transform: None,
            generation,
            waker: std::sync::Arc::new(|| {}),
        }
    }

    #[test]
    fn replacing_and_evicting_images_defers_their_release() {
        let mut lru = PixelLru::new(300, 2);
        put(&mut lru, "a", 100);
        put(&mut lru, "b", 100);
        let mut retired = Vec::new();
        assert_eq!(
            lru.insert(key("a"), px(250).0, 250, &mut retired),
            DecodeOutcome::Cached
        );
        assert_eq!(retired.len(), 2);
        assert_eq!(lru.total_bytes, 250);
        assert!(lru.get(&key("a")).is_some());
    }

    #[test]
    fn a_visible_request_promotes_queued_and_in_flight_prefetch_wakes() {
        for started in [false, true] {
            let mut q = DecodeState::default();
            q.request(job("preview", 1));
            if started {
                q.take_next(1).unwrap();
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let mut visible = job("preview", 1);
            visible.waker = Arc::new(move || tx.send(()).unwrap());
            assert!(!q.request(visible));
            let wake = if started {
                q.finish(&key("preview")).unwrap()
            } else {
                q.take_next(1).unwrap().waker
            };
            wake();
            assert!(rx.try_recv().is_ok());
            assert!(q.visible_wakes.is_empty());
        }
    }

    #[test]
    fn decode_queue_is_lifo_so_the_newest_request_decodes_first() {
        let mut q = DecodeState::default();
        for name in ["a", "b", "c"] {
            assert!(q.request(job(name, 1)));
        }
        assert_eq!(q.take_next(1).map(|j| j.path), Some(PathBuf::from("c")));
        assert_eq!(q.take_next(1).map(|j| j.path), Some(PathBuf::from("b")));
        assert_eq!(q.take_next(1).map(|j| j.path), Some(PathBuf::from("a")));
        assert!(q.take_next(1).is_none());
    }

    #[test]
    fn decode_queue_drops_stale_generations_before_decoding() {
        let mut q = DecodeState::default();
        q.request(job("old-1", 1));
        q.request(job("old-2", 1));
        q.request(job("new", 2));
        // Generation 2 is current: the two generation-1 jobs are discarded, never returned.
        let new = q.take_next(2).expect("current-generation job");
        assert_eq!(new.path, PathBuf::from("new"));
        assert!(q.take_next(2).is_none(), "stale jobs were dropped");
        q.finish(&new.key);
        assert!(
            q.pending.is_empty(),
            "and no stale key stays 'pending' forever"
        );
        // The dropped keys can be requested again by the new view.
        assert!(q.request(job("old-1", 2)));
    }

    #[test]
    fn decode_queue_cancel_clears_queued_jobs_but_not_in_flight_ones() {
        let mut q = DecodeState::default();
        q.request(job("flying", 1));
        q.request(job("queued", 1));
        let flying = q.take_next(1).expect("newest first");
        assert_eq!(flying.path, PathBuf::from("queued"));
        q.cancel_queued();
        assert!(q.take_next(1).is_none());
        assert!(
            q.pending.contains(&key("queued")),
            "in flight until it finishes"
        );
        q.finish(&flying.key);
        assert!(q.pending.is_empty());
    }

    #[test]
    fn a_repeated_request_jumps_the_queue_and_is_not_duplicated() {
        let mut q = DecodeState::default();
        for name in ["a", "b", "c"] {
            q.request(job(name, 1));
        }
        // `a` scrolls back into view: it moves to the front instead of queueing twice.
        assert!(!q.request(job("a", 1)), "already queued: no extra wake-up");
        assert_eq!(q.jobs.len(), 3);
        assert_eq!(q.take_next(1).map(|j| j.path), Some(PathBuf::from("a")));
    }

    #[test]
    fn a_stale_queued_job_that_is_wanted_again_survives_the_next_generation() {
        let mut q = DecodeState::default();
        q.request(job("a", 1));
        // The new view still shows `a`: re-requesting restamps the queued job.
        q.request(job("a", 2));
        assert_eq!(q.take_next(2).map(|j| j.path), Some(PathBuf::from("a")));
    }

    #[test]
    fn decode_queue_overflow_drops_the_oldest_request() {
        let mut q = DecodeState::default();
        for i in 0..=DECODE_QUEUE_CAPACITY {
            q.request(job(&format!("f{i}"), 1));
        }
        assert_eq!(q.jobs.len(), DECODE_QUEUE_CAPACITY);
        assert!(
            !q.pending.contains(&key("f0")),
            "oldest was dropped and may retry"
        );
        assert!(
            q.pending
                .contains(&key(&format!("f{DECODE_QUEUE_CAPACITY}")))
        );
    }

    fn write_png(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let path = dir.join(name);
        image::RgbaImage::from_pixel(w, h, image::Rgba([10, 120, 200, 255]))
            .save(&path)
            .expect("save png");
        path
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("suzaku-assets-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn tile_decode_downscales_large_originals_but_the_full_decode_does_not() {
        let dir = temp_dir("tile");
        let big = write_png(&dir, "big.png", 1600, 1000);
        let small = write_png(&dir, "small.png", 200, 120);

        let (tile, bytes) = decode_tile_to_pixels(&big);
        let (w, h) = tile.expect("tile").size();
        assert_eq!(
            (w, h),
            (512, 320),
            "long edge capped at TILE_MAX_EDGE, aspect kept"
        );
        assert_eq!(bytes, 512 * 320 * 4);

        let (w, h) = load_pixels(&big).expect("full").size();
        assert_eq!(
            (w, h),
            (1600, 1000),
            "the viewer's decode stays full-resolution"
        );

        let (w, h) = decode_tile_to_pixels(&small).0.expect("small tile").size();
        assert_eq!((w, h), (200, 120), "small sidecars pass through untouched");

        // Tile and full decodes are cached under different keys: one never shadows the other.
        let tile = load_tile(&big).expect("cached tile");
        assert_eq!(tile.size(), (512, 320));
        assert_eq!(load_pixels(&big).expect("full again").size(), (1600, 1000));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_decode_is_not_cached_and_recovers_after_the_backoff() {
        let dir = temp_dir("fail");
        let path = dir.join("late.png");
        assert!(load_tile(&path).is_none(), "missing file: no image yet");
        assert!(
            cache_get(&CacheKey::Tile(path.clone())).is_none(),
            "a failure is never stored in the pixel cache"
        );
        // The thumbnail appears; inside the backoff window the failure still holds ...
        write_png(&dir, "late.png", 64, 64);
        assert!(load_tile(&path).is_none(), "backing off");
        // ... and once the backoff has passed the very same lookup succeeds.
        failures().lock().unwrap().failed_at.insert(
            CacheKey::Tile(path.clone()),
            Instant::now() - Duration::from_secs(6),
        );
        assert!(load_tile(&path).is_some(), "recovered without a restart");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn busy_auxiliary_lock_wakes_only_visible_requests() {
        let cache = Mutex::new(17);
        let held = cache.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let retry: rune::Waker = Arc::new(move || tx.send(()).unwrap());
        assert!(poll_lock(&cache, None).is_none());
        assert!(rx.try_recv().is_err());
        assert!(poll_lock(&cache, Some(&retry)).is_none());
        assert!(rx.try_recv().is_ok());
        drop(held);
        assert_eq!(*poll_lock(&cache, Some(&retry)).unwrap(), 17);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn an_async_decode_advances_the_decode_epoch_and_wakes_the_ui() {
        use std::sync::atomic::AtomicUsize;
        let dir = temp_dir("epoch");
        let path = write_png(&dir, "epoch.png", 900, 900);
        let before = decode_epoch();
        let wakes = std::sync::Arc::new(AtomicUsize::new(0));
        let w = std::sync::Arc::clone(&wakes);
        let waker: rune::Waker = std::sync::Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        });
        // First request misses and queues the decode.
        let mut pixels = load_tile_async(&path, Some(waker.clone()));
        assert!(pixels.is_none());
        let deadline = Instant::now() + Duration::from_secs(20);
        while pixels.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            // Re-ask like the UI does every frame (a parallel test may have bumped the view
            // generation and dropped the first request).
            pixels = load_tile_async(&path, Some(waker.clone()));
        }
        let pixels = pixels.expect("decoded in the background");
        assert_eq!(
            pixels.size(),
            (TILE_MAX_EDGE, TILE_MAX_EDGE),
            "grid tiles never exceed the tile cap"
        );
        // The worker caches the pixels before it advances the epoch (and wakes the UI after
        // that), so a cache hit can come first: wait for both within the same deadline.
        while (decode_epoch() == before || wakes.load(Ordering::SeqCst) == 0)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            decode_epoch() > before,
            "the epoch advanced when pixels landed"
        );
        assert!(wakes.load(Ordering::SeqCst) >= 1, "and the waker fired");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bumping_the_generation_never_hurts_a_later_request() {
        let dir = temp_dir("gen");
        let path = write_png(&dir, "gen.png", 50, 50);
        bump_decode_generation();
        let waker: rune::Waker = std::sync::Arc::new(|| {});
        let mut pixels = load_tile_async(&path, Some(waker.clone()));
        let deadline = Instant::now() + Duration::from_secs(20);
        while pixels.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            pixels = load_tile_async(&path, Some(waker.clone()));
        }
        assert!(pixels.is_some(), "requests made after a bump still decode");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_thumbnail_sidecar_falls_back_to_valid_sibling_original() {
        let dir = temp_dir("corrupt-thumb-fallback");
        // Write a macOS AppleDouble junk file + corrupt _thumbnail.png + valid sibling original.
        std::fs::write(dir.join("._sample.png"), b"\x00\x05\x16\x07Mac OS X").unwrap();
        let corrupt_thumb = dir.join("sample_thumbnail.png");
        std::fs::write(&corrupt_thumb, b"not a valid png or webp").unwrap();
        let _orig = write_png(&dir, "sample.png", 120, 80);

        let (pixels, bytes) = decode_tile_to_pixels(&corrupt_thumb);
        assert!(
            pixels.is_some(),
            "corrupt sidecar should fall back to sibling original"
        );
        assert!(bytes > 0);
        assert_eq!(pixels.unwrap().size(), (120, 80));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;
    use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
    use phoenix_core::CropRect;

    /// A 3×2 image where every pixel is unique, so any wrong mapping shows up.
    fn asymmetric() -> DynamicImage {
        let mut img = RgbaImage::new(3, 2);
        for y in 0..2u32 {
            for x in 0..3u32 {
                img.put_pixel(
                    x,
                    y,
                    Rgba([(x * 40 + 10) as u8, (y * 100 + 5) as u8, 7, 255]),
                );
            }
        }
        DynamicImage::ImageRgba8(img)
    }

    fn same(a: &DynamicImage, b: &DynamicImage) -> bool {
        a.dimensions() == b.dimensions() && a.to_rgba8() == b.to_rgba8()
    }

    #[test]
    fn rotate_cw_turns_the_picture_clockwise() {
        let src = asymmetric();
        let out = apply_item_edit(src.clone(), &ItemEdit::default().rotate_cw());
        assert_eq!(out.dimensions(), (2, 3));
        // Top-left pixel of the source lands in the top-right corner after a clockwise turn.
        assert_eq!(out.get_pixel(1, 0), src.get_pixel(0, 0));
        // Bottom-left of the source lands top-left.
        assert_eq!(out.get_pixel(0, 0), src.get_pixel(0, 1));
        assert!(same(&out, &src.rotate90()));
    }

    #[test]
    fn rotate_ccw_is_the_inverse() {
        let src = asymmetric();
        // rotate_cw then rotate_ccw is the identity edit; apply it to the source itself.
        assert!(same(
            &apply_item_edit(src.clone(), &ItemEdit::default().rotate_cw().rotate_ccw()),
            &src
        ));
        assert!(same(
            &apply_item_edit(src.clone(), &ItemEdit::default().rotate_ccw()),
            &src.rotate270()
        ));
    }

    #[test]
    fn flips_mirror_the_displayed_picture() {
        let src = asymmetric();
        assert!(same(
            &apply_item_edit(src.clone(), &ItemEdit::default().flip_horizontal()),
            &src.fliph()
        ));
        assert!(same(
            &apply_item_edit(src.clone(), &ItemEdit::default().flip_vertical()),
            &src.flipv()
        ));
    }

    #[test]
    fn flip_after_rotate_acts_on_the_screen_axes() {
        let src = asymmetric();
        // Rotated image, then the user presses "flip horizontal": mirrors the *rotated* picture.
        let edit = ItemEdit::default().rotate_cw().flip_horizontal();
        assert!(same(
            &apply_item_edit(src.clone(), &edit),
            &src.rotate90().fliph()
        ));
        // Rotated image, then "flip vertical": mirrors the rotated picture top-to-bottom.
        let edit = ItemEdit::default().rotate_cw().flip_vertical();
        assert!(same(
            &apply_item_edit(src.clone(), &edit),
            &src.rotate90().flipv()
        ));
        // Flipped, then "rotate right": the rotated picture still turns clockwise on screen.
        let edit = ItemEdit::default().flip_horizontal().rotate_cw();
        assert!(same(
            &apply_item_edit(src.clone(), &edit),
            &src.fliph().rotate90()
        ));
        let edit = ItemEdit::default().flip_horizontal().rotate_ccw();
        assert!(same(
            &apply_item_edit(src.clone(), &edit),
            &src.fliph().rotate270()
        ));
    }

    #[test]
    fn crop_keeps_the_chosen_region_and_composes_with_rotation() {
        let src = asymmetric();
        // The right two columns of the 3-wide source (x from 1/3).
        let crop = CropRect::from_norm(1.0 / 3.0, 0.0, 2.0 / 3.0, 1.0);
        let edit = ItemEdit {
            turns: 0,
            flip_h: false,
            crop: Some(crop),
        };
        let out = apply_item_edit(src.clone(), &edit);
        assert_eq!(out.dimensions(), (2, 2));
        assert_eq!(out.get_pixel(0, 0), src.get_pixel(1, 0));
        assert_eq!(out.get_pixel(1, 1), src.get_pixel(2, 1));
        // Rotating afterwards keeps the same region: the edit's own size maths agrees.
        let rotated = ItemEdit { turns: 1, ..edit };
        let out = apply_item_edit(src.clone(), &rotated);
        assert_eq!(out.dimensions(), rotated.output_size(3, 2));
        assert!(same(&out, &src.crop_imm(1, 0, 2, 2).rotate90()));
    }

    #[test]
    fn a_crop_drawn_on_the_rotated_view_selects_that_part_of_the_picture() {
        let src = asymmetric();
        // After one clockwise turn the display is 2 wide × 3 tall. Crop its top row (y: 0..1/3).
        let turned = ItemEdit::default().rotate_cw();
        let edit = turned.with_oriented_crop(CropRect::from_norm(0.0, 0.0, 1.0, 1.0 / 3.0));
        let out = apply_item_edit(src.clone(), &edit);
        assert_eq!(out.dimensions(), (2, 1));
        let expect = src.rotate90().crop_imm(0, 0, 2, 1);
        assert!(same(&out, &expect));
    }

    #[test]
    fn edited_decodes_never_change_the_file_on_disk() {
        let dir = std::env::temp_dir().join(format!("suzaku-edit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("orig.png");
        asymmetric().save(&path).expect("save");
        let before = std::fs::read(&path).expect("read");
        let edit = ItemEdit::default().rotate_cw().flip_horizontal();
        let pixels = load_edited_pixels(&path, edit).expect("edited decode");
        assert_eq!(pixels.size(), (2, 3));
        let tile = load_edited_tile(&path, edit).expect("edited tile");
        assert_eq!(tile.size(), (2, 3));
        // Identity edits fall back to the plain decode.
        let plain = load_edited_pixels(&path, ItemEdit::default()).expect("plain");
        assert_eq!(plain.size(), (3, 2));
        assert_eq!(std::fs::read(&path).expect("read again"), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_app_icon_assets_decode_with_expected_resolutions() {
        let light_brand =
            phoenix_brand_pixels(false).expect("embedded 64px light brand icon decodes");
        let dark_brand = phoenix_brand_pixels(true).expect("embedded 64px dark brand icon decodes");
        assert_eq!(light_brand.size(), (64, 64));
        assert_eq!(dark_brand.size(), (64, 64));

        // Sample an interior tile corner region inside the squircle (away from the central bird)
        // to confirm light vs dark icons have distinctly bright vs dark tile backgrounds.
        let corner_luma = |px: &Pixels| -> f32 {
            let (w, h, rgba) = px.to_rgba().expect("rgba bytes");
            assert_eq!((w, h), (64, 64));
            let mut sum = 0.0_f32;
            let mut count = 0_u32;
            for y in 8..16 {
                for x in 8..16 {
                    let idx = ((y * w + x) * 4) as usize;
                    assert!(rgba[idx + 3] > 240, "interior tile pixel must be opaque");
                    let luma = 0.2126 * f32::from(rgba[idx])
                        + 0.7152 * f32::from(rgba[idx + 1])
                        + 0.0722 * f32::from(rgba[idx + 2]);
                    sum += luma;
                    count += 1;
                }
            }
            sum / count as f32
        };
        let light_luma = corner_luma(&light_brand);
        let dark_luma = corner_luma(&dark_brand);
        assert!(
            light_luma > 200.0,
            "light brand icon tile should be bright, got luma {light_luma:.1}"
        );
        assert!(
            dark_luma < 60.0,
            "dark brand icon tile should be dark, got luma {dark_luma:.1}"
        );

        let light_256 =
            image::load_from_memory(APP_ICON_LIGHT_256_PNG).expect("embedded 256px light icon");
        let dark_256 =
            image::load_from_memory(APP_ICON_DARK_256_PNG).expect("embedded 256px dark icon");
        assert_eq!((light_256.width(), light_256.height()), (256, 256));
        assert_eq!((dark_256.width(), dark_256.height()), (256, 256));
        assert_ne!(APP_ICON_LIGHT_256_PNG, APP_ICON_DARK_256_PNG);

        let assets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets");
        for (name, expected) in [
            ("suzaku-icon-64.png", (64, 64)),
            ("suzaku-icon-256.png", (256, 256)),
            ("suzaku-icon-512.png", (512, 512)),
            ("suzaku-icon-dark-64.png", (64, 64)),
            ("suzaku-icon-dark-256.png", (256, 256)),
            ("suzaku-icon-dark-512.png", (512, 512)),
        ] {
            let bytes = std::fs::read(assets_dir.join(name)).expect(name);
            let img = image::load_from_memory(&bytes).expect(name);
            assert_eq!(
                (img.width(), img.height()),
                expected,
                "{name} must be {}x{}",
                expected.0,
                expected.1
            );
        }

        let ico = std::fs::read(assets_dir.join("suzaku.ico")).expect("suzaku.ico");
        assert!(ico.len() >= 6, "ICO header too short");
        let reserved = u16::from_le_bytes([ico[0], ico[1]]);
        let kind = u16::from_le_bytes([ico[2], ico[3]]);
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        assert_eq!(reserved, 0);
        assert_eq!(kind, 1, "ICO resource type must be 1");

        let mut sizes: Vec<u16> = Vec::with_capacity(count);
        for i in 0..count {
            let entry = 6 + i * 16;
            assert!(entry + 16 <= ico.len());
            let w = if ico[entry] == 0 {
                256
            } else {
                u16::from(ico[entry])
            };
            let h = if ico[entry + 1] == 0 {
                256
            } else {
                u16::from(ico[entry + 1])
            };
            assert_eq!(w, h, "ICO entry must be square");
            let byte_len = u32::from_le_bytes([
                ico[entry + 8],
                ico[entry + 9],
                ico[entry + 10],
                ico[entry + 11],
            ]) as usize;
            let offset = u32::from_le_bytes([
                ico[entry + 12],
                ico[entry + 13],
                ico[entry + 14],
                ico[entry + 15],
            ]) as usize;
            assert!(
                offset
                    .checked_add(byte_len)
                    .is_some_and(|end| end <= ico.len()),
                "ICO entry {i} out of bounds"
            );
            sizes.push(w);
        }
        sizes.sort_unstable();
        assert_eq!(sizes, vec![16, 24, 32, 48, 64, 128, 256]);
    }

    #[test]
    fn desktop_assets_decode_heic_and_font_specimen_files() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Real HEIC fixture decodes cleanly in desktop assets pipeline (thumbnails + viewer).
        let heic_path = dir.path().join("iphone.heic");
        std::fs::write(
            &heic_path,
            include_bytes!("../../phoenixd/tests/fixtures/gradient.heic"),
        )
        .expect("write heic");
        let heic_px = load_pixels(&heic_path).expect("desktop decodes heic");
        assert!(heic_px.size().0 > 0 && heic_px.size().1 > 0);

        // 2. Corrupt HEIC/AVIF files fail cleanly without panicking.
        let bad_avif = dir.path().join("corrupt.avif");
        std::fs::write(&bad_avif, b"\0\0\0\x18ftypavif\0\0\0\0broken").expect("write bad avif");
        assert!(load_pixels(&bad_avif).is_none());
    }

    #[test]
    fn desktop_assets_decode_camera_raw_files() {
        use image::{ExtendedColorType, ImageEncoder as _, Rgb, RgbImage};

        let dir = tempfile::tempdir().expect("tempdir");
        let img = RgbImage::from_fn(48, 32, |x, y| Rgb([(x * 5) as u8, (y * 7) as u8, 190]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 88)
            .write_image(img.as_raw(), 48, 32, ExtendedColorType::Rgb8)
            .expect("encode jpeg");

        // 1. Fuji RAF decodes cleanly in desktop assets pipeline.
        let mut raf = vec![0u8; 128];
        raf[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
        raf[84..88].copy_from_slice(&128u32.to_be_bytes());
        raf[88..92].copy_from_slice(&(jpeg.len() as u32).to_be_bytes());
        raf.extend_from_slice(&jpeg);
        let raf_path = dir.path().join("photo.raf");
        std::fs::write(&raf_path, &raf).expect("write raf");
        let raf_px = load_pixels(&raf_path).expect("desktop decodes raf");
        assert_eq!(raf_px.size(), (48, 32));

        // 2. Corrupt RAW file fails cleanly without panicking.
        let bad_cr3 = dir.path().join("corrupt.cr3");
        std::fs::write(&bad_cr3, b"\0\0\0\x18ftypcrx \0\0\0\0broken").expect("write bad cr3");
        assert!(load_pixels(&bad_cr3).is_none());
    }
}
