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

    /**
     * Starts the host: a TLS gRPC file server over [bridge], discovery, and the
     * pairing listener, which asks [approver] before trusting a new device.
     * Identity, TLS material, paired devices and clock stores live in [configDir].
     * Returns "ok <device id> <token>" or "error <message>". Only one host can run.
     */
    external fun start(
        bridge: SafIoBridge,
        approver: HostApprover,
        configDir: String,
        cacheDir: String,
        displayName: String,
        port: Int,
    ): String

    /** Why the host last failed after starting, or an empty string. */
    external fun lastError(): String

    /** Stops the host started by [start] and waits for it. Safe to call when it is not running. */
    external fun stop()
}

/**
 * Asked, on a native thread, when a device wants to pair. Blocks until the person
 * answers; anything other than `true` (including an exception) is a denial.
 * Rust calls this by name and signature, `approve(String, String): boolean`.
 */
fun interface HostApprover {
    fun approve(deviceName: String, code: String): Boolean
}
