package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.content.SharedPreferences
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import java.security.KeyStore
import java.security.KeyStoreException
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Secrets in private SharedPreferences, each value encrypted with AES-256-GCM under a key that
 * lives in the Android Keystore and never leaves it. A value that can never decrypt (for
 * example after a backup restore to another device, where the key does not exist) reads as
 * missing and is removed; transient Keystore errors are reported, not treated as missing.
 */
internal object SecretStore {
  private const val KEYSTORE = "AndroidKeyStore"
  private const val KEY_ALIAS = "com.lipphardt.suzaku.secrets.v1"
  private const val PREFS = "com.lipphardt.suzaku.secrets"
  private const val TRANSFORMATION = "AES/GCM/NoPadding"
  private const val IV_BYTES = 12
  private const val TAG_BITS = 128

  private val prefs: SharedPreferences
    get() = SuzakuNativeModule.context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

  private fun keyStore(): KeyStore = KeyStore.getInstance(KEYSTORE).apply { load(null) }

  /** The existing key, or null when the alias does not exist. Keystore errors propagate. */
  private fun existingKey(): SecretKey? {
    val keyStore = keyStore()
    if (!keyStore.containsAlias(KEY_ALIAS)) return null
    return keyStore.getKey(KEY_ALIAS, null) as? SecretKey
      ?: throw KeyStoreException("Keystore entry $KEY_ALIAS is not a secret key.")
  }

  private fun secretKey(): SecretKey {
    existingKey()?.let { return it }
    val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE)
    generator.init(
      KeyGenParameterSpec.Builder(KEY_ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
        .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
        .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
        .setKeySize(256)
        .build(),
    )
    return generator.generateKey()
  }

  private fun requireKey(key: String) {
    require(key.isNotEmpty()) { "Secret key must not be empty." }
  }

  @Synchronized
  fun get(key: String): String? {
    requireKey(key)
    val stored = prefs.getString(key, null) ?: return null
    // Only a value that can never decrypt is dropped: no key (e.g. restored from a backup on
    // another device), a corrupt entry, or a failed GCM tag. Transient Keystore errors propagate.
    val secretKey = existingKey() ?: return discard(key)
    val bytes = try {
      Base64.decode(stored, Base64.NO_WRAP)
    } catch (error: IllegalArgumentException) {
      return discard(key)
    }
    if (bytes.size < IV_BYTES + TAG_BITS / 8) return discard(key)
    val cipher = Cipher.getInstance(TRANSFORMATION)
    cipher.init(Cipher.DECRYPT_MODE, secretKey, GCMParameterSpec(TAG_BITS, bytes, 0, IV_BYTES))
    return try {
      String(cipher.doFinal(bytes, IV_BYTES, bytes.size - IV_BYTES), Charsets.UTF_8)
    } catch (error: AEADBadTagException) {
      discard(key)
    }
  }

  private fun discard(key: String): String? {
    prefs.edit().remove(key).commit()
    return null
  }

  @Synchronized
  fun set(key: String, value: String): Boolean {
    requireKey(key)
    val cipher = Cipher.getInstance(TRANSFORMATION)
    cipher.init(Cipher.ENCRYPT_MODE, secretKey())
    val iv = cipher.iv
    check(iv.size == IV_BYTES) { "Unexpected IV length ${iv.size}." }
    val encrypted = cipher.doFinal(value.toByteArray(Charsets.UTF_8))
    val stored = Base64.encodeToString(iv + encrypted, Base64.NO_WRAP)
    check(prefs.edit().putString(key, stored).commit()) { "Could not store the secret." }
    return true
  }

  @Synchronized
  fun delete(key: String): Boolean {
    requireKey(key)
    check(prefs.edit().remove(key).commit()) { "Could not delete the secret." }
    return true
  }
}
