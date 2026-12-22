package com.vectorzero.nexus.host

import java.io.FileNotFoundException
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/** In-memory [DocTree]; ids are opaque like a real provider's. */
private class FakeTree : DocTree {
    class Node(val id: String, var name: String, val isDir: Boolean, var parent: String?, var size: Long = 0, var modified: Long = 0)

    val nodes = linkedMapOf<String, Node>()
    var next = 1
    val opened = mutableListOf<Pair<String, String>>()
    var failWith: RuntimeException? = null
    var moveSupported = true
    override val rootId = "root"

    init { nodes["root"] = Node("root", "", true, null) }

    private fun e(n: Node) = DocEntry(n.id, n.name, n.isDir, n.size, n.modified)
    private fun node(id: String) = nodes[id] ?: throw FileNotFoundException(id)
    private fun guard() { failWith?.let { throw it } }

    fun add(parent: String, name: String, dir: Boolean, size: Long = 0, modified: Long = 0): String {
        val id = "d${next++}"
        nodes[id] = Node(id, name, dir, parent, size, modified)
        return id
    }

    override fun children(dirId: String): List<DocEntry> {
        guard()
        return nodes.values.filter { it.parent == dirId }.map(::e)
    }
    override fun createDir(parentId: String, name: String) = e(nodes[add(parentId, name, true)]!!)
    override fun createFile(parentId: String, name: String) = e(nodes[add(parentId, name, false)]!!)
    override fun delete(id: String) { guard(); node(id); nodes.remove(id) }
    override fun rename(id: String, newName: String): DocEntry { val n = node(id); n.name = newName; return e(n) }
    override fun move(id: String, fromParentId: String, toParentId: String): DocEntry {
        if (!moveSupported) throw UnsupportedOperationException("no move")
        val n = node(id); n.parent = toParentId; return e(n)
    }
    override fun openFd(id: String, mode: String): Int {
        guard()
        node(id)
        opened += id to mode
        if (mode == "wt") nodes[id]!!.size = 0
        return 40 + opened.size
    }
}

class SafIoBridgeTest {
    private lateinit var t: FakeTree
    private lateinit var b: SafIoBridge

    @Before fun setUp() { t = FakeTree(); b = SafIoBridge(t) }

    private fun ok(vararg rest: String) = arrayOf("ok", *rest)

    @Test fun listsEntriesAsFourStringGroups() {
        val d = t.add("root", "docs", true, modified = 5_000)
        t.add(d, "a.txt", false, size = 12, modified = 1_700_000_123_999)
        t.add("root", "b", false, size = 3)
        val r = b.list("")
        assertEquals("ok", r[0])
        assertEquals(1 + 8, r.size)
        assertEquals(listOf("docs", "d", "0", "5"), r.slice(1..4))
        assertEquals(listOf("b", "f", "3", "0"), r.slice(5..8))
        // Milliseconds from the provider become unix seconds.
        assertEquals(listOf("a.txt", "f", "12", "1700000123"), b.list("docs").slice(1..4))
    }

    @Test fun listOfMissingIsNotFoundAndOfFileIsIoError() {
        t.add("root", "f", false)
        assertArrayEquals(arrayOf("notfound"), b.list("nope"))
        assertEquals("io", b.list("f")[0])
    }

    @Test fun statReturnsEntryOrNothing() {
        val d = t.add("root", "d", true)
        t.add(d, "f", false, size = 9)
        assertArrayEquals(ok("f", "f", "9", "0"), b.stat("d/f"))
        assertArrayEquals(ok(), b.stat("d/missing"))
        assertArrayEquals(ok(), b.stat("missing/x"))
        // The root is a directory with no name.
        assertArrayEquals(ok("", "d", "0", "0"), b.stat(""))
    }

    @Test fun pathBelowAFileIsAbsentNotAnError() {
        t.add("root", "f", false)
        assertArrayEquals(ok(), b.stat("f/child"))
    }

    @Test fun pathsTolerateExtraSlashes() {
        val d = t.add("root", "d", true)
        t.add(d, "f", false)
        assertEquals("ok", b.stat("/d//f/")[0])
        assertEquals(4, b.stat("/d//f/").size - 1)
    }

    @Test fun openReadReturnsTheDescriptorAndOpensForReading() {
        val id = t.add("root", "f", false)
        assertArrayEquals(ok("41"), b.openRead("f"))
        assertEquals(listOf(id to "r"), t.opened)
        assertArrayEquals(arrayOf("notfound"), b.openRead("nope"))
        t.add("root", "dir", true)
        assertEquals("io", b.openRead("dir")[0])
    }

    @Test fun openWriteCreatesWhenMissing() {
        val d = t.add("root", "d", true)
        assertArrayEquals(ok("41"), b.openWrite("d/new"))
        val created = t.nodes.values.single { it.name == "new" }
        assertEquals(d, created.parent)
        assertEquals(listOf(created.id to "wt"), t.opened)
    }

    @Test fun openWriteTruncatesWhenPresent() {
        val id = t.add("root", "f", false, size = 100)
        assertEquals("ok", b.openWrite("f")[0])
        assertEquals("wt", t.opened.single().second)
        assertEquals(0L, t.nodes[id]!!.size)
        assertEquals(1, t.nodes.values.count { it.name == "f" })
    }

    @Test fun openWriteNeedsAnExistingDirectoryParent() {
        t.add("root", "f", false)
        assertArrayEquals(arrayOf("notfound"), b.openWrite("missing/x"))
        assertEquals("io", b.openWrite("f/x")[0])
        assertEquals("io", b.openWrite("")[0])
        t.add("root", "dir", true)
        assertEquals("io", b.openWrite("dir")[0])
    }

    @Test fun mkdirCreatesAndRefusesExisting() {
        assertArrayEquals(ok(), b.mkdir("a"))
        assertArrayEquals(ok(), b.mkdir("a/b"))
        assertTrue(t.nodes.values.any { it.name == "b" && it.isDir })
        assertEquals("io", b.mkdir("a")[0])
        assertArrayEquals(arrayOf("notfound"), b.mkdir("x/y"))
    }

    @Test fun deleteRemovesFilesAndEmptyDirectories() {
        val d = t.add("root", "d", true)
        t.add(d, "f", false)
        assertEquals("io", b.delete("d")[0])           // not empty
        assertArrayEquals(ok(), b.delete("d/f"))
        assertArrayEquals(ok(), b.delete("d"))
        assertArrayEquals(arrayOf("notfound"), b.delete("d"))
        assertEquals("io", b.delete("")[0])            // never the granted root
        assertTrue("root" in t.nodes)
    }

    @Test fun renameWithinOneDirectory() {
        val id = t.add("root", "a", false)
        assertArrayEquals(ok(), b.rename("a", "b"))
        assertEquals("b", t.nodes[id]!!.name)
    }

    @Test fun renameAcrossDirectoriesMovesThenRenames() {
        val d = t.add("root", "d", true)
        val e = t.add("root", "e", true)
        val id = t.add(d, "a", false)
        assertArrayEquals(ok(), b.rename("d/a", "e/b"))
        assertEquals(e, t.nodes[id]!!.parent)
        assertEquals("b", t.nodes[id]!!.name)
    }

    @Test fun renameReplacesAnExistingFileButNotADirectory() {
        val src = t.add("root", "a", false)
        val old = t.add("root", "b", false)
        assertArrayEquals(ok(), b.rename("a", "b"))
        assertTrue(old !in t.nodes)
        assertEquals("b", t.nodes[src]!!.name)

        t.add("root", "dir", true)
        t.add("root", "c", false)
        assertEquals("io", b.rename("c", "dir")[0])
        assertTrue(t.nodes.values.any { it.name == "c" })
    }

    @Test fun renameOfMissingSourceOrTargetParent() {
        t.add("root", "a", false)
        assertArrayEquals(arrayOf("notfound"), b.rename("nope", "x"))
        assertArrayEquals(arrayOf("notfound"), b.rename("a", "missing/x"))
        assertEquals("io", b.rename("", "x")[0])
    }

    @Test fun renameToItselfChangesNothing() {
        val id = t.add("root", "a", false)
        assertArrayEquals(ok(), b.rename("a", "a"))
        assertEquals("a", t.nodes[id]!!.name)
        assertTrue(id in t.nodes)
    }

    @Test fun providerFailuresMapToStatuses() {
        t.add("root", "f", false)
        t.failWith = SecurityException("grant revoked")
        assertArrayEquals(arrayOf("denied"), b.list(""))
        assertArrayEquals(arrayOf("denied"), b.stat("f"))
        t.failWith = UnsupportedOperationException()
        assertArrayEquals(arrayOf("unsupported"), b.list(""))
        t.failWith = IllegalStateException("boom")
        assertArrayEquals(arrayOf("io", "boom"), b.list(""))
    }

    @Test fun moveThatTheProviderCannotDoIsUnsupported() {
        t.add("root", "d", true)
        t.add("root", "a", false)
        t.moveSupported = false
        assertArrayEquals(arrayOf("unsupported"), b.rename("a", "d/a"))
    }

    /** Rust finds these by name and signature; a rename here breaks it silently. */
    @Test fun methodNamesAndSignaturesMatchWhatRustCalls() {
        val one = listOf("list", "stat", "openRead", "openWrite", "mkdir", "delete")
        for (name in one) {
            val m = SafIoBridge::class.java.getMethod(name, String::class.java)
            assertEquals(name, Array<String>::class.java, m.returnType)
        }
        val m = SafIoBridge::class.java.getMethod("rename", String::class.java, String::class.java)
        assertEquals(Array<String>::class.java, m.returnType)
    }
}
