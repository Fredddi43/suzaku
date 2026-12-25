import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";

test("Share sweep removes only abandoned staging directories", {skip: process.platform !== "darwin"}, () => {
  const source = readFileSync(new URL("../ios/NitroUI/ShareStaging.swift", import.meta.url), "utf8");
  const result = spawnSync("swift", ["-"], {encoding:"utf8", input:source + `
let fm = FileManager.default
let root = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString)
try fm.createDirectory(at: root, withIntermediateDirectories: true)
defer { try? fm.removeItem(at: root) }
let now = Date()
let names = [".share-" + UUID().uuidString, ".share-" + UUID().uuidString, "Incoming", ".share-other", ".share-" + UUID().uuidString]
for (index, name) in names.enumerated() {
  let url = root.appendingPathComponent(name)
  if index == 4 { try fm.createSymbolicLink(at: url, withDestinationURL: root.appendingPathComponent("Incoming")); continue }
  try fm.createDirectory(at: url, withIntermediateDirectories: true)
  try fm.setAttributes([.modificationDate: now.addingTimeInterval(index == 1 ? -60 : -7200)], ofItemAtPath: url.path)
}
let busy = root.appendingPathComponent(names[0])
ShareStaging.touch(busy, now: now.addingTimeInterval(-60))
ShareStaging.sweep(in: root, now: now)
assert(fm.fileExists(atPath: busy.path))
// A fresh heartbeat protects only the active directory at the next sweep.
let later = now.addingTimeInterval(3500)
ShareStaging.touch(busy, now: later)
ShareStaging.sweep(in: root, now: later.addingTimeInterval(100))
assert(fm.fileExists(atPath: busy.path))
assert(!fm.fileExists(atPath: root.appendingPathComponent(names[1]).path))
// A killed extension stops refreshing the timestamp.
ShareStaging.sweep(in: root, now: later.addingTimeInterval(3601))
assert(Set(try! fm.contentsOfDirectory(atPath: root.path)) == Set(names.dropFirst(2)))
print("sweep passed")
`});
  assert.equal(result.status, 0, result.stderr);
});
