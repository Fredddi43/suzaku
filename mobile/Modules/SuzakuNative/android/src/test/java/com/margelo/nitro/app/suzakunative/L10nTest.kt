package com.margelo.nitro.app.suzakunative

import android.content.Context
import com.margelo.nitroui.runtime.R
import java.util.Locale
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class L10nTest {
  private val context: Context = RuntimeEnvironment.getApplication()

  @After fun useSystemLanguage() = L10n.select(context, "")

  @Test fun followsTheLanguageChosenInTheAppAndFallsBackToTheSystem() {
    assertEquals("Cancel", L10n.text(context, R.string.suzaku_cancel))
    for ((language, text) in listOf("ja" to "キャンセル", "zh-Hans" to "导入", "zh-Hant" to "匯入", "pt-BR" to "Importar")) {
      L10n.select(context, language)
      assertEquals(text, L10n.text(context, if (language == "ja") R.string.suzaku_cancel else R.string.suzaku_import))
    }
    L10n.select(context, "en")
    assertEquals("Import to Studio?", L10n.text(context, R.string.suzaku_import_to_question, "Studio"))
    L10n.select(context, "system")
    assertEquals("Cancel", L10n.text(context, R.string.suzaku_cancel))
  }

  @Test fun mapsSystemLocalesLikeTheJavaScriptCatalogs() {
    for ((tag, expected) in listOf("zh-CN" to "zh-Hans", "zh-TW" to "zh-Hant", "zh-Hant-HK" to "zh-Hant", "pt-PT" to "pt-BR", "fr-CA" to "fr", "nl-NL" to "en")) {
      assertEquals(tag, expected, L10n.resolve(Locale.forLanguageTag(tag)))
    }
  }

  @Test fun translatesOnlyWhatAMenuCommandShows() {
    L10n.select(context, "de")
    assertEquals("In den Papierkorb", L10n.command(context, "Move to Trash"))
    assertEquals("unknown", L10n.command(context, "unknown"))
  }
}
