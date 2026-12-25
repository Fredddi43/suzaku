import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  buildWallRows,
  captionHeight,
  distributeColumnWidths,
  LIST_ROW_HEIGHT,
  MIN_TILE_BOX,
  resolveColumns,
  rowsHaveExplicitHeights,
  subfolderGridColumns,
} from "../src/ui/gridLayout.ts";
import { DEMO_ITEMS } from "../src/ui/demo.ts";

const readSrc = (rel) => readFileSync(new URL(`../src/ui/${rel}`, import.meta.url), "utf8");

test("resolveColumns respects compact (2..5) & wide (3..8) preferences and guarantees >= 44pt tile boxes", () => {
  assert.equal(resolveColumns(3, 5, "compact", 390), 3);
  assert.equal(resolveColumns(5, 8, "compact", 390), 5);
  assert.equal(resolveColumns(3, 5, "wide", 1024), 5);
  assert.equal(resolveColumns(3, 8, "wide", 1024), 8);
  // Very narrow split pane clamps density so tiles never shrink below 44pt.
  const narrow = resolveColumns(5, 8, "wide", 180);
  assert.ok(narrow <= 3);
  const widths = distributeColumnWidths(narrow, 180, 8, 4);
  assert.ok(widths.every((w) => w >= MIN_TILE_BOX));
});

test("distributeColumnWidths distributes integer remainder across leading cells cleanly", () => {
  const widths390 = distributeColumnWidths(3, 390, 8, 4);
  assert.deepEqual(widths390, [122, 122, 122]);
  assert.equal(widths390.reduce((a, b) => a + b, 0) + 16 + 8, 390);

  const widths430 = distributeColumnWidths(3, 430, 8, 4);
  assert.deepEqual(widths430, [136, 135, 135]);
  assert.equal(widths430.reduce((a, b) => a + b, 0) + 16 + 8, 430);
});

test("all 4 display modes produce positive integer heights at compact and wide densities with captions on and off", () => {
  const sample = DEMO_ITEMS.slice(0, 30);
  for (const mode of ["justified", "uniform", "masonry", "list"]) {
    for (const [cols, width] of [[2, 320], [3, 390], [5, 430], [5, 744], [8, 1366]]) {
      for (const showFilenames of [false, true]) {
        for (const showMetadata of [false, true]) {
          const rows = buildWallRows(sample, {
            mode,
            columns: cols,
            width,
            thumbnailAspect: "square",
            showFilenames,
            showMetadata,
          });
          assert.ok(rows.length > 0, `${mode} ${cols}x${width}`);
          assert.ok(rowsHaveExplicitHeights(rows), `${mode} ${cols}x${width} explicit integer heights`);
          if (mode === "justified") {
            const cap = captionHeight(showFilenames, showMetadata);
            for (const row of rows) {
              assert.ok(row.cellHeight <= 260, "justified height cap 260");
              assert.equal(row.captionHeight, cap);
            }
          }
          if (mode === "masonry") {
            const cap = captionHeight(showFilenames, showMetadata);
            for (const row of rows) {
              for (const col of row.columns) {
                for (const cell of col) {
                  assert.equal(cell.captionHeight, cap);
                  assert.equal(cell.height, cell.thumbHeight + cap);
                  assert.ok(cell.thumbHeight >= MIN_TILE_BOX);
                }
              }
            }
          }
          if (mode === "list") {
            for (const row of rows) assert.equal(row.height, LIST_ROW_HEIGHT);
          }
        }
      }
    }
  }
});

test("subfolderGridColumns follows max(2, floor((C - 16 + 8) / 148))", () => {
  assert.equal(subfolderGridColumns(360), 2);
  assert.equal(subfolderGridColumns(430), 2);
  assert.equal(subfolderGridColumns(560), 3);
  assert.equal(subfolderGridColumns(744), 4);
  assert.equal(subfolderGridColumns(1024), 6);
});

test("desktop-parity FilterStrip, Subfolder Strip, DisplayOptionsSheet and Grid wiring invariants", () => {
  const wallChrome = readSrc("screens/WallChrome.tsx");
  // Desktop order: Color -> Tags -> Shape -> Rating -> Types -> Unseen -> Favorites.
  assert.match(wallChrome, /t\("filter\.color"\)[\s\S]*t\("filter\.tags"\)[\s\S]*shapeChipLabel\(t[\s\S]*ratingChipLabel\(t[\s\S]*typesChipLabel\(t[\s\S]*t\("filter\.unseen"\)[\s\S]*t\("nav\.favorites"\)/);
  assert.match(wallChrome, /"wall\.panoramic_ratio"/);
  assert.match(wallChrome, /t\("wall\.clear_all"\)/);
  assert.match(wallChrome, /t\("wall\.subfolders"\)\} · /);
  assert.match(wallChrome, /buildSubfolderHeaderRows/);
  assert.match(wallChrome, /t\("common\.apply"\)/);
  assert.match(wallChrome, /t\("common\.cancel"\)/);

  // FolderBody has NO 15-item hiding threshold and embeds buildSubfolderHeaderRows.
  const folders = readSrc("screens/FoldersScreen.tsx");
  assert.doesNotMatch(folders, /<15 && !anyFiltered/);
  assert.match(folders, /buildSubfolderHeaderRows/);
  assert.match(folders, /foldersui\.no_items_directly_here/);

  // DisplayOptionsSheet has independent Sort Key + Ascending/Descending + column stepper + all toggles.
  const display = readSrc("screens/DisplayOptionsSheet.tsx");
  assert.match(display, /SORT_KEYS/);
  assert.match(display, /t\("sort\.ascending"\)/);
  assert.match(display, /t\("sort\.descending"\)/);
  assert.match(display, /t\("display\.fewer_columns"\)/);
  assert.match(display, /t\("display\.more_columns"\)/);
  assert.match(display, /t\("display\.show_names"\)/);
  assert.match(display, /t\("display\.show_meta"\)/);
  assert.match(display, /t\("display\.show_extension"\)/);
  assert.match(display, /t\("display\.show_badges"\)/);
  assert.match(display, /t\("display\.include_subfolders"\)/);
  assert.match(display, /t\("display\.show_subfolder_strip"\)/);

  // Grid renders priority badges, 52pt List rows, and captions in Justified, Uniform and Masonry.
  const grid = readSrc("screens/Grid.tsx");
  assert.match(grid, /showExtension/);
  assert.match(grid, /tileWidth < 96/);
  assert.match(grid, /width: 52, height: 52/);
  assert.equal((grid.match(/<Caption /g) ?? []).length, 3, "captions rendered in Justified, Uniform and Masonry");
});
