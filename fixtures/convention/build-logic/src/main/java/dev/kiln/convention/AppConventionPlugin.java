package dev.kiln.convention;

import com.android.build.api.dsl.ApplicationExtension;
import org.gradle.api.Plugin;
import org.gradle.api.Project;

/** Applies AGP's application plugin, the way nowinandroid's build-logic does. */
public class AppConventionPlugin implements Plugin<Project> {
    @Override
    public void apply(Project project) {
        project.getPluginManager().apply("com.android.application");
        ApplicationExtension android = project.getExtensions().getByType(ApplicationExtension.class);
        android.setCompileSdk(36);
        android.getDefaultConfig().setMinSdk(26);
        android.getDefaultConfig().setTargetSdk(36);
    }
}
