package com.vectorzero.nexus.transfer

import org.junit.Assert.assertEquals
import org.junit.Test

class UiHelpersTest {
    @Test fun sizesAreReadable() {
        assertEquals("0 B", humanSize(0))
        assertEquals("1023 B", humanSize(1023))
        assertEquals("1.0 KB", humanSize(1024))
        assertEquals("1.5 MB", humanSize(1_572_864))
        assertEquals("100 MB", humanSize(100L * 1024 * 1024))
        assertEquals("2.0 GB", humanSize(2L * 1024 * 1024 * 1024))
    }

    @Test fun timesAreReadable() {
        assertEquals("5s", humanTime(5))
        assertEquals("2m 3s", humanTime(123))
        assertEquals("1h 1m", humanTime(3700))
    }
}
