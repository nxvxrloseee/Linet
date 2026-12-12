package org.linet

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.selection.toggleable
import androidx.compose.ui.semantics.Role
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.linet_ffi.LinetException

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        if (Linet.client(this).paired() != null) {
            LinetService.start(this)
        } else {
            Thread {
                ExternalProxy.restore(this)
                LinetService.syncTransports(this)
            }.start()
        }
        if (Build.VERSION.SDK_INT >= 33 &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 0)
        }
        setContent { LinetTheme { Surface(Modifier.fillMaxSize()) { Screen() } } }
        handleInstall(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleInstall(intent)
    }

    /** Нажали на уведомление «Обновление готово» — сразу открываем установщик. */
    private fun handleInstall(intent: Intent?) {
        if (intent?.getBooleanExtra(AppUpdate.EXTRA_INSTALL, false) == true) {
            intent.removeExtra(AppUpdate.EXTRA_INSTALL)
            AppUpdate.install(this)
        }
    }
}

@Composable
private fun LinetTheme(content: @Composable () -> Unit) {
    val context = LocalContext.current
    val dark = isSystemInDarkTheme()
    val colors = when {
        Build.VERSION.SDK_INT >= 31 && dark -> dynamicDarkColorScheme(context)
        Build.VERSION.SDK_INT >= 31 -> dynamicLightColorScheme(context)
        dark -> darkColorScheme()
        else -> lightColorScheme()
    }
    MaterialTheme(colorScheme = colors, content = content)
}

internal fun shouldShowUnlockCard(caps: List<String>): Boolean = "unlock" in caps

internal fun shouldShowLaptopScreenCard(connected: Boolean, caps: List<String>): Boolean =
    connected && (caps.isEmpty() || "vnc" in caps)

internal fun peerStatusLabel(connected: Boolean, viaVpn: Boolean): String = when {
    !connected -> "○ Не в сети"
    viaVpn -> "● Подключено · VPN"
    else -> "● Подключено · LAN"
}

@Composable
private fun Screen() {
    val status by Linet.status.collectAsStateWithLifecycle()
    val peerCaps = when (val s = status) {
        is Status.Connected -> s.peer.caps
        is Status.Offline -> s.peer.caps
        Status.NotPaired -> emptyList()
    }
    Column(
        Modifier.safeDrawingPadding().padding(16.dp).verticalScroll(rememberScrollState()),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Text("Linet", style = MaterialTheme.typography.headlineMedium)
        when (val s = status) {
            Status.NotPaired -> PairCard()
            is Status.Offline -> PeerCard(s.peer.name, connected = false, viaVpn = false, detail = s.reason)
            is Status.Connected -> PeerCard(s.peer.name, connected = true, viaVpn = s.viaVpn, detail = "TLS 1.3 · ${s.keyExchange}")
        }
        UpdateCard()
        if (status !is Status.NotPaired) NotificationsCard()
        if (shouldShowLaptopScreenCard(status is Status.Connected, peerCaps)) LaptopScreenCard()
        if (shouldShowUnlockCard(peerCaps)) UnlockCard()
        PowerCard()
    }
}

private suspend fun <T> io(block: () -> T): Result<T> = withContext(Dispatchers.IO) {
    try {
        Result.success(block())
    } catch (e: LinetException) {
        Result.failure(e)
    }
}

@Composable
private fun PairCard() {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var uri by remember { mutableStateOf("") }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }

    fun pair(value: String) {
        busy = true
        error = null
        scope.launch {
            io {
                LinetService.syncTransports(context)
                Linet.client(context).pair(value.trim())
            }
                .onSuccess { LinetService.start(context) }
                .onFailure { error = it.message }
            busy = false
        }
    }

    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("Сопряжение", style = MaterialTheme.typography.titleMedium)
            Text("Запусти на ноутбуке `linetctl pair` и отсканируй QR-код.")
            Button(
                enabled = !busy,
                onClick = {
                    val options = GmsBarcodeScannerOptions.Builder().setBarcodeFormats(Barcode.FORMAT_QR_CODE).build()
                    GmsBarcodeScanning.getClient(context, options).startScan()
                        .addOnSuccessListener { code -> code.rawValue?.let(::pair) }
                        .addOnFailureListener { error = it.message }
                },
            ) { Text(if (busy) "Подключение…" else "Сканировать QR") }
            OutlinedTextField(
                value = uri,
                onValueChange = { uri = it },
                label = { Text("или вставь ссылку linet://pair…") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedButton(enabled = !busy && uri.isNotBlank(), onClick = { pair(uri) }) { Text("Сопрячь") }
            ExternalProxyToggle { LinetService.syncTransports(context) }
            error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        }
    }
}

@Composable
private fun ExternalProxyToggle(onChanged: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val proxyState by ExternalProxy.state.collectAsStateWithLifecycle()
    Row(
        modifier = Modifier.fillMaxWidth().toggleable(
            value = proxyState.enabled,
            enabled = !proxyState.busy,
            role = Role.Switch,
            onValueChange = {
                scope.launch {
                    io { ExternalProxy.setEnabled(context, it) }
                    onChanged()
                }
            },
        ).padding(vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text("Tailscale через root-прокси")
            Text(
                if (proxyState.busy) "Проверяю защиту маршрута…" else
                    "Для StealthSurf без VPN/TUN. Linet запросит root только для установки " +
                        "защиты от прямой отправки в мобильную сеть.",
                style = MaterialTheme.typography.bodySmall,
            )
        }
        Switch(checked = proxyState.enabled, onCheckedChange = null, enabled = !proxyState.busy)
    }
    proxyState.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
}

@Composable
private fun PeerCard(name: String, connected: Boolean, viaVpn: Boolean = false, detail: String?) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var info by remember { mutableStateOf<String?>(null) }
    var showAddrInput by remember { mutableStateOf(false) }
    var manualAddr by remember { mutableStateOf("") }
    var savingAddr by remember { mutableStateOf(false) }
    val pickFiles = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        LinetService.sendFiles(context, uris)
    }

    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text(name, style = MaterialTheme.typography.titleMedium)
            Text(peerStatusLabel(connected, viaVpn))
            if (detail != null) {
                Text(detail, style = MaterialTheme.typography.bodySmall)
            }
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (connected) {
                    Button(onClick = { pickFiles.launch(arrayOf("*/*")) }) { Text("Файл") }
                    OutlinedButton(onClick = { ClipboardSync.sendCurrent(context as android.app.Activity) }) {
                        Text("Буфер")
                    }
                    OutlinedButton(onClick = {
                        scope.launch {
                            info = io { Linet.client(context).ping() }
                                .fold({ "Ping: %.1f мс".format(it) }, { it.message })
                        }
                    }) { Text("Ping") }
                } else {
                    Button(onClick = { Linet.client(context).kick() }) { Text("Подключиться") }
                    OutlinedButton(onClick = { showAddrInput = !showAddrInput }) {
                        Text("Указать адрес (Tailscale / IP)")
                    }
                }
                OutlinedButton(onClick = {
                    scope.launch {
                        io { Linet.client(context).unpair() }
                        LinetService.stop(context)
                    }
                }) { Text("Отвязать") }
            }
            if (!connected && showAddrInput) {
                OutlinedTextField(
                    value = manualAddr,
                    onValueChange = { manualAddr = it },
                    label = { Text("100.x.y.z или имя в Tailscale") },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedButton(
                    enabled = !savingAddr && manualAddr.isNotBlank(),
                    onClick = {
                        savingAddr = true
                        info = null
                        scope.launch {
                            info = io { Linet.client(context).addAddress(manualAddr) }.fold(
                                {
                                    showAddrInput = false
                                    manualAddr = ""
                                    "Адрес сохранён, подключаюсь…"
                                },
                                { it.message },
                            )
                            savingAddr = false
                        }
                    },
                ) { Text(if (savingAddr) "Проверка…" else "Сохранить") }
            }
            ExternalProxyToggle { LinetService.start(context) }
            info?.let { Text(it) }
        }
    }
}

@Composable
private fun NotificationsCard() {
    val context = LocalContext.current
    var enabled by remember { mutableStateOf(NotifyListener.isEnabled(context)) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { enabled = NotifyListener.isEnabled(context) }
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("Уведомления на ноутбуке", style = MaterialTheme.typography.titleMedium)
            if (!enabled) {
                Text("Разреши Linet доступ к уведомлениям, чтобы видеть их на ноутбуке и отвечать оттуда.")
                Button(onClick = { NotifyListener.openSettings(context) }) { Text("Разрешить") }
                return@Column
            }
            var apps by remember { mutableStateOf(NotifyFilter.seen(context)) }
            LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { apps = NotifyFilter.seen(context) }
            var expanded by remember { mutableStateOf(false) }
            if (apps.isEmpty()) {
                Text(
                    "Пока пусто: здесь появятся приложения, от которых приходили уведомления, " +
                        "и для каждого можно будет выключить пересылку.",
                    style = MaterialTheme.typography.bodySmall,
                )
                return@Column
            }
            OutlinedButton(onClick = { expanded = !expanded }) {
                Text(if (expanded) "Скрыть приложения" else "Какие приложения пересылать (${apps.size})")
            }
            if (expanded) {
                apps.forEach { (pkg, label) ->
                    var on by remember(pkg) { mutableStateOf(!NotifyFilter.isMuted(context, pkg)) }
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(label, Modifier.weight(1f))
                        Switch(checked = on, onCheckedChange = {
                            on = it
                            NotifyFilter.setMuted(context, pkg, !it)
                        })
                    }
                }
            }
        }
    }
}

@Composable
private fun UpdateCard() {
    val context = LocalContext.current
    var pending by remember { mutableStateOf(AppUpdate.pending(context)) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { pending = AppUpdate.pending(context) }
    if (!pending) return
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("Есть обновление Linet", style = MaterialTheme.typography.titleMedium)
            Button(onClick = { AppUpdate.install(context as android.app.Activity) }) { Text("Установить") }
        }
    }
}

@Composable
private fun LaptopScreenCard() {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var busy by remember { mutableStateOf(false) }
    fun open(extend: Boolean) {
        busy = true
        scope.launch {
            LaptopScreen.open(context as android.app.Activity, extend)
            busy = false
        }
    }
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("Экран ноутбука", style = MaterialTheme.typography.titleMedium)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(enabled = !busy, onClick = { open(false) }) { Text("Показать экран") }
                OutlinedButton(enabled = !busy, onClick = { open(true) }) { Text("Второй монитор") }
            }
            Text(
                "Откроется в VNC-клиенте (AVNC). Закроешь его — ноутбук перестанет показывать экран.",
                style = MaterialTheme.typography.bodySmall,
            )
        }
    }
}

@Composable
private fun UnlockCard() {
    val context = LocalContext.current
    var auto by remember { mutableStateOf(Unlock.isAuto(context)) }
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text("Разблокировка ноутбука", style = MaterialTheme.typography.titleMedium)
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text("Без подтверждения, если телефон разблокирован", Modifier.weight(1f))
                Switch(checked = auto, onCheckedChange = {
                    auto = it
                    Unlock.setAuto(context, it)
                })
            }
            Text(
                if (auto) {
                    "Открыл крышку с телефоном в руке — ноутбук разблокирован. Если телефон заблокирован, придёт запрос."
                } else {
                    "Каждый раз придёт запрос на телефон с подтверждением отпечатком или PIN."
                },
                style = MaterialTheme.typography.bodySmall,
            )
        }
    }
}

@Composable
private fun PowerCard() {
    val context = LocalContext.current
    var ignoring by remember { mutableStateOf(Power.isIgnoringOptimizations(context)) }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { ignoring = Power.isIgnoringOptimizations(context) }

    if (ignoring && !Power.isXiaomi) return
    Card(Modifier.fillMaxWidth()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            Text("Работа в фоне", style = MaterialTheme.typography.titleMedium)
            if (!ignoring) {
                Text("Без исключения из оптимизации батареи Android закроет Linet в фоне.")
                Button(onClick = { Power.requestIgnoreOptimizations(context) }) { Text("Снять ограничение") }
            }
            if (Power.isXiaomi) {
                Text(
                    "На Xiaomi ещё нужно: включить «Автозапуск», в «Контроле активности» выбрать " +
                        "«Нет ограничений» и закрепить Linet в списке недавних приложений (замок).",
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(onClick = { Power.openXiaomiAutostart(context) }) { Text("Автозапуск") }
                    OutlinedButton(onClick = { Power.openAppSettings(context) }) { Text("Настройки") }
                }
            }
        }
    }
}
