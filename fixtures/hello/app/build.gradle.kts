plugins { id("com.android.application"); id("org.jetbrains.kotlin.android") }
android {
    namespace = "dev.kiln.hello"
    compileSdk = 36
    defaultConfig { applicationId = "dev.kiln.hello"; minSdk = 26; targetSdk = 36; versionCode = 1; versionName = "1.0" }
}
kotlin { jvmToolchain(17) }
