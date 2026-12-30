//! Non-destructive per-item image edits: orientation (quarter turns and a horizontal flip) and a
//! crop rectangle. The original file is never touched; an [`ItemEdit`] is stored beside the item
//! (`item_edits` table) and applied whenever the image is decoded for display or export.
//!
//! Pipeline order is fixed: **crop** (in the source image's own pixel space) → **rotate** by
//! `turns` quarter-turns clockwise → **flip** horizontally. Every orientation of the dihedral
//! group of a rectangle fits `(turns, flip_h)`, so a vertical flip is stored as a half turn plus
//! a horizontal flip. Keeping the crop in source space means rotating or flipping an already
//! cropped image keeps the same region of the picture.

use serde::{Deserialize, Serialize};

/// A crop is stored in integer units of `1 / CROP_UNIT` of the source width/height, so it is
/// resolution independent (a library can swap the original for a larger one) and exactly hashable.
pub const CROP_UNIT: u32 = 65_536;

/// A rectangle in `1 / CROP_UNIT` units, `x`/`y` from the top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl CropRect {
    /// The whole image.
    pub const FULL: CropRect = CropRect {
        x: 0,
        y: 0,
        w: CROP_UNIT,
        h: CROP_UNIT,
    };

    /// Whether this rectangle covers the whole image.
    pub fn is_full(&self) -> bool {
        *self == Self::FULL
    }

    /// Returns `true` when this rectangle has positive width and height and stays within
    /// `0..=CROP_UNIT` without overflowing `u32`.
    pub fn is_valid(&self) -> bool {
        self.w > 0
            && self.h > 0
            && self.x.checked_add(self.w).is_some_and(|r| r <= CROP_UNIT)
            && self.y.checked_add(self.h).is_some_and(|b| b <= CROP_UNIT)
    }

    /// Clamps the rectangle into the unit square with at least one unit of width and height.
    pub fn clamped(self) -> Self {
        let w = self.w.clamp(1, CROP_UNIT);
        let h = self.h.clamp(1, CROP_UNIT);
        let x = self.x.min(CROP_UNIT - w);
        let y = self.y.min(CROP_UNIT - h);
        Self { x, y, w, h }
    }

    /// Builds a rectangle from normalized floats (`0.0..=1.0` fractions of the image), rounded to
    /// units and clamped.
    pub fn from_norm(x: f32, y: f32, w: f32, h: f32) -> Self {
        let unit = |v: f32| -> u32 {
            if v.is_finite() {
                (f64::from(v).clamp(0.0, 1.0) * f64::from(CROP_UNIT)).round() as u32
            } else {
                0
            }
        };
        let (x0, y0) = (unit(x), unit(y));
        let (x1, y1) = (unit(x + w), unit(y + h));
        Self {
            x: x0,
            y: y0,
            w: x1.saturating_sub(x0),
            h: y1.saturating_sub(y0),
        }
        .clamped()
    }

    /// The rectangle as normalized floats `(x, y, w, h)`.
    pub fn to_norm(&self) -> (f32, f32, f32, f32) {
        let unit = CROP_UNIT as f32;
        (
            self.x as f32 / unit,
            self.y as f32 / unit,
            self.w as f32 / unit,
            self.h as f32 / unit,
        )
    }

    /// The pixel rectangle `(x, y, w, h)` this crop selects in a `width × height` image. The
    /// result is never empty and never leaves the image.
    pub fn pixel_rect(&self, width: u32, height: u32) -> (u32, u32, u32, u32) {
        let width = width.max(1);
        let height = height.max(1);
        let axis = |start: u32, len: u32, extent: u32| -> (u32, u32) {
            let from = ((u64::from(start) * u64::from(extent) + u64::from(CROP_UNIT) / 2)
                / u64::from(CROP_UNIT)) as u32;
            let to = (((u64::from(start) + u64::from(len)) * u64::from(extent)
                + u64::from(CROP_UNIT) / 2)
                / u64::from(CROP_UNIT)) as u32;
            let from = from.min(extent - 1);
            let to = to.clamp(from + 1, extent);
            (from, to - from)
        };
        let (x, w) = axis(self.x, self.w, width);
        let (y, h) = axis(self.y, self.h, height);
        (x, y, w, h)
    }

    /// This source-space rectangle as seen after `turns` clockwise quarter-turns and an optional
    /// horizontal flip (the display space the user crops in).
    pub fn to_oriented(self, turns: u8, flip_h: bool) -> Self {
        let mut rect = self;
        for _ in 0..turns % 4 {
            rect = Self {
                x: CROP_UNIT - (rect.y + rect.h),
                y: rect.x,
                w: rect.h,
                h: rect.w,
            };
        }
        if flip_h {
            rect.x = CROP_UNIT - (rect.x + rect.w);
        }
        rect
    }

    /// The inverse of [`Self::to_oriented`]: a rectangle drawn in display space, as a rectangle of
    /// the source image.
    pub fn from_oriented(oriented: Self, turns: u8, flip_h: bool) -> Self {
        let mut rect = oriented.clamped();
        if flip_h {
            rect.x = CROP_UNIT - (rect.x + rect.w);
        }
        for _ in 0..turns % 4 {
            rect = Self {
                x: rect.y,
                y: CROP_UNIT - (rect.x + rect.w),
                w: rect.h,
                h: rect.w,
            };
        }
        rect
    }
}

/// One item's non-destructive edit. The default value is "no edit".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ItemEdit {
    /// Clockwise quarter-turns, `0..4`.
    pub turns: u8,
    /// Mirror left-to-right after rotating.
    pub flip_h: bool,
    /// Region of the source image that is kept; `None` keeps all of it.
    pub crop: Option<CropRect>,
}

impl ItemEdit {
    /// Canonical form: turns wrapped into `0..4` and a full-frame crop dropped.
    pub fn normalized(mut self) -> Self {
        self.turns %= 4;
        self.crop = self.crop.map(CropRect::clamped).filter(|c| !c.is_full());
        self
    }

    /// True when applying this edit changes nothing.
    pub fn is_identity(&self) -> bool {
        self.normalized() == Self::default()
    }

    /// True when the displayed image has its width and height swapped relative to the source.
    pub fn swaps_axes(&self) -> bool {
        self.turns % 2 == 1
    }

    /// One more clockwise quarter-turn *as seen on screen*, whatever the flip state.
    pub fn rotate_cw(self) -> Self {
        self.turned(if self.flip_h { 3 } else { 1 })
    }

    /// One more counter-clockwise quarter-turn as seen on screen.
    pub fn rotate_ccw(self) -> Self {
        self.turned(if self.flip_h { 1 } else { 3 })
    }

    fn turned(mut self, by: u8) -> Self {
        self.turns = (self.turns + by) % 4;
        self
    }

    /// Mirrors the displayed image left-to-right.
    pub fn flip_horizontal(mut self) -> Self {
        self.flip_h = !self.flip_h;
        self
    }

    /// Mirrors the displayed image top-to-bottom (a half turn plus a horizontal flip).
    pub fn flip_vertical(mut self) -> Self {
        self.flip_h = !self.flip_h;
        self.turns = (self.turns + 2) % 4;
        self
    }

    /// Size of the edited image for a `width × height` source.
    pub fn output_size(&self, width: u32, height: u32) -> (u32, u32) {
        let (w, h) = match self.crop {
            Some(crop) => {
                let (_, _, w, h) = crop.pixel_rect(width, height);
                (w, h)
            }
            None => (width, height),
        };
        if self.swaps_axes() { (h, w) } else { (w, h) }
    }

    /// The crop rectangle as drawn in display space (`FULL` when there is no crop).
    pub fn oriented_crop(&self) -> CropRect {
        self.crop
            .unwrap_or(CropRect::FULL)
            .to_oriented(self.turns, self.flip_h)
    }

    /// Replaces the crop with a rectangle drawn in display space.
    pub fn with_oriented_crop(mut self, oriented: CropRect) -> Self {
        let source = CropRect::from_oriented(oriented, self.turns, self.flip_h);
        self.crop = Some(source).filter(|c| !c.is_full());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u32, y: u32, w: u32, h: u32) -> CropRect {
        CropRect { x, y, w, h }
    }

    #[test]
    fn identity_and_normalization() {
        assert!(ItemEdit::default().is_identity());
        let full = ItemEdit {
            turns: 4,
            flip_h: false,
            crop: Some(CropRect::FULL),
        };
        assert!(full.is_identity());
        assert_eq!(full.normalized(), ItemEdit::default());
        assert!(
            !ItemEdit {
                turns: 1,
                ..ItemEdit::default()
            }
            .is_identity()
        );
    }

    #[test]
    fn four_rotations_and_double_flips_return_to_identity() {
        let mut edit = ItemEdit::default();
        for _ in 0..4 {
            edit = edit.rotate_cw();
        }
        assert!(edit.is_identity());
        let edit = ItemEdit::default().flip_horizontal().flip_horizontal();
        assert!(edit.is_identity());
        let edit = ItemEdit::default().flip_vertical().flip_vertical();
        assert!(edit.is_identity());
        let edit = ItemEdit::default().rotate_cw().rotate_ccw();
        assert!(edit.is_identity());
    }

    #[test]
    fn vertical_flip_equals_half_turn_plus_horizontal_flip() {
        let v = ItemEdit::default().flip_vertical();
        assert_eq!((v.turns, v.flip_h), (2, true));
    }

    #[test]
    fn rotating_a_flipped_image_still_turns_clockwise_on_screen() {
        // Flip then rotate-right must differ from rotate then flip.
        let a = ItemEdit::default().flip_horizontal().rotate_cw();
        let b = ItemEdit::default().rotate_cw().flip_horizontal();
        assert_ne!(a, b);
        // Rotating right then left cancels in any state.
        let c = ItemEdit::default()
            .flip_horizontal()
            .rotate_cw()
            .rotate_ccw();
        assert_eq!(c, ItemEdit::default().flip_horizontal());
    }

    #[test]
    fn output_size_swaps_axes_for_odd_turns_and_applies_the_crop_first() {
        let edit = ItemEdit {
            turns: 1,
            flip_h: false,
            crop: None,
        };
        assert_eq!(edit.output_size(300, 200), (200, 300));
        let cropped = ItemEdit {
            turns: 0,
            flip_h: false,
            crop: Some(rect(0, 0, CROP_UNIT / 2, CROP_UNIT)),
        };
        assert_eq!(cropped.output_size(300, 200), (150, 200));
        let both = ItemEdit {
            turns: 3,
            ..cropped
        };
        assert_eq!(both.output_size(300, 200), (200, 150));
    }

    #[test]
    fn pixel_rect_is_never_empty_and_stays_inside() {
        let tiny = rect(CROP_UNIT - 1, CROP_UNIT - 1, 1, 1);
        let (x, y, w, h) = tiny.pixel_rect(100, 80);
        assert!(w >= 1 && h >= 1 && x + w <= 100 && y + h <= 80);
        let half = rect(0, 0, CROP_UNIT / 2, CROP_UNIT / 2);
        assert_eq!(half.pixel_rect(100, 80), (0, 0, 50, 40));
    }

    #[test]
    fn oriented_rect_round_trips_for_every_orientation() {
        let src = rect(6_000, 11_000, 20_000, 30_000);
        for turns in 0..4 {
            for flip in [false, true] {
                let oriented = src.to_oriented(turns, flip);
                assert_eq!(
                    CropRect::from_oriented(oriented, turns, flip),
                    src,
                    "turns {turns} flip {flip}"
                );
            }
        }
    }

    #[test]
    fn oriented_rect_matches_where_the_corner_goes_on_screen() {
        // A crop hugging the top-left of the source lands top-right after one clockwise turn.
        let corner = rect(0, 0, 10_000, 20_000);
        let turned = corner.to_oriented(1, false);
        assert_eq!(turned, rect(CROP_UNIT - 20_000, 0, 20_000, 10_000));
        // …and top-right after a horizontal flip of the unrotated image.
        let flipped = corner.to_oriented(0, true);
        assert_eq!(flipped, rect(CROP_UNIT - 10_000, 0, 10_000, 20_000));
    }

    #[test]
    fn with_oriented_crop_keeps_the_same_source_region_after_a_later_rotation() {
        let edit = ItemEdit::default().with_oriented_crop(rect(0, 0, CROP_UNIT / 2, CROP_UNIT));
        let source = edit.crop.expect("crop");
        let later = edit.rotate_cw();
        assert_eq!(
            later.crop,
            Some(source),
            "rotating keeps the source-space crop"
        );
        assert_eq!(edit.oriented_crop(), rect(0, 0, CROP_UNIT / 2, CROP_UNIT));
        assert_ne!(later.oriented_crop(), edit.oriented_crop());
    }

    #[test]
    fn a_full_oriented_crop_clears_the_crop() {
        let edit = ItemEdit::default().with_oriented_crop(CropRect::FULL);
        assert_eq!(edit.crop, None);
    }

    #[test]
    fn from_norm_quantizes_and_clamps() {
        let r = CropRect::from_norm(0.25, 0.25, 0.5, 0.5);
        assert_eq!(
            r,
            rect(CROP_UNIT / 4, CROP_UNIT / 4, CROP_UNIT / 2, CROP_UNIT / 2)
        );
        let wild = CropRect::from_norm(-1.0, 0.9, 5.0, f32::NAN);
        assert!(wild.x + wild.w <= CROP_UNIT && wild.y + wild.h <= CROP_UNIT);
        assert!(wild.w >= 1 && wild.h >= 1);
    }
}
