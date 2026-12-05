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

    @Test
    fun peerStatusLabelDistinguishesLanVpnAndOffline() {
        assertEquals("○ Не в сети", peerStatusLabel(connected = false, viaVpn = false))
        assertEquals("○ Не в сети", peerStatusLabel(connected = false, viaVpn = true))
        assertEquals("● Подключено · LAN", peerStatusLabel(connected = true, viaVpn = false))
        assertEquals("● Подключено · VPN", peerStatusLabel(connected = true, viaVpn = true))
    }
}
