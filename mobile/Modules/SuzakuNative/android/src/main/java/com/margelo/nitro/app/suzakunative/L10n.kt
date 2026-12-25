package com.margelo.nitro.app.suzakunative

import android.content.Context
import android.content.res.Configuration
import android.content.res.Resources
import com.margelo.nitroui.runtime.R
import java.util.Locale

/**
 * Text drawn by native code (`res/values-*`), in the language chosen inside the app.
 *
 * Names that cross the bridge (menu commands, transfer errors) stay English in the code;
 * translate only what is shown.
 */
internal object L10n {
  /**
   * `setSecret` with this key carries the app language from JavaScript (`setNativeLanguage`)
   * instead of writing to the Keystore.
   */
  const val CHANNEL_KEY = "suzaku.ui.language"
  private const val PREFS = "suzaku_ui"
  private const val LANGUAGE = "language"
  private val supported = setOf("en", "zh-Hans", "zh-Hant", "ja", "ko", "es", "de", "fr", "pt-BR", "ru", "it")

  private class Localized(val app: Context, val tag: String, val resources: Resources)
  @Volatile private var cached: Localized? = null

  private fun prefs(app: Context) = app.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

  /** Remembers the language for this and later launches. An unknown value means the system language. */
  fun select(context: Context, language: String) {
    val editor = prefs(context.applicationContext ?: context).edit()
    if (language in supported) editor.putString(LANGUAGE, language) else editor.remove(LANGUAGE)
    editor.apply()
  }

  /** The same mapping as `resolveSystemLocale` in `src/i18n/core.ts`. */
  fun resolve(locale: Locale): String {
    val language = locale.language
    return when {
      language == "zh" ->
        if (locale.script == "Hant" || locale.country in setOf("TW", "HK", "MO")) "zh-Hant" else "zh-Hans"
      language == "pt" -> "pt-BR"
      language in supported -> language
      else -> "en"
    }
  }

  fun text(context: Context, id: Int, vararg values: String): String {
    val app = context.applicationContext ?: context
    val tag = prefs(app).getString(LANGUAGE, null)?.takeIf { it in supported }
      ?: resolve(app.resources.configuration.locales[0])
    val localized = cached?.takeIf { it.app === app && it.tag == tag } ?: run {
      val configuration = Configuration(app.resources.configuration)
      configuration.setLocale(Locale.forLanguageTag(tag))
      Localized(app, tag, app.createConfigurationContext(configuration).resources).also { cached = it }
    }
    return if (values.isEmpty()) localized.resources.getString(id) else localized.resources.getString(id, *values)
  }

  /** What to show for a media menu command. JavaScript matches on the English [command] itself. */
  fun command(context: Context, command: String): String {
    val id = when (command) {
      "Open" -> R.string.suzaku_open
      "Select" -> R.string.suzaku_select
      "Favorite" -> R.string.suzaku_favorite
      "Unfavorite" -> R.string.suzaku_unfavorite
      "Rate" -> R.string.suzaku_rate
      "More actions" -> R.string.suzaku_more_actions
      "1 star" -> R.string.suzaku_stars_1
      "2 stars" -> R.string.suzaku_stars_2
      "3 stars" -> R.string.suzaku_stars_3
      "4 stars" -> R.string.suzaku_stars_4
      "5 stars" -> R.string.suzaku_stars_5
      "Clear rating" -> R.string.suzaku_clear_rating
      "Add to folder" -> R.string.suzaku_add_to_folder
      "Share" -> R.string.suzaku_share
      "Move to Trash" -> R.string.suzaku_move_to_trash
      else -> return command
    }
    return text(context, id)
  }
}
