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
      // Only when asked (`kiln deps`): VariantDependencies resolves the variant's classpaths, so
      // it is slow. `-Pkiln.variant=<v>` picks the variant. The builder takes AGP's
      // ModelBuilderParameter, an interface of bean properties; a proxy over a map stands in for
      // the one the tooling API would make. Test classpaths are skipped: only main is shown.
      p.tasks.register("kilnDumpDependencies") {
        onlyIf { kilnPlugins.any { p.plugins.hasPlugin(it) } }
        doLast {
          val variant = p.findProperty("kiln.variant")?.toString() ?: error("-Pkiln.variant is required")
          val m = "VariantDependencies"
          try {
            val registry = (p as org.gradle.api.internal.project.ProjectInternal).services.get(ToolingModelBuilderRegistry::class.java)
            val name = "com.android.builder.model.v2.models.$m"
            // getBuilder wraps AGP's builder in Gradle's lenient one, which hides the parameter
            // type; the wrapped builder is its one ToolingModelBuilder field.
            // ponytail: Gradle internals; a Gradle that renames it gives KILN-MODEL-ERROR, not a crash.
            var b: Any = registry.getBuilder(name)
            if (b !is org.gradle.tooling.provider.model.ParameterizedToolingModelBuilder<*>) {
              val f = b.javaClass.declaredFields.first { org.gradle.tooling.provider.model.ToolingModelBuilder::class.java.isAssignableFrom(it.type) }
              f.isAccessible = true
              b = f.get(b)
            }
            @Suppress("UNCHECKED_CAST")
            val builder = b as org.gradle.tooling.provider.model.ParameterizedToolingModelBuilder<Any>
            val type = builder.parameterType
            val values = mutableMapOf<String, Any?>("variantName" to variant)
            val param = java.lang.reflect.Proxy.newProxyInstance(type.classLoader, arrayOf(type)) { self, method, args ->
              val n = method.name
              val key = n.removePrefix("set").removePrefix("get").removePrefix("is").replaceFirstChar { it.lowercase() }
              when {
                n == "toString" -> "KilnModelBuilderParameter$values"
                n == "hashCode" -> System.identityHashCode(self)
                n == "equals" -> self === args?.get(0)
                n.startsWith("set") -> { values[key] = args?.get(0); null }
                key in values -> values[key]
                method.returnType == java.lang.Boolean.TYPE -> key.startsWith("dontBuild") && key != "dontBuildRuntimeClasspath"
                Map::class.java.isAssignableFrom(method.returnType) -> emptyMap<String, Boolean>()
                else -> null
              }
            }
            val model = builder.buildAll(name, param, p)
            // Written by hand, not JsonOutput.toJson(model): a library's node is shared by every
            // parent, and the bean walk copies its subtree under each one (160 MB for the stock
            // Compose template). Each tree gives a library's children once; a repeat is marked.
            fun get(o: Any?, n: String): Any? = o?.let { it.javaClass.getMethod(n).invoke(it) }
            fun tree(items: Any?): List<Map<String, Any?>> {
              val seen = HashSet<String>()
              fun walk(l: Any?): List<Map<String, Any?>> = (l as? List<*>).orEmpty().map { g ->
                val key = get(g, "getKey").toString()
                val kids = get(g, "getDependencies") as? List<*>
                // Gradle's "(*)": only a repeat that had children to leave out.
                val first = kids.isNullOrEmpty() || seen.add(key)
                mapOf(
                  "key" to key,
                  "requestedCoordinates" to get(g, "getRequestedCoordinates")?.toString(),
                  "dependencies" to if (first) walk(kids) else emptyList(),
                  "repeat" to !first,
                )
              }
              return walk(items)
            }
            val main = get(model, "getMainArtifact")
            val libs = (get(model, "getLibraries") as? Map<*, *>).orEmpty().map { (k, l) ->
              val info = get(l, "getLibraryInfo")
              k.toString() to mapOf(
                "type" to get(l, "getType")?.toString(),
                "artifact" to mapOf("absolutePath" to (get(l, "getArtifact") as? File)?.absolutePath),
                "libraryInfo" to info?.let { mapOf("group" to get(it, "getGroup"), "name" to get(it, "getName"), "version" to get(it, "getVersion")) },
                "projectInfo" to get(l, "getProjectInfo")?.let { mapOf("projectPath" to get(it, "getProjectPath")) },
              )
            }.toMap()
            val out = mapOf(
              "libraries" to libs,
              "mainArtifact" to mapOf(
                "compileDependencies" to tree(get(main, "getCompileDependencies")),
                "runtimeDependencies" to tree(get(main, "getRuntimeDependencies")),
                "unresolvedDependencies" to (get(main, "getUnresolvedDependencies") as? List<*>).orEmpty().map { mapOf("name" to get(it, "getName"), "cause" to get(it, "getCause")) },
              ),
            )
            val dir = p.layout.buildDirectory.dir("kiln").get().asFile
            dir.mkdirs()
            val f = File(dir, "$m-$variant.json")
            f.writeText(JsonOutput.toJson(out))
            println("KILN-MODEL ${p.path} $m-$variant ${f.absolutePath}")
          } catch (e: Throwable) {
            println("KILN-MODEL-ERROR ${p.path} $m-$variant: ${(e.message ?: e.javaClass.name).replace('\n', ' ')}")
          }
          // The model leaves GraphItem.requestedCoordinates null on a version conflict (AGP
          // 8.13), so the requested versions come from Gradle's resolution result of the same,
          // already resolved, classpaths: one {from, requested, selected} per edge that differs.
          try {
            fun id(c: org.gradle.api.artifacts.component.ComponentIdentifier) =
              (c as? org.gradle.api.artifacts.component.ProjectComponentIdentifier)?.projectPath ?: c.displayName
            fun edges(conf: String) = p.configurations.findByName(conf)?.incoming?.resolutionResult?.allDependencies.orEmpty()
              .filterIsInstance<org.gradle.api.artifacts.result.ResolvedDependencyResult>()
              .mapNotNull { d ->
                val req = d.requested as? org.gradle.api.artifacts.component.ModuleComponentSelector
                val sel = d.selected.id as? org.gradle.api.artifacts.component.ModuleComponentIdentifier
                val same = req?.moduleIdentifier == sel?.moduleIdentifier && req?.version == sel?.version
                if (d.isConstraint || req == null || sel == null || same) null
                else mapOf("from" to id(d.from.id), "requested" to req.displayName, "selected" to sel.displayName)
              }
            val dir = p.layout.buildDirectory.dir("kiln").get().asFile
            val f = File(dir, "Requested-$variant.json")
            f.writeText(JsonOutput.toJson(mapOf(
              "compile" to edges("${variant}CompileClasspath"),
              "runtime" to edges("${variant}RuntimeClasspath"),
            )))
            println("KILN-MODEL ${p.path} Requested-$variant ${f.absolutePath}")
          } catch (e: Throwable) {
            println("KILN-MODEL-ERROR ${p.path} Requested-$variant: ${(e.message ?: e.javaClass.name).replace('\n', ' ')}")
          }
        }
      }
    }
  }
}
