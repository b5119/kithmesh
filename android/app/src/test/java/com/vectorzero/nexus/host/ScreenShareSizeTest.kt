package com.vectorzero.nexus.host

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ScreenShareSizeTest {
    @Test
    fun aScreenWithinTheLimitIsKept() {
        assertEquals(1280 to 800, ScreenShareService.encodedSize(1280, 800))
    }

    @Test
    fun aLargePortraitScreenIsScaledSoTheLongEdgeFits() {
        // 1200x1920 is the test tablet's real screen.
        assertEquals(800 to 1280, ScreenShareService.encodedSize(1200, 1920))
    }

    @Test
    fun bothSidesAreEvenAndAtLeastTwo() {
        for ((w, h) in listOf(1081 to 2401, 3 to 5, 1 to 1, 4000 to 3001)) {
            val (ew, eh) = ScreenShareService.encodedSize(w, h)
            assertTrue("$ew x $eh", ew >= 2 && eh >= 2 && ew % 2 == 0 && eh % 2 == 0)
        }
    }

    @Test
    fun theAspectRatioIsKeptToWithinOnePixelPair() {
        val (w, h) = ScreenShareService.encodedSize(1200, 1920)
        assertEquals(1200.0 / 1920.0, w.toDouble() / h, 0.01)
    }
}
