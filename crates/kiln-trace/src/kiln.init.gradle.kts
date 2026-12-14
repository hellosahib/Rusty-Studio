import javax.inject.Inject
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.build.event.BuildEventsListenerRegistry
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFinishEvent

// Kiln's Gradle init script: one KILN-TASK line per task, plus the daemon's pid once per build.
// Configuration-cache safe: the shared build service is created at execution time, also on reuse.
abstract class KilnTaskTimer : BuildService<BuildServiceParameters.None>, OperationCompletionListener {
  init { println("KILN-DAEMON ${ProcessHandle.current().pid()}") }
  override fun onFinish(event: FinishEvent) {
    if (event is TaskFinishEvent) {
      val r = event.result
      println("KILN-TASK ${event.descriptor.taskPath} ${r.startTime} ${r.endTime} ${r.javaClass.simpleName}")
    }
  }
}
abstract class KilnTrace @Inject constructor(private val registry: BuildEventsListenerRegistry) : Plugin<Gradle> {
  override fun apply(gradle: Gradle) {
    val svc = gradle.sharedServices.registerIfAbsent("kilnTaskTimer", KilnTaskTimer::class.java) {}
    registry.onTaskCompletion(svc)
  }
}
apply<KilnTrace>()
