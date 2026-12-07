package org.linet

import org.junit.Assert.*
import org.junit.Test

class ExternalProxyTest {
    @Test
    fun guardScopesCgnatToAppUidAndPreservesExistingProtection() {
        val script = externalProxyGuardScript(10287)
        assertTrue(script.contains("--uid-owner 10287 -d 100.64.0.0/10 -j LINET_OVERLAY_V1"))
        assertTrue(script.contains("-I POSTROUTING 1"))
        assertTrue(script.contains("-A LINET_OVERLAY_V1 -j DROP"))
        assertTrue(script.contains("lo tun+ tailscale+ wg+"))
        assertFalse(script.contains(" -F "))
        assertFalse(script.contains(" -D "))
        assertTrue(script.indexOf("-A LINET_OVERLAY_V1 -j DROP") < script.indexOf("-I POSTROUTING 1"))
    }

    @Test(expected = IllegalArgumentException::class)
    fun guardRefusesSystemUid() {
        externalProxyGuardScript(0)
    }
}
