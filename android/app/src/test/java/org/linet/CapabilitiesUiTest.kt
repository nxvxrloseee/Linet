package org.linet

import org.junit.Assert.*
import org.junit.Test

class CapabilitiesUiTest {
    @Test
    fun unlockCardRequiresExplicitUnlockCap() {
        assertFalse(shouldShowUnlockCard(emptyList()))
        assertFalse(shouldShowUnlockCard(listOf("ping", "files", "vnc")))
        assertTrue(shouldShowUnlockCard(listOf("ping", "unlock")))
    }

    @Test
    fun laptopScreenCardAllowsLegacyEmptyCapsWhenConnected() {
        assertFalse(shouldShowLaptopScreenCard(false, listOf("vnc")))
        assertTrue(shouldShowLaptopScreenCard(true, emptyList()))
        assertTrue(shouldShowLaptopScreenCard(true, listOf("files", "vnc")))
        assertFalse(shouldShowLaptopScreenCard(true, listOf("files", "ping")))
    }
}
