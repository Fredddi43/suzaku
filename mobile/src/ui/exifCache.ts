import type { CameraExifInfo } from "./protocol.ts";

/**
 * Session- and lock-generation-guarded cache for camera EXIF metadata fetched from
 * `GET /api/item/info`. Any lock, auto-relock, server switch, logout, or full refresh bumps
 * `generation` and clears both resolved and in-flight entries so stale in-flight responses
 * started before a lock or session change can never repopulate the cache.
 */
export class ExifInfoCache {
  private readonly fetched = new Map<string, CameraExifInfo | null>();
  private readonly inFlight = new Map<string, Promise<CameraExifInfo | null>>();
  private gen = 0;

  get generation(): number {
    return this.gen;
  }

  has(key: string): boolean {
    return this.fetched.has(key);
  }

  get(key: string): CameraExifInfo | null | undefined {
    return this.fetched.get(key);
  }

  invalidate(): void {
    this.gen += 1;
    this.fetched.clear();
    this.inFlight.clear();
  }

  load(key: string, fetcher: () => Promise<CameraExifInfo | null>): Promise<CameraExifInfo | null> {
    if (this.fetched.has(key)) {
      return Promise.resolve(this.fetched.get(key) ?? null);
    }
    const existing = this.inFlight.get(key);
    if (existing) return existing;

    const startGen = this.gen;
    const task = (async (): Promise<CameraExifInfo | null> => {
      try {
        const result = await fetcher();
        if (this.gen !== startGen) return null;
        this.fetched.set(key, result);
        return result;
      } catch {
        return null;
      } finally {
        if (this.gen === startGen) {
          this.inFlight.delete(key);
        }
      }
    })();
    this.inFlight.set(key, task);
    return task;
  }
}
