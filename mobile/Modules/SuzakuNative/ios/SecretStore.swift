internal import Foundation
internal import NitroModules
internal import Security

/// Generic-password Keychain items under the app's service. Items are readable after the
/// first unlock and never leave this device (no iCloud Keychain, no backup restore).
enum SecretStore {
  static let service = "com.lipphardt.suzaku"

  private static func baseQuery(key: String) -> [String: Any] {
    return [
      kSecClass as String: kSecClassGenericPassword,
      kSecAttrService as String: service,
      kSecAttrAccount as String: key,
    ]
  }

  private static func check(_ key: String) throws {
    if key.isEmpty { throw RuntimeError("Secret key must not be empty.") }
  }

  static func get(key: String) throws -> String? {
    try check(key)
    var query = baseQuery(key: key)
    query[kSecReturnData as String] = true
    query[kSecMatchLimit as String] = kSecMatchLimitOne
    var result: CFTypeRef?
    let status = SecItemCopyMatching(query as CFDictionary, &result)
    if status == errSecItemNotFound { return nil }
    guard status == errSecSuccess else { throw failure("read", status) }
    guard let data = result as? Data else { return nil }
    return String(decoding: data, as: UTF8.self)
  }

  static func set(key: String, value: String) throws -> Bool {
    try check(key)
    let data = Data(value.utf8)
    let attributes: [String: Any] = [
      kSecValueData as String: data,
      kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
    ]
    let updateStatus = SecItemUpdate(baseQuery(key: key) as CFDictionary, attributes as CFDictionary)
    if updateStatus == errSecSuccess { return true }
    guard updateStatus == errSecItemNotFound else { throw failure("update", updateStatus) }
    var add = baseQuery(key: key)
    add.merge(attributes) { _, new in new }
    let addStatus = SecItemAdd(add as CFDictionary, nil)
    guard addStatus == errSecSuccess else { throw failure("store", addStatus) }
    return true
  }

  static func delete(key: String) throws -> Bool {
    try check(key)
    let status = SecItemDelete(baseQuery(key: key) as CFDictionary)
    guard status == errSecSuccess || status == errSecItemNotFound else { throw failure("delete", status) }
    return true
  }

  private static func failure(_ action: String, _ status: OSStatus) -> RuntimeError {
    let detail = (SecCopyErrorMessageString(status, nil) as String?) ?? "OSStatus \(status)"
    return RuntimeError("Could not \(action) the secret in the Keychain: \(detail)")
  }
}
