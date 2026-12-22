import com.google.protobuf.gradle.*

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("com.google.protobuf")
}

android {
    namespace = "com.vectorzero.nexus"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.vectorzero.nexus"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    buildFeatures {
        viewBinding = true
    }

    sourceSets["main"].proto {
        srcDir("../../crates/proto/proto")
    }
}

protobuf {
    protoc {
        artifact = "com.google.protobuf:protoc:4.29.3"
    }
    plugins {
        id("grpc") {
            artifact = "io.grpc:protoc-gen-grpc-java:1.68.1"
        }
        id("grpckt") {
            artifact = "io.grpc:protoc-gen-grpc-kotlin:1.4.1:jdk8@jar"
        }
    }
    generateProtoTasks {
        all().forEach { task ->
            task.builtins {
                id("java") {    // REQUIRED: generates the base Java classes
                    option("lite")
                }
                id("kotlin") {  // generates Kotlin extension DSL on top
                    option("lite")
                }
            }
            task.plugins {
                id("grpc") {    // Java gRPC service stubs
                    option("lite")
                }
                id("grpckt") {  // Kotlin coroutine stubs
                    option("lite")
                }
            }
        }
    }
}

// The Rust library (crates/android-browser) is built with cargo-ndk and packaged as a
// jniLib. It only runs when the APK or its test APK is assembled, so the plain unit
// tests do not need a Rust toolchain. Skip it with -PskipNative for a UI-only build.
val rustJniLibs = layout.buildDirectory.dir("rustJniLibs")
val buildRust by tasks.registering(Exec::class) {
    val repo = rootDir.parentFile
    workingDir = repo
    environment("ANDROID_NDK_HOME", System.getenv("ANDROID_NDK_HOME")
        ?: File(System.getenv("ANDROID_HOME") ?: "${System.getProperty("user.home")}/Android/Sdk", "ndk")
            .listFiles()?.filter { File(it, "source.properties").isFile }?.maxByOrNull { it.name }?.absolutePath ?: "")
    commandLine(
        "cargo", "ndk", "-t", "arm64-v8a", "-o", rustJniLibs.get().asFile.absolutePath,
        "build", "--release", "-p", "nexus-android-browser",
    )
    inputs.files(fileTree(File(repo, "crates")) { exclude("**/target/**") })
    inputs.file(File(repo, "Cargo.lock"))
    outputs.dir(rustJniLibs)
    onlyIf { !project.hasProperty("skipNative") }
}
android.sourceSets["main"].jniLibs.srcDir(rustJniLibs)
tasks.matching { it.name.startsWith("merge") && it.name.endsWith("JniLibFolders") }
    .configureEach { dependsOn(buildRust) }

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")
    implementation("androidx.appcompat:appcompat:1.7.0")
    implementation("androidx.activity:activity-ktx:1.9.3")
    implementation("androidx.recyclerview:recyclerview:1.3.2")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.8.7")
    implementation("androidx.lifecycle:lifecycle-viewmodel-ktx:2.8.7")
    implementation("com.google.android.material:material:1.12.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.9.0")

    implementation("io.grpc:grpc-kotlin-stub:1.4.1")
    implementation("io.grpc:grpc-android:1.68.1")
    implementation("io.grpc:grpc-okhttp:1.68.1")
    implementation("io.grpc:grpc-protobuf-lite:1.68.1")
    implementation("com.google.protobuf:protobuf-kotlin-lite:4.29.3")

    testImplementation("junit:junit:4.13.2")

    androidTestImplementation("androidx.test:runner:1.6.2")
    androidTestImplementation("androidx.test.ext:junit:1.2.1")
}
