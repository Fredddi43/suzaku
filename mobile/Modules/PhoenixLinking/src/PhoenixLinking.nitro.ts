import { Android, iOS, type HybridObject } from 'nitro-core'

export * from '#nitro/PhoenixLinking'

/**
 * Receives `suzaku://` (and legacy `phoenix://`) URLs that open the app. NitroUI's `Linking` can only open URLs in
 * other apps, so the scene delegate (iOS) and the activity (Android) forward incoming URLs
 * here. A URL that arrives before JavaScript subscribes is buffered natively.
 */
@iOS({ language: 'swift', implementation: { className: 'HybridPhoenixLinking' } })
@Android({ language: 'kotlin', implementation: { className: 'HybridPhoenixLinking' } })
export declare class PhoenixLinking extends HybridObject {
  public constructor()
  /**
   * Registers the single open-URL listener and replays every URL buffered so far, including
   * the one that launched the app. Replaces a previous listener.
   */
  setOpenURLListener(listener: (url: string) => void): void
  /** Removes the listener; later URLs are buffered again. */
  clearOpenURLListener(): void
}
