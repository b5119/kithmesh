package com.vectorzero.nexus.host

import android.provider.DocumentsContract
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith

/**
 * The whole stack on the device: the Rust storage code (Synced over SafBackend
 * over JniSafIo) calling this app's Kotlin [SafIoBridge] through JNI, against a
 * real DocumentsProvider. This is the only test that crosses the JNI boundary.
 */
@RunWith(AndroidJUnit4::class)
class NativeHostInstrumentedTest {
    private lateinit var base: File
    private lateinit var scratch: File
    private lateinit var tree: AndroidDocTree

    @Before fun setUp() {
        val ctx = InstrumentationRegistry.getInstrumentation().targetContext
        base = FileBackedProvider.baseDir(ctx)
        base.deleteRecursively()
        base.mkdirs()
        scratch = File(ctx.cacheDir, "native-selftest").also { it.deleteRecursively(); it.mkdirs() }
        File(scratch, "cache").mkdirs()
        File(scratch, "state").mkdirs()
        tree = AndroidDocTree(
            ctx.contentResolver,
            DocumentsContract.buildTreeDocumentUri(FileBackedProvider.AUTHORITY, FileBackedProvider.ROOT_ID),
        )
    }

    private fun run(t: DocTree): String =
        NativeHost.selfTest(SafIoBridge(t), File(scratch, "cache").path, File(scratch, "state").path)

    @Test fun rustStorageStackPassesAgainstTheKotlinBridge() {
        val report = run(tree)
        println(report)
        assertTrue(report, report.startsWith("PASS"))
        assertEquals(17, report.lines().count { it.startsWith("ok: ") })
        // What Rust did is really on the provider's storage.
        assertTrue(File(base, "dir").isDirectory)
        assertFalse(File(base, "dir/b.txt").exists())           // deleted at the end
        assertFalse(File(base, "shared").exists())              // renamed to "moved"
        assertFalse(File(base.parentFile, "outside").exists())  // the escape was refused
        assertTrue(File(base, "moved/x").exists())
        // The conflict copy sits next to the original.
        assertTrue(File(base, "dir").listFiles()!!.any { it.name.contains(".conflict-") })
        // Staging left nothing behind in the app cache.
        assertEquals(0, File(scratch, "cache").listFiles()!!.size)
    }

    @Test fun aLostGrantComesBackAsAReportNotACrash() {
        val denied = object : DocTree by tree {
            override fun children(dirId: String): List<DocEntry> = throw SecurityException("grant revoked")
        }
        val report = run(denied)
        assertTrue(report, report.startsWith("FAIL"))
        assertTrue(report, report.contains("denied", ignoreCase = true) || report.contains("permission", ignoreCase = true))
    }
}
