package org.linet

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.Uri
import android.os.BatteryManager
import android.os.IBinder
import android.util.Log
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.withContext
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock

/**
 * Держит процесс живым, пока есть сопряжённый ноутбук.
 *
 * Экономия батареи:
 * - никаких WakeLock, AlarmManager и периодических задач;
 * - соединение держит Rust-ядро, сам телефон keepalive не шлёт;
 * - переподключение запускается событиями (появился Wi-Fi, включился экран),
 *   а не опросом;
 * - mDNS-поиск — только короткими сеансами, когда ноутбук не найден по старому адресу.
 */
class LinetService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private lateinit var connectivity: ConnectivityManager
    private var discovery: Discovery? = null
    private val sending = Mutex()
    private val netLock = Any()
    private val lanNetworks = HashSet<Network>()
    private val vpnNetworks = HashSet<Network>()
    private var callbacksRegistered = false

    private val lanCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = updateNetwork(lan = true, network = network, available = true)
        override fun onLost(network: Network) = updateNetwork(lan = true, network = network, available = false)
    }

    private val vpnCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = updateNetwork(lan = false, network = network, available = true)
        override fun onLost(network: Network) = updateNetwork(lan = false, network = network, available = false)
    }

    private val defaultCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = onTransportsChanged()
        override fun onLost(network: Network) = onTransportsChanged()
    }

    private val screenOn = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            if (Linet.status.value is Status.Offline && hasAnyTransport()) onTransportsChanged()
        }
    }

    /** Последний отправленный заряд: шлём только изменения (шаг 1 % или зарядка). */
    private var battery: Pair<Int, Boolean>? = null

    private val batteryReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            val scale = intent.getIntExtra(BatteryManager.EXTRA_SCALE, 100).coerceAtLeast(1)
            val level = intent.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) * 100 / scale
            val status = intent.getIntExtra(BatteryManager.EXTRA_STATUS, -1)
            val charging = status == BatteryManager.BATTERY_STATUS_CHARGING ||
                status == BatteryManager.BATTERY_STATUS_FULL
            if (level < 0) return
            val now = level to charging
            if (now != battery) {
                battery = now
                sendBattery()
            }
        }
    }

    private fun sendBattery() {
        val (level, charging) = battery ?: return
        Linet.client(this).sendBattery(level.coerceIn(0, 100).toUByte(), charging)
    }

    override fun onCreate() {
        super.onCreate()
        createChannel()
        // startForeground обязателен даже перед немедленной остановкой, иначе Android уронит процесс.
        ServiceCompat.startForeground(
            this, NOTIFICATION_ID, notification(Linet.status.value),
            ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
        )
        if (Linet.client(this).paired() == null) {
            // Решение об остановке — в onStartCommand: можно повторить сохранение
            // уже принятого файла даже после удаления сопряжения.
            return
        }
        ensureStarted()
    }

    private fun ensureStarted() {
        if (callbacksRegistered) return
        connectivity = getSystemService(ConnectivityManager::class.java)
        discovery = Discovery(this)
        synchronized(netLock) {
            @Suppress("DEPRECATION")
            for (net in connectivity.allNetworks) {
                val caps = connectivity.getNetworkCapabilities(net) ?: continue
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
                ) {
                    lanNetworks.add(net)
                }
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) {
                    vpnNetworks.add(net)
                }
            }
        }
        val lanReq = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET)
            .build()
        val vpnReq = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_VPN)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        connectivity.registerNetworkCallback(lanReq, lanCallback)
        connectivity.registerNetworkCallback(vpnReq, vpnCallback)
        connectivity.registerDefaultNetworkCallback(defaultCallback)
        ContextCompat.registerReceiver(
            this, screenOn, IntentFilter(Intent.ACTION_SCREEN_ON), ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        // BATTERY_CHANGED рассылает сама система; липкий интент сразу даёт текущий заряд.
        ContextCompat.registerReceiver(
            this, batteryReceiver, IntentFilter(Intent.ACTION_BATTERY_CHANGED), ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        callbacksRegistered = true
        onTransportsChanged()
        scope.launch {
            withContext(Dispatchers.IO) { ExternalProxy.restore(this@LinetService) }
            onTransportsChanged()
        }

        scope.launch {
            Linet.status.distinctUntilChanged { a, b ->
                a::class == b::class && (a as? Status.Connected)?.viaVpn == (b as? Status.Connected)?.viaVpn
            }.collect { status ->
                getSystemService(NotificationManager::class.java).notify(NOTIFICATION_ID, notification(status))
                if (status is Status.Connected) {
                    discovery?.stop()
                    sendBattery()
                }
            }
        }
    }

    private fun updateNetwork(lan: Boolean, network: Network, available: Boolean) {
        val changed = synchronized(netLock) {
            val set = if (lan) lanNetworks else vpnNetworks
            if (available) set.add(network) else set.remove(network)
        }
        if (changed) onTransportsChanged()
    }

    private fun hasAnyTransport(): Boolean = synchronized(netLock) {
        lanNetworks.isNotEmpty() || vpnNetworks.isNotEmpty() ||
            (ExternalProxy.state.value.enabled && connectivity.activeNetwork != null)
    }

    private fun onTransportsChanged() {
        val (lan, vpn) = synchronized(netLock) {
            lanNetworks.isNotEmpty() to vpnNetworks.isNotEmpty()
        }
        val client = Linet.client(this)
        client.networkChanged(lan, vpn, ExternalProxy.state.value.enabled && connectivity.activeNetwork != null)
        scope.launch {
            if (!lan) {
                discovery?.stop()
            } else if (!client.isConnected()) {
                val peer = client.paired() ?: return@launch
                discovery?.findOnce(peer.id) { addr ->
                    runCatching { client.addAddress(addr) }
                }
            }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_RETRY_SAVE) {
            ServiceCompat.startForeground(
                this, NOTIFICATION_ID, notification(Linet.status.value),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
            )
            // Копирование большого файла не ограничено временем BroadcastReceiver.
            Transfers.retrySave(this, intent) {
                if (Linet.client(this).paired() == null) stopSelf(startId)
            }
            return if (Linet.client(this).paired() == null) START_NOT_STICKY else START_STICKY
        }
        if (Linet.client(this).paired() == null) {
            stopSelf(startId)
            return START_NOT_STICKY
        }
        ensureStarted()
        onTransportsChanged()
        if (intent?.action == ACTION_SEND_FILES) {
            // Каждый startForegroundService требует startForeground, даже если сервис уже запущен.
            ServiceCompat.startForeground(
                this, NOTIFICATION_ID, notification(Linet.status.value),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
            )
            val clip = intent.clipData
            val uris = (0 until (clip?.itemCount ?: 0)).mapNotNull { clip!!.getItemAt(it).uri }
            scope.launch(Dispatchers.IO) {
                // По одному файлу: так прогресс понятнее и меньше пиковая нагрузка.
                sending.withLock {
                    val connected = withTimeoutOrNull(CONNECT_WAIT_MS) {
                        Linet.client(this@LinetService).kick()
                        Linet.status.first { it is Status.Connected }
                    }
                    if (connected == null) {
                        Log.w(TAG, "нет соединения, отправка отменена")
                        return@withLock
                    }
                    for (uri in uris) {
                        runCatching { Transfers.send(this@LinetService, uri) }
                            .onFailure { Log.w(TAG, "send $uri", it) }
                    }
                }
            }
        }
        return START_STICKY
    }

    override fun onDestroy() {
        scope.cancel()
        discovery?.stop()
        if (callbacksRegistered) {
            connectivity.unregisterNetworkCallback(lanCallback)
            connectivity.unregisterNetworkCallback(vpnCallback)
            connectivity.unregisterNetworkCallback(defaultCallback)
            unregisterReceiver(screenOn)
            unregisterReceiver(batteryReceiver)
        }
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun createChannel() {
        val channel = NotificationChannel(CHANNEL_ID, "Подключение", NotificationManager.IMPORTANCE_MIN).apply {
            description = "Постоянное уведомление, без него Android закроет Linet в фоне"
            setShowBadge(false)
        }
        getSystemService(NotificationManager::class.java).createNotificationChannel(channel)
    }

    private fun notification(status: Status): Notification {
        val text = when (status) {
            is Status.Connected -> if (status.viaVpn) {
                "Подключено к ${status.peer.name} · VPN"
            } else {
                "Подключено к ${status.peer.name}"
            }
            is Status.Offline -> "${status.peer.name} не в сети"
            Status.NotPaired -> "Нет сопряжённых устройств"
        }
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_linet)
            .setContentTitle(text)
            .setContentIntent(open)
            .setOngoing(true)
            .setShowWhen(false)
            .build()
    }

    companion object {
        private const val TAG = "LinetService"
        private const val ACTION_SEND_FILES = "org.linet.SEND_FILES"
        const val ACTION_RETRY_SAVE = "org.linet.RETRY_SAVE"
        private const val CONNECT_WAIT_MS = 15_000L
        private const val CHANNEL_ID = "connection"
        private const val NOTIFICATION_ID = 1

        fun start(context: Context) {
            ContextCompat.startForegroundService(context, Intent(context, LinetService::class.java))
        }

        /** Синхронизирует текущие транспорты Android с Rust-клиентом до запуска сервиса (например, при сопряжении). */
        fun syncTransports(context: Context) {
            val cm = context.getSystemService(ConnectivityManager::class.java)
            var lan = false
            var vpn = false
            @Suppress("DEPRECATION")
            for (net in cm.allNetworks) {
                val caps = cm.getNetworkCapabilities(net) ?: continue
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                    caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
                ) {
                    lan = true
                }
                if (caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) {
                    vpn = true
                }
            }
            val externalProxy = ExternalProxy.state.value.enabled && cm.activeNetwork != null
            Linet.client(context).networkChanged(lan, vpn, externalProxy)
        }

        /** URI передаются через clipData вместе с правом на чтение. */
        fun sendFiles(context: Context, uris: List<Uri>) {
            if (uris.isEmpty()) return
            val clip = ClipData.newRawUri("files", uris.first())
            uris.drop(1).forEach { clip.addItem(ClipData.Item(it)) }
            val intent = Intent(context, LinetService::class.java)
                .setAction(ACTION_SEND_FILES)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            intent.clipData = clip
            ContextCompat.startForegroundService(context, intent)
        }

        fun stop(context: Context) {
            context.stopService(Intent(context, LinetService::class.java))
        }
    }
}
