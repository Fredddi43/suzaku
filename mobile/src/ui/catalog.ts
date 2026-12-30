// The offline library in SQLite: the server's item bodies (`item`), the sync checkpoint
// (`meta`), and the derived browse/search rows (`media`, `tags`, `paths`, `words`), which carry
// queued edits. One sync page is one transaction. MMKV keeps only preferences, the edit and
// upload queue, and a small cold-start cache. Every user value is bound. The same statements
// run under the native SQLite modules and node:sqlite.
import { archiveBoundary, colorFamilyFor, isFavourite, shuffleKey, type BrowseOptions } from "./logic.ts";
import { randomSeedParams } from "./collections/query.ts";
import type { PhoenixItem } from "./protocol.ts";
import type { CollectionSort } from "./studioContracts.ts";
import { tagHierarchyIndex, type TagParentsMap } from "./tagHierarchy.ts";

export type Bind = string | number;
export type Statement = [string, Bind[][]?];
export interface Constraints {
  refine?:ReturnType<typeof import("./refine.ts").resolveRefine>;
  include: string[]; exclude: string[]; exactInclude?: string[]; exactExclude?: string[]; kinds: string[]; extensions: string[]; terms: string[];
  min: number; max: number; fav: boolean; unseen: boolean; untagged: boolean; unsorted: boolean;
  scope?: Set<string>; after: number; before: number;
}

// Delimit code points so a single character is one full trigram. Substrings of
// every length (including two Han characters) use the same FTS posting lists.
function searchable(text: string) {
  return "\u0001" + [...text.toLowerCase().replaceAll("\u0001", " ")].join("\u0001") + "\u0001";
}

/**
 * Layout of the catalog file. Bump it whenever a table, column, index or stored
 * value encoding changes. `formatSql` runs before `schema`, so a mismatch drops
 * the file before any new DDL meets an old table. The file holds the item bodies and
 * the checkpoint too, so a bump means a full sync of the library.
 */
export const CATALOG_FORMAT = 4;
/** Column 0 is the stored format, 0 for an older layout, or -1 for an empty file. */
export const formatSql: Statement[] = [
  ["CREATE TABLE IF NOT EXISTS format(value INTEGER NOT NULL)"],
  ["SELECT coalesce((SELECT max(value) FROM format), CASE WHEN EXISTS(SELECT 1 FROM sqlite_master WHERE name='media') THEN 0 ELSE -1 END)"],
];

export const schema: Statement[] = [
  ["CREATE TABLE IF NOT EXISTS revision(value INTEGER NOT NULL)"],
  ["CREATE TABLE IF NOT EXISTS format(value INTEGER NOT NULL)"],
  // The server's body of each item, exactly as synced; `media` and friends are derived from it
  // with queued edits applied. `modified` decides whether an older delta row may replace it.
  ["CREATE TABLE IF NOT EXISTS item(id TEXT PRIMARY KEY, modified INTEGER, json TEXT NOT NULL) WITHOUT ROWID"],
  // Sync checkpoint, initial-sync flag and the legacy-import marker, written in the same
  // transaction as the page they describe. Losing the file therefore means a full sync.
  ["CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID"],
  // Ids received so far by a full resync after phoenixd answered 410 Gone (its deletions were
  // pruned); stored items missing from it when the resync ends are deleted. A new table needs
  // no format bump: CREATE IF NOT EXISTS adds it to an existing file.
  ["CREATE TABLE IF NOT EXISTS resync_seen(id TEXT PRIMARY KEY) WITHOUT ROWID"],
  // Items whose derived rows carry a queued edit; reprojected after an interrupted acknowledgement.
  ["CREATE TABLE IF NOT EXISTS dirty(id TEXT PRIMARY KEY)"],
  ["CREATE TABLE IF NOT EXISTS media(id TEXT UNIQUE NOT NULL, name TEXT, body TEXT, ext TEXT, kind TEXT, created INTEGER, size INTEGER, rating INTEGER, fav INTEGER, seen INTEGER, trash INTEGER, shape TEXT, shuffled INTEGER, colors TEXT, tagged INTEGER, filed INTEGER, width INTEGER,height INTEGER,duration_ms INTEGER,modified INTEGER,rawname TEXT,url TEXT,notes TEXT,digest TEXT)"],
  // Digests are stored lowercase. Duplicate clusters, the sidebar duplicate count and
  // active "same file" refines read this index. Without ANALYZE the planner prefers the
  // trash prefix of a browse index, so those queries name it with INDEXED BY.
  ["CREATE INDEX IF NOT EXISTS active_digest ON media(digest) WHERE trash=0 AND length(digest)=64"],
  ["CREATE VIRTUAL TABLE IF NOT EXISTS words USING fts5(body,content='media',content_rowid='rowid',tokenize='trigram')"],
  ["CREATE TRIGGER IF NOT EXISTS words_insert AFTER INSERT ON media BEGIN INSERT INTO words(rowid,body) VALUES(new.rowid,new.body); END"],
  ["CREATE TRIGGER IF NOT EXISTS words_delete AFTER DELETE ON media BEGIN INSERT INTO words(words,rowid,body) VALUES('delete',old.rowid,old.body); END"],
  ["CREATE TABLE IF NOT EXISTS paths(folder TEXT, item TEXT REFERENCES media(id) ON DELETE CASCADE, unseen INTEGER, pos INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(folder,item)) WITHOUT ROWID"],
  ["CREATE INDEX IF NOT EXISTS unread ON paths(folder) WHERE unseen=1"],
  ["CREATE INDEX IF NOT EXISTS paths_item ON paths(item)"],
  ["CREATE INDEX IF NOT EXISTS paths_order ON paths(folder, pos, item)"],
  // `active` mirrors media.trash=0 (like paths.unseen) so tag counts walk the primary
  // key in tag order without joining media.
  ["CREATE TABLE IF NOT EXISTS tags(tag TEXT, item TEXT REFERENCES media(id) ON DELETE CASCADE, active INTEGER, PRIMARY KEY(tag,item)) WITHOUT ROWID"],
  ["CREATE INDEX IF NOT EXISTS tags_item ON tags(item)"],
  ...["created DESC,id","rating DESC,created DESC,id","fav,created DESC,id","seen,created DESC,id","kind,created DESC,id","ext,created DESC,id","shape,created DESC,id","name,id","size DESC,id","shuffled,id","tagged,created DESC,id","filed,created DESC,id","modified DESC,id"].map((cols,i): Statement =>
    ["CREATE INDEX IF NOT EXISTS browse"+i+" ON media(trash,"+cols+")"]),
];

/** Replaces the stored server bodies; a null record deletes the item. */
export function writeItems(records: readonly (readonly [string, PhoenixItem | null])[]): Statement[] {
  const rows: Bind[][] = [];
  for (const [id, item] of records) if (item) rows.push([id, item.modifiedAt ?? -1, JSON.stringify(item)]);
  return [
    ["DELETE FROM item WHERE id=?", records.filter(([, body]) => body === null).map(([id]) => [id])],
    ["INSERT INTO item VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET json=excluded.json, modified=excluded.modified", rows],
  ];
}
/** Stored bodies for `ids`, one JSON document per row. */
export function itemBodiesSql(ids: readonly string[]): Statement {
  return ["SELECT json FROM item WHERE id IN (SELECT value FROM json_each(?))", [[JSON.stringify(ids)]]];
}
/** Only partial deltas need to decode stored text. */
export function storedFieldsSql(ids: readonly string[], includeText: boolean): Statement {
  const fields = includeText ? "id,modified,json_extract(json,'$.url'),json_extract(json,'$.annotation')" : "id,modified";
  return [`SELECT json_array(${fields}) FROM item WHERE id IN (SELECT value FROM json_each(?))`, [[JSON.stringify(ids)]]];
}
export const itemCountSql: Statement = ["SELECT count(*) FROM item"];
export function setMeta(key: string, value: unknown): Statement {
  return ["INSERT OR REPLACE INTO meta VALUES(?,?)", [[key, JSON.stringify(value)]]];
}
/** One JSON object: the meta values (as JSON text) and the item count. */
export const metaSql: Statement = ["SELECT json_object('count',(SELECT count(*) FROM item),'values',json((SELECT json_group_object(key,value) FROM meta)))"];

export function updateCatalog(records: readonly (readonly [string, PhoenixItem | null])[], revision?: number): Statement[] {
  const rows: Bind[][] = [], tags: Bind[][] = [], paths: Bind[][] = [];
  for (const [id,i] of records) {
    if (!i || ![i.tags,i.folders].every(list=>Array.isArray(list) && list.every(v=>typeof v==="string"))) continue;
    try {
      const shape = !i.width || !i.height ? "" : i.width === i.height ? "square" : i.width > i.height ? "landscape" : "portrait";
      const row = [id, i.name.toLowerCase().replace(/\d+/g, n => n.padStart(15,"0")),
        searchable([i.name,i.url,i.annotation,...i.tags].join(" ")), i.ext.toLowerCase(), i.kind,
        i.createdAt ?? i.modifiedAt ?? 0, i.size, i.star, +isFavourite(i), +!!i.seen, +!!i.trashed, shape,
        shuffleKey(id), i.palettes.map(p => colorFamilyFor(p.color)).join(","), +!!i.tags.length, +!!i.folders.length,i.width,i.height,i.durationMs??-1,i.modifiedAt??0,
        i.name.toLowerCase(),i.url.toLowerCase(),i.annotation.toLowerCase(),(i.blake3??"").toLowerCase()];
      if (!row.every(v=>typeof v==="string" || Number.isFinite(v))) continue;
      rows.push(row);
      for (const tag of i.tags) tags.push([tag.toLowerCase(),id,+!i.trashed]);
      i.folders.forEach((folder, idx) => {
        const rawPos = i.folderPositions?.[folder];
        const pos = typeof rawPos === "number" && Number.isFinite(rawPos) ? Math.trunc(rawPos) : idx;
        paths.push([folder,id,+(!i.seen && !i.trashed),pos]);
      });
    } catch {
      // A malformed legacy record must not poison the whole projection batch.
      continue;
    }
  }
  const statements: Statement[] = [
    ["DELETE FROM media WHERE id=?", records.map(([id]) => [id])],
    ["INSERT INTO media VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", rows],
    ["INSERT OR IGNORE INTO tags VALUES(?,?,?)", tags],
    ["INSERT OR IGNORE INTO paths VALUES(?,?,?,?)", paths],
  ];
  if (revision !== undefined) statements.push(["DELETE FROM revision"], ["INSERT INTO revision VALUES(?)", [[revision]]],
    ["DELETE FROM format"], ["INSERT INTO format VALUES(?)", [[CATALOG_FORMAT]]]);
  return statements;
}

function buildWhere(o: BrowseOptions, trash: boolean, scope?: ReadonlySet<string>, prefix = false): { clauses: string[]; args: Bind[] } {
  const c = o.constraints;
  const args: Bind[] = [+trash], clauses = ["trash=?"];
  function add(sql: string, value: Bind) { clauses.push(sql); args.push(value); }
  function any(column: string, values?: readonly string[]) {
    if (values?.length) add(column + " IN (SELECT value FROM json_each(?))", JSON.stringify(values));
  }
  function inFolders(ids: readonly string[]) {
    add("id IN (SELECT item FROM paths WHERE folder IN (SELECT value FROM json_each(?)))", JSON.stringify(ids));
  }
  if (scope) inFolders([...scope]);
  else if (o.folderId) inFolders([o.folderId]);
  if (c?.scope) inFolders([...c.scope]);
  const filter = o.filter;
  if (o.archiveMonth) {
    const oldest = o.sortSpec ? o.sortSpec.key === "created" && o.sortSpec.direction === "asc" : o.sort === "oldest";
    add(oldest ? "created>=?" : "created<?", archiveBoundary(o.archiveMonth, oldest));
  }
  if (o.kind) add("kind=?", o.kind);
  any("kind", o.kinds);
  if (filter === "videos") clauses.push("kind='video'");
  if (filter === "images") clauses.push("kind IN ('image','animated_image')");
  if (filter === "unseen" || c?.unseen || o.unseenOnly) clauses.push("seen=0");
  if (filter === "untagged" || c?.untagged) clauses.push("tagged=0");
  if (c?.unsorted) clauses.push("filed=0");
  if (filter === "favourites" || c?.fav) clauses.push("fav=1");
  if (o.favourite !== undefined) add("fav=?",+o.favourite);
  if (o.orientation) add("shape=?",o.orientation);
  if (o.shape) {
    if (o.shape === "panoramic") clauses.push("width>0 AND height>0 AND (1.0*width/height)>=2.0");
    else add("shape=?", o.shape);
  }
  if (o.colorFamily) add("instr(colors,?)>0",o.colorFamily);
  if (o.rating && o.rating.mode === "exact") {
    add("rating=?", o.rating.stars);
  }
  const min = Math.max(
    c?.min ?? 0,
    o.minRating ?? 0,
    o.rating?.mode === "min" ? o.rating.stars : 0,
    filter === "rated4" || filter === "topRated" ? 4 : 0,
  );
  if (min) add("rating>=?",min);
  if (c && c.max < 5) add("rating<=?",c.max);
  if (c && Number.isFinite(c.after)) add("created>=?",c.after);
  if (c && Number.isFinite(c.before)) add("created<?",c.before);
  if (o.dateFromMs !== undefined && Number.isFinite(o.dateFromMs)) add("created>=?", o.dateFromMs);
  if (o.dateToMs !== undefined && Number.isFinite(o.dateToMs)) add("created<=?", o.dateToMs);
  any("kind", c?.kinds);
  any("ext", c?.extensions);
  any("ext", o.formats);
  const group = o.tagFilter;
  const hierarchy = tagHierarchyIndex(o.tagParents);
  const all = [...(c?.include ?? []),...(o.tags ?? []),...(group?.required ?? []),...(group?.rule === "and" ? group.include : [])];
  for (const tag of all) {
    const expanded = [...hierarchy.descendants(tag)];
    if (expanded.length === 1) add("id IN (SELECT item FROM tags WHERE tag=?)", expanded[0]!);
    else if (expanded.length > 1) add("id IN (SELECT item FROM tags WHERE tag IN (SELECT value FROM json_each(?)))", JSON.stringify(expanded));
  }
  if (group?.rule === "or" && group.include.length) {
    const expandedOr = new Set<string>();
    for (const tag of group.include) {
      for (const desc of hierarchy.descendants(tag)) expandedOr.add(desc);
    }
    if (expandedOr.size > 0) {
      add("id IN (SELECT item FROM tags WHERE tag IN (SELECT value FROM json_each(?)))", JSON.stringify([...expandedOr]));
    }
  }
  for (const tag of [...(c?.exclude ?? []),...(group?.exclude ?? [])]) {
    const expanded = [...hierarchy.descendants(tag)];
    if (expanded.length === 1) add("NOT EXISTS(SELECT 1 FROM tags WHERE item=media.id AND tag=?)", expanded[0]!);
    else if (expanded.length > 1) add("NOT EXISTS(SELECT 1 FROM tags WHERE item=media.id AND tag IN (SELECT value FROM json_each(?)))", JSON.stringify(expanded));
  }
  for (const tag of [...(c?.exactInclude ?? []),...(group?.exactInclude ?? [])]) {
    add("id IN (SELECT item FROM tags WHERE tag=?)", tag.toLowerCase());
  }
  for (const tag of [...(c?.exactExclude ?? []),...(group?.exactExclude ?? [])]) {
    add("NOT EXISTS(SELECT 1 FROM tags WHERE item=media.id AND tag=?)", tag.toLowerCase());
  }
  if(c?.refine){
    const {x,bounds,scoped,subtree}=c.refine;
    if(x.folders?.length)inFolders([...subtree]);
    if(x.omit)add("id<>?",x.omit);
    if(x.digest){
      const digest=x.digest.toLowerCase();
      // Partial indexes only match literal predicates, not the bound trash=?.
      if(!trash && digest.length===64)add("id IN (SELECT id FROM media INDEXED BY active_digest WHERE trash=0 AND length(digest)=64 AND digest=?)",digest);
      else{clauses.push("digest<>''");add("digest=?",digest);}
    }
    if(x.rating_set)add("((1 << rating) & ?)<>0",x.rating_set);
    if(x.has_note!=null)clauses.push(x.has_note?"notes<>''":"notes=''");
    if(x.has_url!=null)clauses.push(x.has_url?"url<>''":"url=''");
    if(x.note_text)add("instr(notes,?)>0",x.note_text.toLowerCase());
    if(x.url_text)add("instr(url,?)>0",x.url_text.toLowerCase());
    for(const [key,b] of bounds){
      const col=key==="size_bytes"?"size":key==="ratio"?"(1.0*width/height)":key;
      if(key==="duration_ms")clauses.push("duration_ms>=0");
      if(key==="ratio")clauses.push("width>0 AND height>0");
      if(b.min!=null)add(col+">=?",b.min);
      if(b.max!=null)add(col+"<=?",b.max);
    }
    for(const {term,ids} of scoped){
      const choices:string[]=[];
      for(const key of ["name","notes","url"] as const)if(x.scope?.[key]){
        choices.push("instr("+(key==="name"?"rawname":key)+",?)>0");args.push(term);
      }
      if(x.scope?.extension && term!=="."){choices.push("instr(ext,?)>0");args.push(term.replace(/^\./,""));}
      if(x.scope?.tags){choices.push("EXISTS(SELECT 1 FROM tags WHERE item=media.id AND instr(tag,?)>0)");args.push(term);}
      if(ids.size){choices.push("id IN (SELECT item FROM paths WHERE folder IN (SELECT value FROM json_each(?)))");args.push(JSON.stringify([...ids]));}
      clauses.push("("+ (choices.join(" OR ")||"0") +")");
    }
  }
  const scopeFields=c?.refine?.x.scope;
  const outsideBody=scopeFields?.extension || scopeFields?.folder_name || scopeFields?.folder_description;
  const terms = [...(outsideBody?[]:c?.terms ?? []),...(o.query?.toLowerCase().split(/\s+/) ?? [])].filter(Boolean);
  // A sequence number is usually much rarer than the shoot or series name. When present
  // use its posting list, then verify the other substrings on that bounded set of IDs.
  const sequence = terms.filter(t=>/^\d{4,}$/.test(t)).sort((a,b)=>b.length-a.length)[0];
  // Adjacent pairs are selective ("6·8", "8·3", "3·9"). Matching every
  // intervening one-character posting can cost more than the rest of the query.
  // Verify order and repetitions against the candidate body after the intersection.
  const postings = new Set<string>();
  for (const term of terms) {
    const encoded = searchable(term);
    if (!prefix && (!sequence || term===sequence)) {
      const chars = [...encoded];
      if (chars.length === 3) postings.add(encoded);
      else for (let i=1; i+2<chars.length && postings.size<64; i+=2) {
        postings.add(chars.slice(i,i+3).join(""));
      }
    }
    add("instr(body,?)>0",encoded);
  }
  if (postings.size) add("rowid IN (SELECT rowid FROM words WHERE words MATCH ?)",
    [...postings].map(term=>'"'+term.replace(/"/g,'""')+'"').join(" AND "));
  // Without ANALYZE, SQLite can walk the complete chronological index to find 20 IDs.
  // Disqualify that index when a posting list already provides the candidate set.
  if (clauses.some(sql => sql.startsWith("id IN") || sql.startsWith("rowid IN"))) clauses[0] = "+trash=?";
  return { clauses, args };
}

/** ORDER BY for a browse page. Each order is one of the `browse*` indexes read forwards or
 * backwards, tie-breaks included (`modified,id DESC` is `modified DESC,id` backwards), so a page
 * filtered by trash state, flags or unindexed ranges walks an index in page order instead of
 * sorting. Rows picked by id (folder, tag, search: `+trash`) or by a rating, size, created or modified range
 * under an order on another column are sought and sorted (the rating order walks for a date range
 * alone); a seeded random order is an expression and always sorts. See docs/design/mobile-v2.md.
 * `compareItemsBySort` / `compareForCatalog` must order ties the same way. */
function allowlistedOrderBy(sortSpec: CollectionSort | undefined, legacySort: BrowseOptions["sort"], manualFolderId: string | null = null): { sql: string; orderArgs: Bind[] } {
  if (sortSpec) {
    const dir = sortSpec.direction === "asc" ? "ASC" : "DESC";
    switch (sortSpec.key) {
      case "manual":
        if (manualFolderId) {
          return { sql: `(SELECT pos FROM paths WHERE folder=? AND item=media.id) ${dir},id ${dir}`, orderArgs: [manualFolderId] };
        }
        return { sql: sortSpec.direction === "asc" ? "created,id DESC" : "created DESC,id", orderArgs: [] };
      case "created":
        return { sql: sortSpec.direction === "asc" ? "created,id DESC" : "created DESC,id", orderArgs: [] };
      case "modified":
        return { sql: sortSpec.direction === "asc" ? "modified,id DESC" : "modified DESC,id", orderArgs: [] };
      case "name":
        return { sql: sortSpec.direction === "asc" ? "name,id" : "name DESC,id DESC", orderArgs: [] };
      case "size":
        return { sql: sortSpec.direction === "asc" ? "size,id DESC" : "size DESC,id", orderArgs: [] };
      case "rating":
        return { sql: sortSpec.direction === "asc" ? "rating,created,id DESC" : "rating DESC,created DESC,id", orderArgs: [] };
      case "random": {
        if (sortSpec.seed !== undefined && Number.isFinite(sortSpec.seed)) {
          const { mult, add } = randomSeedParams(sortSpec.seed);
          return { sql: `((shuffled * ? + ?) & 2147483647) ${dir},id`, orderArgs: [mult, add] };
        }
        return { sql: sortSpec.direction === "desc" ? "shuffled DESC,id DESC" : "shuffled,id", orderArgs: [] };
      }
    }
  }
  if (legacySort === "manual" && manualFolderId) {
    return { sql: "(SELECT pos FROM paths WHERE folder=? AND item=media.id) ASC,id ASC", orderArgs: [manualFolderId] };
  }
  const order = { manual:"created DESC,id",newest:"created DESC,id",oldest:"created,id DESC",name:"name,id",size:"size DESC,id",rating:"rating DESC,created DESC,id",random:"shuffled,id" }[legacySort ?? "newest"];
  return { sql: order, orderArgs: [] };
}

export function selectCatalog(o: BrowseOptions, limit: number, offset = 0, trash = false, scope?: ReadonlySet<string>, prefix = false): Statement {
  const { clauses, args } = buildWhere(o, trash, scope, prefix);
  const manualFolderId =
    o.folderId && !o.includeSubfolders && (!scope || (scope.size === 1 && scope.has(o.folderId)))
      ? o.folderId
      : !o.includeSubfolders && scope && scope.size === 1
        ? [...scope][0]!
        : null;
  const { sql: order, orderArgs } = allowlistedOrderBy(o.sortSpec, o.sort, manualFolderId);
  // A common word can have millions of postings. A full page from the sorted prefix
  // is conclusive. A partial page must always fall through to the complete FTS plan.
  const from = prefix ? "(SELECT * FROM media WHERE trash=0 ORDER BY created DESC,id LIMIT 3072) AS media" : "media";
  return ["SELECT id FROM "+from+" WHERE "+clauses.join(" AND ")+" ORDER BY "+order+" LIMIT ? OFFSET ?",[[...args,...orderArgs,limit,offset]]];
}

export function countCatalog(o: BrowseOptions, trash = false, scope?: ReadonlySet<string>): Statement {
  const { clauses, args } = buildWhere(o, trash, scope, false);
  return ["SELECT count(*) FROM media WHERE " + clauses.join(" AND "), [args]];
}

export async function searchCatalog(options:BrowseOptions,limit:number,offset:number,trash:boolean,scope:ReadonlySet<string>|undefined,
  execute:(statement:Statement)=>Promise<string[]|null>) {
  const isCreatedDesc = options.sortSpec
    ? options.sortSpec.key === "created" && options.sortSpec.direction === "desc"
    : (options.sort ?? "newest") === "newest";
  if(!trash && !offset && limit<=800 && options.constraints?.terms.length && isCreatedDesc && !scope && !options.constraints.scope) {
    const first=await execute(selectCatalog(options,limit,0,false,undefined,true));
    if(first?.length===limit)return first;
  }
  return execute(selectCatalog(options,limit,offset,trash,scope));
}

/**
 * Single scalar JSON object with sidebar counts; matches native Catalog's column-0 string contract.
 * Each count is its own index range: browse indexes lead with trash then the flag, tag counts
 * walk the tags primary key in order, and duplicates read only the partial digest index.
 */
export const sidebarCountsSql: Statement = [`
  SELECT json_object(
    'all', (SELECT count(*) FROM media WHERE trash=0),
    'unsorted', (SELECT count(*) FROM media WHERE trash=0 AND filed=0),
    'favorites', (SELECT count(*) FROM media WHERE trash=0 AND fav=1),
    'untagged', (SELECT count(*) FROM media WHERE trash=0 AND tagged=0),
    'trash', (SELECT count(*) FROM media WHERE trash=1),
    'tags', (SELECT count(*) FROM (SELECT 1 FROM tags WHERE active=1 AND tag<>'favourite' GROUP BY tag)),
    'duplicates', (SELECT count(*) FROM (SELECT 1 FROM media INDEXED BY active_digest WHERE trash=0 AND length(digest)=64 GROUP BY digest HAVING count(*)>1))
  )
`];

/**
 * Every assigned tag on an active item as column-0 `json_array(tag, count)` strings, in tag order.
 * The caller merges tag groups and pages in memory, so one scan serves every page and keystroke.
 */
export const assignedTagsSql: Statement = [
  "SELECT json_array(tag, count(*)) FROM tags WHERE active=1 AND tag<>'favourite' GROUP BY tag",
];

/**
 * Deduplicated active-item subtree counts for every parent tag referenced in `tagParents`,
 * returning column-0 `json_array(parentLower, distinctItemCount)` strings.
 * Runs against the existing `tags(tag, item)` table with zero schema changes (`CATALOG_FORMAT = 4`)
 * and terminates safely even when `tagParents` contains cycles (`UNION` deduplication).
 */
export function subtreeTagCountsSql(tagParents?: TagParentsMap): Statement | null {
  const { edges } = tagHierarchyIndex(tagParents);
  if (edges.length === 0) return null;
  return [
    `WITH RECURSIVE
       edges(child, parent) AS (
         SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]')
         FROM json_each(?)
       ),
       closure(tag, ancestor) AS (
         SELECT child, parent FROM edges
         UNION
         SELECT c.tag, e.parent FROM closure c JOIN edges e ON c.ancestor = e.child
       ),
       ancestors(tag) AS (
         SELECT DISTINCT ancestor FROM closure
       ),
       expanded(ancestor, item) AS (
         SELECT a.tag, t.item FROM ancestors a JOIN tags t ON t.tag = a.tag AND t.active = 1
         UNION
         SELECT c.ancestor, t.item FROM closure c JOIN tags t ON t.tag = c.tag AND t.active = 1
       )
     SELECT json_array(ancestor, count(*)) FROM expanded GROUP BY ancestor`,
    [[JSON.stringify(edges)]],
  ];
}

/** Exact BLAKE3 duplicate clusters returning column-0 `json_array(digest, count)` strings. */
export function duplicateClustersSql(limit: number, offset = 0): Statement {
  return [
    "SELECT json_array(digest, count(*)) FROM media INDEXED BY active_digest WHERE trash=0 AND length(digest)=64 GROUP BY digest HAVING count(*)>1 ORDER BY count(*) DESC, digest ASC LIMIT ? OFFSET ?",
    [[limit, offset]],
  ];
}

/** Hydrates member IDs for a page of duplicate digests in one bound query. */
export function duplicateMembersSql(digests: readonly string[]): Statement {
  return [
    "SELECT id FROM media INDEXED BY active_digest WHERE trash=0 AND length(digest)=64 AND digest IN (SELECT value FROM json_each(?)) ORDER BY digest, created DESC, id",
    [[JSON.stringify(digests.map((d) => d.toLowerCase()))]],
  ];
}

/**
 * Random active image: the first image at or after `target` on the shuffle index, wrapping
 * to the start. One range seek on (trash, shuffled, id) instead of sorting every row.
 */
export function randomImageIdSql(target: number, excludeId?: string | null): Statement {
  const safeTarget = Math.max(0, Math.min(0xffffffff, Math.floor(target)));
  const image = "trash=0 AND +kind IN ('image','animated_image')" + (excludeId ? " AND id<>?" : "");
  const pick = (from: string) => "SELECT * FROM (SELECT id FROM media WHERE " + image + from + " ORDER BY shuffled,id LIMIT 1)";
  const exclude = excludeId ? [excludeId] : [];
  return [
    pick(" AND shuffled>=?") + " UNION ALL " + pick("") + " LIMIT 1",
    [[...exclude, safeTarget, ...exclude]],
  ];
}

// One index seek per occupied month, including gaps of many years. Recursion stops
// at the oldest dated record. Never group a million strftime() calls on the UI path.
export const monthKeys: Statement = [`
  WITH RECURSIVE months(stamp) AS (
    SELECT max(created) FROM media WHERE trash=0 AND created>0
    UNION ALL
    SELECT (SELECT max(created) FROM media
            WHERE trash=0 AND created>0 AND created <
              CAST(strftime('%s',months.stamp/1000,'unixepoch','localtime','start of month','utc') AS INTEGER)*1000)
    FROM months WHERE stamp IS NOT NULL LIMIT 2400
  )
  SELECT stamp FROM months WHERE stamp IS NOT NULL ORDER BY stamp DESC
`];
