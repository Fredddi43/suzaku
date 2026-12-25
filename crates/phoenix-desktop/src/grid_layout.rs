//! Pure layout and scroll geometry for the item canvas: the cached justified row packing, the
//! scroll-to-item math and the scrollbar thumb. No UI types, so it is cheap to test at 1.5 M
//! items.

use std::sync::{Arc, Mutex};

use crate::item_store::QuerySnapshot;

/// Width granularity the layout cache is keyed on: a window resize of a few pixels reuses the
/// same packing (rows are fitted to the real width when drawn).
pub const WIDTH_BUCKET_PX: f32 = 8.0;

/// Identifies one packing: the snapshot it was computed from and the geometry inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LayoutKey {
    pub epoch: u64,
    pub width_bucket: u32,
    pub target_bits: u32,
    pub caption_bits: u32,
    /// Speed arrangement: aspect ratios snap to a coarse step (see [`snap_aspect`]).
    pub speed: bool,
}

impl LayoutKey {
    pub fn new(epoch: u64, content_w: f32, target_row_h: f32, caption_h: f32) -> Self {
        Self {
            epoch,
            width_bucket: width_bucket(content_w),
            target_bits: target_row_h.to_bits(),
            caption_bits: caption_h.to_bits(),
            speed: false,
        }
    }

    /// The same key with the Speed (`true`) or Quality (`false`) arrangement.
    pub fn with_speed(mut self, speed: bool) -> Self {
        self.speed = speed;
        self
    }

    /// The width rows are packed at (the bucket's lower edge).
    pub fn packed_width(&self) -> f32 {
        self.width_bucket as f32 * WIDTH_BUCKET_PX
    }

    pub fn target_row_height(&self) -> f32 {
        f32::from_bits(self.target_bits)
    }

    pub fn caption_height(&self) -> f32 {
        f32::from_bits(self.caption_bits)
    }
}

/// The bucket (`>= 1`) a content width falls into.
pub fn width_bucket(content_w: f32) -> u32 {
    if !content_w.is_finite() {
        return 1;
    }
    ((content_w / WIDTH_BUCKET_PX).floor() as u32).max(1)
}

/// The coarse aspect ratios the Speed arrangement snaps to (portrait 1:2 … panorama 2:1).
const SPEED_ASPECTS: [f32; 9] = [0.5, 0.667, 0.75, 1.0, 1.25, 1.333, 1.5, 1.778, 2.0];

/// The nearest coarse aspect ratio: rows keep a stable shape while thumbnails stream in, and
/// near-identical ratios pack identically.
pub fn snap_aspect(aspect: f32) -> f32 {
    SPEED_ASPECTS
        .iter()
        .copied()
        .min_by(|a, b| (a - aspect).abs().total_cmp(&(b - aspect).abs()))
        .unwrap_or(aspect)
}

/// Fixed inputs of a packing besides the [`LayoutKey`].
#[derive(Debug, Clone, Copy)]
pub struct JustifiedParams {
    pub gap: f32,
    pub row_gap: f32,
    pub min_aspect: f32,
    pub max_aspect: f32,
}

/// Packs `n` items (aspect ratio from `aspect(i)`) into justified rows: `(start, end, height)`.
///
/// Items are added to a row until fitting the row to `content_w` would bring its height down to
/// `target_row_h`; whether the overshooting item stays in or moves to the next row is decided by
/// which result lands closer to the target. Every closed row spans exactly `content_w`
/// (`sum(widths) + gaps`); the unfinished last row keeps `target_row_h` and stays left-aligned.
/// Deterministic and linear in `n`, with no per-row allocation. The flag reports whether the
/// last row is that unfinished remainder.
pub fn pack_rows(
    n: usize,
    aspect: impl Fn(usize) -> f32,
    content_w: f32,
    target_row_h: f32,
    gap: f32,
) -> (Vec<(usize, usize, f32)>, bool) {
    if n == 0
        || !content_w.is_finite()
        || content_w <= 0.0
        || !target_row_h.is_finite()
        || target_row_h <= 0.0
    {
        return (Vec::new(), false);
    }
    let gap = if gap.is_finite() { gap.max(0.0) } else { 0.0 };
    // The height that makes `count` items with aspect sum `sum` span the full content width.
    let fit_height = |sum: f32, count: usize| {
        let gaps = gap * (count.saturating_sub(1) as f32);
        (content_w - gaps).max(1.0) / sum.max(f32::EPSILON)
    };
    let mut rows = Vec::new();
    let mut start = 0;
    let mut sum = 0.0_f32;
    for index in 0..n {
        let a = aspect(index);
        let count_before = index - start;
        sum += a;
        let height = fit_height(sum, count_before + 1);
        if height > target_row_h {
            continue;
        }
        // The row is now at least full. Keep the overshooting item only when that lands closer
        // to the target than leaving it for the next row.
        if count_before >= 1 {
            let height_without = fit_height(sum - a, count_before);
            if height_without - target_row_h < target_row_h - height {
                rows.push((start, index, height_without));
                start = index;
                sum = a;
                let alone = fit_height(sum, 1);
                if alone <= target_row_h {
                    rows.push((start, index + 1, alone));
                    start = index + 1;
                    sum = 0.0;
                }
                continue;
            }
        }
        rows.push((start, index + 1, height));
        start = index + 1;
        sum = 0.0;
    }
    let remainder = start < n;
    if remainder {
        // The last, unfinished row: target height, left-aligned.
        rows.push((start, n, target_row_h));
    }
    (rows, remainder)
}

/// A cached justified packing of a whole snapshot: per-row start index, tile height and
/// cumulative top offset. Widths are derived from the snapshot's aspect ratios only when a row
/// is drawn, so the structure is three small vectors even for 1.5 M items.
#[derive(Debug)]
pub struct JustifiedLayout {
    pub key: LayoutKey,
    /// Index of the first item of each row.
    pub starts: Vec<u32>,
    /// Tile height of each row.
    pub heights: Vec<f32>,
    /// Cumulative top of each row; the final entry is the total content height. `f64` so the
    /// offsets of 200 k+ rows never lose pixel precision.
    pub tops: Vec<f64>,
    pub item_count: usize,
    /// Whether the last row is a full, justified row (as opposed to the left-aligned remainder).
    pub last_closed: bool,
    pub gap: f32,
    pub min_aspect: f32,
    pub max_aspect: f32,
}

impl JustifiedLayout {
    /// Packs `snapshot` for `key` (aspect ratios only; no hydrated rows needed).
    pub fn build(snapshot: &QuerySnapshot, key: LayoutKey, params: &JustifiedParams) -> Self {
        Self::build_prefix(snapshot, key, params, usize::MAX)
    }

    /// Packs only the first `limit` items of `snapshot` (the fast stand-in drawn while the full
    /// packing of a huge snapshot runs off-thread). The last row is the left-aligned remainder.
    pub fn build_prefix(
        snapshot: &QuerySnapshot,
        key: LayoutKey,
        params: &JustifiedParams,
        limit: usize,
    ) -> Self {
        let n = snapshot.len().min(limit);
        let (rows, remainder) = pack_rows(
            n,
            |i| {
                let a = snapshot.aspect(i, params.min_aspect, params.max_aspect);
                if key.speed { snap_aspect(a) } else { a }
            },
            key.packed_width(),
            key.target_row_height(),
            params.gap,
        );
        let caption = f64::from(key.caption_height());
        let row_gap = f64::from(params.row_gap);
        let mut starts = Vec::with_capacity(rows.len());
        let mut heights = Vec::with_capacity(rows.len());
        let mut tops = Vec::with_capacity(rows.len() + 1);
        let mut y = 0.0_f64;
        tops.push(y);
        for &(start, _, height) in &rows {
            starts.push(start as u32);
            heights.push(height);
            y += f64::from(height) + caption + row_gap;
            tops.push(y);
        }
        let last_closed = !rows.is_empty() && !remainder;
        Self {
            key,
            starts,
            heights,
            tops,
            item_count: n,
            last_closed,
            gap: params.gap,
            min_aspect: params.min_aspect,
            max_aspect: params.max_aspect,
        }
    }

    pub fn rows(&self) -> usize {
        self.starts.len()
    }

    /// Total content height in pixels.
    pub fn total_height(&self) -> f64 {
        self.tops.last().copied().unwrap_or(0.0)
    }

    /// One past the last item index of `row`.
    pub fn row_end(&self, row: usize) -> usize {
        self.starts
            .get(row + 1)
            .map_or(self.item_count, |&next| next as usize)
    }

    /// The row holding item `index`.
    pub fn row_of(&self, index: usize) -> usize {
        self.starts
            .partition_point(|&start| start as usize <= index)
            .saturating_sub(1)
            .min(self.rows().saturating_sub(1))
    }

    /// The row under pixel offset `scroll`.
    pub fn row_of_scroll(&self, scroll: f64) -> usize {
        self.tops
            .partition_point(|&top| top <= scroll)
            .saturating_sub(1)
            .min(self.rows().saturating_sub(1))
    }

    /// Vertical `(top, bottom)` of the tile row holding `index` (caption included).
    pub fn item_span(&self, index: usize) -> (f64, f64) {
        if self.rows() == 0 {
            return (0.0, 0.0);
        }
        let row = self.row_of(index);
        (self.tops[row], self.tops[row + 1])
    }

    /// Tile widths of `row`, fitted to the real content width `content_w`: rows packed at the
    /// bucket width are stretched by `(content_w - gaps) / (packed - gaps)` so every closed row
    /// still spans the real width exactly.
    pub fn row_widths(&self, snapshot: &QuerySnapshot, row: usize, content_w: f32) -> Vec<f32> {
        if row >= self.rows() {
            return Vec::new();
        }
        let (start, end) = (self.starts[row] as usize, self.row_end(row));
        let height = self.heights[row];
        let count = end - start;
        let gaps = self.gap * count.saturating_sub(1) as f32;
        let closed = row + 1 < self.rows() || self.last_closed;
        let packed = self.key.packed_width();
        let fit = if closed && packed > gaps {
            ((content_w - gaps).max(1.0)) / (packed - gaps)
        } else {
            1.0
        };
        (start..end)
            .map(|i| {
                let a = snapshot.aspect(i, self.min_aspect, self.max_aspect);
                let a = if self.key.speed { snap_aspect(a) } else { a };
                a * height * fit
            })
            .collect()
    }

    /// Row range `(first, end_exclusive)` intersecting `scroll..scroll + viewport_h`, widened by
    /// `overscan` rows, plus the paint offset of the first row relative to the viewport top.
    pub fn visible_rows(
        &self,
        scroll: f64,
        viewport_h: f32,
        overscan: usize,
    ) -> (usize, usize, f64) {
        let rows = self.rows();
        if rows == 0 {
            return (0, 0, 0.0);
        }
        let first_visible = self.row_of_scroll(scroll);
        let limit = scroll + f64::from(viewport_h.max(1.0));
        let end_visible = self.tops.partition_point(|&top| top < limit).min(rows);
        let start = first_visible.saturating_sub(overscan);
        let end = end_visible
            .saturating_add(overscan)
            .min(rows)
            .max(start + 1);
        (start, end, scroll - self.tops[start])
    }
}

/// Snapshots above this many items are packed on a background worker thread (a 1.5 M-item
/// `All Items` packing would otherwise stall the UI thread for tens of milliseconds on every
/// resize, zoom or edit). Smaller snapshots pack inline: zero frames of latency.
pub const ASYNC_PACK_MIN_ITEMS: usize = 4096;

/// How many items the instant stand-in layout packs while no earlier layout exists to draw.
const PREFIX_PACK_ITEMS: usize = 2048;

/// One packing request.
#[derive(Debug)]
struct PackJob {
    snapshot: Arc<QuerySnapshot>,
    key: LayoutKey,
    params: JustifiedParams,
}

/// State shared with the packing worker. At most one worker runs; it keeps taking the NEWEST
/// wanted job until none is left (latest wins: requests made while it was busy collapse into
/// the last one, which is also the debounce for a window drag that changes the width bucket
/// every frame).
#[derive(Debug, Default)]
struct PackShared {
    wanted: Option<PackJob>,
    /// The key the worker is packing right now (so a frame asking for it again queues nothing).
    building: Option<LayoutKey>,
    running: bool,
    done: Option<Arc<JustifiedLayout>>,
    /// The key the canvas asked for most recently. A finished packing for any other key is stale
    /// and is dropped instead of replacing the layout the canvas currently wants.
    latest_requested: Option<LayoutKey>,
}

/// What [`LayoutCache::resolve`] hands the canvas.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub layout: Arc<JustifiedLayout>,
    /// `true` when `layout` is only a stand-in (the previous layout, or a prefix packing) while
    /// the exact packing of the current snapshot is computed off-thread. The canvas then draws
    /// it without rebasing or storing any scroll geometry from it.
    pub pending: bool,
}

/// Cache holding the most recent [`JustifiedLayout`]; one entry is enough because the layout
/// only ever changes with the snapshot, the window width bucket, the zoom or the caption toggle.
#[derive(Debug, Default, Clone)]
pub struct LayoutCache {
    entry: Option<Arc<JustifiedLayout>>,
    /// How many layouts were actually packed (tests assert cache hits through this).
    pub builds: u64,
    /// How many of those were packed on the worker thread.
    pub async_builds: u64,
    shared: Arc<Mutex<PackShared>>,
    /// The cheap prefix stand-in of the key it was packed for.
    prefix: Option<Arc<JustifiedLayout>>,
}

impl LayoutCache {
    /// The layout for `key`, packing `snapshot` inline when no cached layout matches.
    pub fn get_or_build(
        &mut self,
        snapshot: &QuerySnapshot,
        key: LayoutKey,
        params: &JustifiedParams,
    ) -> Arc<JustifiedLayout> {
        self.install_finished();
        self.note_current(key);
        if let Some(hit) = &self.entry
            && hit.key == key
        {
            return Arc::clone(hit);
        }
        let layout = Arc::new(JustifiedLayout::build(snapshot, key, params));
        self.builds += 1;
        self.entry = Some(Arc::clone(&layout));
        layout
    }

    /// The layout for `key`: a cache hit, an inline packing for a small snapshot (or when there
    /// is no `waker` to announce an off-thread result, as in headless runs and unit tests), or,
    /// for a huge one, a background packing with a stand-in returned meanwhile.
    pub fn resolve(
        &mut self,
        snapshot: &Arc<QuerySnapshot>,
        key: LayoutKey,
        params: &JustifiedParams,
        waker: Option<&rune::Waker>,
    ) -> Resolved {
        self.install_finished();
        self.note_current(key);
        if let Some(hit) = &self.entry
            && hit.key == key
        {
            return Resolved {
                layout: Arc::clone(hit),
                pending: false,
            };
        }
        let Some(waker) = waker.filter(|_| snapshot.len() > ASYNC_PACK_MIN_ITEMS) else {
            return Resolved {
                layout: self.get_or_build(snapshot, key, params),
                pending: false,
            };
        };
        self.request(snapshot, key, params, waker);
        let layout = match &self.entry {
            // The previous layout keeps the scroll position meaningful (a trash or a resize
            // swaps the exact packing in a moment later).
            Some(previous) => Arc::clone(previous),
            None => match self.prefix.as_ref().filter(|p| p.key == key) {
                Some(prefix) => Arc::clone(prefix),
                None => {
                    let prefix = Arc::new(JustifiedLayout::build_prefix(
                        snapshot,
                        key,
                        params,
                        PREFIX_PACK_ITEMS,
                    ));
                    self.prefix = Some(Arc::clone(&prefix));
                    prefix
                }
            },
        };
        Resolved {
            layout,
            pending: true,
        }
    }

    /// Records `key` as the layout the canvas wants now: a queued job for another key is
    /// dropped, and a result a worker finishes later for another key is ignored.
    fn note_current(&self, key: LayoutKey) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.latest_requested = Some(key);
        if shared.wanted.as_ref().is_some_and(|job| job.key != key) {
            shared.wanted = None;
        }
    }

    /// Queues `key` for the worker (a no-op when it is already the wanted job).
    fn request(
        &mut self,
        snapshot: &Arc<QuerySnapshot>,
        key: LayoutKey,
        params: &JustifiedParams,
        waker: &rune::Waker,
    ) {
        let spawn = {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.latest_requested = Some(key);
            if shared.building == Some(key) {
                // The running job is exactly what is wanted again (a resize that came back):
                // drop any different job queued in between instead of letting it overwrite it.
                shared.wanted = None;
                return;
            }
            if shared.wanted.as_ref().is_some_and(|job| job.key == key) {
                return;
            }
            shared.wanted = Some(PackJob {
                snapshot: Arc::clone(snapshot),
                key,
                params: *params,
            });
            !std::mem::replace(&mut shared.running, true)
        };
        if !spawn {
            return; // the running worker will pick the newer job up
        }
        let shared = Arc::clone(&self.shared);
        let waker = Arc::clone(waker);
        std::thread::spawn(move || {
            loop {
                let job = {
                    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                    match guard.wanted.take() {
                        Some(job) => {
                            guard.building = Some(job.key);
                            job
                        }
                        None => {
                            guard.running = false;
                            return;
                        }
                    }
                };
                let layout = Arc::new(JustifiedLayout::build(&job.snapshot, job.key, &job.params));
                let last = {
                    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                    guard.done = Some(layout);
                    guard.building = None;
                    // Retire BEFORE waking the UI, under the same lock that published the
                    // result: a poll triggered by the wake never sees `running` still set for
                    // a worker that has nothing left to do.
                    let last = guard.wanted.is_none();
                    if last {
                        guard.running = false;
                    }
                    last
                };
                waker();
                if last {
                    return;
                }
            }
        });
    }

    /// Moves a layout the worker finished into the cache. `true` when one was installed (the
    /// poll hook then repaints so the exact packing replaces the stand-in).
    pub fn install_finished(&mut self) -> bool {
        let done = {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            // A packing for a key the canvas no longer asks for is stale: drop it.
            let latest = shared.latest_requested;
            shared
                .done
                .take()
                .filter(|layout| latest.is_none_or(|key| layout.key == key))
        };
        match done {
            Some(layout) => {
                self.builds += 1;
                self.async_builds += 1;
                self.entry = Some(layout);
                true
            }
            None => false,
        }
    }

    /// Whether a background packing is queued or running.
    pub fn is_packing(&self) -> bool {
        let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.running || shared.wanted.is_some() || shared.done.is_some()
    }
}

/// How the item canvas is currently laid out: enough to turn an item index into a vertical
/// span and a pixel scroll into the `(first_row, sub_row_offset)` the viewport stores.
#[derive(Debug, Clone)]
pub enum ScrollGeom {
    /// Fixed row height, `columns` items per row (grid, masonry, list).
    Uniform {
        columns: u32,
        row_h: f32,
        items: u32,
        viewport_h: f32,
        heading_h: f32,
    },
    /// Variable-height justified rows; the viewport scrolls in single pixels.
    Justified {
        layout: Arc<JustifiedLayout>,
        viewport_h: f32,
        heading_h: f32,
    },
}

impl ScrollGeom {
    pub fn heading_h(&self) -> f32 {
        match self {
            Self::Uniform { heading_h, .. } | Self::Justified { heading_h, .. } => *heading_h,
        }
    }

    pub fn body_scroll(&self, scroll: f64) -> f64 {
        (scroll - f64::from(self.heading_h())).max(0.0)
    }

    pub fn viewport_h(&self) -> f32 {
        match self {
            Self::Uniform { viewport_h, .. } | Self::Justified { viewport_h, .. } => *viewport_h,
        }
    }

    pub fn content_h(&self) -> f64 {
        f64::from(self.heading_h())
            + match self {
                Self::Uniform {
                    columns,
                    row_h,
                    items,
                    ..
                } => f64::from(items.div_ceil((*columns).max(1))) * f64::from(*row_h),
                Self::Justified { layout, .. } => layout.total_height(),
            }
    }

    /// The largest scroll offset (the last row flush with the viewport bottom).
    pub fn max_scroll(&self) -> f64 {
        (self.content_h() - f64::from(self.viewport_h())).max(0.0)
    }

    /// The unit `viewport.row_height` is expressed in: one pixel for justified, the row pitch
    /// for uniform canvases.
    pub fn unit_height(&self) -> f32 {
        match self {
            Self::Uniform { row_h, .. } => row_h.max(1.0),
            Self::Justified { .. } => 1.0,
        }
    }

    /// `(unit_total, columns)` for the viewport: total scroll units and items per unit row.
    pub fn viewport_units(&self) -> (u32, u32) {
        match self {
            Self::Uniform { columns, items, .. } => (*items, (*columns).max(1)),
            Self::Justified { layout, .. } => (layout.total_height().ceil() as u32, 1),
        }
    }

    /// Whether `other` lays items out identically (same mode, columns/row height or packing
    /// key). A change means the pixel offset no longer points at the same item.
    pub fn same_layout(&self, other: &Self) -> bool {
        if self.heading_h() != other.heading_h() {
            return false;
        }
        self.same_packing(other)
    }

    pub fn same_packing(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Uniform {
                    columns: a_columns,
                    row_h: a_row,
                    ..
                },
                Self::Uniform {
                    columns: b_columns,
                    row_h: b_row,
                    ..
                },
            ) => a_columns == b_columns && a_row.to_bits() == b_row.to_bits(),
            (Self::Justified { layout: a, .. }, Self::Justified { layout: b, .. }) => {
                a.key == b.key
            }
            _ => false,
        }
    }

    /// The first item of the row under pixel offset `scroll`.
    pub fn item_at_scroll(&self, scroll: f64) -> usize {
        let scroll = self.body_scroll(scroll);
        match self {
            Self::Uniform { columns, row_h, .. } => {
                let row = (scroll.max(0.0) / f64::from(row_h.max(1.0))).floor() as usize;
                row.saturating_mul((*columns).max(1) as usize)
            }
            Self::Justified { layout, .. } => layout
                .starts
                .get(layout.row_of_scroll(scroll))
                .map_or(0, |&start| start as usize),
        }
    }

    /// Vertical `(top, bottom)` of the row holding item `index`.
    pub fn item_span(&self, index: usize) -> (f64, f64) {
        let (top, bottom) = match self {
            Self::Uniform { columns, row_h, .. } => {
                let row = index / (*columns).max(1) as usize;
                let top = row as f64 * f64::from(*row_h);
                (top, top + f64::from(*row_h))
            }
            Self::Justified { layout, .. } => layout.item_span(index),
        };
        let lead = f64::from(self.heading_h());
        (top + lead, bottom + lead)
    }

    /// The scroll offset that brings `index` into view from `current`, moving as little as
    /// possible (`None` when it is already fully visible).
    pub fn scroll_to_reveal(&self, index: usize, current: f64, pad: f64) -> Option<f64> {
        let (top, bottom) = self.item_span(index);
        let viewport = f64::from(self.viewport_h());
        // Revealing the first row must also reveal the heading's controls.
        // Keep downward reveals at the bottom of short, barely overflowing lists.
        let heading = f64::from(self.heading_h());
        if top == heading && heading > 0.0 && current > 0.0 && bottom <= viewport {
            return Some(0.0);
        }
        let target = if top < current {
            if top - pad < heading { 0.0 } else { top - pad }
        } else if bottom > current + viewport {
            bottom - viewport + pad
        } else {
            return None;
        };
        Some(target.clamp(0.0, self.max_scroll()))
    }
}

/// Splits a pixel scroll into `(first_row, sub_row_offset)` for rows `unit` pixels tall.
pub fn split_scroll(px: f64, unit: f32) -> (u32, f32) {
    let unit = f64::from(unit.max(1.0));
    let px = px.max(0.0);
    let row = (px / unit).floor();
    (row as u32, (px - row * unit) as f32)
}

/// The scrollbar thumb for a canvas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollbarGeometry {
    pub track_h: f32,
    pub thumb_h: f32,
    pub thumb_top: f32,
    pub max_scroll: f64,
}

impl ScrollbarGeometry {
    /// Smallest thumb height, so a 1.5 M-item list still has something to grab.
    pub const MIN_THUMB: f32 = 36.0;

    /// The thumb for `scroll` within `content_h`; `None` when the content fits the viewport.
    pub fn new(content_h: f64, viewport_h: f32, scroll: f64, track_h: f32) -> Option<Self> {
        let viewport = f64::from(viewport_h.max(1.0));
        if !content_h.is_finite() || content_h <= viewport || track_h <= 0.0 {
            return None;
        }
        let max_scroll = content_h - viewport;
        let thumb_h = ((f64::from(track_h) * viewport / content_h) as f32)
            .max(Self::MIN_THUMB.min(track_h))
            .min(track_h);
        let travel = f64::from(track_h - thumb_h);
        let thumb_top = (scroll.clamp(0.0, max_scroll) / max_scroll * travel) as f32;
        Some(Self {
            track_h,
            thumb_h,
            thumb_top,
            max_scroll,
        })
    }

    /// Whether a pointer at track-relative `y` is on the thumb.
    pub fn hits_thumb(&self, y: f32) -> bool {
        y >= self.thumb_top && y <= self.thumb_top + self.thumb_h
    }

    /// The scroll offset for a thumb whose top edge is at `top` (clamped to the track).
    pub fn scroll_for_thumb_top(&self, top: f32) -> f64 {
        let travel = f64::from((self.track_h - self.thumb_h).max(0.0));
        if travel <= 0.0 {
            return 0.0;
        }
        (f64::from(top).clamp(0.0, travel) / travel) * self.max_scroll
    }

    /// The scroll offset while dragging: the pointer at track-relative `y` holds the thumb at
    /// `grab` pixels below its top edge.
    pub fn scroll_for_pointer(&self, y: f32, grab: f32) -> f64 {
        self.scroll_for_thumb_top(y - grab)
    }

    /// The grab offset for a press at `y`: where the thumb was hit, or its centre when the press
    /// landed on the bare track (which also jumps the thumb under the pointer).
    pub fn grab_for_press(&self, y: f32) -> f32 {
        if self.hits_thumb(y) {
            y - self.thumb_top
        } else {
            self.thumb_h * 0.5
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_of(n: usize, dims: impl Fn(usize) -> (u16, u16)) -> QuerySnapshot {
        QuerySnapshot::new((0..n as u32).collect(), (0..n).map(dims).collect())
    }

    const PARAMS: JustifiedParams = JustifiedParams {
        gap: 0.0,
        row_gap: 4.0,
        min_aspect: 0.45,
        max_aspect: 2.4,
    };

    fn key(epoch: u64, w: f32, target: f32, caption: f32) -> LayoutKey {
        LayoutKey::new(epoch, w, target, caption)
    }

    #[test]
    fn width_buckets_group_nearby_widths() {
        assert_eq!(width_bucket(800.0), 100);
        assert_eq!(width_bucket(803.9), 100);
        assert_eq!(width_bucket(807.9), 100);
        assert_eq!(width_bucket(808.0), 101);
        assert_eq!(width_bucket(0.0), 1);
        assert_eq!(width_bucket(f32::NAN), 1);
        assert_eq!(key(1, 801.0, 100.0, 0.0).packed_width(), 800.0);
    }

    #[test]
    fn layout_is_cached_by_epoch_width_bucket_target_and_caption() {
        let snap = snapshot_of(500, |_| (100, 100));
        let mut cache = LayoutCache::default();
        let k = key(snap.epoch, 800.0, 100.0, 0.0);
        let a = cache.get_or_build(&snap, k, &PARAMS);
        let b = cache.get_or_build(&snap, k, &PARAMS);
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(cache.builds, 1);
        // Same bucket: a 3 px resize is a cache hit.
        cache.get_or_build(&snap, key(snap.epoch, 803.0, 100.0, 0.0), &PARAMS);
        assert_eq!(cache.builds, 1);
        // Each key component invalidates.
        cache.get_or_build(&snap, key(snap.epoch, 900.0, 100.0, 0.0), &PARAMS);
        assert_eq!(cache.builds, 2);
        cache.get_or_build(&snap, key(snap.epoch, 900.0, 120.0, 0.0), &PARAMS);
        assert_eq!(cache.builds, 3);
        cache.get_or_build(&snap, key(snap.epoch, 900.0, 120.0, 30.0), &PARAMS);
        assert_eq!(cache.builds, 4);
        let other = snapshot_of(500, |_| (100, 100));
        cache.get_or_build(&other, key(other.epoch, 900.0, 120.0, 30.0), &PARAMS);
        assert_eq!(cache.builds, 5, "a new snapshot epoch repacks");
    }

    #[test]
    fn offsets_stay_exact_at_two_hundred_thousand_rows() {
        // Square items, 800 px wide, no gaps, 100 px target: exactly 8 per row, 100 px tall.
        // A 3 px row gap makes the pitch 103, so the total is odd and above 2^24 (not an f32).
        let params = JustifiedParams {
            row_gap: 3.0,
            ..PARAMS
        };
        let rows = 249_999usize;
        let snap = snapshot_of(rows * 8, |_| (50, 50));
        let layout = JustifiedLayout::build(&snap, key(snap.epoch, 800.0, 100.0, 0.0), &params);
        assert_eq!(layout.rows(), rows);
        let pitch = 103.0_f64;
        assert_eq!(layout.total_height(), rows as f64 * pitch);
        assert_eq!(layout.tops[rows - 1], (rows - 1) as f64 * pitch);
        // The point of f64: this total is not representable as an f32.
        let total = layout.total_height();
        assert_eq!(total, 25_749_897.0);
        assert_ne!(
            f64::from(total as f32),
            total,
            "f32 would have lost a pixel"
        );
        assert_eq!(layout.row_of(rows * 8 - 1), rows - 1);
        assert_eq!(layout.item_span(0), (0.0, pitch));
        let last = layout.item_span(rows * 8 - 1);
        assert_eq!(last.1, total);
    }

    #[test]
    fn packing_needs_only_aspect_ratios() {
        // Landscape and portrait mix; no ItemSummary anywhere.
        let snap = snapshot_of(60, |i| if i % 2 == 0 { (200, 100) } else { (100, 200) });
        let layout = JustifiedLayout::build(&snap, key(snap.epoch, 800.0, 120.0, 20.0), &PARAMS);
        assert!(layout.rows() > 3);
        assert_eq!(layout.starts[0], 0);
        assert!(layout.starts.windows(2).all(|w| w[0] < w[1]));
        // Every closed row spans exactly the real content width after fitting.
        for row in 0..layout.rows() - 1 {
            let widths = layout.row_widths(&snap, row, 803.0);
            let total: f32 = widths.iter().sum();
            assert!((total - 803.0).abs() < 0.05, "row {row} spans {total}");
        }
        // Rows pitch = height + caption + row gap.
        let h0 = f64::from(layout.heights[0]);
        assert!((layout.tops[1] - (h0 + 20.0 + 4.0)).abs() < 1e-9);
    }

    #[test]
    fn unfinished_last_row_keeps_target_height_and_is_not_stretched() {
        let snap = snapshot_of(11, |_| (100, 100));
        let layout = JustifiedLayout::build(&snap, key(snap.epoch, 800.0, 100.0, 0.0), &PARAMS);
        assert_eq!(layout.rows(), 2);
        assert!(!layout.last_closed);
        assert_eq!(layout.heights[1], 100.0);
        let widths = layout.row_widths(&snap, 1, 900.0);
        assert_eq!(widths.len(), 3);
        assert!(widths.iter().all(|w| (*w - 100.0).abs() < 1e-3));
    }

    #[test]
    fn visible_rows_binary_search_with_overscan() {
        let snap = snapshot_of(8 * 1_000, |_| (50, 50));
        let layout = JustifiedLayout::build(&snap, key(snap.epoch, 800.0, 100.0, 0.0), &PARAMS);
        // Row pitch 104: scroll 5,200 px is exactly the top of row 50.
        let (first, end, offset) = layout.visible_rows(5_200.0, 520.0, 0);
        assert_eq!((first, offset), (50, 0.0));
        assert_eq!(end, 55);
        let (first, _, offset) = layout.visible_rows(5_230.0, 520.0, 2);
        assert_eq!(first, 48);
        assert!((offset - (5_230.0 - 48.0 * 104.0)).abs() < 1e-9);
        assert_eq!(layout.visible_rows(0.0, 100.0, 0).0, 0);
        let (first, end, _) = layout.visible_rows(1.0e12, 100.0, 0);
        assert_eq!(
            (first, end),
            (999, 1_000),
            "scrolling past the end clamps to the last row"
        );
        let empty = JustifiedLayout::build(
            &snapshot_of(0, |_| (1, 1)),
            key(1, 800.0, 100.0, 0.0),
            &PARAMS,
        );
        assert_eq!(empty.visible_rows(0.0, 100.0, 2), (0, 0, 0.0));
    }

    #[test]
    fn scroll_to_reveal_moves_the_minimum_distance() {
        let geom = ScrollGeom::Uniform {
            heading_h: 0.0,
            columns: 4,
            row_h: 100.0,
            items: 4_000,
            viewport_h: 500.0,
        };
        assert_eq!(geom.content_h(), 100_000.0);
        // Item 0..19 occupy rows 0..4: visible from scroll 0.
        assert_eq!(geom.scroll_to_reveal(19, 0.0, 0.0), None);
        // Item 20 is row 5 (top 500, bottom 600): scroll down just enough.
        assert_eq!(geom.scroll_to_reveal(20, 0.0, 0.0), Some(100.0));
        // Scrolled far below: an earlier item scrolls up to its own top.
        assert_eq!(geom.scroll_to_reveal(8, 1_000.0, 0.0), Some(200.0));
        assert_eq!(geom.scroll_to_reveal(8, 1_000.0, 10.0), Some(190.0));
        // Never past the end.
        assert_eq!(geom.scroll_to_reveal(3_999, 0.0, 50.0), Some(99_500.0));
    }

    #[test]
    fn justified_scroll_geometry_is_pixel_based() {
        let snap = snapshot_of(80, |_| (50, 50));
        let layout = Arc::new(JustifiedLayout::build(
            &snap,
            key(snap.epoch, 800.0, 100.0, 0.0),
            &PARAMS,
        ));
        let geom = ScrollGeom::Justified {
            heading_h: 0.0,
            layout,
            viewport_h: 208.0,
        };
        assert_eq!(geom.unit_height(), 1.0);
        assert_eq!(geom.viewport_units(), (1_040, 1));
        assert_eq!(geom.item_span(16), (208.0, 312.0));
        assert_eq!(geom.scroll_to_reveal(24, 0.0, 0.0), Some(208.0));
        assert_eq!(split_scroll(1_234.75, 1.0), (1_234, 0.75));
        assert_eq!(split_scroll(250.0, 100.0), (2, 50.0));
        assert_eq!(split_scroll(-5.0, 100.0), (0, 0.0));
    }

    #[test]
    fn scrollbar_thumb_is_proportional_with_a_minimum_height() {
        assert!(ScrollbarGeometry::new(400.0, 500.0, 0.0, 480.0).is_none());
        let bar = ScrollbarGeometry::new(2_000.0, 500.0, 0.0, 500.0).unwrap();
        assert_eq!(
            bar.thumb_h, 125.0,
            "a quarter of the content: a quarter of the track"
        );
        assert_eq!(bar.thumb_top, 0.0);
        let end = ScrollbarGeometry::new(2_000.0, 500.0, 1_500.0, 500.0).unwrap();
        assert_eq!(end.thumb_top, 375.0, "flush with the track bottom");
        // 1.5 M items: the thumb would be a hair; it keeps a clickable minimum.
        let huge = ScrollbarGeometry::new(50_000_000.0, 800.0, 0.0, 800.0).unwrap();
        assert_eq!(huge.thumb_h, ScrollbarGeometry::MIN_THUMB);
    }

    #[test]
    fn dragging_the_thumb_jumps_across_the_whole_list() {
        let content = 50_000_000.0;
        let bar = ScrollbarGeometry::new(content, 800.0, 0.0, 800.0).unwrap();
        let travel = bar.track_h - bar.thumb_h;
        // Grab the thumb at its middle, drag to the middle of the track.
        let grab = bar.grab_for_press(10.0);
        assert_eq!(grab, 10.0);
        let mid = bar.scroll_for_pointer(grab + travel * 0.5, grab);
        assert!((mid - bar.max_scroll * 0.5).abs() < 1.0);
        // Dragging past either end clamps.
        assert_eq!(bar.scroll_for_pointer(-100.0, grab), 0.0);
        assert_eq!(bar.scroll_for_pointer(10_000.0, grab), bar.max_scroll);
        // A press on the bare track centres the thumb under the pointer.
        let off = ScrollbarGeometry::new(content, 800.0, 0.0, 800.0).unwrap();
        assert!(!off.hits_thumb(400.0));
        assert_eq!(off.grab_for_press(400.0), off.thumb_h * 0.5);
        let jumped = off.scroll_for_pointer(400.0, off.grab_for_press(400.0));
        let back = ScrollbarGeometry::new(content, 800.0, jumped, 800.0).unwrap();
        assert!((back.thumb_top + back.thumb_h * 0.5 - 400.0).abs() < 0.5);
    }

    #[test]
    fn pack_rows_rejects_degenerate_input() {
        assert!(pack_rows(0, |_| 1.0, 800.0, 100.0, 4.0).0.is_empty());
        assert!(pack_rows(5, |_| 1.0, 0.0, 100.0, 4.0).0.is_empty());
        assert!(pack_rows(5, |_| 1.0, 800.0, f32::NAN, 4.0).0.is_empty());
    }

    #[test]
    fn the_top_item_survives_a_layout_change() {
        let snap = snapshot_of(8_000, |i| if i % 3 == 0 { (200, 100) } else { (100, 150) });
        let justified = ScrollGeom::Justified {
            heading_h: 0.0,
            layout: Arc::new(JustifiedLayout::build(
                &snap,
                key(snap.epoch, 900.0, 120.0, 20.0),
                &PARAMS,
            )),
            viewport_h: 600.0,
        };
        let grid = ScrollGeom::Uniform {
            heading_h: 0.0,
            columns: 8,
            row_h: 160.0,
            items: 8_000,
            viewport_h: 600.0,
        };
        assert!(!justified.same_layout(&grid));
        assert!(grid.same_layout(&grid.clone()));
        let wider = ScrollGeom::Uniform {
            heading_h: 0.0,
            columns: 9,
            row_h: 160.0,
            items: 8_000,
            viewport_h: 600.0,
        };
        assert!(
            !grid.same_layout(&wider),
            "a zoom change is a layout change"
        );

        // Deep in the justified layout, rebase onto the grid through the top item.
        let deep = justified.max_scroll() * 0.6;
        let top = justified.item_at_scroll(deep);
        let rebased = grid.item_span(top).0;
        let new_top = grid.item_at_scroll(rebased);
        assert!(
            new_top.abs_diff(top) < 8,
            "the same item (within a row) stays at the top: {top} vs {new_top}"
        );
        assert!(rebased > 0.0 && rebased <= grid.max_scroll());
        // And back: grid → justified keeps the item within one justified row.
        let back = justified.item_span(new_top).0;
        let back_top = justified.item_at_scroll(back);
        assert!(back_top.abs_diff(top) < 24, "{back_top} vs {top}");
        assert_eq!(grid.item_at_scroll(0.0), 0);
        assert_eq!(justified.item_at_scroll(0.0), 0);
    }

    // ── Off-thread packing of huge snapshots ────────────────────────────────────────────

    fn big_snapshot(n: usize) -> Arc<QuerySnapshot> {
        Arc::new(snapshot_of(n, |i| {
            (100 + (i % 7) as u16 * 20, 100 + (i % 5) as u16 * 15)
        }))
    }

    /// A waker that counts and signals each call.
    fn counting_waker() -> (rune::Waker, std::sync::mpsc::Receiver<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        let waker: rune::Waker = Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        });
        (waker, rx)
    }

    fn wait_for_pack(cache: &mut LayoutCache, rx: &std::sync::mpsc::Receiver<()>) {
        rx.recv_timeout(std::time::Duration::from_secs(20))
            .expect("the worker finished");
        assert!(cache.install_finished(), "a finished layout was waiting");
    }

    /// Polls `is_packing()` until the worker retired (short timeout) instead of asserting once
    /// right after the wake.
    fn wait_until_idle(cache: &LayoutCache) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while cache.is_packing() {
            assert!(
                std::time::Instant::now() < deadline,
                "the packing worker never went idle"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn a_result_for_a_key_that_is_no_longer_wanted_is_dropped() {
        let (waker, rx) = counting_waker();
        let snap = big_snapshot(60_000);
        let k1 = LayoutKey::new(snap.epoch, 1_000.0, 200.0, 24.0);
        let k2 = LayoutKey::new(snap.epoch, 1_200.0, 200.0, 24.0);
        let mut cache = LayoutCache::default();
        assert!(cache.resolve(&snap, k1, &PARAMS, Some(&waker)).pending);
        // The window moves on to k2 and then comes back to k1. k1 is usually still packing; on a
        // fast worker it may already have been installed, so this resolve can also be a hit.
        assert!(cache.resolve(&snap, k2, &PARAMS, Some(&waker)).pending);
        let _ = cache.resolve(&snap, k1, &PARAMS, Some(&waker));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(20));
            let resolved = cache.resolve(&snap, k1, &PARAMS, Some(&waker));
            if !resolved.pending {
                assert_eq!(resolved.layout.key, k1, "k2 never replaces the wanted k1");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "k1 never landed");
        }
        // Drain while waiting: a stale k2 result counts as packing until it is dropped, and it
        // must never be installed over k1.
        while cache.is_packing() {
            assert!(!cache.install_finished(), "a stale result was installed");
            assert!(
                std::time::Instant::now() < deadline,
                "the worker never went idle"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let after = cache.resolve(&snap, k1, &PARAMS, Some(&waker));
        assert!(!after.pending);
        assert_eq!(after.layout.key, k1);
    }

    #[test]
    fn small_snapshots_pack_inline_even_with_a_waker() {
        let (waker, rx) = counting_waker();
        let snap = big_snapshot(ASYNC_PACK_MIN_ITEMS);
        let key = LayoutKey::new(snap.epoch, 1_000.0, 200.0, 24.0);
        let mut cache = LayoutCache::default();
        let resolved = cache.resolve(&snap, key, &PARAMS, Some(&waker));
        assert!(!resolved.pending, "<= 4096 items: zero frames of latency");
        assert_eq!((cache.builds, cache.async_builds), (1, 0));
        assert!(rx.try_recv().is_err(), "no worker was started");
        assert!(!cache.is_packing());
        assert_eq!(resolved.layout.item_count, ASYNC_PACK_MIN_ITEMS);
    }

    #[test]
    fn no_waker_means_inline_packing_for_any_size() {
        let snap = big_snapshot(ASYNC_PACK_MIN_ITEMS + 1_000);
        let key = LayoutKey::new(snap.epoch, 1_000.0, 200.0, 24.0);
        let mut cache = LayoutCache::default();
        let resolved = cache.resolve(&snap, key, &PARAMS, None);
        assert!(!resolved.pending);
        assert_eq!(
            (cache.builds, cache.async_builds),
            (1, 0),
            "headless runs stay deterministic"
        );
    }

    #[test]
    fn a_huge_snapshot_packs_off_thread_and_the_exact_layout_matches_the_inline_one() {
        let (waker, rx) = counting_waker();
        let snap = big_snapshot(30_000);
        let key = LayoutKey::new(snap.epoch, 1_000.0, 200.0, 24.0);
        let mut cache = LayoutCache::default();

        let first = cache.resolve(&snap, key, &PARAMS, Some(&waker));
        assert!(
            first.pending,
            "the exact packing is not ready on the first frame"
        );
        assert_eq!(cache.builds, 0, "nothing was packed on the calling thread");
        assert!(
            first.layout.item_count < snap.len(),
            "a prefix stand-in, not the full list"
        );
        assert_eq!(first.layout.key, key);
        // Asking again queues nothing new: while the pack still runs it returns the same cached
        // stand-in; if the (fast) pack already finished and was installed, the exact layout.
        let again = cache.resolve(&snap, key, &PARAMS, Some(&waker));
        if again.pending {
            assert!(
                Arc::ptr_eq(&first.layout, &again.layout),
                "the prefix is cached per key"
            );
            wait_for_pack(&mut cache, &rx);
        } else {
            assert_eq!(again.layout.item_count, 30_000, "the finished exact layout");
        }
        let exact = cache.resolve(&snap, key, &PARAMS, Some(&waker));
        assert!(!exact.pending);
        assert_eq!((cache.builds, cache.async_builds), (1, 1));
        assert_eq!(exact.layout.item_count, 30_000);
        let inline = JustifiedLayout::build(&snap, key, &PARAMS);
        assert_eq!(exact.layout.starts, inline.starts);
        assert_eq!(exact.layout.heights, inline.heights);
        assert_eq!(exact.layout.tops, inline.tops);
        wait_until_idle(&cache);
        // Frames after that are plain cache hits.
        cache.resolve(&snap, key, &PARAMS, Some(&waker));
        assert_eq!(cache.builds, 1);
    }

    #[test]
    fn the_previous_layout_is_the_stand_in_while_the_next_one_packs() {
        let (waker, rx) = counting_waker();
        let old = big_snapshot(20_000);
        let old_key = LayoutKey::new(old.epoch, 1_000.0, 200.0, 24.0);
        let mut cache = LayoutCache::default();
        cache.resolve(&old, old_key, &PARAMS, Some(&waker));
        wait_for_pack(&mut cache, &rx);

        // A trash makes a new snapshot (new epoch): the user's scroll position must survive.
        let next = big_snapshot(19_999);
        let next_key = LayoutKey::new(next.epoch, 1_000.0, 200.0, 24.0);
        let resolved = cache.resolve(&next, next_key, &PARAMS, Some(&waker));
        assert!(resolved.pending);
        assert_eq!(
            resolved.layout.key, old_key,
            "the previous layout keeps drawing"
        );
        assert_eq!(resolved.layout.item_count, 20_000);
        wait_for_pack(&mut cache, &rx);
        let exact = cache.resolve(&next, next_key, &PARAMS, Some(&waker));
        assert!(!exact.pending);
        assert_eq!(exact.layout.key, next_key);
        assert_eq!(exact.layout.item_count, 19_999);
    }

    #[test]
    fn requests_made_while_the_worker_is_busy_collapse_into_the_latest() {
        let (waker, rx) = counting_waker();
        let snap = big_snapshot(60_000);
        let mut cache = LayoutCache::default();
        // A window drag: a new width bucket every frame.
        let keys: Vec<LayoutKey> = (0..40)
            .map(|i| LayoutKey::new(snap.epoch, 800.0 + 8.0 * f32::from(i as u8), 200.0, 24.0))
            .collect();
        for key in &keys {
            assert!(cache.resolve(&snap, *key, &PARAMS, Some(&waker)).pending);
        }
        let latest = *keys.last().unwrap();
        // Drain until the newest key lands.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(50));
            cache.install_finished();
            let resolved = cache.resolve(&snap, latest, &PARAMS, Some(&waker));
            if !resolved.pending {
                assert_eq!(resolved.layout.key, latest);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the latest key never landed"
            );
        }
        assert!(
            cache.async_builds < keys.len() as u64,
            "40 requests were debounced into {} packings",
            cache.async_builds
        );
        assert!(!cache.is_packing() || cache.async_builds >= 1);
    }

    #[test]
    fn empty_justified_layout_item_span_and_row_widths_never_panic() {
        let empty = QuerySnapshot::empty();
        let key = LayoutKey::new(empty.epoch, 800.0, 200.0, 24.0);
        let layout = JustifiedLayout::build(&empty, key, &PARAMS);
        assert_eq!(layout.rows(), 0);
        assert_eq!(layout.item_span(0), (0.0, 0.0));
        assert!(layout.row_widths(&empty, 0, 800.0).is_empty());
    }

    #[test]
    fn the_speed_arrangement_snaps_aspect_ratios_and_gets_its_own_cache_key() {
        assert_eq!(snap_aspect(1.02), 1.0);
        assert_eq!(snap_aspect(1.7), 1.778);
        assert_eq!(snap_aspect(0.3), 0.5);
        assert_eq!(snap_aspect(9.0), 2.0);
        let quality = LayoutKey::new(1, 1_000.0, 200.0, 24.0);
        assert_ne!(quality, quality.with_speed(true));
        // 1.70 and 1.75 are different widths in Quality and the same width in Speed.
        let snap = snapshot_of(40, |i| {
            if i % 2 == 0 {
                (1_700, 1_000)
            } else {
                (1_750, 1_000)
            }
        });
        let params = JustifiedParams {
            gap: 4.0,
            row_gap: 4.0,
            min_aspect: 0.45,
            max_aspect: 2.4,
        };
        let exact = JustifiedLayout::build(&snap, quality, &params).row_widths(&snap, 0, 1_000.0);
        let speed = JustifiedLayout::build(&snap, quality.with_speed(true), &params)
            .row_widths(&snap, 0, 1_000.0);
        assert!(
            (exact[0] - exact[1]).abs() > 1e-3,
            "Quality keeps each ratio: {exact:?}"
        );
        assert!(
            (speed[0] - speed[1]).abs() < 1e-3,
            "Speed snaps both to one step: {speed:?}"
        );
    }
}
