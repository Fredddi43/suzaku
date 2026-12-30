// Pure helper for privacy-safe "Strip GPS / location on share" resolution.
// Uses phoenixd's `GET /api/item/original?id=...&removeLocation=1` for supported still image
// formats, and refuses to silently fall back to an unstripped image when stripping is enabled
// but the server rejects the format (e.g. animated PNG) or the device is offline.

import type { TranslationKey } from "../i18n/core.ts";
import { originalUrl, type PhoenixItem } from "./protocol.ts";

/** Still image extensions supported by `phoenixd`'s `GET /api/item/original?removeLocation=1`. */
export const STRIP_LOCATION_IMAGE_EXTENSIONS: ReadonlySet<string> = new Set([
  "jpg",
  "jpeg",
  "jpe",
  "png",
  "webp",
  "heic",
  "heif",
  "avif",
  "dng",
  "cr2",
  "cr3",
  "nef",
  "arw",
  "orf",
  "rw2",
  "raf",
  "pef",
  "srw",
  "rwl",
  "sr2",
  "nrw",
  "3fr",
  "fff",
  "iiq",
  "kdc",
  "dcr",
  "mrw",
  "x3f",
  "erf",
  "mef",
  "mos",
]);

/** True when `item` is a still image format that `phoenixd` can strip GPS/location metadata from. */
export function supportsRemoveLocationFormat(
  item: Pick<PhoenixItem, "kind" | "ext">,
): boolean {
  if (item.kind !== "image") return false;
  return STRIP_LOCATION_IMAGE_EXTENSIONS.has(item.ext.trim().toLowerCase());
}

/** True when `item` is an image or animated image (i.e. a format where GPS stripping applies or fails). */
export function isImageShareCandidate(item: Pick<PhoenixItem, "kind">): boolean {
  return item.kind === "image" || item.kind === "animated_image";
}

export interface MediaSourceDescriptor {
  readonly url: string;
  readonly bearerToken: string;
}

export type ShareSourceResolution =
  | {
      readonly ok: true;
      readonly source: MediaSourceDescriptor;
      readonly stripped: boolean;
    }
  | {
      readonly ok: false;
      readonly reason:
        | "unavailable"
        | "offline"
        | "server_unsupported"
        | "unsupported_format"
        | "server_error";
      readonly errorKey: TranslationKey;
      readonly detail?: string;
    };

export interface ResolveShareSourceArgs {
  readonly item: Pick<PhoenixItem, "id" | "kind" | "ext">;
  readonly stripLocation: boolean;
  readonly demoMode: boolean;
  readonly online: boolean;
  readonly serverSupportsRemoveLocation: boolean;
  readonly baseUrl: string | null;
  readonly bearerToken: string;
  readonly readDefaultSource: () => Promise<MediaSourceDescriptor | null>;
  readonly probeRemoveLocation?: (
    id: string,
  ) => Promise<{ readonly ok: true } | { readonly ok: false; readonly status: number; readonly message: string }>;
}

/**
 * Resolves the URL + bearer token to hand to the native Share sheet.
 * - When `stripLocation` is false (or for non-image files like videos/documents): returns the
 *   standard `original` media source.
 * - When `stripLocation` is true for an image / animated image:
 *   - Rejects animated or unsupported image formats cleanly without leaking GPS.
 *   - Requires a live connection to a server advertising `removeLocation` (refuses to silently
 *     share an unstripped offline cached original).
 *   - Probes `GET /api/item/original?id=...&removeLocation=1` when `probeRemoveLocation` is
 *     provided so server-side rejections (e.g. APNG stored as `.png` returning HTTP 400) surface
 *     a clear error instead of failing opaquely or leaking unstripped bytes.
 */
export async function resolveShareMediaSource(
  args: ResolveShareSourceArgs,
): Promise<ShareSourceResolution> {
  const { item, stripLocation } = args;

  if (!stripLocation || !isImageShareCandidate(item)) {
    const source = await args.readDefaultSource();
    if (!source) {
      return { ok: false, reason: "unavailable", errorKey: "viewerui.pair_to_open_original" };
    }
    return { ok: true, source, stripped: false };
  }

  if (!supportsRemoveLocationFormat(item)) {
    return {
      ok: false,
      reason: "unsupported_format",
      errorKey: "viewerui.strip_location_unsupported",
    };
  }

  if (args.demoMode || !args.baseUrl) {
    const source = await args.readDefaultSource();
    if (!source) {
      return { ok: false, reason: "unavailable", errorKey: "viewerui.pair_to_open_original" };
    }
    return { ok: true, source, stripped: false };
  }

  if (!args.online) {
    return {
      ok: false,
      reason: "offline",
      errorKey: "viewerui.strip_location_offline",
    };
  }

  if (!args.serverSupportsRemoveLocation) {
    return {
      ok: false,
      reason: "server_unsupported",
      errorKey: "viewerui.strip_location_update_desktop",
    };
  }

  if (args.probeRemoveLocation) {
    const probe = await args.probeRemoveLocation(item.id);
    if (!probe.ok) {
      if (probe.status === 400) {
        return {
          ok: false,
          reason: "unsupported_format",
          errorKey: "viewerui.strip_location_unsupported",
          detail: probe.message,
        };
      }
      if (probe.status === 0) {
        return {
          ok: false,
          reason: "offline",
          errorKey: "viewerui.strip_location_offline",
          detail: probe.message,
        };
      }
      return {
        ok: false,
        reason: "server_error",
        errorKey: "viewerui.sharing_unavailable",
        detail: probe.message,
      };
    }
  }

  return {
    ok: true,
    source: {
      url: originalUrl(args.baseUrl, item.id, true),
      bearerToken: args.bearerToken,
    },
    stripped: true,
  };
}
