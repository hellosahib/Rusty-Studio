import javax.inject.Inject
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.build.event.BuildEventsListenerRegistry
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskSkippedResult
import org.gradle.tooling.events.task.TaskSuccessResult

// Kiln's Gradle init script: one KILN-TASK line per task, plus the daemon's pid once per build.
// Configuration-cache safe: the shared build service is created at execution time, also on reuse.
abstract class KilnTaskTimer : BuildService<BuildServiceParameters.None>, OperationCompletionListener {
  init { println("KILN-DAEMON ${ProcessHandle.current().pid()}") }
  override fun onFinish(event: FinishEvent) {
    if (event is TaskFinishEvent) {
      val r = event.result
      // UP-TO-DATE and FROM-CACHE feed gate G3 (how often a run did no work).
      val kind = when (r) {
        is TaskSkippedResult -> "SKIPPED"
        is TaskFailureResult -> "FAILED"
        is TaskSuccessResult -> if (r.isFromCache) "FROM-CACHE" else if (r.isUpToDate) "UP-TO-DATE" else "EXECUTED"
        else -> r.javaClass.simpleName
      }
      println("KILN-TASK ${event.descriptor.taskPath} ${r.startTime} ${r.endTime} $kind")
    }
  }
}
abstract class KilnTrace @Inject constructor(private val registry: BuildEventsListenerRegistry) : Plugin<Gradle> {
  override fun apply(gradle: Gradle) {
    // Init scripts run for every build in a composite (e.g. an included build-logic), and the
    // listener sees every task of the build tree: register once, from the root build only.
    if (gradle.parent != null) return
    val svc = gradle.sharedServices.registerIfAbsent("kilnTaskTimer", KilnTaskTimer::class.java) {}
    registry.onTaskCompletion(svc)
  }
}
apply<KilnTrace>()
