plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
}

val targetPlatformToAbi = mapOf(
    "android-arm" to "armeabi-v7a",
    "android-arm64" to "arm64-v8a",
    "android-x64" to "x86_64",
    "android-x86" to "x86",
)

val supportedNativeAbis = listOf("armeabi-v7a", "arm64-v8a", "x86_64")

val requestedNativeAbis: List<String> = providers.gradleProperty("target-platform").orNull
    ?.split(",")
    ?.mapNotNull { targetPlatformToAbi[it.trim()] }
    ?.distinct()
    .orEmpty()

val activeNativeAbis: List<String> =
    if (requestedNativeAbis.isNotEmpty()) requestedNativeAbis else supportedNativeAbis

android {
    namespace = "com.follow.clashx.core"
    compileSdk = 37
    ndkVersion = "28.2.13676358"

    defaultConfig {
        minSdk = 23
        ndk {
            abiFilters += activeNativeAbis
        }
    }

    buildTypes {
        release {
            isJniDebuggable = false
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
    }

    sourceSets {
        getByName("main") {
            jniLibs.srcDirs("src/main/jniLibs")
        }
    }

    externalNativeBuild {
        cmake {
            path("src/main/cpp/CMakeLists.txt")
            version = "3.22.1"
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}
dependencies {
    implementation("androidx.annotation:annotation-jvm:1.11.0")
}

val syncNativeLibs by tasks.register<Sync>("syncNativeLibs") {
    from("../../libclash/android") {
        exclude("includes/**")
        for (abi in activeNativeAbis) {
            include("$abi/**")
        }
    }
    into("src/main/jniLibs")
}

val syncNativeIncludes by tasks.register<Copy>("syncNativeIncludes") {
    from("../../libclash/android/includes") {
        for (abi in activeNativeAbis) {
            include("$abi/**")
        }
    }
    into("src/main/cpp/includes")
}

val copyNativeLibs by tasks.register("copyNativeLibs") {
    dependsOn(syncNativeLibs, syncNativeIncludes)
}

afterEvaluate {
    tasks.named("preBuild") {
        dependsOn(copyNativeLibs)
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    }
}
