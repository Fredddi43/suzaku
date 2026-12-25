import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import test from "node:test";

// UIKit asks for a cell, React renders it synchronously and commits a pending
// navigation, and its microtask tries to clear the very list UIKit is reading.
// Exercise the shipped Swift scheduling method with a controllable main queue.
test("a nested cell layout cannot clear or replace its own list snapshot", { skip: process.platform !== "darwin" }, () => {
  const source = name => readFileSync(new URL(
    "../node_modules/nitro-ui-renderer/Sources/NitroUIRenderer/Components/List/" + name + ".swift", import.meta.url
  ), "utf8");
  const list = source("NativeListCollectionView");
  const host = source("HybridListView");
  const gate = list.match(/var isRenderingCells: Bool \{[^}]+\}/)?.[0];
  const layout = list.match(/override func layoutSubviews\(\) \{[\s\S]*?super\.layoutSubviews\(\)/)?.[0];
  const apply = host.match(/private func applyPendingUpdates\(\) \{[\s\S]*?\n  \}/)?.[0];
  assert.ok(gate && layout && apply, "Install the patched renderer before running this test");
  const result = spawnSync("swift", ["-"], { encoding: "utf8", input: `
final class DispatchQueue {
  static let main = DispatchQueue()
  var jobs: [() -> Void] = []
  func async(_ job: @escaping () -> Void) { jobs.append(job) }
}
class CellLayout {
  var render: () -> Void = {}
  func layoutSubviews() { render() }
}
final class List: CellLayout {
  var layoutDepth = 0
  var bindingCell: Int?
  ${gate}
  ${layout}
  }
  var view: List { self }
  var collectionView: List { self }
  let bounds = 1, estimatedItemSize = 1, contentPadding = 1
  var pendingUpdate: String?
  var isApplyScheduled = true
  var applied: [String] = []
  func updateFrame(_ size: Int, estimatedItemSize: Int, contentPadding: Int) -> Bool {
    precondition(!isRenderingCells)
    return false
  }
  func apply(_ update: String, crossAxisChanged: Bool) { applied.append(update) }
  func updateContentLayout(crossAxisChanged: Bool) { fatalError("lost the pending update") }
  func drain() { applyPendingUpdates() }
  ${apply}
}
let list = List()
list.render = {
  if list.layoutDepth == 1 {
    list.layoutSubviews()
    list.pendingUpdate = "clear"
    precondition(list.isApplyScheduled && list.isRenderingCells)
  } else {
    list.pendingUpdate = "replace"
    list.drain()
  }
}
list.layoutSubviews()
precondition(list.applied.isEmpty && !list.isRenderingCells)
precondition(DispatchQueue.main.jobs.count == 1)
DispatchQueue.main.jobs.removeFirst()()
precondition(list.applied == ["clear"] && !list.isApplyScheduled)
list.pendingUpdate = "next"
list.drain()
precondition(list.applied == ["clear","next"] && DispatchQueue.main.jobs.isEmpty)
` });
  assert.equal(result.status, 0, result.stderr);
});
