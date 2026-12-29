plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

fun resolveClientVersion(): String {
    System.getenv("XP_CLIENT_VERSION")?.takeIf { it.isNotBlank() }?.let { return it }
    val cargoToml = file("../../crates/xp-client-android/Cargo.toml")
    if (cargoToml.isFile) {
        val match = Regex("""(?m)^version\s*=\s*"([^"]+)"""").find(cargoToml.readText())
        if (match != null) {
            return match.groupValues[1]
        }
    }
    return "0.2.0"
}

android {
    namespace = "cc.ivanli.xp.client"
    compileSdk = 35

    defaultConfig {
        applicationId = "cc.ivanli.xp.client"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = resolveClientVersion()

        ndk {
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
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

    sourceSets["main"].jniLibs.srcDirs("src/main/jniLibs")
}

dependencies {
    implementation("androidx.core:core-ktx:1.15.0")
}
