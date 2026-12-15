// A Java class plugin: no kotlin-dsl, so it builds offline from the caches fixtures/multi fills.
plugins { `java-gradle-plugin` }
dependencies { implementation("com.android.tools.build:gradle:8.13.0") }
gradlePlugin {
    plugins.create("app") {
        id = "kiln.convention.app"
        implementationClass = "dev.kiln.convention.AppConventionPlugin"
    }
}
