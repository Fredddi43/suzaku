//! Curated clean-room built-in folder icon catalog and identifier mapping.
//!
//! Each folder's custom icon identifier is persisted under the standard `"icon"` key inside
//! `folders.eagle_extra_json` (without a SQLite migration). Unknown identifiers fall back
//! gracefully to the default folder icon when rendered while staying preserved in storage.

use rune::Icon;

use crate::assets;

/// Built-in folder icons selectable in the sidebar `Folder Icon` submenu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FolderIcon {
    Star,
    Heart,
    Image,
    Video,
    Music,
    Palette,
    Brush,
    Camera,
    Code,
    Book,
    Archive,
    Globe,
    Sparkles,
    Flame,
    Leaf,
    Tag,
    Bookmark,
    Bolt,
    Puzzle,
}

impl FolderIcon {
    /// Every curated folder icon, in submenu display order.
    pub const ALL: [FolderIcon; 19] = [
        Self::Star,
        Self::Heart,
        Self::Image,
        Self::Video,
        Self::Music,
        Self::Palette,
        Self::Brush,
        Self::Camera,
        Self::Code,
        Self::Book,
        Self::Archive,
        Self::Globe,
        Self::Sparkles,
        Self::Flame,
        Self::Leaf,
        Self::Tag,
        Self::Bookmark,
        Self::Bolt,
        Self::Puzzle,
    ];

    /// Canonical identifier stored in `folders.eagle_extra_json` (`"icon": "<id>"`).
    pub const fn id(self) -> &'static str {
        match self {
            Self::Star => "star",
            Self::Heart => "heart",
            Self::Image => "image",
            Self::Video => "video",
            Self::Music => "music",
            Self::Palette => "palette",
            Self::Brush => "brush",
            Self::Camera => "camera",
            Self::Code => "code",
            Self::Book => "book",
            Self::Archive => "archive",
            Self::Globe => "globe",
            Self::Sparkles => "sparkles",
            Self::Flame => "flame",
            Self::Leaf => "leaf",
            Self::Tag => "tag",
            Self::Bookmark => "bookmark",
            Self::Bolt => "bolt",
            Self::Puzzle => "puzzle",
        }
    }

    /// Human-readable label shown in menus and toasts.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Star => "Star",
            Self::Heart => "Heart",
            Self::Image => "Image",
            Self::Video => "Video",
            Self::Music => "Music",
            Self::Palette => "Palette",
            Self::Brush => "Brush",
            Self::Camera => "Camera",
            Self::Code => "Code",
            Self::Book => "Book",
            Self::Archive => "Archive",
            Self::Globe => "Globe",
            Self::Sparkles => "Sparkles",
            Self::Flame => "Flame",
            Self::Leaf => "Leaf",
            Self::Tag => "Tag",
            Self::Bookmark => "Bookmark",
            Self::Bolt => "Bolt",
            Self::Puzzle => "Puzzle",
        }
    }

    /// Clean-room SVG glyph rendered for this folder icon.
    pub const fn glyph(self) -> &'static Icon {
        match self {
            Self::Star => &assets::STAR_OUTLINE,
            Self::Heart => &assets::HEART_OUTLINE,
            Self::Image => &assets::IMAGE_OUTLINE,
            Self::Video => &assets::FILM_SLATE,
            Self::Music => &assets::MUSIC_NOTE,
            Self::Palette => &assets::PALETTE,
            Self::Brush => &assets::BRUSH,
            Self::Camera => &assets::CAMERA,
            Self::Code => &assets::CODE_BRACKETS,
            Self::Book => &assets::BOOK_OPEN,
            Self::Archive => &assets::ARCHIVE_BOX,
            Self::Globe => &assets::GLOBE,
            Self::Sparkles => &assets::SPARKLE,
            Self::Flame => &assets::FLAME_ICON,
            Self::Leaf => &assets::LEAF,
            Self::Tag => &assets::TAG_ICON,
            Self::Bookmark => &assets::BOOKMARK_RIBBON,
            Self::Bolt => &assets::BOLT,
            Self::Puzzle => &assets::PUZZLE,
        }
    }

    /// Exact lookup by canonical menu id.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|icon| icon.id() == id)
    }

    /// Resolves a persisted folder icon identifier (including common imported aliases) to a
    /// built-in [`FolderIcon`]. Returns `None` for `"default"` / `"folder"` or unknown tokens so
    /// callers gracefully fall back to the default folder glyph.
    pub fn resolve(raw: Option<&str>) -> Option<Self> {
        let raw = raw?.trim();
        if raw.is_empty() {
            return None;
        }
        let lower = raw.to_ascii_lowercase();
        let stripped = lower
            .strip_prefix("icon-")
            .or_else(|| lower.strip_prefix("icon_"))
            .or_else(|| lower.strip_prefix("ic-"))
            .or_else(|| lower.strip_prefix("ic_"))
            .or_else(|| lower.strip_prefix("folder-"))
            .or_else(|| lower.strip_prefix("folder_"))
            .unwrap_or(&lower);
        match stripped {
            "star" | "stars" | "favorite" | "favourite" | "favorites" => Some(Self::Star),
            "heart" | "hearts" | "love" | "like" => Some(Self::Heart),
            "image" | "images" | "photo" | "photos" | "picture" | "pictures" | "gallery" => {
                Some(Self::Image)
            }
            "video" | "videos" | "movie" | "movies" | "film" | "play" | "clapper" => {
                Some(Self::Video)
            }
            "music" | "audio" | "sound" | "note" | "headphones" | "song" => Some(Self::Music),
            "palette" | "color" | "colors" | "colour" | "art" | "swatch" => Some(Self::Palette),
            "brush" | "paint" | "draw" | "pen" | "pencil" | "design" | "sketch" => {
                Some(Self::Brush)
            }
            "camera" | "shot" | "lens" | "capture" => Some(Self::Camera),
            "code" | "dev" | "terminal" | "script" | "programming" => Some(Self::Code),
            "book" | "books" | "doc" | "docs" | "document" | "reading" | "notes" | "notebook" => {
                Some(Self::Book)
            }
            "archive" | "box" | "zip" | "package" | "storage" | "inbox" => Some(Self::Archive),
            "globe" | "web" | "link" | "url" | "world" | "internet" | "browser" => {
                Some(Self::Globe)
            }
            "sparkles" | "sparkle" | "magic" | "ai" | "idea" | "lightbulb" => Some(Self::Sparkles),
            "flame" | "fire" | "hot" | "trending" => Some(Self::Flame),
            "leaf" | "nature" | "plant" | "tree" | "eco" => Some(Self::Leaf),
            "tag" | "tags" | "label" => Some(Self::Tag),
            "bookmark" | "bookmarks" | "saved" | "ribbon" => Some(Self::Bookmark),
            "bolt" | "lightning" | "flash" | "fast" | "action" | "zap" => Some(Self::Bolt),
            "puzzle" | "plugin" | "extension" | "game" | "games" => Some(Self::Puzzle),
            _ => None,
        }
    }
}

/// Resolves the glyph to display for a folder, returning its custom icon when known or the
/// default open/closed folder icon otherwise.
pub fn folder_glyph(raw_icon: Option<&str>, expanded: bool) -> &'static Icon {
    if let Some(custom) = FolderIcon::resolve(raw_icon) {
        custom.glyph()
    } else if expanded {
        &assets::FOLDER_OPEN
    } else {
        &assets::FOLDER_SIMPLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_ids_roundtrip_and_aliases_resolve_with_graceful_fallback() {
        for icon in FolderIcon::ALL {
            assert_eq!(FolderIcon::from_id(icon.id()), Some(icon));
            assert_eq!(FolderIcon::resolve(Some(icon.id())), Some(icon));
            assert_eq!(
                FolderIcon::resolve(Some(&icon.id().to_ascii_uppercase())),
                Some(icon)
            );
        }

        // Common imported identifier aliases.
        assert_eq!(
            FolderIcon::resolve(Some("icon-favorite")),
            Some(FolderIcon::Star)
        );
        assert_eq!(
            FolderIcon::resolve(Some("folder_audio")),
            Some(FolderIcon::Music)
        );
        assert_eq!(FolderIcon::resolve(Some("ic_web")), Some(FolderIcon::Globe));
        assert_eq!(FolderIcon::resolve(Some("photo")), Some(FolderIcon::Image));
        assert_eq!(FolderIcon::resolve(Some("fire")), Some(FolderIcon::Flame));

        // Unknown / default tokens fall back cleanly to the default folder glyph.
        assert_eq!(FolderIcon::resolve(None), None);
        assert_eq!(FolderIcon::resolve(Some("")), None);
        assert_eq!(FolderIcon::resolve(Some("default")), None);
        assert_eq!(FolderIcon::resolve(Some("folder")), None);
        assert_eq!(FolderIcon::resolve(Some("unknown-custom-token")), None);

        assert_eq!(folder_glyph(None, false).name, assets::FOLDER_SIMPLE.name);
        assert_eq!(folder_glyph(None, true).name, assets::FOLDER_OPEN.name);
        assert_eq!(
            folder_glyph(Some("unknown-custom-token"), false).name,
            assets::FOLDER_SIMPLE.name
        );
        assert_eq!(
            folder_glyph(Some("palette"), false).name,
            assets::PALETTE.name
        );
    }
}
