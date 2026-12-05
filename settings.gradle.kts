rootProject.name = "aa-proxy-wireless"

pluginManagement {
	repositories {
		google {
			mavenContent {
				includeGroupAndSubgroups("androidx")
				includeGroupAndSubgroups("com.android")
				includeGroupAndSubgroups("com.google")
			}
		}
		mavenCentral()
		gradlePluginPortal()
	}
}

dependencyResolutionManagement {
	repositories {
		google {
			mavenContent {
				includeGroupAndSubgroups("androidx")
				includeGroupAndSubgroups("com.android")
				includeGroupAndSubgroups("com.google")
			}
		}
		mavenCentral()
	}
}

plugins {
	id("org.gradle.toolchains.foojay-resolver-convention") version "1.0.0"
}

include(":app")

// Optional local project in the local.properties `aa.certs.dir` directory
java.util
	.Properties()
	.apply { settingsDir.resolve("local.properties").takeIf { it.isFile }?.reader()?.use(::load) }
	.getProperty("aa.certs.dir")
	?.let(settingsDir::resolve)
	?.takeIf { it.resolve("build.gradle.kts").isFile }
	?.let {
		include(":certificates")
		project(":certificates").projectDir = it
	}
