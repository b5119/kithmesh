package com.vectorzero.nexus

import android.content.Context

/**
 * Pairing by approval, shared by the pairing screen and the "send to a computer" screen.
 * The computer shows a dialog with a short code; [onCode] gets the same code to show here
 * so the user can compare. Resolves to the saved host, or throws if it was denied or timed out.
 */
object PairFlow {

    suspend fun pair(
        context: Context,
        host: NearbyHost,
        deviceId: String,
        onStatus: (String) -> Unit,
        onCode: (String) -> Unit,
    ): PairedHost {
        onStatus("Contacting ${host.name}…")
        val deviceName = "${android.os.Build.MANUFACTURER} ${android.os.Build.MODEL}".trim()
        val resp = GrpcClient.pairByApproval(
            host.address, host.approvePort, deviceId, deviceName,
            onRetry = { attempt, of -> onStatus("Reaching ${host.name}… (try $attempt of $of)") },
        ) { fingerprint -> onCode(Sas.compute(deviceId, fingerprint)) }
        if (!resp.accepted) {
            throw IllegalStateException(resp.errorMessage.ifEmpty { "${host.name} did not approve" })
        }
        val paired = PairedHost(
            id = resp.hostDeviceId, name = host.name, address = host.address,
            hostDeviceId = resp.hostDeviceId, certPem = resp.hostCertPem, authToken = resp.authToken,
        )
        HostStore.saveHost(context, paired)
        return paired
    }
}
