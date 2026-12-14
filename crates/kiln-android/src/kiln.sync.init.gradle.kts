import groovy.json.JsonOutput
import org.gradle.tooling.provider.model.ToolingModelBuilderRegistry

// Kiln's sync init script (run with --no-configuration-cache: the task reads the project at
// execution time). Same technique as `android describe`: when AGP's AndroidBasePlugin lands on a
// project, register a task that asks the tooling-model registry for AGP's v2 models and writes
// each to build/kiln/<Model>.json. One line per file: KILN-MODEL <path> <model> <abs-path>; a
// failing model prints KILN-MODEL-ERROR <path> <message> and the rest carry on.
val kilnModels = listOf("BasicAndroidProject", "AndroidProject", "AndroidDsl", "Versions")
val kilnPlugins = listOf(
  "com.android.application", "com.android.library", "com.android.dynamic-feature",
  "com.android.kotlin.multiplatform.library",
)

gradle.allprojects {
  val p = this
  plugins.whenPluginAdded {
    if (javaClass.name == "com.android.build.gradle.api.AndroidBasePlugin" && p.tasks.findByName("kilnDumpModels") == null) {
      p.tasks.register("kilnDumpModels") {
        onlyIf { kilnPlugins.any { p.plugins.hasPlugin(it) } }
        doLast {
          val registry = (p as org.gradle.api.internal.project.ProjectInternal).services.get(ToolingModelBuilderRegistry::class.java)
          val dir = p.layout.buildDirectory.dir("kiln").get().asFile
          dir.mkdirs()
          for (m in kilnModels) {
            try {
              val name = "com.android.builder.model.v2.models.$m"
              val model = registry.getBuilder(name).buildAll(name, p)
              val f = File(dir, "$m.json")
              f.writeText(JsonOutput.toJson(model))
              println("KILN-MODEL ${p.path} $m ${f.absolutePath}")
            } catch (e: Throwable) {
              println("KILN-MODEL-ERROR ${p.path} $m: ${(e.message ?: e.javaClass.name).replace('\n', ' ')}")
            }
          }
        }
      }
    }
  }
}
