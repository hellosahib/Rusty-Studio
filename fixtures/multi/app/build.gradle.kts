plugins { id("com.android.application"); id("org.jetbrains.kotlin.android") }
android {
    namespace = "dev.kiln.multi"
    compileSdk = 36
    defaultConfig { applicationId = "dev.kiln.multi"; minSdk = 26; targetSdk = 36; versionCode = 1; versionName = "1.0" }
    flavorDimensions += "tier"
    productFlavors {
        create("free") { dimension = "tier"; applicationIdSuffix = ".free" }
        create("paid") { dimension = "tier" }
    }
}
kotlin { jvmToolchain(17) }
dependencies { implementation(project(":core")) }
