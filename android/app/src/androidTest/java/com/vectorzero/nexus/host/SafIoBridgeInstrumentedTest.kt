package com.vectorzero.nexus.host

import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Runs the real [AndroidDocTree] and [SafIoBridge] against a real
 * DocumentsProvider on the device, through the framework. This is what the
 * Rust side will see, apart from the JNI hop itself.
 */
@RunWith(AndroidJUnit4::class)
class SafIoBridgeInstrumentedTest {
    private lateinit var base: File
    private lateinit var b: SafIoBridge

    @Before fun setUp() {
        // Instrumented tests run inside the app's own process, so the provider
        // (debug build, same uid) and this code share one data directory.
        val test = InstrumentationRegistry.getInstrumentation().targetContext
        base = FileBackedProvider.baseDir(test)
        base.deleteRecursively()
        base.mkdirs()
        val tree = DocumentsContract.buildTreeDocumentUri(FileBackedProvider.AUTHORITY, FileBackedProvider.ROOT_ID)
        b = SafIoBridge(AndroidDocTree(test.contentResolver, tree))
    }

    /** Takes ownership of a descriptor number the way the Rust side does. */
    private fun adopt(reply: Array<String>): ParcelFileDescriptor {
        assertEquals(reply.toList().toString(), "ok", reply[0])
        return ParcelFileDescriptor.adoptFd(reply[1].toInt())
    }

    @Test fun listsAndStatsThroughTheFramework() {
        File(base, "docs").mkdir()
        File(base, "docs/a.txt").writeText("hello")
        val root = b.list("")
        assertEquals("ok", root[0])
        assertEquals(listOf("docs", "d"), root.slice(1..2))
        val st = b.stat("docs/a.txt")
        assertEquals(listOf("ok", "a.txt", "f", "5"), st.slice(0..3))
        assertTrue("modified is unix seconds", st[4].toLong() in 1_000_000_000L..99_999_999_999L)
        assertArrayEquals(arrayOf("ok"), b.stat("docs/none"))
        assertArrayEquals(arrayOf("notfound"), b.list("nowhere"))
    }

    @Test fun writesThroughADetachedDescriptorAndReadsItBack() {
        val out = adopt(b.openWrite("note.txt"))
        FileOutputStream(out.fileDescriptor).use { it.write("kithmesh".toByteArray()) }
        out.close()
        assertEquals("kithmesh", File(base, "note.txt").readText())

        val inp = adopt(b.openRead("note.txt"))
        val text = FileInputStream(inp.fileDescriptor).use { it.readBytes().decodeToString() }
        inp.close()
        assertEquals("kithmesh", text)
        assertEquals("8", b.stat("note.txt")[3])
    }

    @Test fun openWriteTruncatesAnExistingFile() {
        File(base, "f").writeText("a long old body")
        val out = adopt(b.openWrite("f"))
        FileOutputStream(out.fileDescriptor).use { it.write("new".toByteArray()) }
        out.close()
        assertEquals("new", File(base, "f").readText())
    }

    @Test fun descriptorReadsAtAnOffsetLikeTheRustReader() {
        File(base, "f").writeText("0123456789")
        val inp = adopt(b.openRead("f"))
        val ch = FileInputStream(inp.fileDescriptor).channel
        ch.position(4)
        val buf = java.nio.ByteBuffer.allocate(3)
        ch.read(buf)
        assertEquals("456", String(buf.array()))
        inp.close()
    }

    @Test fun mkdirDeleteAndRename() {
        assertArrayEquals(arrayOf("ok"), b.mkdir("d"))
        assertTrue(File(base, "d").isDirectory)
        assertEquals("io", b.mkdir("d")[0])

        File(base, "d/f").writeText("x")
        assertEquals("io", b.delete("d")[0])            // not empty
        assertTrue(File(base, "d").exists())

        assertArrayEquals(arrayOf("ok"), b.rename("d/f", "d/g"))
        assertTrue(File(base, "d/g").exists())
        assertFalse(File(base, "d/f").exists())

        assertArrayEquals(arrayOf("ok"), b.mkdir("e"))
        assertArrayEquals(arrayOf("ok"), b.rename("d/g", "e/h"))     // across directories
        assertEquals("x", File(base, "e/h").readText())

        assertArrayEquals(arrayOf("ok"), b.delete("e/h"))
        assertArrayEquals(arrayOf("ok"), b.delete("d"))
        assertFalse(File(base, "d").exists())
        assertArrayEquals(arrayOf("notfound"), b.delete("d"))
    }

    @Test fun renameReplacesAnExistingFile() {
        File(base, "a").writeText("new")
        File(base, "b").writeText("old")
        assertArrayEquals(arrayOf("ok"), b.rename("a", "b"))
        assertEquals("new", File(base, "b").readText())
        assertFalse(File(base, "a").exists())
    }

    @Test fun anAbsentParentIsNotFoundAndAFileParentIsAnError() {
        File(base, "f").writeText("x")
        assertArrayEquals(arrayOf("notfound"), b.openWrite("missing/x"))
        assertEquals("io", b.mkdir("f/sub")[0])
        assertArrayEquals(arrayOf("ok"), b.stat("f/child"))
    }
}
