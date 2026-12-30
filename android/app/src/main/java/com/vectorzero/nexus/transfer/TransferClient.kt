package com.vectorzero.nexus.transfer

import com.google.protobuf.ByteString
import com.vectorzero.nexus.GrpcClient
import com.vectorzero.nexus.PairedHost
import io.grpc.ManagedChannel
import io.grpc.stub.ClientCallStreamObserver
import io.grpc.stub.ClientResponseObserver
import nexus.fs.v1.FileServiceGrpc
import nexus.fs.v1.FileServiceOuterClass.FileEntry
import nexus.fs.v1.FileServiceOuterClass.ListDirRequest
import nexus.fs.v1.FileServiceOuterClass.MkdirFileRequest
import nexus.fs.v1.FileServiceOuterClass.ReadFileRequest
import nexus.fs.v1.FileServiceOuterClass.StatRequest
import nexus.fs.v1.FileServiceOuterClass.VectorClock
import nexus.fs.v1.FileServiceOuterClass.WriteFileChunk
import nexus.fs.v1.FileServiceOuterClass.WriteFileResponse
import java.io.InputStream
import java.io.OutputStream
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

/**
 * File transfer against one paired computer: browse, upload and download.
 *
 * One channel is shared by all the files of a transfer (HTTP/2 multiplexes them), so
 * several files can move at once without extra connections. [myDeviceId] is this
 * phone's id; the host uses it to order writes and to name conflict copies.
 */
class TransferClient(host: PairedHost, private val myDeviceId: String) : AutoCloseable {

    private val channel: ManagedChannel =
        GrpcClient.newDataChannel(host.address, host.certPem, host.authToken)
    private val blocking = FileServiceGrpc.newBlockingStub(channel)
    private val async = FileServiceGrpc.newStub(channel)

    override fun close() {
        channel.shutdownNow()
    }

    fun list(path: String): List<FileEntry> =
        blocking.withDeadlineAfter(CONTROL_DEADLINE_S, TimeUnit.SECONDS)
            .listDir(ListDirRequest.newBuilder().setPath(path).build())
            .entriesList
            .sortedWith(compareByDescending<FileEntry> { it.isDir }.thenBy { it.name.lowercase() })

    /** Creates [path] and any missing parents. Folders that already exist are fine. */
    fun mkdirs(path: String) {
        var current = ""
        for (segment in path.split('/').filter { it.isNotEmpty() }) {
            current = "$current/$segment"
            try {
                blocking.withDeadlineAfter(CONTROL_DEADLINE_S, TimeUnit.SECONDS).mkdirFile(
                    MkdirFileRequest.newBuilder().setPath(current)
                        .setClock(clockOf(mapOf(myDeviceId to 1L)))
                        .setWriterDeviceId(myDeviceId).build()
                )
            } catch (e: io.grpc.StatusRuntimeException) {
                // Already there as a folder is the normal case; a real failure shows up on the write.
            }
        }
    }

    /**
     * Sends [input] to [path] on the computer. [onBytes] is called as data leaves, so a
     * progress bar can follow it. @return what the host did with it.
     */
    fun upload(path: String, input: InputStream, onBytes: (Long) -> Unit): UploadOutcome {
        val existing = blocking.withDeadlineAfter(CONTROL_DEADLINE_S, TimeUnit.SECONDS)
            .stat(StatRequest.newBuilder().setPath(path).build())
        val counters = HashMap<String, Long>()
        if (existing.found) counters.putAll(existing.clock.countersMap)
        counters[myDeviceId] = (counters[myDeviceId] ?: 0L) + 1L

        val done = CountDownLatch(1)
        val response = AtomicReference<WriteFileResponse?>()
        val failure = AtomicReference<Throwable?>()
        val lock = Object()
        var sender: ClientCallStreamObserver<WriteFileChunk>? = null

        val observer = object : ClientResponseObserver<WriteFileChunk, WriteFileResponse> {
            override fun beforeStart(call: ClientCallStreamObserver<WriteFileChunk>) {
                sender = call
                call.setOnReadyHandler { synchronized(lock) { lock.notifyAll() } }
            }

            override fun onNext(value: WriteFileResponse) = response.set(value)

            override fun onError(t: Throwable) {
                failure.set(t)
                synchronized(lock) { lock.notifyAll() }
                done.countDown()
            }

            override fun onCompleted() = done.countDown()
        }

        val call = async.writeFileStream(observer)
        val out = sender!!
        val buffer = ByteArray(CHUNK)
        var first = true
        try {
            while (true) {
                val n = readFully(input, buffer)
                if (n < 0 && !first) break
                val len = maxOf(n, 0)
                // Flow control: wait while the connection is full instead of buffering a whole file.
                synchronized(lock) {
                    while (!out.isReady && failure.get() == null) lock.wait(200)
                }
                failure.get()?.let { throw it }
                val chunk = WriteFileChunk.newBuilder().setData(ByteString.copyFrom(buffer, 0, len))
                if (first) {
                    chunk.setPath(path).setClock(clockOf(counters)).setWriterDeviceId(myDeviceId)
                    first = false
                }
                call.onNext(chunk.build())
                onBytes(len.toLong())
                if (n < 0) break
            }
            call.onCompleted()
        } catch (e: Throwable) {
            out.cancel("upload aborted", e)
            throw e
        }
        if (!done.await(60, TimeUnit.SECONDS)) throw java.io.IOException("the computer did not confirm the file")
        failure.get()?.let { throw it }
        val r = response.get() ?: throw java.io.IOException("no answer from the computer")
        return UploadOutcome(r.result, r.conflictPath)
    }

    /** Fetches [path] from the computer into [output]. @return the number of bytes written. */
    fun download(path: String, size: Long, output: OutputStream, onBytes: (Long) -> Unit): Long {
        val chunks = blocking.withDeadlineAfter(DOWNLOAD_DEADLINE_S, TimeUnit.SECONDS).readFile(
            ReadFileRequest.newBuilder().setPath(path).setOffset(0).setLength(size).build()
        )
        var total = 0L
        while (chunks.hasNext()) {
            val data = chunks.next().data
            data.writeTo(output)
            total += data.size()
            onBytes(data.size().toLong())
        }
        return total
    }

    private fun clockOf(counters: Map<String, Long>): VectorClock =
        VectorClock.newBuilder().putAllCounters(counters).build()

    /** Fills [buffer] as far as the stream allows. @return bytes read, or -1 at the end. */
    private fun readFully(input: InputStream, buffer: ByteArray): Int {
        var read = 0
        while (read < buffer.size) {
            val n = input.read(buffer, read, buffer.size - read)
            if (n < 0) return if (read == 0) -1 else read
            read += n
        }
        return read
    }

    data class UploadOutcome(val result: WriteFileResponse.Result, val conflictPath: String) {
        val kept: Boolean get() = result == WriteFileResponse.Result.APPLIED
    }

    private companion object {
        const val CHUNK = 256 * 1024
        const val CONTROL_DEADLINE_S = 30L
        const val DOWNLOAD_DEADLINE_S = 6 * 60 * 60L
    }
}
