import org.gradle.api.GradleException
import org.gradle.api.tasks.Exec

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

data class GameBuildConfig(
    val applicationId: String,
    val port: Int,
)

val games = mapOf(
    "official_server" to GameBuildConfig("com.example.langame.officialserver", 9001),
    "ws_server" to GameBuildConfig("com.example.langame.wsserver", 9003),
    "p2p" to GameBuildConfig("com.example.langame.p2pserver", 9005),
)
val game = providers.gradleProperty("game").orElse("official_server").get()
val gameConfig = games[game]
    ?: throw GradleException("Unknown -Pgame=$game. Expected one of: ${games.keys.joinToString()}")
val skipRustBuild = providers.gradleProperty("skipRustBuild").orNull?.toBoolean() ?: false
val rustAbis = providers.gradleProperty("rustAbis")
    .orNull
    ?.split(",")
    ?.map { it.trim() }
    ?.filter { it.isNotEmpty() }
    ?: listOf("arm64-v8a", "x86_64")
val rustWorkspaceDir = layout.projectDirectory.dir("../..")
val rustProjectDir = layout.projectDirectory.dir("../../rust")
val rustShareTypesDir = layout.projectDirectory.dir("../../share_type_public")
val rustJniLibsDir = layout.projectDirectory.dir("src/main/jniLibs")
val rustLibraries = rustAbis.map { rustJniLibsDir.file("$it/libws_server.so") }
val cargoBinDir = file("${System.getProperty("user.home")}/.cargo/bin")
val cargoFileName = if (System.getProperty("os.name").startsWith("Windows")) "cargo.exe" else "cargo"
val cargoExecutable = providers.gradleProperty("cargo")
    .orElse(cargoBinDir.resolve(cargoFileName).absolutePath)
    .get()

android {
    namespace = "com.example.langameserver"
    compileSdk = 35
    ndkVersion = "27.0.12077973"

    defaultConfig {
        applicationId = gameConfig.applicationId
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"

        buildConfigField("String", "GAME_ID", "\"$game\"")
        buildConfigField("String", "RUST_LIBRARY", "\"ws_server\"")
        buildConfigField("int", "SERVER_PORT", gameConfig.port.toString())

        ndk {
            abiFilters += rustAbis
        }
    }

    buildFeatures {
        buildConfig = true
    }

    sourceSets {
        getByName("main") {
            jniLibs.srcDir(rustJniLibsDir)
        }
    }
}

kotlin {
    jvmToolchain(17)
}

val buildRustGame by tasks.registering(Exec::class) {
    group = "rust"
    description = "Builds the $game Rust websocket server as Android native libraries."
    inputs.property("game", game)
    inputs.property("rustAbis", rustAbis)
    workingDir = rustWorkspaceDir.asFile
    val rustPath = listOf(cargoBinDir.absolutePath, System.getenv("PATH").orEmpty())
        .filter { it.isNotEmpty() }
        .joinToString(File.pathSeparator)
    environment("PATH", rustPath)
    commandLine(
        listOf(cargoExecutable, "ndk") +
            rustAbis.flatMap { listOf("-t", it) } +
            listOf(
                "--platform",
                "26",
                "-o",
                rustJniLibsDir.asFile.absolutePath,
                "build",
                "--manifest-path",
                rustWorkspaceDir.file("Cargo.toml").asFile.absolutePath,
                "-p",
                "ws_android_server",
                "--release",
                "--lib",
                "--no-default-features",
                "--features",
                game,
            ),
    )

    inputs.files(
        fileTree(rustWorkspaceDir) {
            include("Cargo.toml")
        },
        fileTree(rustProjectDir) {
            include("*/Cargo.toml")
            include("*/src/**/*.rs")
        },
        fileTree(rustShareTypesDir) {
            include("Cargo.toml")
            include("src/**/*.rs")
        },
    )
    outputs.files(rustLibraries)

    doFirst {
        rustJniLibsDir.asFile.deleteRecursively()
        rustJniLibsDir.asFile.mkdirs()
        val cargoNdkAvailable = runCatching {
            val cargoNdk = ProcessBuilder(cargoExecutable, "ndk", "--version")
                .redirectErrorStream(true)
                .apply { environment()["PATH"] = rustPath }
                .start()
            cargoNdk.waitFor() == 0
        }.getOrDefault(false)
        if (!cargoNdkAvailable) {
            throw GradleException(
                "cargo-ndk is required. Install it with `cargo install cargo-ndk`, " +
                    "or pass `-Pcargo=/path/to/cargo`.",
            )
        }
    }
}

if (!skipRustBuild) {
    tasks.named("preBuild") {
        dependsOn(buildRustGame)
    }
}
