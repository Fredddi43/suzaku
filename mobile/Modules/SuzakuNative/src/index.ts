import { SuzakuNative } from './SuzakuNative.nitro'

export { SuzakuNative } from './SuzakuNative.nitro'

/** Limit for legacy inline base64 uploads. Native pickers now return a path for streaming. */
export const MAX_IMPORT_BYTES = 32 * 1024 * 1024

/** The parsed result of `pickPhotoOrVideo` / `pickDocumentFile`. */
export interface PickedFile {
  filename: string
  mimeType: string
  sizeBytes: number
  /** Empty for a staged file. Older pickers returned inline base64. */
  base64Data: string
  transferPath?: string
}

let shared: SuzakuNative | undefined

/** One shared native instance (the module holds no per-instance state). */
export function getSuzakuNative(): SuzakuNative {
  shared ??= new SuzakuNative()
  return shared
}

/**
 * Parses the JSON string a picker resolves. Returns `null` for `""` (the user cancelled);
 * throws on a malformed payload.
 */
export function parsePickedFile(json: string): PickedFile | null {
  if (json === '') return null
  const value: unknown = JSON.parse(json)
  if (typeof value !== 'object' || value === null) throw new Error('Picker returned an invalid payload.')
  const record = value as Record<string, unknown>
  const { filename, mimeType, sizeBytes, base64Data, transferPath } = record
  if (
    typeof filename !== 'string' ||
    typeof mimeType !== 'string' ||
    typeof sizeBytes !== 'number' ||
    typeof base64Data !== 'string'
  ) {
    throw new Error('Picker returned an invalid payload.')
  }
  return { filename, mimeType, sizeBytes, base64Data, ...(typeof transferPath === "string" ? {transferPath} : {}) }
}
