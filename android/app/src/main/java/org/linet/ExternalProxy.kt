package org.linet

import android.content.Context
import android.os.Process
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.concurrent.TimeUnit

internal data class ExternalProxyState(
    val enabled: Boolean = false,
    val busy: Boolean = false,
    val error: String? = null,
)

/** Root is used only for the egress guard; QUIC still runs under Linet's ordinary UID. */
internal object ExternalProxy {
    private val current = MutableStateFlow(ExternalProxyState())
    val state = current.asStateFlow()

    @Synchronized
    fun restore(context: Context) {
        setEnabled(context, context.getSharedPreferences("network", Context.MODE_PRIVATE)
            .getBoolean("external_proxy", false))
    }

    @Synchronized
    fun setEnabled(context: Context, enabled: Boolean) {
        current.value = ExternalProxyState(busy = enabled)
        val result = runCatching {
            if (enabled) {
                val process = ProcessBuilder("su", "-c", externalProxyGuardScript(Process.myUid()))
                    .redirectErrorStream(true).start()
                try {
                    check(process.waitFor(30, TimeUnit.SECONDS) && process.exitValue() == 0)
                } finally {
                    process.destroyForcibly()
                    process.inputStream.close()
                    process.outputStream.close()
                    process.errorStream.close()
                }
            }
        }
        val active = enabled && result.isSuccess
        context.getSharedPreferences("network", Context.MODE_PRIVATE)
            .edit().putBoolean("external_proxy", active).apply()
        current.value = ExternalProxyState(
            enabled = active,
            error = if (result.isFailure) "Не удалось установить защиту. Разреши Linet root " +
                "в KernelSU/Magisk и повтори. Режим не включён." else null,
        )
    }
}

internal fun externalProxyGuardScript(uid: Int): String {
    require(uid >= 10000)
    // POSTROUTING sees the rerouted interface; OUTPUT still sees the original mobile interface.
    // Never flush this chain: existing connections must stay protected during revalidation.
    return """
        set -eu
        iptables -w 2 -t mangle -N LINET_OVERLAY_V1 2>/dev/null || true
        for iface in lo tun+ tailscale+ wg+; do
            iptables -w 2 -t mangle -C LINET_OVERLAY_V1 -o "${'$'}iface" -j RETURN 2>/dev/null ||
                iptables -w 2 -t mangle -I LINET_OVERLAY_V1 1 -o "${'$'}iface" -j RETURN
        done
        iptables -w 2 -t mangle -C LINET_OVERLAY_V1 -j DROP 2>/dev/null ||
            iptables -w 2 -t mangle -A LINET_OVERLAY_V1 -j DROP
        iptables -w 2 -t mangle -C POSTROUTING -m owner --uid-owner $uid -d 100.64.0.0/10 -j LINET_OVERLAY_V1 2>/dev/null ||
            iptables -w 2 -t mangle -I POSTROUTING 1 -m owner --uid-owner $uid -d 100.64.0.0/10 -j LINET_OVERLAY_V1
        iptables -w 2 -t mangle -C POSTROUTING -m owner --uid-owner $uid -d 100.64.0.0/10 -j LINET_OVERLAY_V1
    """.trimIndent()
}
