plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
    id("org.jetbrains.kotlin.plugin.serialization")
}

// Only apply google-services plugin if config file exists (gitignored, not in repo)
if (file("../google-services.json").exists() || file("google-services.json").exists()) {
    apply(plugin = "com.google.gms.google-services")
}

android {
    namespace = "com.stablechannels.app"
    compileSdk = 36

    defaultConfig {
        applicationId = "com.stablechannels.app"
        minSdk = 26
        // Google Play requires target API 36+ from 2026-08-31 (evaluated across ALL
        // active tracks, not just production — a stale testing-track bundle targeting
        // 35 trips the requirement for the whole app).
        targetSdk = 36
        // Play has already consumed versionCodes 6 and 7 (0.9.5, released 2026-08-06
        // from the sheet-to-edge-fix branch); those bumps never landed on main, so
        // main's uploadable builds resumed at 8 (v0.9.6, 2026-09-03).
        versionCode = 11
        versionName = "0.10.0"
    }

    // Play upload signing. Reads STABLECHANNELS_UPLOAD_* Gradle properties
    // (kept out of the repo — set in ~/.gradle/gradle.properties, or via -P /
    // ORG_GRADLE_PROJECT_* env vars). When absent, release builds are unsigned
    // and Android Studio's "Generate Signed Bundle" dialog can sign instead.
    val uploadStoreFile = findProperty("STABLECHANNELS_UPLOAD_STORE_FILE") as String?
    if (uploadStoreFile != null) {
        signingConfigs {
            create("upload") {
                storeFile = file(uploadStoreFile)
                storePassword = findProperty("STABLECHANNELS_UPLOAD_STORE_PASSWORD") as String?
                keyAlias = findProperty("STABLECHANNELS_UPLOAD_KEY_ALIAS") as String?
                keyPassword = findProperty("STABLECHANNELS_UPLOAD_KEY_PASSWORD") as String?
            }
        }
    }

    // The LSP's HTTP API (push registration, channel-exists, stablecoin onboarding swaps #391),
    // exposed as BuildConfig.LSP_API_BASE_URL and BuildConfig.ONBOARDING_SWAP_BASE_URL.
    val lspApiProductionUrl = "https://stablechannels.com/api"

    buildTypes {
        debug {
            // Debug only: point every LSP API call at your own LSP (set the same LSP in
            // Settings → LSP so its channel and invoices go through it)
            //   ./gradlew installDebug -PlspApiBaseUrl=https://my-lsp.example/api
            // or only the onboarding swap API at a local LSP, e.g. from an emulator
            //   ./gradlew installDebug -PonboardingSwapUrl=http://10.0.2.2:3002/api/onboarding-swap
            val api = (findProperty("lspApiBaseUrl") as String?)?.trimEnd('/') ?: lspApiProductionUrl
            val swap = (findProperty("onboardingSwapUrl") as String?) ?: "$api/onboarding-swap"
            buildConfigField("String", "LSP_API_BASE_URL", "\"$api\"")
            buildConfigField("String", "ONBOARDING_SWAP_BASE_URL", "\"$swap\"")
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
            signingConfig = signingConfigs.findByName("upload")
            // Release never takes an override.
            buildConfigField("String", "LSP_API_BASE_URL", "\"$lspApiProductionUrl\"")
            buildConfigField(
                "String",
                "ONBOARDING_SWAP_BASE_URL",
                "\"$lspApiProductionUrl/onboarding-swap\"",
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
        compose = true
        buildConfig = true
    }

    testOptions {
        unitTests.isIncludeAndroidResources = true
    }
}

dependencies {
    // LDK Node — toneloc/ldk-node fork (splice + close fixes, LDK 0.3), version 0.7.5.
    // Pulled from the fork's GitHub release via the Ivy repo in settings.gradle.kts,
    // mirroring how iOS pulls the xcframework through SwiftPM.
    implementation("org.lightningdevkit:ldk-node-android:0.7.5@aar")
    // The @aar dependency carries no POM, so its transitive deps are declared explicitly:
    implementation(
        "net.java.dev.jna:jna:5.17.0@aar"
    ) // loads libldk_node.so via JNA; 5.17+ is 16 KB page aligned (Play requirement)
    implementation("org.slf4j:slf4j-api:1.7.30")
    implementation("androidx.appcompat:appcompat:1.4.0")

    // Compose BOM
    val composeBom = platform("androidx.compose:compose-bom:2024.12.01")
    implementation(composeBom)
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-graphics")
    implementation("androidx.compose.ui:ui-tooling-preview")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-extended")
    testImplementation(composeBom)
    testImplementation("androidx.compose.ui:ui-test-junit4")
    debugImplementation("androidx.compose.ui:ui-test-manifest")

    // Navigation
    implementation("androidx.navigation:navigation-compose:2.8.5")

    // Lifecycle / ViewModel
    implementation("androidx.lifecycle:lifecycle-viewmodel-compose:2.8.7")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.8.7")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.8.7")

    // Activity
    implementation("androidx.activity:activity-compose:1.9.3")

    // Core
    implementation("androidx.core:core-ktx:1.15.0")

    // Kotlin Serialization
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json:1.7.3")

    // Coroutines
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.9.0")

    // QR code generation
    implementation("com.google.zxing:core:3.5.3")

    // QR code scanning
    implementation("com.journeyapps:zxing-android-embedded:4.3.0")

    // Keys and signing to move funds a force close left on chain after the channel data is lost
    // (#364). Same libraries as Phoenix; secp256k1-kmp 0.19+ ships 16 KB page aligned libraries.
    implementation("fr.acinq.bitcoin:bitcoin-kmp-jvm:0.26.0")
    implementation("fr.acinq.secp256k1:secp256k1-kmp-jni-android:0.19.0")

    // OkHttp for network calls
    implementation("com.squareup.okhttp3:okhttp:4.12.0")

    // Charts
    implementation("io.github.bytebeats:compose-charts:0.2.1")

    // Firebase
    implementation(platform("com.google.firebase:firebase-bom:33.7.0"))
    implementation("com.google.firebase:firebase-messaging-ktx")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-play-services:1.9.0")

    // Biometric authentication
    implementation("androidx.biometric:biometric:1.2.0-alpha05")

    // CameraX
    implementation("androidx.camera:camera-camera2:1.4.1")
    implementation("androidx.camera:camera-lifecycle:1.4.1")
    implementation("androidx.camera:camera-view:1.4.1")

    // In-app browser
    implementation("androidx.browser:browser:1.8.0")

    // ML Kit Barcode Scanning
    implementation("com.google.mlkit:barcode-scanning:17.3.0")

    // Unit tests
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.mockito:mockito-core:5.12.0")
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.9.0")
    testImplementation("org.robolectric:robolectric:4.16.1")
    testImplementation("com.squareup.okhttp3:mockwebserver:4.12.0")
    testImplementation("fr.acinq.secp256k1:secp256k1-kmp-jni-jvm:0.19.0")
}

// The app's own force close (#456) uses a Rust library that is built, not committed.
val forceCloseFiles =
    listOf(
        file("src/main/jniLibs/arm64-v8a/libsc_force_close.so"),
        file("src/main/java/uniffi/sc_force_close/sc_force_close.kt"),
    )
val checkForceCloseLibrary by
    tasks.registering {
        doLast {
            check(forceCloseFiles.all { it.exists() }) {
                "Run mobile/force-close/build-android.sh first: it builds the force close library."
            }
        }
    }
tasks.named("preBuild") { dependsOn(checkForceCloseLibrary) }
