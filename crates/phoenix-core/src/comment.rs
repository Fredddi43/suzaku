//! Item comments: notes pinned to a region of an image, a moment of a video, or the item as a
//! whole. They mirror Eagle's per-item `comments` (`{id, x, y, width, height, annotation,
//! lastModified}` for a region, `{id, duration, annotation, lastModified}` for a timestamp), so a
//! library round-trips through Eagle without losing them.
//!
//! Region geometry is kept in Eagle's own units: source-image pixels from the top-left corner,
//! stored verbatim so an Eagle round-trip is exact. Viewers scale it by the item's
//! `width`/`height`. A timestamp is in seconds from the start of the media, also as Eagle has it.

use serde::{Deserialize, Serialize};

use crate::error::{PhoenixError, Result};
use crate::model::ItemId;

/// The longest comment text accepted, in characters.
pub const MAX_COMMENT_CHARS: usize = 10_000;
/// The longest comment id accepted, in bytes.
pub const MAX_COMMENT_ID_LEN: usize = 64;

/// Where a comment is anchored.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommentAnchor {
    /// A note on the item as a whole.
    Item,
    /// A rectangle of an image, in source-image pixels from the top-left corner.
    Region {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    /// A moment of a video or audio item, in seconds from the start.
    Time { seconds: f64 },
}

// Every float is checked finite by `validate` before it is stored or applied.
impl Eq for CommentAnchor {}

impl CommentAnchor {
    /// The storage name of the anchor kind (`item`, `region`, `time`).
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Item => "item",
            Self::Region { .. } => "region",
            Self::Time { .. } => "time",
        }
    }

    /// Rejects non-finite numbers, negative positions, empty rectangles and negative times.
    pub fn validate(&self) -> Result<()> {
        match *self {
            Self::Item => Ok(()),
            Self::Region {
                x,
                y,
                width,
                height,
            } => {
                if ![x, y, width, height].iter().all(|v| v.is_finite()) {
                    return Err(PhoenixError::InvalidInput(
                        "comment region must be finite numbers".into(),
                    ));
                }
                if x < 0.0 || y < 0.0 {
                    return Err(PhoenixError::InvalidInput(
                        "comment region must not start at a negative position".into(),
                    ));
                }
                if width <= 0.0 || height <= 0.0 {
                    return Err(PhoenixError::InvalidInput(
                        "comment region width and height must be greater than 0".into(),
                    ));
                }
                Ok(())
            }
            Self::Time { seconds } => {
                if !seconds.is_finite() || seconds < 0.0 {
                    return Err(PhoenixError::InvalidInput(
                        "comment time must be a finite number of seconds, 0 or more".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// One comment on one item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemComment {
    /// Stable id within the item (Eagle's comment id, or an Eagle-style id Suzaku generated).
    pub id: String,
    pub item_id: ItemId,
    #[serde(flatten)]
    pub anchor: CommentAnchor,
    pub text: String,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
    /// Eagle keys of this comment that Suzaku does not model, kept for a lossless export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eagle_extra_json: Option<String>,
}

impl ItemComment {
    /// Checks the id, the text length and the anchor.
    pub fn validate(&self) -> Result<()> {
        self.validate_shape()?;
        if self.text.chars().count() > MAX_COMMENT_CHARS {
            return Err(PhoenixError::InvalidInput(format!(
                "comment text is longer than {MAX_COMMENT_CHARS} characters"
            )));
        }
        Ok(())
    }

    /// Checks the id and the anchor, not the text length: for a comment put back as it was (an
    /// Undo), whose text may be a longer one taken whole from Eagle.
    pub fn validate_shape(&self) -> Result<()> {
        validate_comment_id(&self.id)?;
        self.anchor.validate()
    }

    /// [`Self::validate`] for an edit of a comment whose text was `previous_text`: text the edit
    /// leaves unchanged is not length-checked, so an over-long Eagle comment can still be moved.
    pub fn validate_edit(&self, previous_text: Option<&str>) -> Result<()> {
        if previous_text == Some(self.text.as_str()) {
            self.validate_shape()
        } else {
            self.validate()
        }
    }
}

/// A comment id: 1 to [`MAX_COMMENT_ID_LEN`] bytes of ASCII letters, digits, `-` or `_`.
pub fn validate_comment_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > MAX_COMMENT_ID_LEN
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(PhoenixError::InvalidInput(format!(
            "invalid comment id {id:?}: use 1-{MAX_COMMENT_ID_LEN} letters, digits, '-' or '_'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(anchor: CommentAnchor) -> ItemComment {
        ItemComment {
            id: "MX27WCY6ABCDE".into(),
            item_id: ItemId(1),
            anchor,
            text: "look here".into(),
            created_at_ms: 1,
            modified_at_ms: 2,
            eagle_extra_json: None,
        }
    }

    #[test]
    fn anchors_validate_their_geometry() {
        assert!(comment(CommentAnchor::Item).validate().is_ok());
        assert!(
            comment(CommentAnchor::Region {
                x: 0.0,
                y: 4.5,
                width: 10.0,
                height: 2.0
            })
            .validate()
            .is_ok()
        );
        for bad in [
            CommentAnchor::Region {
                x: -1.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            CommentAnchor::Region {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 1.0,
            },
            CommentAnchor::Region {
                x: f64::NAN,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            CommentAnchor::Time { seconds: -0.5 },
            CommentAnchor::Time {
                seconds: f64::INFINITY,
            },
        ] {
            assert!(comment(bad).validate().is_err(), "{bad:?} must be rejected");
        }
        assert!(
            comment(CommentAnchor::Time { seconds: 0.0 })
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn ids_and_text_are_bounded() {
        let mut c = comment(CommentAnchor::Item);
        c.id = "bad id".into();
        assert!(c.validate().is_err());
        c.id = "x".repeat(MAX_COMMENT_ID_LEN + 1);
        assert!(c.validate().is_err());
        c.id = "ok_id-1".into();
        c.text = "y".repeat(MAX_COMMENT_CHARS + 1);
        assert!(c.validate().is_err());
        // An over-long text from Eagle may be kept as it is, but not written anew.
        assert!(c.validate_shape().is_ok());
        let long = c.text.clone();
        assert!(c.validate_edit(Some(&long)).is_ok());
        assert!(c.validate_edit(Some("short")).is_err());
        assert!(c.validate_edit(None).is_err());
    }
}
