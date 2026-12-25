//! Pure geometry of the viewer's crop box: hit-testing the handles, dragging an edge, a corner
//! or the whole box (optionally locked to an aspect ratio or resizing around its centre),
//! aspect presets and keyboard nudging. Everything works in the *displayed* image's own pixels
//! (the space the user sees, after rotation and flip), so the readout and the maths agree.

/// Smallest crop edge, in image pixels.
pub const MIN_CROP_PX: f32 = 8.0;

/// A rectangle in image pixels, `x`/`y` from the top-left corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PxRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl PxRect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// The whole `bounds` image.
    pub fn full(bounds: (f32, f32)) -> Self {
        Self::new(0.0, 0.0, bounds.0, bounds.1)
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// Normalized `(x, y, w, h)` fractions of `bounds`.
    pub fn to_norm(self, bounds: (f32, f32)) -> (f32, f32, f32, f32) {
        (
            self.x / bounds.0,
            self.y / bounds.1,
            self.w / bounds.0,
            self.h / bounds.1,
        )
    }

    /// Builds a rectangle from normalized fractions of `bounds`.
    pub fn from_norm(n: (f32, f32, f32, f32), bounds: (f32, f32)) -> Self {
        Self::new(
            n.0 * bounds.0,
            n.1 * bounds.1,
            n.2 * bounds.0,
            n.3 * bounds.1,
        )
    }

    /// Rounded pixel size `(w, h)`, at least `1 × 1`.
    pub fn pixel_size(&self) -> (u32, u32) {
        (
            self.w.round().max(1.0) as u32,
            self.h.round().max(1.0) as u32,
        )
    }
}

/// Which part of the crop box a pointer grabbed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grip {
    Move,
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

impl Grip {
    fn dir(self) -> (i8, i8) {
        match self {
            Grip::Move => (0, 0),
            Grip::N => (0, -1),
            Grip::S => (0, 1),
            Grip::E => (1, 0),
            Grip::W => (-1, 0),
            Grip::NE => (1, -1),
            Grip::NW => (-1, -1),
            Grip::SE => (1, 1),
            Grip::SW => (-1, 1),
        }
    }
}

/// What a press at `p` (image pixels) grabs: a corner or edge handle within `tol` pixels, the
/// inside of the box (move), or nothing (outside: the caller starts a new box).
pub fn hit_test(rect: &PxRect, p: (f32, f32), tol: f32) -> Option<Grip> {
    let within_x = p.0 >= rect.x - tol && p.0 <= rect.right() + tol;
    let within_y = p.1 >= rect.y - tol && p.1 <= rect.bottom() + tol;
    // A box thinner than a few handles keeps its middle free to move it.
    let tol_x = tol.min(rect.w / 3.0);
    let tol_y = tol.min(rect.h / 3.0);
    let left = (p.0 - rect.x).abs() <= tol_x.max(1.0);
    let right = (p.0 - rect.right()).abs() <= tol_x.max(1.0);
    let top = (p.1 - rect.y).abs() <= tol_y.max(1.0);
    let bottom = (p.1 - rect.bottom()).abs() <= tol_y.max(1.0);
    if within_x && within_y {
        match (left, right, top, bottom) {
            (true, _, true, _) => return Some(Grip::NW),
            (_, true, true, _) => return Some(Grip::NE),
            (true, _, _, true) => return Some(Grip::SW),
            (_, true, _, true) => return Some(Grip::SE),
            (true, _, _, _) => return Some(Grip::W),
            (_, true, _, _) => return Some(Grip::E),
            (_, _, true, _) => return Some(Grip::N),
            (_, _, _, true) => return Some(Grip::S),
            _ => {}
        }
    }
    let inside = p.0 >= rect.x && p.0 <= rect.right() && p.1 >= rect.y && p.1 <= rect.bottom();
    inside.then_some(Grip::Move)
}

/// The crop box after dragging `grip` by `delta` image pixels from `start`.
///
/// * `ratio` (width / height) locks the proportions.
/// * `symmetric` resizes around the box centre (Alt).
/// * The result always stays inside `bounds` and keeps at least [`MIN_CROP_PX`] per side.
pub fn drag(
    start: PxRect,
    grip: Grip,
    delta: (f32, f32),
    bounds: (f32, f32),
    ratio: Option<f32>,
    symmetric: bool,
) -> PxRect {
    let (bw, bh) = bounds;
    if grip == Grip::Move {
        let x = (start.x + delta.0).clamp(0.0, (bw - start.w).max(0.0));
        let y = (start.y + delta.1).clamp(0.0, (bh - start.h).max(0.0));
        return PxRect::new(x, y, start.w, start.h);
    }
    let (hd, vd) = grip.dir();
    let cx = start.x + start.w / 2.0;
    let cy = start.y + start.h / 2.0;
    let min_w = MIN_CROP_PX.min(bw);
    let min_h = MIN_CROP_PX.min(bh);

    // Free size from the pointer, plus the room available on each axis.
    let axis =
        |dir: i8, d: f32, lo: f32, size: f32, centre: f32, bound: f32, min: f32| -> (f32, f32) {
            if dir == 0 {
                return (size, f32::INFINITY);
            }
            let hi = lo + size;
            let (raw, room) = if symmetric {
                (
                    size + 2.0 * f32::from(dir) * d,
                    2.0 * centre.min(bound - centre),
                )
            } else if dir > 0 {
                (hi + d - lo, bound - lo)
            } else {
                (hi - (lo + d), hi)
            };
            (raw.clamp(min.min(room), room.max(0.0)), room)
        };
    let (mut w, room_w) = axis(hd, delta.0, start.x, start.w, cx, bw, min_w);
    let (mut h, room_h) = axis(vd, delta.1, start.y, start.h, cy, bh, min_h);

    if let Some(r) = ratio.filter(|r| r.is_finite() && *r > 0.0) {
        match (hd != 0, vd != 0) {
            (true, true) => {
                let wide = w.max(h * r);
                w = wide;
                h = wide / r;
            }
            (true, false) => h = w / r,
            (false, true) => w = h * r,
            (false, false) => {}
        }
        // Room on the axis that follows the pointer is the dominant limit; the other axis is
        // centred on the original box, so it has its own room.
        let rw = if hd != 0 {
            room_w
        } else {
            2.0 * cx.min(bw - cx)
        };
        let rh = if vd != 0 {
            room_h
        } else {
            2.0 * cy.min(bh - cy)
        };
        let scale = (rw / w).min(rh / h).min(1.0);
        if scale < 1.0 {
            w *= scale;
            h *= scale;
        }
        if w < min_w {
            w = min_w;
            h = w / r;
        }
        if h < min_h {
            h = min_h;
            w = h * r;
        }
    }

    let place = |dir: i8, lo: f32, size_old: f32, centre: f32, size_new: f32, follows: bool| {
        if symmetric || (dir == 0 && follows) {
            centre - size_new / 2.0
        } else if dir >= 0 {
            lo
        } else {
            lo + size_old - size_new
        }
    };
    let x = place(hd, start.x, start.w, cx, w, ratio.is_some());
    let y = place(vd, start.y, start.h, cy, h, ratio.is_some());
    PxRect::new(
        x.clamp(0.0, (bw - w).max(0.0)),
        y.clamp(0.0, (bh - h).max(0.0)),
        w.min(bw),
        h.min(bh),
    )
}

/// A new box begun by a press at `origin` outside the old one: a minimum-size box whose
/// bottom-right corner follows the drag (grab it with [`Grip::SE`]).
pub fn begin_new(origin: (f32, f32), bounds: (f32, f32)) -> PxRect {
    let w = MIN_CROP_PX.min(bounds.0);
    let h = MIN_CROP_PX.min(bounds.1);
    PxRect::new(
        origin.0.clamp(0.0, (bounds.0 - w).max(0.0)),
        origin.1.clamp(0.0, (bounds.1 - h).max(0.0)),
        w,
        h,
    )
}

/// The largest box of `ratio` (width / height) that fits inside `rect`, centred in it.
pub fn fit_ratio(rect: PxRect, ratio: f32) -> PxRect {
    if !ratio.is_finite() || ratio <= 0.0 {
        return rect;
    }
    let (w, h) = if rect.w / rect.h > ratio {
        (rect.h * ratio, rect.h)
    } else {
        (rect.w, rect.w / ratio)
    };
    PxRect::new(
        rect.x + (rect.w - w) / 2.0,
        rect.y + (rect.h - h) / 2.0,
        w,
        h,
    )
}

/// Moves the box by whole pixels (arrow keys), staying inside `bounds`.
pub fn nudge(rect: PxRect, dx: f32, dy: f32, bounds: (f32, f32)) -> PxRect {
    drag(rect, Grip::Move, (dx, dy), bounds, None, false)
}

/// Grows or shrinks the box by whole pixels from its top-left (Ctrl + arrow keys).
pub fn resize_by(rect: PxRect, dw: f32, dh: f32, bounds: (f32, f32), ratio: Option<f32>) -> PxRect {
    // With a locked ratio a corner follows the larger side, so a one-axis step would be lost;
    // grab the edge of the axis that changes instead (the other axis follows the ratio).
    let grip = match (dw != 0.0, dh != 0.0) {
        (true, false) => Grip::E,
        (false, true) => Grip::S,
        _ => Grip::SE,
    };
    drag(rect, grip, (dw, dh), bounds, ratio, false)
}

/// Aspect-ratio presets of the crop bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AspectPreset {
    #[default]
    Free,
    Original,
    Square,
    FourThree,
    ThreeTwo,
    SixteenNine,
    NineSixteen,
}

impl AspectPreset {
    pub const ALL: [AspectPreset; 7] = [
        AspectPreset::Free,
        AspectPreset::Original,
        AspectPreset::Square,
        AspectPreset::FourThree,
        AspectPreset::ThreeTwo,
        AspectPreset::SixteenNine,
        AspectPreset::NineSixteen,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AspectPreset::Free => "Free",
            AspectPreset::Original => "Original",
            AspectPreset::Square => "1:1",
            AspectPreset::FourThree => "4:3",
            AspectPreset::ThreeTwo => "3:2",
            AspectPreset::SixteenNine => "16:9",
            AspectPreset::NineSixteen => "9:16",
        }
    }

    /// Stable key fragment for element keys.
    pub fn slug(self) -> &'static str {
        match self {
            AspectPreset::Free => "free",
            AspectPreset::Original => "original",
            AspectPreset::Square => "1x1",
            AspectPreset::FourThree => "4x3",
            AspectPreset::ThreeTwo => "3x2",
            AspectPreset::SixteenNine => "16x9",
            AspectPreset::NineSixteen => "9x16",
        }
    }

    /// Width / height for an image of `bounds` pixels; `None` for [`AspectPreset::Free`].
    pub fn ratio(self, bounds: (f32, f32)) -> Option<f32> {
        match self {
            AspectPreset::Free => None,
            AspectPreset::Original => (bounds.1 > 0.0).then(|| bounds.0 / bounds.1),
            AspectPreset::Square => Some(1.0),
            AspectPreset::FourThree => Some(4.0 / 3.0),
            AspectPreset::ThreeTwo => Some(3.0 / 2.0),
            AspectPreset::SixteenNine => Some(16.0 / 9.0),
            AspectPreset::NineSixteen => Some(9.0 / 16.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B: (f32, f32) = (1000.0, 800.0);

    fn rect() -> PxRect {
        PxRect::new(200.0, 200.0, 400.0, 300.0)
    }

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.01
    }

    #[test]
    fn hit_test_finds_corners_edges_inside_and_outside() {
        let r = rect();
        assert_eq!(hit_test(&r, (200.0, 200.0), 10.0), Some(Grip::NW));
        assert_eq!(hit_test(&r, (600.0, 200.0), 10.0), Some(Grip::NE));
        assert_eq!(hit_test(&r, (200.0, 500.0), 10.0), Some(Grip::SW));
        assert_eq!(hit_test(&r, (600.0, 500.0), 10.0), Some(Grip::SE));
        assert_eq!(hit_test(&r, (400.0, 200.0), 10.0), Some(Grip::N));
        assert_eq!(hit_test(&r, (400.0, 500.0), 10.0), Some(Grip::S));
        assert_eq!(hit_test(&r, (200.0, 350.0), 10.0), Some(Grip::W));
        assert_eq!(hit_test(&r, (600.0, 350.0), 10.0), Some(Grip::E));
        assert_eq!(hit_test(&r, (400.0, 350.0), 10.0), Some(Grip::Move));
        assert_eq!(hit_test(&r, (50.0, 50.0), 10.0), None);
        // Just outside the tolerance band of an edge is outside.
        assert_eq!(hit_test(&r, (185.0, 350.0), 10.0), None);
    }

    #[test]
    fn a_thin_box_can_still_be_moved_from_its_middle() {
        let thin = PxRect::new(100.0, 100.0, 20.0, 400.0);
        assert_eq!(hit_test(&thin, (110.0, 300.0), 10.0), Some(Grip::Move));
    }

    #[test]
    fn move_is_clamped_to_the_image() {
        let moved = drag(rect(), Grip::Move, (5000.0, -5000.0), B, None, false);
        assert_eq!(moved, PxRect::new(600.0, 0.0, 400.0, 300.0));
    }

    #[test]
    fn free_edge_and_corner_resizes_move_only_their_edges() {
        let e = drag(rect(), Grip::E, (50.0, 999.0), B, None, false);
        assert_eq!(e, PxRect::new(200.0, 200.0, 450.0, 300.0));
        let nw = drag(rect(), Grip::NW, (-50.0, -20.0), B, None, false);
        assert_eq!(nw, PxRect::new(150.0, 180.0, 450.0, 320.0));
        let s = drag(rect(), Grip::S, (0.0, 40.0), B, None, false);
        assert_eq!(s, PxRect::new(200.0, 200.0, 400.0, 340.0));
    }

    #[test]
    fn resizing_cannot_leave_the_image_or_invert() {
        let out = drag(rect(), Grip::SE, (9000.0, 9000.0), B, None, false);
        assert_eq!(out, PxRect::new(200.0, 200.0, 800.0, 600.0));
        let tiny = drag(rect(), Grip::E, (-9000.0, 0.0), B, None, false);
        assert!(approx(tiny.w, MIN_CROP_PX), "{tiny:?}");
        assert!(approx(tiny.x, 200.0));
        let left = drag(rect(), Grip::W, (9000.0, 0.0), B, None, false);
        assert!(approx(left.w, MIN_CROP_PX));
        assert!(approx(left.right(), 600.0), "the opposite edge stays put");
    }

    #[test]
    fn aspect_locked_corner_keeps_the_ratio_and_the_opposite_corner() {
        let ratio = 16.0 / 9.0;
        let out = drag(rect(), Grip::SE, (100.0, 0.0), B, Some(ratio), false);
        assert!(approx(out.w / out.h, ratio), "{out:?}");
        assert!(approx(out.x, 200.0) && approx(out.y, 200.0));
        assert!(out.w >= 500.0 - 0.01);
        let nw = drag(rect(), Grip::NW, (-60.0, -10.0), B, Some(1.0), false);
        assert!(approx(nw.w, nw.h), "{nw:?}");
        assert!(approx(nw.right(), 600.0) && approx(nw.bottom(), 500.0));
    }

    #[test]
    fn aspect_locked_edge_resizes_the_other_axis_around_the_centre() {
        let out = drag(rect(), Grip::E, (100.0, 0.0), B, Some(1.0), false);
        assert!(approx(out.w, 500.0) && approx(out.h, 500.0), "{out:?}");
        assert!(approx(out.x, 200.0));
        assert!(
            approx(out.y + out.h / 2.0, 350.0),
            "centred vertically: {out:?}"
        );
        let tall = drag(rect(), Grip::S, (0.0, 100.0), B, Some(1.0), false);
        assert!(approx(tall.w, 400.0) && approx(tall.h, 400.0), "{tall:?}");
        assert!(approx(tall.y, 200.0));
        assert!(approx(tall.x + tall.w / 2.0, 400.0), "{tall:?}");
    }

    #[test]
    fn aspect_locked_growth_stops_at_the_image_edge_without_breaking_the_ratio() {
        let ratio = 2.0;
        let out = drag(rect(), Grip::SE, (5000.0, 5000.0), B, Some(ratio), false);
        assert!(approx(out.w / out.h, ratio), "{out:?}");
        assert!(
            out.right() <= B.0 + 0.01 && out.bottom() <= B.1 + 0.01,
            "{out:?}"
        );
    }

    #[test]
    fn symmetric_resize_grows_around_the_centre() {
        let out = drag(rect(), Grip::E, (50.0, 0.0), B, None, true);
        assert_eq!(out, PxRect::new(150.0, 200.0, 500.0, 300.0));
        let corner = drag(rect(), Grip::SE, (20.0, 10.0), B, None, true);
        assert!(approx(corner.x + corner.w / 2.0, 400.0));
        assert!(approx(corner.y + corner.h / 2.0, 350.0));
        assert!(approx(corner.w, 440.0) && approx(corner.h, 320.0));
    }

    #[test]
    fn symmetric_growth_stops_when_one_side_hits_the_image() {
        let near_edge = PxRect::new(100.0, 100.0, 200.0, 200.0);
        let out = drag(near_edge, Grip::E, (5000.0, 0.0), B, None, true);
        assert!(out.x >= 0.0 - 0.01, "{out:?}");
        assert!(approx(out.x + out.w / 2.0, 200.0));
    }

    #[test]
    fn fit_ratio_centres_the_largest_box_inside() {
        let r = fit_ratio(PxRect::new(0.0, 0.0, 1000.0, 800.0), 1.0);
        assert_eq!(r, PxRect::new(100.0, 0.0, 800.0, 800.0));
        let wide = fit_ratio(PxRect::new(0.0, 0.0, 1000.0, 800.0), 16.0 / 9.0);
        assert!(approx(wide.w, 1000.0) && approx(wide.h, 562.5));
        assert!(approx(wide.y, 118.75));
    }

    #[test]
    fn nudge_and_resize_by_whole_pixels() {
        let n = nudge(rect(), 1.0, -10.0, B);
        assert_eq!(n, PxRect::new(201.0, 190.0, 400.0, 300.0));
        let r = resize_by(rect(), 10.0, 10.0, B, None);
        assert_eq!(r, PxRect::new(200.0, 200.0, 410.0, 310.0));
        let at_edge = nudge(PxRect::new(0.0, 0.0, 400.0, 300.0), -5.0, -5.0, B);
        assert_eq!((at_edge.x, at_edge.y), (0.0, 0.0));
    }

    #[test]
    fn a_one_axis_resize_still_shrinks_a_ratio_locked_box() {
        let square = PxRect::new(0.0, 0.0, 800.0, 800.0);
        let narrower = resize_by(square, -1.0, 0.0, B, Some(1.0));
        assert!(
            approx(narrower.w, 799.0) && approx(narrower.h, 799.0),
            "{narrower:?}"
        );
        let shorter = resize_by(square, 0.0, -10.0, B, Some(1.0));
        assert!(
            approx(shorter.w, 790.0) && approx(shorter.h, 790.0),
            "{shorter:?}"
        );
    }

    #[test]
    fn presets_have_expected_ratios_and_labels() {
        assert_eq!(AspectPreset::Free.ratio(B), None);
        assert_eq!(AspectPreset::Original.ratio(B), Some(1.25));
        assert_eq!(AspectPreset::Square.ratio(B), Some(1.0));
        assert!(approx(AspectPreset::NineSixteen.ratio(B).unwrap(), 0.5625));
        let labels: Vec<_> = AspectPreset::ALL.iter().map(|p| p.label()).collect();
        assert_eq!(
            labels,
            ["Free", "Original", "1:1", "4:3", "3:2", "16:9", "9:16"]
        );
    }

    #[test]
    fn begin_new_stays_inside_and_grows_with_the_drag() {
        let b = begin_new((990.0, 795.0), B);
        assert!(b.right() <= B.0 && b.bottom() <= B.1);
        let grown = drag(
            begin_new((100.0, 100.0), B),
            Grip::SE,
            (200.0, 150.0),
            B,
            None,
            false,
        );
        assert!(approx(grown.w, MIN_CROP_PX + 200.0) && approx(grown.h, MIN_CROP_PX + 150.0));
    }

    #[test]
    fn norm_round_trip_and_pixel_size() {
        let r = rect();
        let back = PxRect::from_norm(r.to_norm(B), B);
        assert!(approx(back.x, r.x) && approx(back.h, r.h));
        assert_eq!(r.pixel_size(), (400, 300));
    }
}
