package com.vectorzero.nexus.host

/**
 * Entry points into the Rust library (`crates/android-browser`). The library
 * is built by `cargo ndk` as part of packaging the app, see `app/build.gradle.kts`.
 */
object NativeHost {
    init {
        System.loadLibrary("nexus_android_browser")
    }

    /**
     * Runs the whole Rust storage stack against [bridge] and reports.
     * Returns "PASS" and one line per check, or "FAIL: <reason>"; it does not throw.
     * Writes scratch data below [cacheDir] and the clock stores below [stateDir].
     */
    external fun selfTest(bridge: SafIoBridge, cacheDir: String, stateDir: String): String
}
