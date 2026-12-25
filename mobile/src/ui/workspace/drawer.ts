export type DrawerPhase = "closed" | "tracking" | "settling" | "open";
export const EDGE_WIDTH = 36;

export function drawerProgress(start: number, dx: number, width: number) {
  return Math.max(0, Math.min(1, start + dx / Math.max(1, width)));
}

export function settleDrawer(startOpen: boolean, progress: number, dx: number, velocity: number, cancel: boolean) {
  if (cancel) return startOpen;
  if (Math.abs(dx) >= 12 && Math.abs(velocity) > 520) return velocity > 0;
  return progress >= 0.5;
}

export function horizontalDrag(dx: number, dy: number) {
  return Math.abs(dx) >= 6 && Math.abs(dx) > 1.3 * Math.abs(dy);
}

export function backTarget(layers: {
  keyboard: boolean;
  menu: boolean;
  drawer: boolean;
  sheet: boolean;
  selecting: boolean;
  history: boolean;
}) {
  for (const key of ["keyboard", "menu", "drawer", "sheet", "selecting", "history"] as const) {
    if (layers[key]) return key;
  }
  return null;
}
