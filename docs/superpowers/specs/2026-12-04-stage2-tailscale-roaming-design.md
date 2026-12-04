# Stage 2 Design: Seamless LAN ↔ Tailscale / WireGuard Roaming

**Date:** 2026-12-04  
**Base branch:** `main` (`2f403cf`)

## 1. Intent and Why

Linet currently works only when the phone and Linux machine share a local Wi-Fi/Ethernet subnet or phone hotspot: `daemon.rs` filters out `tailscale` and `wg` interfaces, `LinetService.kt` only listens for `TRANSPORT_WIFI` `onAvailable` events, `Client` keeps a single unbound UDP socket across network transitions, and losing Wi-Fi leaves an active QUIC session stuck until the 30-minute idle timeout.

The author wants Linet to work outside the home over **Tailscale** (or WireGuard), supporting **both** usage styles seamlessly:
1. **On-demand ("паузами" via Android Quick Settings tile to save battery):** Toggling Tailscale ON in the Android shade while away from home connects Linet within 1–2 seconds in the background without opening the Linet app; when away from Wi-Fi with Tailscale OFF, Linet parks completely (zero retry timers, zero stray packets to carrier CGNAT `100.64.0.0/10`, zero battery drain).
2. **Always-on roaming (home Wi-Fi ↔ mobile LTE + Tailscale):** Walking out of the house detects the dead LAN path in ~3 seconds (instead of 30 minutes) and switches to the laptop's Tailscale/WG IP. Walking back onto home Wi-Fi upgrades back to direct LAN (`192.168.x.x`) once cryptographically verified reachable — without dropping connection on foreign/coffee-shop Wi-Fi and without interrupting active file transfers.

---

## 2. Goals, Non-Goals, and Anti-Goals

### Goals
1. **First-class LAN + overlay (`tailscale*`, `wg*`) address discovery without re-pairing:** Advertise LAN addresses (`addrs`) and VPN/overlay interface addresses (`overlay_addrs`) separately in `Hello` on every handshake and push `Message::PeerAddrs` over active sessions whenever the server's interfaces change (e.g. running `tailscale up` while already connected at home).
2. **Instant reaction to Tailscale VPN & true zero-polling when offline:** Track active `TRANSPORT_WIFI`/`TRANSPORT_ETHERNET` and `TRANSPORT_VPN` (`removeCapability(NET_CAPABILITY_NOT_VPN)`) in `LinetService.kt`. Rebind the QUIC client UDP socket before dialing; never dial overlay/`100.64.0.0/10` addresses when VPN is inactive on Android; park `Client::run` with zero timers when neither LAN/tether nor VPN is active.
3. **Fast dead-path detection & safe return-to-LAN:** On network change/loss, verify an existing session with a 3-second `ping` (closing dead sessions immediately so transfers resume on the surviving path). When Wi-Fi becomes available while connected over an overlay address, probe stored LAN addresses in the background against the pinned laptop certificate and switch to LAN only if the laptop answers on LAN and no file transfer is active.
4. **LAN priority & mDNS/autolock isolation on `linetd`:** Give LAN addresses a 150 ms Happy-Eyeballs head start ahead of overlay addresses during `Client::dial`. Ensure overlay sessions (`tailscale*`, `wg*`, `100.64.0.0/10`, `fd7a:115c:a1e0::/48`) **never** mark a public/coffee-shop Wi-Fi as trusted for mDNS in `NetWatch::check_trust` and **never** count as physical LAN proximity in `--autolock`.
5. **Clear Android UI & manual IPv4/MagicDNS fallback:** Show `● Подключено · LAN` vs `● Подключено · VPN` in `PeerCard`, and provide an inline `"Указать адрес (Tailscale / IP)"` input when offline accepting `100.x.y.z`, `100.x.y.z:47321`, or a MagicDNS hostname (`host.tailnet.ts.net`, defaulting port to `47321`).

### Non-Goals
- Embedding `libtailscale` or userspace WireGuard inside the Android APK (external `AVNC` needs Android's system VPN to reach `vnc://100.x.y.z:5910`, and an in-process control plane would drain phone battery).
- Bypassing full-tunnel VPN Exit Nodes (`0.0.0.0/0`) via Android `Network.bindSocket` JNI for Return-to-LAN (when an Exit Node is explicitly enabled, staying routed over the VPN is expected; Return-to-LAN targets standard split-tunnel Tailscale/WG).
- IPv6 client dialing (Stage 2 keeps IPv4 dialing — every Tailscale node gets a stable `100.x.y.z` IPv4 address; IPv6 literals in manual input return a clear IPv4-only message).
- Wireless `scrcpy` (`ScreenShare.kt`) over mobile Tailscale (Android OS restricts Wireless Debugging `adb_wifi_enabled` to `TRANSPORT_WIFI`).
- Mobile Terminal Remote (`kitty`/`tmux`) and Shelf UI (deferred to Stage 3).

### Anti-Goals
- Breaking `linet/1` wire compatibility (`Hello` new fields use `#[serde(default, skip_serializing_if = "Vec::is_empty")]`; `Message::PeerAddrs` is appended immediately before `#[serde(other)] Unknown`).
- Sending packets to `100.64.0.0/10` over cellular when Android VPN is OFF (RFC 6598 is carrier-internal CGNAT space) or running background backoff loops when no eligible transport is active.
- Marking coffee-shop Wi-Fi as a trusted mDNS network in `trusted_networks.json` merely because the phone connected over Tailscale/WG.

---

## 3. Approaches Considered

### Approach A (Chosen): System Tailscale / WireGuard + Explicit `addrs`/`overlay_addrs` Sync + Transport-Aware Android Client
- Uses system `tailscaled`/`wg` on Linux and the official Tailscale/WireGuard Android VPN app (supporting one-tap Quick Settings tile toggling).
- Separates physical `addrs` from `overlay_addrs` (`tailscale*`/`wg*`) in `Hello`, `Message::PeerAddrs`, and `PeerRecord` so even RFC 1918 WireGuard subnets (`10.x.y.z`) get accurate VPN semantics alongside Tailscale (`100.x.y.z`).
- **Trade-off:** Requires the standard Tailscale/WireGuard app on Android, in exchange for 0% battery overhead when toggled off, full `AVNC` compatibility, and zero NAT/DERP maintenance in Linet.

### Approach B (Rejected): Embedded Userspace WireGuard / `libtailscale` Inside Linet APK
- Bundles Go/Rust WireGuard inside Linet's own process without Android's system VPN.
- **Why rejected:** External `AVNC` cannot route to `100.x.y.z:5910` through a private in-process socket, APK build/size complexity balloons, and Linet itself would pay continuous background control-plane battery cost.

---

## 4. Detailed Technical Design

### 4.1 Wire Protocol & Store Extensions (`crates/linet-core/src/proto.rs`, `store.rs`)

1. **`Hello` (`proto.rs`):**
   - Add `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub addrs: Vec<String>` (physical LAN IPv4 `SocketAddr`s) and `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub overlay_addrs: Vec<String>` (`tailscale*` / `wg*` IPv4 `SocketAddr`s).
2. **`Message::PeerAddrs` (`proto.rs`):**
   - Append `PeerAddrs { #[serde(default)] addrs: Vec<String>, #[serde(default)] overlay_addrs: Vec<String> }` immediately before `#[serde(other)] Unknown`.
3. **`PeerRecord` & bounded merging (`store.rs`):**
   - Add `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub overlay_addrs: Vec<String>` to `PeerRecord`.
   - `pub const MAX_PEER_ADDRS: usize = 8;`
   - `pub fn merge_addrs(target: &mut Vec<String>, active: Option<SocketAddr>, advertised: &[String])`: deduplicates valid IPv4 `SocketAddr` strings (`active` first if `Some`, then `advertised` excluding loopback unless `active` is loopback, then prior `target` entries), removing any entry from the opposite list (`addrs` vs `overlay_addrs`) when an IP's classification is known, and truncating each list to `MAX_PEER_ADDRS`.

### 4.2 Server Interface Classification, mDNS Privacy, and Autolock (`crates/linetd/src/daemon.rs`, `netwatch.rs`, `autolock.rs`)

1. **Physical LAN vs. Overlay (`tailscale*`, `wg*`) in `daemon.rs`:**
   - `const IGNORED_VIRTUAL: &[&str] = &["docker", "br-", "veth", "virbr", "vnet", "tun", "tap", "zt"];`
   - `fn is_overlay_iface(name: &str) -> bool { name.starts_with("tailscale") || name.starts_with("wg") }`
   - `local_interface_addrs(port: u16) -> (Vec<SocketAddr>, Vec<SocketAddr>)`: partitions non-loopback, non-link-local IPv4 interface addresses into `(lan_addrs, overlay_addrs)`:
     - Interface matching `is_overlay_iface(&i.name)` OR IP in CGNAT `100.64.0.0/10` → `overlay_addrs`;
     - Interface matching `IGNORED_VIRTUAL` → skipped;
     - Otherwise → `lan_addrs`.
   - `start_pairing()` includes both `lan_addrs` and `overlay_addrs` (LAN first) in the QR `Invite` so pairing works over LAN or Tailscale.
   - `server_hello(&self) -> Hello` populates `addrs` and `overlay_addrs` dynamically on every `PairAccept` and `Hello` reply.
2. **Preventing VPN sessions from trusting public Wi-Fi (`daemon.rs`, `netwatch.rs`, `autolock.rs`):**
   - Add `pub fn is_lan_session(&self, session: &Session) -> bool` and `pub fn has_lan_session(&self) -> bool` on `Daemon`: a session counts as physical LAN **only** if:
     a) `autolock::is_local_lan_ip(remote_ip)` is `true` (which excludes `100.64.0.0/10` and Tailscale IPv6 `fd7a:115c:a1e0::/48`), **AND**
     b) the local destination IP (`local_ip_towards(remote_ip)` or matching `overlay_addrs`) does **not** belong to an `overlay_iface` (`tailscale*` / `wg*`)!
     *(This guarantees a self-hosted `wg0` session on `10.8.0.x` is ALSO recognized as VPN, never whitelisting coffee-shop Wi-Fi in `NetWatch::check_trust` and never preventing `--autolock` when walking away!)*
   - In `NetWatch`:
     - Replace `if let Some(active) = &active && self.daemon.connected()` in `check_trust` with `&& self.daemon.has_lan_session()`.
     - Track `last_advertised: (Vec<String>, Vec<String>)`; on every 2s tick, if `daemon.advertised_addrs()` changed and `daemon.connected()`, broadcast `Message::PeerAddrs { addrs, overlay_addrs }`.

### 4.3 Transport-Aware Client, Socket Rebind, and Safe Return-to-LAN (`crates/linet-core/src/client.rs`, `files.rs`)

1. **Active transfer guard (`files.rs`):**
   - `pub fn has_active(&self) -> bool`: `true` if any `pending` entry has `active == true` or `!self.results.is_empty()`.
2. **Transport state & zero-battery parking (`client.rs`):**
   - `#[derive(Clone, Copy)] pub struct NetState { pub lan: bool, pub vpn: bool }` stored as `net_state: Mutex<Option<NetState>>` (`None` on CLI `linet-sim`, meaning all stored addresses are eligible; `Some` on Android).
   - `fn eligible_addrs(&self, peer: &PeerRecord) -> (Vec<SocketAddr>, Vec<SocketAddr>)`:
     - Parses `peer.addrs` (moving any `100.64.0.0/10` address into the overlay bucket) and `peer.overlay_addrs` (IPv4 only).
     - When `net_state` is `Some(ns)`:
       - Keep `lan_addrs` only if `ns.lan || !crate::hint::tether_addrs().is_empty()` (plus a one-shot `force_all: AtomicBool` set only by explicit manual user `kick_manual()` / `add_address_str()`, so USB-Ethernet or router-terminated setups still work on manual tap!).
       - Keep `overlay_addrs` (and any `100.64.0.0/10` IP) **only if `ns.vpn == true`**.
     - In `Client::run`: if both `lan_addrs` and `overlay_addrs` from `eligible_addrs(&peer)` are empty, do **not** dial or run a backoff timer — park directly on `tokio::select! { _ = self.kick.notified() => {}, Some(addr) = wait_hint(&peer) => ... }`!
3. **UDP socket rebind + 150 ms LAN head-start (`Client::dial_sets`):**
   - When `self.session()` is `None`, rebind the client endpoint onto a fresh OS UDP socket (`std::net::UdpSocket::bind(([0u8; 4], 0))` → `endpoint.rebind(sock)`) before spawning connection tasks so Android binds the new default/VPN `fwmark`.
   - Spawn `lan_addrs` immediately; if `lan_addrs` is non-empty, delay `overlay_addrs` tasks by `OVERLAY_STAGGER = Duration::from_millis(150)` inside their `JoinSet` futures before calling `connect_with`.
4. **Recording `via_vpn` & handling `Hello` / `PeerAddrs`:**
   - Track whether the connected address came from the overlay bucket (`session_via_vpn: AtomicBool`, `true` if `addr` was in `overlay_addrs` or `is_cgnat(addr.ip())`), exposed in `ClientEvent::Connected { peer: PeerRecord, via_vpn: bool }`.
   - On `pair`: classify `invite.addrs` (`100.64.0.0/10` → `overlay_addrs`, else `addrs`), then merge `hello.addrs` and `hello.overlay_addrs`.
   - On `connect` and inbound `Message::PeerAddrs`: update `PeerRecord.addrs` and `PeerRecord.overlay_addrs` via `merge_addrs` (passing `Some(active_addr)` only to the bucket that `active_addr` belongs to).
5. **Network transitions & Return-to-LAN (`Client::on_network_changed(&self, lan: bool, vpn: bool)`):**
   - Update `*self.net_state.lock().unwrap() = Some(NetState { lan, vpn })`.
   - Coalesce concurrent probes with `probing: AtomicBool` (plus a 200 ms settle sleep so simultaneous Wi-Fi + VPN callbacks merge).
   - If `self.session()` is `None`: call `self.kick()`.
   - Else (`Some(session)`):
     - If `self.is_connected_via_vpn()` && `!vpn`: immediately `session.close("vpn disabled")` + `self.kick()` (Tailscale tile was just turned OFF!).
     - Else check liveness via `tokio::time::timeout(Duration::from_secs(3), session.ping()).await`. If `Err(_)`: `session.close("network lost")` + `self.kick()`.
     - Else (`ping` succeeded) AND `lan` AND `self.is_connected_via_vpn()` AND `!self.transfers.has_active()`:
       - Take `peer.addrs` (non-CGNAT LAN addresses). If non-empty, create a temporary `transport::client_endpoint()` and race a 2-second QUIC handshake (`client_config(&self.identity, peer.fingerprint)`) against `peer.addrs`.
       - If any LAN address completes mTLS verification: close the probe connection, verify `!self.transfers.has_active()`, and call `session.close("switch to lan")` + `self.kick()`. (On coffee-shop Wi-Fi the probe fails/times out in ≤2 s and the Tailscale session continues untouched.)
6. **Manual IPv4 / MagicDNS input (`Client::add_address_str(&self, raw: &str) -> Result<SocketAddr>`):**
   - Trims `raw`. Rejects IPv6 literals (`SocketAddr::V6` / `IpAddr::V6`) with `"поддерживаются только IPv4-адреса (например, 100.x.y.z из Tailscale)"`.
   - Parses `a.b.c.d:port`, or bare `a.b.c.d` with `DEFAULT_PORT` (`47321`), or resolves `host` / `host:port` via `tokio::net::lookup_host` (3s timeout, first IPv4 result).
   - Inserts into `overlay_addrs` if `100.64.0.0/10` (or when `vpn && !lan`), else into `addrs`, sets `force_all` for one dial cycle, and calls `self.kick()`.

### 4.4 FFI & Android Integration (`linet-ffi`, `Linet.kt`, `LinetService.kt`, `MainActivity.kt`)

1. **UniFFI (`crates/linet-ffi/src/lib.rs`):**
   - `ConnState::Connected { peer: PeerInfo, via_vpn: bool }`.
   - `pub fn network_changed(&self, lan_available: bool, vpn_available: bool)` spawning `client.on_network_changed(lan_available, vpn_available)` on `self.rt`.
   - `pub fn kick(&self)` calls `self.client.kick_manual()` (enabling one-shot dial of all stored addresses even if transport detection missed USB-Ethernet/router VPN).
   - `pub fn add_address(&self, addr: String) -> Result<()>` calls `self.rt.block_on(self.client.add_address_str(&addr))`.
   - Rebuild `arm64-v8a/liblinet_ffi.so` and `linet_ffi.kt` via `scripts/build-android-lib.sh`.
2. **Android Service (`Linet.kt`, `LinetService.kt`):**
   - `Status.Connected(val peer: PeerInfo, val viaVpn: Boolean)` in `Linet.kt`.
   - In `LinetService.kt`:
     - Track active network sets (`lanNetworks = HashSet<Network>()`, `vpnNetworks = HashSet<Network>()`) on the main thread (or synchronized) via two `NetworkCallback`s:
       a) `lanCallback` with `NetworkRequest.Builder().addTransportType(TRANSPORT_WIFI).addTransportType(TRANSPORT_ETHERNET).build()` (works even on LAN-only Wi-Fi without WAN internet!);
       b) `vpnCallback` with `NetworkRequest.Builder().addTransportType(TRANSPORT_VPN).removeCapability(NET_CAPABILITY_NOT_VPN).build()`.
     - Also seed initial state in `onCreate` and call `notifyNetworkChanged()`, which invokes `Linet.client(this).networkChanged(lanNetworks.isNotEmpty(), vpnNetworks.isNotEmpty())` and, when disconnected with `lanNetworks.isNotEmpty()`, runs `discovery?.findOnce(...)`.
     - In `screenOn` receiver: only call `reconnect()` if `lanNetworks.isNotEmpty() || vpnNetworks.isNotEmpty()`.
     - Unregister both callbacks cleanly in `onDestroy()`.
3. **Android UI (`MainActivity.kt`):**
   - `PeerCard(name, connected, viaVpn, detail)`:
     - Connected subtitle: `if (viaVpn) "● Подключено · VPN" else "● Подключено · LAN"`.
     - When `!connected`: compact collapsible `"Указать адрес (Tailscale / IP)"` button expanding an `OutlinedTextField` (`"100.x.y.z или имя в Tailscale"`) + `"Сохранить"`, calling `io { Linet.client(context).addAddress(input) }`.

---

## 5. What Is Left to the Builder

- Unit and QUIC regression tests covering: `merge_addrs` non-destructive retention, `Hello`/`PeerAddrs` backward compatibility, `eligible_addrs` parking when VPN+LAN are false (blocking `100.64.0.0/10` on cellular), `150 ms` LAN head-start, `NetWatch`/`autolock` rejecting overlay sessions (`wg0` on `10.x` and `tailscale0` on `100.x` / `fd7a:...`), and `add_address_str` parsing (bare IPv4, `ip:port`, IPv6 rejection).
- Updating `README.md` and `docs/DESIGN.md` with concise Tailscale / WireGuard setup notes.
