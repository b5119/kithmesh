package com.vectorzero.nexus.host

import android.provider.DocumentsContract
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.google.protobuf.ByteString
import com.vectorzero.nexus.GrpcClient
import io.grpc.Status
import io.grpc.StatusRuntimeException
import java.io.File
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.runBlocking
import nexus.fs.v1.FileServiceGrpc
import nexus.fs.v1.FileServiceOuterClass.ListDirRequest
import nexus.fs.v1.FileServiceOuterClass.MkdirFileRequest
import nexus.fs.v1.FileServiceOuterClass.ReadFileRequest
import nexus.fs.v1.FileServiceOuterClass.StatRequest
import nexus.fs.v1.FileServiceOuterClass.VectorClock
import nexus.fs.v1.FileServiceOuterClass.WriteFileRequest
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith

/**
 * The real host on the device: the Rust gRPC server over this app's SafIoBridge and
 * a DocumentsProvider, reached over TLS from this process with the app's own gRPC
 * client. Covers serving, authentication and pairing by approval.
 */
@RunWith(AndroidJUnit4::class)
class HostInstrumentedTest {
    private lateinit var base: File
    private lateinit var config: File
    private lateinit var cache: File
    private lateinit var token: String
    private lateinit var hostId: String
    private val answer = AtomicReference(true)
    private val asked = java.util.concurrent.CopyOnWriteArrayList<Pair<String, String>>()

    @Before fun setUp() {
        val ctx = InstrumentationRegistry.getInstrumentation().targetContext
        base = FileBackedProvider.baseDir(ctx).also { it.deleteRecursively(); it.mkdirs() }
        val work = File(ctx.cacheDir, "host-test").also { it.deleteRecursively(); it.mkdirs() }
        config = File(work, "config")
        cache = File(work, "cache")
        val tree = AndroidDocTree(
            ctx.contentResolver,
            DocumentsContract.buildTreeDocumentUri(FileBackedProvider.AUTHORITY, FileBackedProvider.ROOT_ID),
        )
        val reply = NativeHost.start(
            SafIoBridge(tree),
            HostApprover { name, code -> asked += name to code; answer.get() },
            config.path, cache.path, "Test tablet", 50051,
        )
        assertTrue(reply, reply.startsWith("ok "))
        val parts = reply.split(" ")
        hostId = parts[1]
        token = parts[2]
        waitForPort(50051)
    }

    @After fun tearDown() {
        NativeHost.stop()
    }

    private fun waitForPort(port: Int) {
        val end = System.currentTimeMillis() + 10_000
        while (System.currentTimeMillis() < end) {
            try {
                Socket().use { it.connect(InetSocketAddress("127.0.0.1", port), 300) }
                return
            } catch (_: Exception) {
                Thread.sleep(100)
            }
        }
        val log = File(config, "host.log").takeIf { it.exists() }?.readText()?.takeLast(2500) ?: "(no host.log)"
        fail("host never listened on $port; error='${NativeHost.lastError()}'; log:\n$log")
    }

    private fun clock(device: String, n: Long) = VectorClock.newBuilder().putCounters(device, n).build()

    private fun stub(authToken: String = token): Pair<io.grpc.ManagedChannel, FileServiceGrpc.FileServiceBlockingStub> {
        val ch = GrpcClient.newDataChannel("127.0.0.1", File(config, "cert.pem").readText(), authToken)
        return ch to FileServiceGrpc.newBlockingStub(ch)
    }

    @Test fun servesAFolderOverTlsAndWritesReachTheProvider() {
        val (ch, s) = stub()
        try {
            val dir = s.mkdirFile(
                MkdirFileRequest.newBuilder().setPath("photos").setClock(clock("laptop", 1))
                    .setWriterDeviceId("laptop").build(),
            )
            assertEquals("APPLIED", dir.result.name)
            val body = ByteArray(150_000) { (it % 251).toByte() }
            val w = s.writeFile(
                WriteFileRequest.newBuilder().setPath("photos/a.bin").setData(ByteString.copyFrom(body))
                    .setClock(clock("laptop", 1)).setWriterDeviceId("laptop").build(),
            )
            assertEquals("APPLIED", w.result.name)
            // It is really in the provider's storage, byte for byte.
            assertTrue(File(base, "photos/a.bin").readBytes().contentEquals(body))

            val listing = s.listDir(ListDirRequest.newBuilder().setPath("photos").build())
            assertEquals(listOf("a.bin"), listing.entriesList.map { it.name })
            val st = s.stat(StatRequest.newBuilder().setPath("photos/a.bin").build())
            assertTrue(st.found)
            assertEquals(150_000L, st.entry.sizeBytes)

            val back = ByteArray(150_000)
            var at = 0
            val chunks = s.readFile(ReadFileRequest.newBuilder().setPath("photos/a.bin").setOffset(0).setLength(150_000).build())
            while (chunks.hasNext()) { val d = chunks.next().data.toByteArray(); d.copyInto(back, at); at += d.size }
            assertEquals(150_000, at)
            assertTrue(back.contentEquals(body))
        } finally { ch.shutdownNow() }
    }

    @Test fun aConcurrentWriteKeepsBothVersionsOnTheProvider() {
        val (ch, s) = stub()
        try {
            fun write(device: String, text: String) = s.writeFile(
                WriteFileRequest.newBuilder().setPath("n.txt").setData(ByteString.copyFromUtf8(text))
                    .setClock(clock(device, 1)).setWriterDeviceId(device).build(),
            )
            assertEquals("APPLIED", write("laptop", "one").result.name)
            val second = write("phone", "two")
            assertEquals("CONFLICT", second.result.name)
            assertEquals("one", File(base, "n.txt").readText())
            assertEquals("two", File(base, second.conflictPath).readText())
        } finally { ch.shutdownNow() }
    }

    @Test fun aWrongTokenIsRefused() {
        val (ch, s) = stub("not-the-token")
        try {
            try {
                s.listDir(ListDirRequest.newBuilder().setPath("").build())
                fail("expected UNAUTHENTICATED")
            } catch (e: StatusRuntimeException) {
                assertEquals(Status.Code.UNAUTHENTICATED, e.status.code)
            }
        } finally { ch.shutdownNow() }
    }

    @Test fun pairingAsksThePersonAndTrustsOnlyWhenTheyAgree() = runBlocking {
        waitForPort(50053)
        answer.set(false)
        var shown: String? = null
        val denied = GrpcClient.pairByApproval("127.0.0.1", 50053, "11111111-1111-4111-8111-111111111111", "Laptop") { shown = it }
        assertFalse("denied request must not pair", denied.accepted)
        assertEquals("Laptop", asked.single().first)
        assertTrue("the host asked with a 4-digit code", asked.single().second.matches(Regex("\\d{4}")))
        assertNotNull(shown)
        assertFalse(File(config, "peers.json").exists() && File(config, "peers.json").readText().contains("11111111"))

        answer.set(true)
        val ok = GrpcClient.pairByApproval("127.0.0.1", 50053, "22222222-2222-4222-8222-222222222222", "Desktop") { }
        assertTrue(ok.error_message_or(), ok.accepted)
        assertEquals(hostId, ok.hostDeviceId)
        assertEquals(token, ok.authToken)
        assertTrue(File(config, "peers.json").readText().contains("22222222"))
    }

    private fun nexus.pair.v1.PairServiceOuterClass.PairResponse.error_message_or() = errorMessage

    @Test fun theHostStopsAndCanStartAgain() {
        NativeHost.stop()
        try {
            Socket().use { it.connect(InetSocketAddress("127.0.0.1", 50051), 500) }
            fail("port should be closed after stop")
        } catch (_: java.io.IOException) { /* expected */ }
        val tree = AndroidDocTree(
            InstrumentationRegistry.getInstrumentation().targetContext.contentResolver,
            DocumentsContract.buildTreeDocumentUri(FileBackedProvider.AUTHORITY, FileBackedProvider.ROOT_ID),
        )
        val again = NativeHost.start(SafIoBridge(tree), HostApprover { _, _ -> false }, config.path, cache.path, "Test tablet", 50051)
        assertTrue(again, again.startsWith("ok "))
        assertEquals("device id is stable across restarts", hostId, again.split(" ")[1])
        waitForPort(50051)
    }
}
