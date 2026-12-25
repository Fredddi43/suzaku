//! Synthetic multi-million-item scale benchmark for `phoenix-index` (W4-01).
//!
//! Custom `harness = false` binary so the crate needs no benchmark framework: argument
//! parsing, the deterministic data generator, percentile math and the invariant checks use
//! only `std` (plus `roaring`, already a dependency of this crate, to derive the exact
//! expected result sets from the inverted indexes).
//!
//! ```text
//! cargo bench -p phoenix-index --bench scale_2m -- --items 2000000 --iterations 20
//! ```
//!
//! The run reports the bulk-build duration, the estimated index heap, and p50/p99 latency for
//! five representative query shapes:
//!
//! 1. single folder + `CreatedAt Desc`
//! 2. recursive folder + `Rating Desc`
//! 3. tag `AllOf` + `SizeBytes Desc`
//! 4. normalized extension + OKLab colour bin + `Name Asc`
//! 5. `SortKey::Random(42)`
//!
//! Every result is checked for exact membership (against the inverted-index oracle) and exact
//! ordering (against the documented comparator, including its `ItemId` tie-break). Any failure
//! exits non-zero.

use std::cmp::Ordering;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use phoenix_core::{
    ColorSwatch, ContentRating, EagleId, Filter, Folder, FolderId, Item, ItemId, MediaKind,
    Provenance, Query, SortDir, SortKey, TagAssignment, TagId, TagPredicate, normalize_ext,
};
use phoenix_index::LibraryIndex;
use roaring::RoaringBitmap;

// ---------------------------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------------------------

const DEFAULT_ITEMS: u32 = 200_000;
const DEFAULT_ITERATIONS: u32 = 20;

/// Index-RAM target from the architecture plan (D3/D4: ~160–240 MB at 2M items).
const HEAP_TARGET_BYTES: usize = 250 * 1024 * 1024;
/// Filter + sort interaction budget from the architecture plan.
const FILTER_TARGET_MS: f64 = 15.0;

const USAGE: &str = "\
Phoenix index scale benchmark (custom harness, no extra dependencies)

Usage:
  cargo bench -p phoenix-index --bench scale_2m -- [options]

Options:
  --items <N>        Number of synthetic items to index (default: 200000, supports 2000000)
  --iterations <K>   Timed runs per query shape (default: 20)
  -h, --help         Print this help

The process exits non-zero when a query result violates its exact membership or ordering
invariants, or when an argument is invalid.";

#[derive(Debug, Clone, Copy)]
struct Config {
    items: u32,
    iterations: u32,
}

fn main() -> ExitCode {
    let config = match parse_config(std::env::args().skip(1)) {
        Ok(Some(config)) => config,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(error) = run(config) {
        eprintln!("scale_2m: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn parse_config(arguments: impl Iterator<Item = String>) -> Result<Option<Config>, String> {
    let mut arguments = arguments;
    let mut config = Config {
        items: DEFAULT_ITEMS,
        iterations: DEFAULT_ITERATIONS,
    };
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--help" | "-h" => return Ok(None),
            // `cargo bench` appends this to the target's own arguments; it selects the target
            // and carries no meaning for a custom harness.
            "--bench" => {}
            "--items" => {
                let value = arguments
                    .next()
                    .ok_or_else(|| "--items requires a value".to_owned())?;
                config.items = parse_count("--items", &value)?;
            }
            "--iterations" => {
                let value = arguments
                    .next()
                    .ok_or_else(|| "--iterations requires a value".to_owned())?;
                config.iterations = parse_count("--iterations", &value)?;
            }
            other => {
                if let Some(value) = other.strip_prefix("--items=") {
                    config.items = parse_count("--items", value)?;
                } else if let Some(value) = other.strip_prefix("--iterations=") {
                    config.iterations = parse_count("--iterations", value)?;
                } else {
                    return Err(format!("unrecognized argument {other:?}\n\n{USAGE}"));
                }
            }
        }
    }
    Ok(Some(config))
}

fn parse_count(flag: &str, value: &str) -> Result<u32, String> {
    match value.parse::<u32>() {
        Ok(0) => Err(format!("{flag} must be at least 1")),
        Ok(count) => Ok(count),
        Err(_) => Err(format!("{flag} expects a positive integer, got {value:?}")),
    }
}

// ---------------------------------------------------------------------------------------------
// Benchmark driver
// ---------------------------------------------------------------------------------------------

fn run(config: Config) -> Result<(), String> {
    println!("Phoenix index scale benchmark (deterministic synthetic library)");
    println!(
        "items: {} | iterations: {}",
        config.items, config.iterations
    );
    println!();

    let tree = FolderTree::synthetic();
    let started = Instant::now();
    let items = synthesize_items(config.items, &tree);
    let synthesis_s = started.elapsed().as_secs_f64();

    let started = Instant::now();
    let index = LibraryIndex::build_from_items(&items, &tree.folders);
    let build_ms = elapsed_ms(started.elapsed());

    let indexed = index.columns.len();
    if indexed != config.items as usize {
        return Err(format!("indexed {indexed} rows, expected {}", config.items));
    }
    let active = index.bitmaps.all_active.len();
    let trashed = index.bitmaps.trashed.len();
    if active + trashed != u64::from(config.items) {
        return Err(format!(
            "{active} active + {trashed} trashed bitmap entries do not add up to {}",
            config.items
        ));
    }

    let heap_bytes = index.estimated_heap_bytes();
    let heap_mib = heap_bytes as f64 / (1024.0 * 1024.0);
    println!(
        "folders: {} | active: {active} | trashed: {trashed}",
        tree.folders.len()
    );
    println!("synthesis: {synthesis_s:.2} s");
    println!("index build: {build_ms:.1} ms");
    println!("index heap: {heap_mib:.1} MiB ({heap_bytes} bytes)");

    // Queries only need the index; release the multi-gigabyte `Item` slice before timing.
    drop(items);

    let cases = query_cases(&index, &tree)?;

    println!();
    println!(
        "{:<40} {:>9} {:>9} {:>9} {:>9}",
        "query shape", "matched", "p50 ms", "p99 ms", "min ms"
    );
    println!("{}", "-".repeat(80));

    let mut worst_query_p99 = 0.0f64;
    let mut shuffle_p99 = 0.0f64;

    for case in &cases {
        let mut samples = Vec::with_capacity(config.iterations as usize);
        let mut snapshot = None;
        for _ in 0..config.iterations {
            let started = Instant::now();
            let result = index
                .execute_query(&case.query, None)
                .map_err(|error| format!("{}: {error}", case.label))?;
            samples.push(started.elapsed());
            snapshot = Some(result);
        }
        let snapshot =
            snapshot.ok_or_else(|| format!("{}: no timed runs were recorded", case.label))?;
        samples.sort_unstable();

        let p50 = percentile_ms(&samples, 50);
        let p99 = percentile_ms(&samples, 99);
        let fastest = elapsed_ms(samples[0]);

        verify_case(&index, case, snapshot.as_ids())?;
        if case.repeatable {
            let repeat = index
                .execute_query(&case.query, None)
                .map_err(|error| format!("{}: {error}", case.label))?;
            if repeat.as_ids() != snapshot.as_ids() {
                return Err(format!(
                    "{}: seeded shuffle returned a different order on the second run",
                    case.label
                ));
            }
        }

        println!(
            "{:<40} {:>9} {:>9.3} {:>9.3} {:>9.3}",
            case.label,
            snapshot.total_count(),
            p50,
            p99,
            fastest
        );

        match case.query.sort_key {
            SortKey::Random(_) => shuffle_p99 = p99,
            _ => worst_query_p99 = worst_query_p99.max(p99),
        }
    }

    println!();
    println!(
        "filter + sort p99 target (< {FILTER_TARGET_MS:.0} ms, cases 1-4): {} (worst {worst_query_p99:.3} ms)",
        verdict(worst_query_p99 < FILTER_TARGET_MS)
    );
    println!(
        "index heap target (< 250 MiB): {} ({heap_mib:.1} MiB)",
        verdict(heap_bytes < HEAP_TARGET_BYTES)
    );
    println!("seeded shuffle p99 (informational): {shuffle_p99:.3} ms");
    println!();
    println!("all query invariants hold");
    Ok(())
}

fn verdict(passed: bool) -> &'static str {
    if passed { "PASS" } else { "MISS" }
}

/// Nearest-rank percentile over already-sorted samples.
fn percentile_ms(sorted: &[Duration], percentile: u32) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = (sorted.len() * percentile as usize)
        .div_ceil(100)
        .clamp(1, sorted.len());
    elapsed_ms(sorted[rank - 1])
}

fn elapsed_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

// ---------------------------------------------------------------------------------------------
// Query shapes and invariant checks
// ---------------------------------------------------------------------------------------------

struct Case {
    label: String,
    query: Query,
    /// Exact match set derived from the inverted indexes, not from the query being measured.
    expected: RoaringBitmap,
    /// The seeded shuffle must produce the same order on every run.
    repeatable: bool,
}

fn query_cases(index: &LibraryIndex, tree: &FolderTree) -> Result<Vec<Case>, String> {
    let active = &index.bitmaps.all_active;
    let mut cases = Vec::with_capacity(5);

    // 1. Items filed directly in one leaf folder, newest first.
    let direct = index
        .bitmaps
        .by_folder_direct
        .get(&tree.hero_leaf)
        .cloned()
        .unwrap_or_default();
    cases.push(Case {
        label: format!("single folder {} + created desc", tree.hero_leaf.0),
        query: Query {
            filter: Filter {
                folder_id: Some(tree.hero_leaf),
                ..Filter::default()
            },
            sort_key: SortKey::CreatedAt,
            sort_dir: SortDir::Desc,
        },
        expected: &direct & active,
        repeatable: false,
    });

    // 2. Everything below one root folder, highest star rating first.
    let recursive = index
        .bitmaps
        .by_folder_recursive
        .get(&tree.hero_root)
        .cloned()
        .unwrap_or_default();
    cases.push(Case {
        label: format!("recursive folder {} + rating desc", tree.hero_root.0),
        query: Query {
            filter: Filter {
                folder_id: Some(tree.hero_root),
                include_subfolders: true,
                ..Filter::default()
            },
            sort_key: SortKey::Rating,
            sort_dir: SortDir::Desc,
        },
        expected: &recursive & active,
        repeatable: false,
    });

    // 3. Items carrying both curated tags, largest asset first.
    let first_tag = index
        .bitmaps
        .by_tag
        .get(&TagId(1))
        .cloned()
        .unwrap_or_default();
    let second_tag = index
        .bitmaps
        .by_tag
        .get(&TagId(2))
        .cloned()
        .unwrap_or_default();
    let tagged = &first_tag & &second_tag;
    cases.push(Case {
        label: "tag all-of [1, 2] + size desc".to_owned(),
        query: Query {
            filter: Filter {
                tags: vec![TagPredicate::AllOf(vec![TagId(1), TagId(2)])],
                ..Filter::default()
            },
            sort_key: SortKey::SizeBytes,
            sort_dir: SortDir::Desc,
        },
        expected: &tagged & active,
        repeatable: false,
    });

    // 4. Assets in the highlight colour bin, by name (the filter uses an unnormalized
    //    extension to exercise `normalize_ext` on the query path as well).
    let png = index.bitmaps.by_ext.get("png").cloned().unwrap_or_default();
    let colour_bin = index
        .bitmaps
        .by_oklab_bin
        .get(&COLOUR_QUERY_BIN)
        .cloned()
        .unwrap_or_default();
    let highlighted = &png & &colour_bin;
    cases.push(Case {
        label: format!("ext png + oklab bin {COLOUR_QUERY_BIN} + name asc"),
        query: Query {
            filter: Filter {
                extensions: vec!["PNG".to_owned()],
                oklab_bins: vec![COLOUR_QUERY_BIN],
                ..Filter::default()
            },
            sort_key: SortKey::Name,
            sort_dir: SortDir::Asc,
        },
        expected: &highlighted & active,
        repeatable: false,
    });

    // 5. Seeded shuffle over the whole library.
    cases.push(Case {
        label: "random(42) over library".to_owned(),
        query: Query {
            filter: Filter::default(),
            sort_key: SortKey::Random(42),
            sort_dir: SortDir::Asc,
        },
        expected: active.clone(),
        repeatable: true,
    });

    for case in &cases {
        if case.expected.is_empty() {
            return Err(format!(
                "{}: the synthetic library produced an empty result set",
                case.label
            ));
        }
    }
    Ok(cases)
}

fn verify_case(index: &LibraryIndex, case: &Case, ids: &[u32]) -> Result<(), String> {
    if let Some(&outlier) = ids.iter().find(|&&id| id as usize >= index.columns.len()) {
        return Err(format!(
            "{}: returned id {outlier} outside the {} row column store",
            case.label,
            index.columns.len()
        ));
    }
    if ids.len() != case.expected.len() as usize {
        return Err(format!(
            "{}: returned {} items, expected {}",
            case.label,
            ids.len(),
            case.expected.len()
        ));
    }

    let mut actual = ids.to_vec();
    actual.sort_unstable();
    let expected: Vec<u32> = case.expected.iter().collect();
    if actual != expected {
        return Err(format!(
            "{}: returned id set does not match the inverted-index oracle",
            case.label
        ));
    }

    if let Some(pair) = ids
        .windows(2)
        .find(|pair| native_cmp(index, case.query.sort_key, pair[0], pair[1]) == Ordering::Greater)
    {
        return Err(format!(
            "{}: ids {} and {} are out of order",
            case.label, pair[0], pair[1]
        ));
    }
    Ok(())
}

/// Comparator of the *native* (unreversed) permutation, mirroring the documented contract:
/// descending value with ascending `ItemId` on ties for the value keys, ascending normalized
/// name with ascending `ItemId` on ties for `Name`, and the seeded hash for `Random`.
///
/// Every measured shape asks for its native direction, so a correct result is non-decreasing
/// under this comparator without any extra reversal pass.
fn native_cmp(index: &LibraryIndex, key: SortKey, a: u32, b: u32) -> Ordering {
    let columns = &index.columns;
    let (left, right) = (a as usize, b as usize);
    let order = match key {
        SortKey::CreatedAt => columns
            .created_at_ms
            .get(right)
            .cmp(&columns.created_at_ms.get(left)),
        SortKey::ModifiedAt => columns
            .modified_at_ms
            .get(right)
            .cmp(&columns.modified_at_ms.get(left)),
        SortKey::SizeBytes => columns
            .size_bytes
            .get(right)
            .cmp(&columns.size_bytes.get(left)),
        SortKey::Rating => columns.rating.get(right).cmp(&columns.rating.get(left)),
        SortKey::Name => columns
            .name_lower
            .get(left)
            .map(String::as_str)
            .cmp(&columns.name_lower.get(right).map(String::as_str)),
        SortKey::Random(seed) => random_cmp(seed, a, b),
        // Not part of the measured shapes; a stable id order is still a valid total order.
        SortKey::ManualFolderOrder => a.cmp(&b),
    };
    order.then_with(|| a.cmp(&b))
}

#[inline]
fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = value;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[inline]
fn random_cmp(seed: u64, a: u32, b: u32) -> Ordering {
    splitmix64(seed ^ u64::from(a))
        .cmp(&splitmix64(seed ^ u64::from(b)))
        .then_with(|| a.cmp(&b))
}

// ---------------------------------------------------------------------------------------------
// Deterministic synthesis
// ---------------------------------------------------------------------------------------------

/// Fixed reference instant so every run produces identical timestamps.
const SYNTHETIC_NOW_MS: i64 = 1_785_000_000_000;
const THREE_YEARS_MS: u64 = 3 * 365 * 86_400_000;
const NINETY_DAYS_MS: u64 = 90 * 86_400_000;

/// OKLab bin pinned onto every 13th item (which is always a PNG) so the colour query shape
/// always has members.
const COLOUR_QUERY_BIN: u8 = 7;

const RESOLUTIONS: [(u32, u32); 8] = [
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
    (1080, 1350),
    (2048, 2048),
    (1200, 1600),
    (3024, 4032),
    (1366, 768),
];

const NAME_WORDS: [&str; 12] = [
    "cover", "hero", "shot", "portrait", "texture", "logo", "keyart", "banner", "study", "frame",
    "grid", "mockup",
];

/// (extension, relative weight). Mirrors a photo/video-heavy Eagle library.
const EXTENSIONS: [(&str, u64); 10] = [
    ("png", 24),
    ("jpg", 26),
    ("jpeg", 8),
    ("webp", 10),
    ("gif", 8),
    ("mp4", 10),
    ("mov", 5),
    ("avif", 4),
    ("tiff", 3),
    ("svg", 2),
];

// One seed per synthetic field; the value of a field is a pure function of (seed, item id), so
// the library is reproducible at any size and independent of iteration order.
const SEED_FOLDER: u64 = 0x01;
const SEED_FOLDER_SLOT: u64 = 0x02;
const SEED_FOLDER_EXTRA: u64 = 0x03;
const SEED_EXTENSION: u64 = 0x04;
const SEED_RESOLUTION: u64 = 0x05;
const SEED_CREATED: u64 = 0x06;
const SEED_MODIFIED: u64 = 0x07;
const SEED_RATING: u64 = 0x08;
const SEED_CONTENT_RATING: u64 = 0x09;
const SEED_FAVOURITE: u64 = 0x0A;
const SEED_SEEN: u64 = 0x0B;
const SEED_SIZE: u64 = 0x0C;
const SEED_DURATION: u64 = 0x0D;
const SEED_TAG_THEME: u64 = 0x0E;
const SEED_TAG_MEDIUM: u64 = 0x0F;
const SEED_PALETTE: u64 = 0x10;
const SEED_PALETTE_RATIO: u64 = 0x11;
const SEED_PALETTE_ACCENT: u64 = 0x12;
const SEED_RGB: u64 = 0x13;
const SEED_RGB_ACCENT: u64 = 0x14;
const SEED_NAME: u64 = 0x15;
const SEED_EAGLE_ID: u64 = 0x16;

/// Salted per-field hash: `id * golden ratio` spreads consecutive ids across the splitmix
/// finalizer so neighbouring items do not share folders, tags, or colours.
#[inline]
fn field(seed: u64, id: u32) -> u64 {
    let mut z = seed ^ u64::from(id).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

struct FolderTree {
    folders: Vec<Folder>,
    roots: Vec<FolderId>,
    children: Vec<FolderId>,
    leaves: Vec<FolderId>,
    /// Root and leaf used by the folder query shapes; synthesis guarantees they have members.
    hero_root: FolderId,
    hero_leaf: FolderId,
}

impl FolderTree {
    /// Four roots, five child folders each, five leaf folders each: 124 folders, three levels
    /// deep, which is a realistic Eagle hierarchy for a 2M-item library.
    fn synthetic() -> Self {
        const ROOTS: [&str; 4] = ["Inbox", "Client Work", "Motion", "Archive"];
        const CHILDREN: [&str; 5] = [
            "Branding",
            "Photography",
            "Screenshots",
            "Reference",
            "Deliverables",
        ];
        const LEAVES: [&str; 5] = ["Exports", "Raw", "Edits", "Moodboards", "Approved"];

        let mut folders =
            Vec::with_capacity(ROOTS.len() * (1 + CHILDREN.len() * (1 + LEAVES.len())));
        let mut roots = Vec::with_capacity(ROOTS.len());
        let mut children = Vec::with_capacity(ROOTS.len() * CHILDREN.len());
        let mut leaves = Vec::with_capacity(ROOTS.len() * CHILDREN.len() * LEAVES.len());
        let mut next_id = 1u32;

        for root_name in ROOTS {
            let root_id = FolderId(next_id);
            next_id += 1;
            folders.push(synthetic_folder(root_id, None, root_name));
            roots.push(root_id);

            for child_name in CHILDREN {
                let child_id = FolderId(next_id);
                next_id += 1;
                folders.push(synthetic_folder(child_id, Some(root_id), child_name));
                children.push(child_id);

                for leaf_name in LEAVES {
                    let leaf_id = FolderId(next_id);
                    next_id += 1;
                    folders.push(synthetic_folder(leaf_id, Some(child_id), leaf_name));
                    leaves.push(leaf_id);
                }
            }
        }

        let hero_root = roots[0];
        let hero_leaf = leaves[0];
        Self {
            folders,
            roots,
            children,
            leaves,
            hero_root,
            hero_leaf,
        }
    }
}

fn synthetic_folder(id: FolderId, parent: Option<FolderId>, name: &str) -> Folder {
    Folder {
        id,
        eagle_id: None,
        parent_id: parent,
        name: name.to_owned(),
        description: None,
        tags: Vec::new(),
        modified_at_ms: SYNTHETIC_NOW_MS - i64::from(id.0) * 60_000,
        sort_order: id.0 as i32,
        cover_item_id: None,
        pinned: false,
        unseen_count: 0,
        item_count: 0,
        eagle_extra_json: None,
    }
}

fn synthesize_items(count: u32, tree: &FolderTree) -> Vec<Item> {
    (0..count).map(|id| synthesize_item(id, tree)).collect()
}

fn synthesize_item(id: u32, tree: &FolderTree) -> Item {
    let ext = extension_for(id);
    let kind = kind_for(&ext);
    let (width, height) =
        RESOLUTIONS[(field(SEED_RESOLUTION, id) % RESOLUTIONS.len() as u64) as usize];
    let created_at_ms = SYNTHETIC_NOW_MS - (field(SEED_CREATED, id) % THREE_YEARS_MS) as i64;

    Item {
        id: ItemId(id),
        eagle_id: EagleId(format!(
            "E{:012X}",
            field(SEED_EAGLE_ID, id) & 0x0000_FFFF_FFFF_FFFF
        )),
        name: format!(
            "{} {:06}",
            NAME_WORDS[(field(SEED_NAME, id) % NAME_WORDS.len() as u64) as usize],
            id
        ),
        ext,
        kind,
        size_bytes: size_for(id, kind),
        width,
        height,
        duration_ms: (kind == MediaKind::Video).then(|| 1_000 + field(SEED_DURATION, id) % 900_000),
        created_at_ms,
        modified_at_ms: (created_at_ms + (field(SEED_MODIFIED, id) % NINETY_DAYS_MS) as i64)
            .min(SYNTHETIC_NOW_MS),
        rating: rating_for(id),
        content_rating: content_rating_for(id),
        favourite: field(SEED_FAVOURITE, id).is_multiple_of(101),
        seen: !field(SEED_SEEN, id).is_multiple_of(5),
        trashed_at_ms: id.is_multiple_of(997).then_some(SYNTHETIC_NOW_MS - 60_000),
        url: None,
        annotation: None,
        blake3_hash: None,
        phash: None,
        thumbhash: None,
        folders: folders_for(id, tree),
        tags: tags_for(id),
        palettes: palettes_for(id),
        eagle_extra_json: None,
    }
}

fn folders_for(id: u32, tree: &FolderTree) -> Vec<FolderId> {
    // Every 131st item lands in the hero leaf so both folder query shapes always have members.
    let primary = if id.is_multiple_of(131) {
        Some(tree.hero_leaf)
    } else {
        let bucket = field(SEED_FOLDER, id) % 100;
        let slot = field(SEED_FOLDER_SLOT, id);
        match bucket {
            0..=61 => Some(tree.leaves[slot as usize % tree.leaves.len()]),
            62..=79 => Some(tree.children[slot as usize % tree.children.len()]),
            80..=89 => Some(tree.roots[slot as usize % tree.roots.len()]),
            // The remaining tenth of the library stays unfiled, like never-triaged imports.
            _ => None,
        }
    };

    let mut folders = Vec::with_capacity(2);
    if let Some(folder) = primary {
        folders.push(folder);
    }
    // About 1 in 17 items is filed in a second set, which is common in Eagle libraries.
    if id.is_multiple_of(17) {
        let extra = tree.leaves[field(SEED_FOLDER_EXTRA, id) as usize % tree.leaves.len()];
        if !folders.contains(&extra) {
            folders.push(extra);
        }
    }
    folders
}

fn extension_for(id: u32) -> String {
    // Mixed case and a leading dot on some rows exercise `normalize_ext` during the build.
    if id.is_multiple_of(13) {
        return ".PNG".to_owned();
    }
    let roll = field(SEED_EXTENSION, id) % 100;
    let mut cumulative = 0;
    for (ext, weight) in EXTENSIONS {
        cumulative += weight;
        if roll < cumulative {
            return if id % 16 == 15 {
                ext.to_ascii_uppercase()
            } else {
                ext.to_owned()
            };
        }
    }
    "png".to_owned()
}

fn kind_for(ext: &str) -> MediaKind {
    match normalize_ext(ext).as_str() {
        "mp4" | "mov" => MediaKind::Video,
        "gif" => MediaKind::AnimatedImage,
        "svg" => MediaKind::Other,
        _ => MediaKind::Image,
    }
}

fn size_for(id: u32, kind: MediaKind) -> u64 {
    let hash = field(SEED_SIZE, id);
    match kind {
        MediaKind::Video => 2_000_000 + hash % 800_000_000,
        MediaKind::Other => 4_096 + hash % 500_000,
        _ => 20_000 + hash % 24_000_000,
    }
}

fn rating_for(id: u32) -> u8 {
    match field(SEED_RATING, id) % 100 {
        0..=39 => 0,
        40..=59 => 1,
        60..=74 => 2,
        75..=86 => 3,
        87..=94 => 4,
        _ => 5,
    }
}

fn content_rating_for(id: u32) -> ContentRating {
    match field(SEED_CONTENT_RATING, id) % 100 {
        0..=79 => ContentRating::Safe,
        80..=89 => ContentRating::Unrated,
        90..=96 => ContentRating::Suggestive,
        _ => ContentRating::Explicit,
    }
}

fn tags_for(id: u32) -> Vec<TagAssignment> {
    let mut chosen: Vec<(u32, bool)> = Vec::with_capacity(3);
    let mut push = |tag: u32, suggested: bool| {
        if !chosen.iter().any(|(existing, _)| *existing == tag) {
            chosen.push((tag, suggested));
        }
    };

    // Curated items carry both tag 1 and tag 2, guaranteeing a non-empty `AllOf` query.
    if id.is_multiple_of(97) {
        push(1, false);
        push(2, false);
    }
    let theme = field(SEED_TAG_THEME, id);
    if theme % 100 < 70 {
        push(1 + (theme >> 8) as u32 % 12, false);
    }
    let medium = field(SEED_TAG_MEDIUM, id);
    if medium % 100 < 35 {
        push(13 + (medium >> 8) as u32 % 12, false);
    }
    // Plus a sparse suggested tag, as produced by the local tagger.
    if id.is_multiple_of(23) {
        push(25, true);
    }

    chosen
        .into_iter()
        .map(|(tag, suggested)| TagAssignment {
            tag_id: TagId(tag),
            suggested,
            provenance: Provenance {
                source: if suggested {
                    "ai:wd3-v1".to_owned()
                } else {
                    "eagle-import".to_owned()
                },
                updated_at_ms: SYNTHETIC_NOW_MS - i64::from(id % 10_000),
                confidence_bps: suggested.then_some(8_000 + (id % 2_000) as u16),
            },
        })
        .collect()
}

fn palettes_for(id: u32) -> Vec<ColorSwatch> {
    // The dominant swatch decides the indexed OKLab bin. Every 13th item (always a PNG) is
    // pinned to the highlight bin so the extension + colour query always matches rows.
    let dominant_bin = if id.is_multiple_of(13) {
        COLOUR_QUERY_BIN
    } else {
        (field(SEED_PALETTE, id) % 128) as u8
    };
    let dominant_ratio = 0.55 + (field(SEED_PALETTE_RATIO, id) % 31) as f32 / 100.0;
    let accent_bin = (field(SEED_PALETTE_ACCENT, id) % 128) as u8;

    vec![
        synthetic_swatch(dominant_bin, dominant_ratio, field(SEED_RGB, id)),
        synthetic_swatch(accent_bin, 1.0 - dominant_ratio, field(SEED_RGB_ACCENT, id)),
    ]
}

fn synthetic_swatch(oklab_bin: u8, ratio: f32, hash: u64) -> ColorSwatch {
    ColorSwatch {
        r: hash as u8,
        g: (hash >> 8) as u8,
        b: (hash >> 16) as u8,
        ratio,
        oklab_bin,
    }
}
