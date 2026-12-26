import java.util.Properties

plugins {
  id("com.android.application")
  id("org.jetbrains.kotlin.android")
  id("com.margelo.nitroui")
}

val localDebugKeystore: File = file("debug.keystore")
val debugKeystoreFile: File = if (localDebugKeystore.isFile) {
  localDebugKeystore
} else {
  val nitro = Properties()
  rootProject.file("../.nitro/android/paths.properties").reader(Charsets.UTF_8).use { nitro.load(it) }
  val cliDirectory = requireNotNull(nitro.getProperty("cliDirectory")) {
    "Missing cliDirectory in ../.nitro/android/paths.properties"
  }
  File(cliDirectory, "android/project/app/debug.keystore")
}

android {
  namespace = "jp.lipphardt.phoenix"
  compileSdk = 36
  ndkVersion = "29.0.14206865"
  defaultConfig {
    applicationId = "com.lipphardt.suzaku"
    minSdk = 26
    targetSdk = 36
    versionCode = 2
    versionName = "0.1.1"
  }
  signingConfigs {
    getByName("debug") {
      storeFile = debugKeystoreFile
      storePassword = "android"
      keyAlias = "androiddebugkey"
      keyPassword = "android"
    }
    if (localDebugKeystore.isFile) {
      create("releaseLocal") {
        storeFile = localDebugKeystore
        storePassword = "android"
        keyAlias = "androiddebugkey"
        keyPassword = "android"
      }
    }
  }
  // The language can be chosen inside the app, so store installs need every language, not only the phone's.
  bundle { language { enableSplit = false } }
  buildTypes {
    getByName("debug") {
      signingConfig = signingConfigs.getByName("debug")
    }
    getByName("release") {
      isMinifyEnabled = true
      isShrinkResources = true
      proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
      // Caution! In production, you need to generate your own keystore file.
      // See https://developer.android.com/studio/publish/app-signing.
      signingConfig = signingConfigs.findByName("releaseLocal")
    }
  }
}

// The demo clips live with the iOS target (ios/NitroUI/study-N.mp4); Android packages the same files as assets.
val demoVideos = layout.buildDirectory.dir("generated/demoVideos")
val copyDemoVideos = tasks.register<Copy>("copyDemoVideos") {
  from(rootProject.file("../ios/NitroUI")) { include("study-*.mp4") }
  into(demoVideos)
}
// Use the task's output as the source, including for the release lint model.
android.sourceSets.getByName("main").assets.srcDir(copyDemoVideos)
tasks.matching { it.name.matches(Regex("merge.*Assets")) || it.name.contains("lint", ignoreCase = true) }
  .configureEach { dependsOn(copyDemoVideos) }

val includeFunscript = System.getenv("SUZAKU_INCLUDE_FUNSCRIPT")?.trim()?.lowercase() in setOf("1", "true", "yes")
tasks.matching { it.name.startsWith("bundle") && it.name.endsWith("JavaScript") }.configureEach {
  inputs.property("suzakuIncludeFunscript", includeFunscript)
}

dependencies {
  val runtime = project(":runtime")
  implementation(runtime)
}
