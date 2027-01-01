import com.android.build.api.variant.HostTestBuilder
import java.util.Properties
import org.gradle.api.file.SourceDirectorySet

plugins {
	alias(libs.plugins.androidApplication)
	alias(libs.plugins.composeMultiplatform)
	alias(libs.plugins.composeCompiler)
	alias(libs.plugins.protobuf)
}

val localProps =
	Properties().apply {
		rootProject
			.file("local.properties")
			.takeIf { it.isFile }
			?.inputStream()
			?.use { load(it) }
	}

val targetAbi = (findProperty("aaproxy.abi") as String?) ?: "arm64-v8a"
val coreTarget =
	when (targetAbi) {
		"arm64-v8a" -> "aarch64-linux-android"
		"x86_64" -> "x86_64-linux-android"
		else -> throw GradleException("Unsupported aaproxy.abi: $targetAbi")
	}

android {
	namespace = "me.aap.aaproxy"
	compileSdk {
		val (major, minor) =
			libs.versions.android.compileSdk
				.get()
				.split('.')
				.map(String::toInt)
		version = release(major) { minorApiLevel = minor }
	}
	ndkVersion =
		libs.versions.android.ndk
			.get()

	defaultConfig {
		applicationId = "me.aap.aaproxy"
		minSdk =
			libs.versions.android.minSdk
				.get()
				.toInt()
		targetSdk =
			libs.versions.android.targetSdk
				.get()
				.toInt()
		versionCode = 5
		versionName = "1.0.4"
		testInstrumentationRunner = "me.aap.aaproxy.DhuDriver"
		ndk { abiFilters += targetAbi }
	}

	if (localProps["storeFile"] != null) {
		signingConfigs {
			create("release") {
				storeFile = file(localProps["storeFile"] as String)
				storePassword = localProps.getProperty("storePassword")
				keyAlias = localProps.getProperty("keyAlias")
				keyPassword = localProps.getProperty("keyPassword")
			}
		}
	}

	buildTypes {
		getByName("debug") {
			if (localProps["storeFile"] != null) {
				signingConfig = signingConfigs.getByName("release")
			}
		}
		getByName("release") {
			isMinifyEnabled = true
			isShrinkResources = true
			proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
			if (localProps["storeFile"] != null) {
				signingConfig = signingConfigs.getByName("release")
			}
		}
	}

	compileOptions {
		sourceCompatibility = JavaVersion.VERSION_17
		targetCompatibility = JavaVersion.VERSION_17
	}

	// Compose Preview packages resources through unit tests
	testOptions.unitTests.isIncludeAndroidResources = true

	// protobuf-javalite's own .proto files and descriptors: not used at run time
	packaging.resources.excludes += listOf("google/protobuf/*.proto", "core/java_features_proto-descriptor-set.proto.bin")

	// The app parses only the navigation channel's messages; the other messages are the core's
	sourceSets.named("main") {
		(this as ExtensionAware).extensions.configure<SourceDirectorySet>("proto") {
			srcDir(rootProject.file("core/protos"))
			include("nav_events.proto")
		}
	}
}

/** Packages the TLS certificates as `assets/certs/<name>.pem`. */
abstract class BundleCerts : DefaultTask() {
	@get:InputFiles
	@get:PathSensitive(PathSensitivity.NAME_ONLY)
	abstract val sources: ListProperty<File>

	@get:OutputDirectory
	abstract val output: DirectoryProperty

	@TaskAction
	fun bundle() {
		val dir = output.get().dir("certs").asFile
		sources.get().forEach { src ->
			if (!src.isFile) throw GradleException("Certificate not found: $src")
			src.copyTo(dir.resolve(src.name), overwrite = true)
		}
	}
}

val bundleCerts =
	tasks.register<BundleCerts>("bundleCerts") {
		// Lazy, so the project configures without the certificates
		sources.set(
			provider {
				val dir = localProps.getProperty("aa.certs.dir") ?: throw GradleException("Set aa.certs.dir in local.properties")
				listOf("hu_cert", "hu_key", "md_cert", "md_key").map { rootProject.file("$dir/$it.pem") }
			},
		)
	}

// AGP 9 enables unit tests for debug only; Compose Preview needs them on every variant
androidComponents {
	beforeVariants { it.hostTests[HostTestBuilder.UNIT_TEST_TYPE]?.enable = true }
	onVariants { it.sources.assets?.addGeneratedSourceDirectory(bundleCerts, BundleCerts::output) }
}

kotlin {
	compilerOptions {
		jvmTarget = org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17
	}
}

protobuf {
	protoc { artifact = libs.protobuf.protoc.get().toString() }
	generateProtoTasks {
		all().configureEach { builtins { create("java") { option("lite") } } }
	}
}

// Rust core (P/core) -> libaaproxy.so for targetAbi (default arm64-v8a).
val coreLibs =
	layout.buildDirectory
		.dir("generated/core/jniLibs")
		.get()
		.asFile
android.sourceSets["main"].jniLibs.directories += coreLibs.path
val coreBuild =
	tasks.register<Exec>("cargoCore") {
		val out =
			layout.buildDirectory
				.dir("cargo")
				.get()
				.asFile
		val os = System.getProperty("os.name").lowercase()
		val windows = os.startsWith("windows")
		val host =
			when {
				windows -> "windows-x86_64"
				os.startsWith("mac") -> "darwin-x86_64"
				else -> "linux-x86_64"
			}
		val bin =
			androidComponents.sdkComponents.sdkDirectory.get().asFile.resolve(
				"ndk/${libs.versions.android.ndk.get()}/toolchains/llvm/prebuilt/$host/bin",
			)
		// On Windows the NDK's per-API clang wrappers are .cmd scripts
		val clang = bin.resolve("$coreTarget${libs.versions.android.minSdk.get()}-clang" + if (windows) ".cmd" else "").path
		val prefix = "CARGO_TARGET_${coreTarget.uppercase().replace('-', '_')}"
		val cc = coreTarget.replace('-', '_')
		workingDir(rootProject.file("core"))
		environment("CARGO_TARGET_DIR", out.path)
		environment("${prefix}_LINKER", clang)
		environment("${prefix}_RUSTFLAGS", "-C link-arg=-Wl,-z,max-page-size=16384")
		// ring builds C/asm through the cc crate.
		environment("CC_$cc", clang)
		environment("AR_$cc", bin.resolve("llvm-ar" + if (windows) ".exe" else "").path)
		commandLine("cargo", "build", "--release", "--locked", "--target", coreTarget)
		doLast {
			coreLibs.deleteRecursively()
			out
				.resolve("$coreTarget/release/libaaproxy.so")
				.copyTo(coreLibs.resolve("$targetAbi/libaaproxy.so"), overwrite = true)
		}
	}

tasks.named("preBuild") {
	dependsOn(coreBuild)
}

dependencies {
	implementation(libs.androidx.activity.compose)
	implementation(libs.compose.foundation)
	implementation(libs.compose.material3)
	implementation(libs.compose.ui)
	implementation(libs.protobuf.javalite)
	testImplementation(libs.junit)
}
