/**
 * Pure, DOM-free Suzaku Live Demo State & Query Engine.
 * Supports:
 * - Query DSL (ext:, star>=, star:, star<=, tag:, -tag:, fav:, is:fav, kind:, orient:, folder:, free-text)
 * - Perceptual OKLab dominant color filtering & Find Similar scoring
 * - Smart Folder rule evaluation & live Smart Folder creation
 * - Password-Locked Folder unlock/relock with strict visibility gating
 * - Full-Bleed Lightbox Viewer with filmstrip & Unified Video A–B Repeat state machine
 * - 2-Up Side-by-Side Compare mode (linked/unlinked zoom, swap A↔B)
 * - PureRef-style Moodboard canvas transforms & auto-arrange
 */

import {
  FOLDERS,
  INITIAL_ITEMS,
  INITIAL_MOODBOARD,
  INITIAL_SMART_FOLDERS,
  TAG_GROUPS,
  VAULT_FOLDER_ID,
  VAULT_PASSCODE,
} from './catalog.mjs';
import {
  hasWarmDominantPalette,
  normalizeHex,
  paletteMinDistance,
  paletteToPaletteDistance,
} from './color.mjs';

export function getOrientation(item) {
  const ratio = item.width / Math.max(1, item.height);
  if (ratio > 1.12) return 'landscape';
  if (ratio < 0.89) return 'portrait';
  return 'square';
}

export function formatFileSize(bytes) {
  if (bytes >= 1_000_000) return `${(bytes / 1_000_000).toFixed(1)} MB`;
  if (bytes >= 1_000) return `${Math.round(bytes / 1_000)} KB`;
  return `${bytes} B`;
}

export function formatTimecode(seconds) {
  const s = Math.max(0, Number(seconds) || 0);
  const mins = Math.floor(s / 60);
  const secs = Math.floor(s % 60);
  const tenths = Math.floor((s - Math.floor(s)) * 10);
  return `${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}.${tenths}`;
}

export function parseQuery(rawQuery) {
  const result = {
    exts: [],
    minStar: null,
    maxStar: null,
    exactStar: null,
    includeTags: [],
    excludeTags: [],
    favoriteOnly: false,
    kinds: [],
    orientations: [],
    folderTokens: [],
    terms: [],
  };

  if (typeof rawQuery !== 'string' || !rawQuery.trim()) return result;

  const tokens = rawQuery.trim().match(/(?:[^\s"]+|"[^"]*")+/g) || [];
  for (const rawToken of tokens) {
    const token = rawToken.replace(/^"|"$/g, '');
    const lower = token.toLowerCase();

    if (lower.startsWith('ext:')) {
      const vals = lower.slice(4).split(',').map((s) => s.trim().toUpperCase()).filter(Boolean);
      result.exts.push(...vals);
      continue;
    }

    const starOp = lower.match(/^star(>=|<=|>|<|=|:)(\d)$/);
    if (starOp) {
      const op = starOp[1];
      const n = Number(starOp[2]);
      if (op === '>=') result.minStar = Math.max(result.minStar ?? 0, n);
      else if (op === '>') result.minStar = Math.max(result.minStar ?? 0, n + 1);
      else if (op === '<=') result.maxStar = result.maxStar === null ? n : Math.min(result.maxStar, n);
      else if (op === '<') result.maxStar = result.maxStar === null ? n - 1 : Math.min(result.maxStar, n - 1);
      else result.exactStar = n;
      continue;
    }

    if (lower.startsWith('-tag:')) {
      const tag = lower.slice(5).trim();
      if (tag) result.excludeTags.push(tag);
      continue;
    }

    if (lower.startsWith('tag:')) {
      const vals = lower.slice(4).split(',').map((s) => s.trim()).filter(Boolean);
      result.includeTags.push(...vals);
      continue;
    }

    if (lower === 'fav:true' || lower === 'is:fav' || lower === 'is:favorite') {
      result.favoriteOnly = true;
      continue;
    }

    if (lower.startsWith('kind:')) {
      const vals = lower.slice(5).split(',').map((s) => s.trim()).filter(Boolean);
      result.kinds.push(...vals);
      continue;
    }

    if (lower.startsWith('orient:') || lower.startsWith('orientation:')) {
      const val = lower.split(':')[1]?.trim();
      if (val) result.orientations.push(val);
      continue;
    }

    if (lower.startsWith('folder:')) {
      const val = lower.slice(7).trim();
      if (val) result.folderTokens.push(val);
      continue;
    }

    result.terms.push(lower);
  }

  return result;
}

export function getDescendantFolderIds(folders, rootId) {
  const ids = new Set([rootId]);
  let changed = true;
  while (changed) {
    changed = false;
    for (const f of folders) {
      if (f.parentId && ids.has(f.parentId) && !ids.has(f.id)) {
        ids.add(f.id);
        changed = true;
      }
    }
  }
  return ids;
}

export function evaluateSmartFolder(item, rules = {}) {
  if (rules.minStar != null && item.star < rules.minStar) return false;
  if (rules.favoriteOnly && !item.favorite) return false;
  if (rules.warmTone && !hasWarmDominantPalette(item.palette)) return false;
  if (rules.orientation && getOrientation(item) !== rules.orientation) return false;
  if (Array.isArray(rules.exts) && rules.exts.length > 0) {
    const upper = rules.exts.map((e) => e.toUpperCase());
    if (!upper.includes(item.ext.toUpperCase())) return false;
  }
  if (Array.isArray(rules.kinds) && rules.kinds.length > 0) {
    if (!rules.kinds.includes(item.kind)) return false;
  }
  if (Array.isArray(rules.tags) && rules.tags.length > 0) {
    const itemTags = new Set(item.tags.map((t) => t.toLowerCase()));
    for (const req of rules.tags) {
      if (!itemTags.has(req.toLowerCase())) return false;
    }
  }
  if (rules.text && rules.text.trim()) {
    const needle = rules.text.trim().toLowerCase();
    const hay = `${item.name} ${item.filename} ${item.notes} ${item.tags.join(' ')}`.toLowerCase();
    if (!hay.includes(needle)) return false;
  }
  return true;
}

export function computeSimilarityScore(sourceItem, candidateItem) {
  if (!sourceItem || !candidateItem || sourceItem.id === candidateItem.id) return 0;
  const palDist = paletteToPaletteDistance(sourceItem.palette, candidateItem.palette);
  const colorSim = Math.max(0, 1 - palDist / 0.34);

  const srcTags = new Set(sourceItem.tags);
  let shared = 0;
  for (const t of candidateItem.tags) {
    if (srcTags.has(t)) shared++;
  }
  const tagUnion = Math.max(1, new Set([...sourceItem.tags, ...candidateItem.tags]).size);
  const tagSim = shared / tagUnion;

  const orientBonus = getOrientation(sourceItem) === getOrientation(candidateItem) ? 0.08 : 0;
  return colorSim * 0.68 + tagSim * 0.24 + orientBonus;
}

export function createVideoABState(duration = 10, fps = 24) {
  return {
    duration,
    fps,
    currentTime: 0,
    playing: true,
    speed: 1,
    loop: true,
    muted: true,
    pointA: null,
    pointB: null,
    loopAB: false,
  };
}

export function videoSetPointA(state, time = state.currentTime) {
  const clamped = Math.max(0, Math.min(state.duration, Number(time) || 0));
  let pointA = clamped;
  let pointB = state.pointB;
  if (pointB !== null && pointB <= pointA) {
    pointB = Math.min(state.duration, pointA + 0.5);
  }
  return { ...state, pointA, pointB };
}

export function videoSetPointB(state, time = state.currentTime) {
  const clamped = Math.max(0, Math.min(state.duration, Number(time) || 0));
  let pointA = state.pointA ?? 0;
  let pointB = clamped;
  if (pointB < pointA) {
    [pointA, pointB] = [pointB, pointA];
  }
  if (Math.abs(pointB - pointA) < 0.1) {
    pointB = Math.min(state.duration, pointA + 0.5);
  }
  return { ...state, pointA, pointB, loopAB: true };
}

export function videoToggleLoopAB(state) {
  if (state.pointA === null || state.pointB === null) return state;
  return { ...state, loopAB: !state.loopAB };
}

export function videoClearAB(state) {
  return { ...state, pointA: null, pointB: null, loopAB: false };
}

export function videoStepFrame(state, deltaFrames) {
  const step = 1 / Math.max(1, state.fps || 24);
  let next = state.currentTime + deltaFrames * step;
  if (state.loopAB && state.pointA !== null && state.pointB !== null) {
    if (next > state.pointB) next = state.pointA;
    if (next < state.pointA) next = state.pointB;
  } else {
    next = Math.max(0, Math.min(state.duration, next));
  }
  return { ...state, playing: false, currentTime: Number(next.toFixed(4)) };
}

export function videoAdvanceTime(state, deltaSeconds) {
  if (!state.playing) return state;
  let next = state.currentTime + deltaSeconds * state.speed;
  if (state.loopAB && state.pointA !== null && state.pointB !== null && state.pointB > state.pointA) {
    if (next >= state.pointB || next < state.pointA) {
      next = state.pointA + Math.max(0, (next - state.pointB) % (state.pointB - state.pointA));
    }
    return { ...state, currentTime: next };
  }
  if (next >= state.duration) {
    if (state.loop) {
      next = next % state.duration;
    } else {
      return { ...state, currentTime: state.duration, playing: false };
    }
  }
  return { ...state, currentTime: next };
}

export function autoArrangeMoodboard(cards, { columns = 3, gap = 22, startX = 40, startY = 40 } = {}) {
  if (!Array.isArray(cards) || cards.length === 0) return [];
  const colWidth = 240;
  const colHeights = new Array(columns).fill(startY);
  return cards.map((card, index) => {
    let shortestCol = 0;
    for (let c = 1; c < columns; c++) {
      if (colHeights[c] < colHeights[shortestCol]) shortestCol = c;
    }
    const aspect = card.height / Math.max(1, card.width);
    const width = colWidth;
    const height = Math.round(colWidth * aspect);
    const x = startX + shortestCol * (colWidth + gap);
    const y = colHeights[shortestCol];
    colHeights[shortestCol] += height + gap;
    return {
      ...card,
      x,
      y,
      width,
      height,
      zIndex: index + 1,
    };
  });
}

function deepClone(obj) {
  return JSON.parse(JSON.stringify(obj));
}

export function createDemoEngine() {
  const state = {
    theme: 'dark',
    deviceMode: 'desktop',
    fullscreen: false,
    inspectorOpen: true,
    sidebarOpen: false,
    filterStripOpen: true,
    shortcutsEnabled: true,

    folders: deepClone(FOLDERS),
    tagGroups: deepClone(TAG_GROUPS),
    smartFolders: deepClone(INITIAL_SMART_FOLDERS),
    items: deepClone(INITIAL_ITEMS),
    moodboard: deepClone(INITIAL_MOODBOARD),

    vaultUnlocked: false,

    activeView: 'all',
    folderFilterText: '',

    query: '',
    colorFilter: null,
    colorThreshold: 0.17,
    minRating: 0,
    mediaKind: 'all',
    orientation: 'all',
    unseenOnly: false,
    favoritesOnly: false,
    similarToId: null,

    sortBy: 'newest',
    displayMode: 'justified',
    thumbSize: 185,

    selectedIds: ['sz-01'],
    primaryId: 'sz-01',

    viewer: {
      open: false,
      itemId: null,
      zoom: 1,
      panX: 0,
      panY: 0,
      grayscale: false,
      flipH: false,
      rotateDeg: 0,
      chromeHidden: false,
      video: createVideoABState(12, 24),
    },

    compare: {
      open: false,
      leftId: null,
      rightId: null,
      linkedZoom: true,
      zoomLeft: 1,
      zoomRight: 1,
      grayscale: false,
      flipH: false,
    },

    mobileTab: 'library',
  };

  function isItemAccessible(item) {
    if (item.folderId === VAULT_FOLDER_ID && !state.vaultUnlocked) {
      return false;
    }
    return true;
  }

  function getAccessibleItems() {
    return state.items.filter(isItemAccessible);
  }

  function getItemById(id) {
    return state.items.find((i) => i.id === id) || null;
  }

  function getFilteredItems() {
    const parsed = parseQuery(state.query);
    const folderNameMap = new Map(state.folders.map((f) => [f.id, f.name.toLowerCase()]));

    let items = getAccessibleItems();

    if (state.activeView === 'favorites') {
      items = items.filter((i) => i.favorite);
    } else if (state.activeView === 'unsorted') {
      items = items.filter((i) => i.folderId === null);
    } else if (state.activeView === 'untagged') {
      items = items.filter((i) => i.tags.length === 0);
    } else if (state.activeView === 'trash') {
      items = [];
    } else if (state.activeView === 'videos') {
      items = items.filter((i) => i.kind === 'video' || i.kind === 'gif');
    } else if (state.activeView.startsWith('folder:')) {
      const fId = state.activeView.slice(7);
      const allowed = getDescendantFolderIds(state.folders, fId);
      items = items.filter((i) => i.folderId && allowed.has(i.folderId));
    } else if (state.activeView.startsWith('smart:')) {
      const sfId = state.activeView.slice(6);
      const sf = state.smartFolders.find((s) => s.id === sfId);
      if (sf) {
        items = items.filter((i) => evaluateSmartFolder(i, sf.rules));
      }
    } else if (state.activeView.startsWith('tag:')) {
      const tag = state.activeView.slice(4).toLowerCase();
      items = items.filter((i) => i.tags.some((t) => t.toLowerCase() === tag));
    }

    if (state.minRating > 0) {
      items = items.filter((i) => i.star >= state.minRating);
    }
    if (state.unseenOnly) {
      items = items.filter((i) => Boolean(i.unseen));
    }
    if (state.favoritesOnly) {
      items = items.filter((i) => i.favorite);
    }
    if (state.mediaKind === 'image') {
      items = items.filter((i) => i.kind === 'image' && i.ext !== 'SVG' && i.ext !== 'PSD');
    } else if (state.mediaKind === 'vector') {
      items = items.filter((i) => i.ext === 'SVG' || i.ext === 'PSD');
    } else if (state.mediaKind === 'video') {
      items = items.filter((i) => i.kind === 'video' || i.kind === 'gif');
    }
    if (state.orientation !== 'all') {
      items = items.filter((i) => getOrientation(i) === state.orientation);
    }

    if (parsed.exts.length > 0) {
      items = items.filter((i) => parsed.exts.includes(i.ext.toUpperCase()));
    }
    if (parsed.minStar !== null) {
      items = items.filter((i) => i.star >= parsed.minStar);
    }
    if (parsed.maxStar !== null) {
      items = items.filter((i) => i.star <= parsed.maxStar);
    }
    if (parsed.exactStar !== null) {
      items = items.filter((i) => i.star === parsed.exactStar);
    }
    if (parsed.favoriteOnly) {
      items = items.filter((i) => i.favorite);
    }
    if (parsed.kinds.length > 0) {
      items = items.filter((i) => {
        if (parsed.kinds.includes('video')) return i.kind === 'video' || i.kind === 'gif';
        return parsed.kinds.includes(i.kind);
      });
    }
    if (parsed.orientations.length > 0) {
      items = items.filter((i) => parsed.orientations.includes(getOrientation(i)));
    }
    if (parsed.includeTags.length > 0) {
      items = items.filter((i) => {
        const set = new Set(i.tags.map((t) => t.toLowerCase()));
        return parsed.includeTags.every((req) => set.has(req));
      });
    }
    if (parsed.excludeTags.length > 0) {
      items = items.filter((i) => {
        const set = new Set(i.tags.map((t) => t.toLowerCase()));
        return parsed.excludeTags.every((ex) => !set.has(ex));
      });
    }
    if (parsed.folderTokens.length > 0) {
      items = items.filter((i) => {
        const fname = i.folderId ? folderNameMap.get(i.folderId) || '' : 'unsorted';
        return parsed.folderTokens.every((ft) => fname.includes(ft));
      });
    }
    if (parsed.terms.length > 0) {
      items = items.filter((i) => {
        const exifStr = i.exif ? `${i.exif.camera} ${i.exif.lens}` : '';
        const hay = `${i.name} ${i.filename} ${i.ext} ${i.notes} ${i.tags.join(' ')} ${exifStr}`.toLowerCase();
        return parsed.terms.every((t) => hay.includes(t));
      });
    }

    const targetHex = normalizeHex(state.colorFilter);
    const colorDistMap = new Map();
    if (targetHex) {
      items = items.filter((i) => {
        const dist = paletteMinDistance(i.palette, targetHex);
        colorDistMap.set(i.id, dist);
        return dist <= state.colorThreshold;
      });
    }

    const rawSimSource = state.similarToId ? getItemById(state.similarToId) : null;
    const simSource = rawSimSource && isItemAccessible(rawSimSource) ? rawSimSource : null;
    if (simSource) {
      const scored = items
        .map((i) => ({
          item: i,
          score: i.id === simSource.id ? 2 : computeSimilarityScore(simSource, i),
        }))
        .filter((e) => e.score >= 0.42)
        .sort((a, b) => b.score - a.score);
      return scored.map((e) => e.item);
    }

    const sorted = [...items];
    if (targetHex && (state.sortBy === 'color' || state.sortBy === 'newest')) {
      sorted.sort((a, b) => (colorDistMap.get(a.id) ?? 1) - (colorDistMap.get(b.id) ?? 1));
    } else if (state.sortBy === 'name') {
      sorted.sort((a, b) => a.name.localeCompare(b.name));
    } else if (state.sortBy === 'rating') {
      sorted.sort((a, b) => b.star - a.star || b.createdAt.localeCompare(a.createdAt));
    } else if (state.sortBy === 'size') {
      sorted.sort((a, b) => b.sizeBytes - a.sizeBytes);
    } else {
      sorted.sort((a, b) => b.createdAt.localeCompare(a.createdAt));
    }

    return sorted;
  }

  function getAccessibleMoodboardCards() {
    return state.moodboard.cards.filter((card) => {
      const item = getItemById(card.itemId);
      return Boolean(item && isItemAccessible(item));
    });
  }

  function getCounts() {
    const accessible = getAccessibleItems();
    const folderCounts = {};
    for (const f of state.folders) {
      if (f.id === VAULT_FOLDER_ID && !state.vaultUnlocked) {
        folderCounts[f.id] = state.items.filter((i) => i.folderId === VAULT_FOLDER_ID).length;
      } else {
        const tree = getDescendantFolderIds(state.folders, f.id);
        folderCounts[f.id] = accessible.filter((i) => i.folderId && tree.has(i.folderId)).length;
      }
    }

    const smartCounts = {};
    for (const sf of state.smartFolders) {
      smartCounts[sf.id] = accessible.filter((i) => evaluateSmartFolder(i, sf.rules)).length;
    }

    const tagCounts = {};
    let totalTagRefs = 0;
    for (const item of accessible) {
      for (const tag of item.tags) {
        tagCounts[tag] = (tagCounts[tag] || 0) + 1;
        totalTagRefs += 1;
      }
    }

    return {
      all: accessible.length,
      recent: accessible.length,
      favorites: accessible.filter((i) => i.favorite).length,
      unsorted: accessible.filter((i) => i.folderId === null).length,
      untagged: accessible.filter((i) => i.tags.length === 0).length,
      totalTagRefs,
      videos: accessible.filter((i) => i.kind === 'video' || i.kind === 'gif').length,
      moodboard: getAccessibleMoodboardCards().length,
      folders: folderCounts,
      smartFolders: smartCounts,
      tags: tagCounts,
    };
  }

  function unlockVault(passcode) {
    if (String(passcode).trim() === VAULT_PASSCODE) {
      state.vaultUnlocked = true;
      state.activeView = `folder:${VAULT_FOLDER_ID}`;
      const firstVault = state.items.find((i) => i.folderId === VAULT_FOLDER_ID);
      if (firstVault) {
        state.selectedIds = [firstVault.id];
        state.primaryId = firstVault.id;
      }
      return { ok: true };
    }
    return { ok: false, error: 'Incorrect passcode. Hint: 1234' };
  }

  function lockVault() {
    state.vaultUnlocked = false;
    if (state.activeView === `folder:${VAULT_FOLDER_ID}`) {
      state.activeView = 'all';
    }
    state.selectedIds = state.selectedIds.filter((id) => {
      const it = getItemById(id);
      return it && it.folderId !== VAULT_FOLDER_ID;
    });
    if (state.primaryId) {
      const prim = getItemById(state.primaryId);
      if (!prim || prim.folderId === VAULT_FOLDER_ID) {
        state.primaryId = getAccessibleItems()[0]?.id || null;
        state.selectedIds = state.primaryId ? [state.primaryId] : [];
      }
    }
    if (state.similarToId) {
      const sim = getItemById(state.similarToId);
      if (!sim || !isItemAccessible(sim)) {
        state.similarToId = null;
      }
    }
    if (state.viewer.open && state.viewer.itemId) {
      const v = getItemById(state.viewer.itemId);
      if (!v || !isItemAccessible(v)) {
        state.viewer.open = false;
        state.viewer.itemId = null;
      }
    }
    if (state.compare.open) {
      const l = getItemById(state.compare.leftId);
      const r = getItemById(state.compare.rightId);
      if (!l || !r || !isItemAccessible(l) || !isItemAccessible(r)) {
        state.compare.open = false;
        state.compare.leftId = null;
        state.compare.rightId = null;
      }
    }
  }

  function createSmartFolder({ name, minStar = null, exts = [], tag = '', orientation = '', favoriteOnly = false, warmTone = false }) {
    const trimmed = String(name || '').trim();
    if (!trimmed) return { ok: false, error: 'Name is required' };
    const rules = {};
    const descParts = [];
    if (minStar && Number(minStar) > 0) {
      rules.minStar = Number(minStar);
      descParts.push(`star >= ${rules.minStar}`);
    }
    if (Array.isArray(exts) && exts.length > 0) {
      rules.exts = exts.map((e) => e.trim().toUpperCase()).filter(Boolean);
      if (rules.exts.length) descParts.push(`ext:${rules.exts.join(',').toLowerCase()}`);
    }
    if (tag && tag.trim()) {
      rules.tags = [tag.trim().toLowerCase()];
      descParts.push(`tag:${rules.tags[0]}`);
    }
    if (orientation && orientation !== 'all') {
      rules.orientation = orientation;
      descParts.push(`orient:${orientation}`);
    }
    if (favoriteOnly) {
      rules.favoriteOnly = true;
      descParts.push('is:fav');
    }
    if (warmTone) {
      rules.warmTone = true;
      descParts.push('warm palette');
    }

    const sf = {
      id: `sf-custom-${Date.now()}-${state.smartFolders.length + 1}`,
      name: trimmed,
      icon: 'sparkle',
      accent: '#e85d3f',
      rules,
      description: descParts.join(' AND ') || 'All items',
    };
    state.smartFolders.push(sf);
    state.activeView = `smart:${sf.id}`;
    return { ok: true, smartFolder: sf };
  }

  function selectItem(id, { multi = false, range = false } = {}) {
    const filtered = getFilteredItems();
    if (range && state.primaryId) {
      const idxA = filtered.findIndex((i) => i.id === state.primaryId);
      const idxB = filtered.findIndex((i) => i.id === id);
      if (idxA !== -1 && idxB !== -1) {
        const [lo, hi] = idxA < idxB ? [idxA, idxB] : [idxB, idxA];
        state.selectedIds = filtered.slice(lo, hi + 1).map((i) => i.id);
        state.primaryId = id;
        return;
      }
    }
    if (multi) {
      if (state.selectedIds.includes(id)) {
        state.selectedIds = state.selectedIds.filter((x) => x !== id);
        if (state.primaryId === id) {
          state.primaryId = state.selectedIds[state.selectedIds.length - 1] || null;
        }
      } else {
        state.selectedIds = [...state.selectedIds, id];
        state.primaryId = id;
      }
      return;
    }
    state.selectedIds = [id];
    state.primaryId = id;
  }

  function updateItem(id, patch) {
    const item = getItemById(id);
    if (!item) return null;
    if (typeof patch.name === 'string' && patch.name.trim()) item.name = patch.name.trim();
    if (typeof patch.star === 'number') item.star = Math.max(0, Math.min(5, Math.round(patch.star)));
    if (typeof patch.favorite === 'boolean') item.favorite = patch.favorite;
    if (typeof patch.notes === 'string') item.notes = patch.notes;
    return item;
  }

  function addTagToItem(id, tag) {
    const item = getItemById(id);
    const cleaned = String(tag || '').trim().toLowerCase().replace(/^#/, '');
    if (!item || !cleaned) return false;
    if (!item.tags.includes(cleaned)) {
      item.tags.push(cleaned);
      return true;
    }
    return false;
  }

  function removeTagFromItem(id, tag) {
    const item = getItemById(id);
    if (!item) return false;
    const before = item.tags.length;
    item.tags = item.tags.filter((t) => t !== tag);
    return item.tags.length !== before;
  }

  function addCommentToItem(id, text, author = 'You') {
    const item = getItemById(id);
    const cleaned = String(text || '').trim();
    if (!item || !cleaned) return null;
    const comment = { id: `c-${Date.now()}`, author, text: cleaned, time: 'Just now' };
    item.comments.push(comment);
    return comment;
  }

  function openViewer(itemId) {
    const item = getItemById(itemId);
    if (!item || !isItemAccessible(item)) return false;
    state.viewer.open = true;
    state.viewer.itemId = item.id;
    state.viewer.zoom = 1;
    state.viewer.panX = 0;
    state.viewer.panY = 0;
    state.viewer.grayscale = false;
    state.viewer.flipH = false;
    state.viewer.rotateDeg = 0;
    state.viewer.chromeHidden = false;
    if (item.kind === 'video' || item.kind === 'gif') {
      state.viewer.video = createVideoABState(item.duration || 12, item.fps || 24);
    }
    state.primaryId = item.id;
    if (!state.selectedIds.includes(item.id)) state.selectedIds = [item.id];
    return true;
  }

  function stepViewer(delta) {
    const list = getFilteredItems();
    if (list.length === 0) return false;
    const idx = list.findIndex((i) => i.id === state.viewer.itemId);
    const nextIdx = idx === -1 ? 0 : (idx + delta + list.length) % list.length;
    return openViewer(list[nextIdx].id);
  }

  function panViewer(dx, dy) {
    state.viewer.panX = Math.max(-600, Math.min(600, state.viewer.panX + dx));
    state.viewer.panY = Math.max(-600, Math.min(600, state.viewer.panY + dy));
  }

  function openCompare(leftId = null, rightId = null) {
    const accessible = getFilteredItems();
    const picks = [];
    const tryAdd = (id) => {
      if (!id || picks.includes(id)) return;
      const item = getItemById(id);
      if (item && isItemAccessible(item)) picks.push(id);
    };
    tryAdd(leftId);
    tryAdd(rightId);
    for (const id of state.selectedIds) {
      if (picks.length >= 2) break;
      tryAdd(id);
    }
    for (const item of accessible) {
      if (picks.length >= 2) break;
      tryAdd(item.id);
    }
    if (picks.length < 2) return false;
    state.compare.open = true;
    state.compare.leftId = picks[0];
    state.compare.rightId = picks[1];
    state.compare.zoomLeft = 1;
    state.compare.zoomRight = 1;
    state.compare.grayscale = false;
    state.compare.flipH = false;
    return true;
  }

  function swapCompare() {
    if (!state.compare.open) return;
    [state.compare.leftId, state.compare.rightId] = [state.compare.rightId, state.compare.leftId];
    [state.compare.zoomLeft, state.compare.zoomRight] = [state.compare.zoomRight, state.compare.zoomLeft];
  }

  function setCompareZoom(side, nextZoom) {
    const z = Math.max(0.5, Math.min(4, Number(nextZoom) || 1));
    if (state.compare.linkedZoom) {
      state.compare.zoomLeft = z;
      state.compare.zoomRight = z;
    } else if (side === 'left') {
      state.compare.zoomLeft = z;
    } else {
      state.compare.zoomRight = z;
    }
  }

  function addToMoodboard(itemId) {
    const item = getItemById(itemId);
    if (!item || !isItemAccessible(item)) return null;
    const maxZ = state.moodboard.cards.reduce((m, c) => Math.max(m, c.zIndex), 0);
    const aspect = item.height / Math.max(1, item.width);
    const width = 220;
    const height = Math.round(width * aspect);
    const card = {
      id: `mc-${Date.now()}-${state.moodboard.cards.length + 1}`,
      itemId: item.id,
      x: 64 + (state.moodboard.cards.length % 4) * 44,
      y: 64 + (state.moodboard.cards.length % 3) * 36,
      width,
      height,
      zIndex: maxZ + 1,
      flipH: false,
      grayscale: false,
      locked: false,
    };
    state.moodboard.cards.push(card);
    return card;
  }

  function moveMoodboardCard(cardId, x, y) {
    const card = state.moodboard.cards.find((c) => c.id === cardId);
    if (!card || card.locked) return false;
    card.x = Math.round(x);
    card.y = Math.round(y);
    return true;
  }

  function nudgeMoodboardCard(cardId, dx, dy) {
    const card = state.moodboard.cards.find((c) => c.id === cardId);
    if (!card || card.locked) return false;
    card.x = Math.round(card.x + dx);
    card.y = Math.round(card.y + dy);
    return true;
  }

  function resizeMoodboardCard(cardId, width, height) {
    const card = state.moodboard.cards.find((c) => c.id === cardId);
    if (!card || card.locked) return false;
    card.width = Math.max(110, Math.min(540, Math.round(width)));
    card.height = Math.max(90, Math.min(540, Math.round(height)));
    return true;
  }

  function scaleMoodboardCard(cardId, deltaW) {
    const card = state.moodboard.cards.find((c) => c.id === cardId);
    if (!card || card.locked) return false;
    const aspect = card.height / Math.max(1, card.width);
    const nextW = Math.max(110, Math.min(540, Math.round(card.width + deltaW)));
    card.width = nextW;
    card.height = Math.max(90, Math.round(nextW * aspect));
    return true;
  }

  function panMoodboard(dx, dy) {
    state.moodboard.panX = Math.max(-800, Math.min(800, state.moodboard.panX + dx));
    state.moodboard.panY = Math.max(-800, Math.min(800, state.moodboard.panY + dy));
  }

  function toggleMoodboardCardFlag(cardId, flag) {
    const card = state.moodboard.cards.find((c) => c.id === cardId);
    if (!card || !['flipH', 'grayscale', 'locked'].includes(flag)) return false;
    card[flag] = !card[flag];
    return true;
  }

  function removeMoodboardCard(cardId) {
    const before = state.moodboard.cards.length;
    state.moodboard.cards = state.moodboard.cards.filter((c) => c.id !== cardId);
    return state.moodboard.cards.length !== before;
  }

  function arrangeMoodboard() {
    state.moodboard.cards = autoArrangeMoodboard(state.moodboard.cards);
    state.moodboard.panX = 0;
    state.moodboard.panY = 0;
    state.moodboard.zoom = 1;
  }

  function clearFilters() {
    state.query = '';
    state.colorFilter = null;
    state.minRating = 0;
    state.mediaKind = 'all';
    state.orientation = 'all';
    state.unseenOnly = false;
    state.favoritesOnly = false;
    state.similarToId = null;
  }

  return {
    state,
    isItemAccessible,
    getAccessibleItems,
    getAccessibleMoodboardCards,
    getItemById,
    getFilteredItems,
    getCounts,
    unlockVault,
    lockVault,
    createSmartFolder,
    selectItem,
    updateItem,
    addTagToItem,
    removeTagFromItem,
    addCommentToItem,
    openViewer,
    stepViewer,
    panViewer,
    openCompare,
    swapCompare,
    setCompareZoom,
    addToMoodboard,
    moveMoodboardCard,
    nudgeMoodboardCard,
    resizeMoodboardCard,
    scaleMoodboardCard,
    panMoodboard,
    toggleMoodboardCardFlag,
    removeMoodboardCard,
    arrangeMoodboard,
    clearFilters,
  };
}
