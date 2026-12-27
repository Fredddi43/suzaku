internal import Foundation

/// Pure-Swift streaming BLAKE3 hasher (256-bit output), implementing the official BLAKE3
/// specification without external dependencies so iOS can hash large photos and videos
/// directly from disk or `PHAssetResourceManager` data chunks.
struct Blake3Hasher {
  private static let outLen = 32
  private static let blockLen = 64
  private static let chunkLen = 1024

  private static let chunkStart: UInt32 = 1 << 0
  private static let chunkEnd: UInt32 = 1 << 1
  private static let parentFlag: UInt32 = 1 << 2
  private static let rootFlag: UInt32 = 1 << 3

  private static let iv: [UInt32] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
    0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
  ]

  private static let msgPermutation: [Int] = [
    2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8,
  ]

  private struct Output {
    let inputCV: [UInt32]
    let blockWords: [UInt32]
    let counter: UInt64
    let blockLen: UInt32
    let flags: UInt32

    func chainingValue() -> [UInt32] {
      Array(Blake3Hasher.compress(
        chainingValue: inputCV,
        blockWords: blockWords,
        counter: counter,
        blockLen: blockLen,
        flags: flags
      ).prefix(8))
    }

    func rootOutputBytes() -> [UInt8] {
      let words = Blake3Hasher.compress(
        chainingValue: inputCV,
        blockWords: blockWords,
        counter: 0,
        blockLen: blockLen,
        flags: flags | Blake3Hasher.rootFlag
      )
      var out = [UInt8](repeating: 0, count: 32)
      for i in 0..<8 {
        let w = words[i]
        out[i * 4 + 0] = UInt8(truncatingIfNeeded: w)
        out[i * 4 + 1] = UInt8(truncatingIfNeeded: w >> 8)
        out[i * 4 + 2] = UInt8(truncatingIfNeeded: w >> 16)
        out[i * 4 + 3] = UInt8(truncatingIfNeeded: w >> 24)
      }
      return out
    }
  }

  private struct ChunkState {
    var chainingValue: [UInt32]
    var chunkCounter: UInt64
    var block: [UInt8] = [UInt8](repeating: 0, count: 64)
    var blockLen: Int = 0
    var blocksCompressed: Int = 0

    init(chunkCounter: UInt64) {
      self.chainingValue = Blake3Hasher.iv
      self.chunkCounter = chunkCounter
    }

    var len: Int { Blake3Hasher.blockLen * blocksCompressed + blockLen }

    private var startFlag: UInt32 { blocksCompressed == 0 ? Blake3Hasher.chunkStart : 0 }

    mutating func update(_ input: UnsafeBufferPointer<UInt8>) {
      var offset = 0
      while offset < input.count {
        if blockLen == Blake3Hasher.blockLen {
          let words = Blake3Hasher.wordsFromLittleEndian(block)
          chainingValue = Array(Blake3Hasher.compress(
            chainingValue: chainingValue,
            blockWords: words,
            counter: chunkCounter,
            blockLen: UInt32(Blake3Hasher.blockLen),
            flags: startFlag
          ).prefix(8))
          blocksCompressed += 1
          block = [UInt8](repeating: 0, count: Blake3Hasher.blockLen)
          blockLen = 0
        }
        let want = Blake3Hasher.blockLen - blockLen
        let take = min(want, input.count - offset)
        for i in 0..<take {
          block[blockLen + i] = input[offset + i]
        }
        blockLen += take
        offset += take
      }
    }

    func output() -> Output {
      let words = Blake3Hasher.wordsFromLittleEndian(block)
      return Output(
        inputCV: chainingValue,
        blockWords: words,
        counter: chunkCounter,
        blockLen: UInt32(blockLen),
        flags: startFlag | Blake3Hasher.chunkEnd
      )
    }
  }

  private var chunkState = ChunkState(chunkCounter: 0)
  private var cvStack: [[UInt32]] = []

  mutating func update(_ data: Data) {
    data.withUnsafeBytes { raw in
      guard let base = raw.bindMemory(to: UInt8.self).baseAddress else { return }
      var offset = 0
      let total = raw.count
      while offset < total {
        if chunkState.len == Self.chunkLen {
          let chunkCV = chunkState.output().chainingValue()
          let totalChunks = chunkState.chunkCounter + 1
          addChunkChainingValue(chunkCV, totalChunks: totalChunks)
          chunkState = ChunkState(chunkCounter: totalChunks)
        }
        let want = Self.chunkLen - chunkState.len
        let take = min(want, total - offset)
        let slice = UnsafeBufferPointer(start: base.advanced(by: offset), count: take)
        chunkState.update(slice)
        offset += take
      }
    }
  }

  func finalizeHex() -> String {
    var output = chunkState.output()
    var remaining = cvStack.count
    while remaining > 0 {
      remaining -= 1
      output = Self.parentOutput(leftCV: cvStack[remaining], rightCV: output.chainingValue())
    }
    return output.rootOutputBytes().map { String(format: "%02x", $0) }.joined()
  }

  private mutating func addChunkChainingValue(_ firstCV: [UInt32], totalChunks: UInt64) {
    var newCV = firstCV
    var count = totalChunks
    while (count & 1) == 0 {
      let left = cvStack.removeLast()
      newCV = Self.parentOutput(leftCV: left, rightCV: newCV).chainingValue()
      count >>= 1
    }
    cvStack.append(newCV)
  }

  private static func parentOutput(leftCV: [UInt32], rightCV: [UInt32]) -> Output {
    var words = [UInt32](repeating: 0, count: 16)
    for i in 0..<8 {
      words[i] = leftCV[i]
      words[i + 8] = rightCV[i]
    }
    return Output(
      inputCV: iv,
      blockWords: words,
      counter: 0,
      blockLen: UInt32(blockLen),
      flags: parentFlag
    )
  }

  private static func wordsFromLittleEndian(_ bytes: [UInt8]) -> [UInt32] {
    var words = [UInt32](repeating: 0, count: 16)
    for i in 0..<16 {
      let base = i * 4
      words[i] = UInt32(bytes[base])
        | (UInt32(bytes[base + 1]) << 8)
        | (UInt32(bytes[base + 2]) << 16)
        | (UInt32(bytes[base + 3]) << 24)
    }
    return words
  }

  @inline(__always)
  private static func rotr(_ x: UInt32, _ n: UInt32) -> UInt32 {
    (x >> n) | (x << (32 - n))
  }

  @inline(__always)
  private static func g(_ state: inout [UInt32], _ a: Int, _ b: Int, _ c: Int, _ d: Int, _ mx: UInt32, _ my: UInt32) {
    state[a] = state[a] &+ state[b] &+ mx
    state[d] = rotr(state[d] ^ state[a], 16)
    state[c] = state[c] &+ state[d]
    state[b] = rotr(state[b] ^ state[c], 12)
    state[a] = state[a] &+ state[b] &+ my
    state[d] = rotr(state[d] ^ state[a], 8)
    state[c] = state[c] &+ state[d]
    state[b] = rotr(state[b] ^ state[c], 7)
  }

  private static func round(_ state: inout [UInt32], _ m: [UInt32]) {
    g(&state, 0, 4, 8, 12, m[0], m[1])
    g(&state, 1, 5, 9, 13, m[2], m[3])
    g(&state, 2, 6, 10, 14, m[4], m[5])
    g(&state, 3, 7, 11, 15, m[6], m[7])
    g(&state, 0, 5, 10, 15, m[8], m[9])
    g(&state, 1, 6, 11, 12, m[10], m[11])
    g(&state, 2, 7, 8, 13, m[12], m[13])
    g(&state, 3, 4, 9, 14, m[14], m[15])
  }

  private static func compress(
    chainingValue: [UInt32],
    blockWords: [UInt32],
    counter: UInt64,
    blockLen: UInt32,
    flags: UInt32
  ) -> [UInt32] {
    var state: [UInt32] = [
      chainingValue[0], chainingValue[1], chainingValue[2], chainingValue[3],
      chainingValue[4], chainingValue[5], chainingValue[6], chainingValue[7],
      iv[0], iv[1], iv[2], iv[3],
      UInt32(truncatingIfNeeded: counter),
      UInt32(truncatingIfNeeded: counter >> 32),
      blockLen,
      flags,
    ]
    var m = blockWords
    for r in 0..<7 {
      round(&state, m)
      if r < 6 {
        var permuted = [UInt32](repeating: 0, count: 16)
        for i in 0..<16 {
          permuted[i] = m[msgPermutation[i]]
        }
        m = permuted
      }
    }
    for i in 0..<8 {
      state[i] ^= state[i + 8]
      state[i + 8] ^= chainingValue[i]
    }
    return state
  }

  /// Streams a file from disk in 64 KiB chunks and returns its 64-character lowercase hex BLAKE3 digest.
  static func hashFile(at url: URL) throws -> String {
    let handle = try FileHandle(forReadingFrom: url)
    defer { try? handle.close() }
    var hasher = Blake3Hasher()
    while true {
      guard let chunk = try handle.read(upToCount: 64 * 1024), !chunk.isEmpty else { break }
      hasher.update(chunk)
    }
    return hasher.finalizeHex()
  }
}
