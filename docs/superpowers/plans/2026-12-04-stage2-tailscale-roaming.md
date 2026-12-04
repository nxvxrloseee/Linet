# Stage 2: Seamless LAN ↔ Tailscale / WireGuard Roaming Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Enable Linet to roam seamlessly between local Wi-Fi/Ethernet/hotspot and Tailscale/WireGuard VPN (both always-on and toggled on-demand via Android Quick Settings) with zero battery drain when offline, automatic Return-to-LAN, and zero mDNS/autolock leaks on public Wi-Fi.

**Architecture:** Separate physical `addrs` from `overlay_addrs` (`tailscale*`/`wg*`) across `Hello`, `Message::PeerAddrs`, and `PeerRecord` so both Tailscale (`100.64.0.0/10`) and RFC 1918 WireGuard (`10.x.y.z`) get exact VPN semantics. Track `TRANSPORT_WIFI`/`TRANSPORT_ETHERNET` and `TRANSPORT_VPN` (`removeCapability(NET_CAPABILITY_NOT_VPN)`) in `LinetService.kt`, feeding `Client::on_network_changed(lan, vpn)` to park `Client::run` with zero timers when offline, rebind the QUIC UDP socket before dialing, give LAN a 150 ms Happy-Eyeballs head start, detect dead paths in 3 s, and upgrade VPN sessions back to cryptographically verified LAN when idle.

**Tech Stack:** Rust (`quinn` 0.11, `tokio`, `serde`/`ciborium`, `if-addrs`, `uniffi`), Kotlin + Jetpack Compose, Android `ConnectivityManager` (`NetworkCallback`), Gradle / JUnit4.

**Spec:** `docs/superpowers/specs/2026-12-04-stage2-tailscale-roaming-design.md`

## Global Constraints

- Preserve `linet/1` (`PROTO_VERSION = 1`) wire compatibility: new `Hello` fields use `#[serde(default, skip_serializing_if = "Vec::is_empty")]`; `Message::PeerAddrs` is appended immediately before `#[serde(other)] Unknown`.
- Never dial `overlay_addrs` or any RFC 6598 CGNAT (`100.64.0.0/10`) address on Android when `vpn == false` (except one-shot `force_all` from explicit user `kick_manual()` / `add_address_str()`), and run zero retry/backoff timers when `eligible_addrs` is empty.
- Overlay sessions (`tailscale*`, `wg*`, `100.64.0.0/10`, `fd7a:115c:a1e0::/48`) must never mark a NetworkManager connection as trusted in `trusted_networks.json` and must never count as physical LAN presence in `--autolock`.
- Client dialing remains IPv4-only in Stage 2; IPv6 literals in `add_address_str` fail with `"поддерживаются только IPv4-адреса (например, 100.x.y.z из Tailscale)"`.
- Any change to `crates/linet-ffi/src/lib.rs` types or methods requires running `bash scripts/build-android-lib.sh` so both `android/app/src/main/jniLibs/arm64-v8a/liblinet_ffi.so` and `android/app/src/main/java/uniffi/linet_ffi/linet_ffi.kt` stay ABI-synchronized.
- Keep zero `ryoku` references in `crates/`, `scripts/`, and `dist/`, and do not restart the user's live `linetd.service` or run network `git push`/`git pull`.

## Review Focus

1. Laptop temporarily disables `tailscaled` while connected on home Wi-Fi (`Hello.overlay_addrs` / `PeerAddrs.overlay_addrs` empty): `PeerStore` must retain previously learned `overlay_addrs` rather than wiping them (Task 1).
2. Self-hosted WireGuard (`wg0`) using RFC 1918 `10.8.0.1/24` while laptop is on coffee-shop Wi-Fi: `linetd` must classify `wg0` into `overlay_addrs` and treat `10.8.0.x` sessions arriving via `wg0` as non-LAN so public Wi-Fi is never added to `trusted_networks.json` and `--autolock` is not suppressed (Task 2).
3. Address bucket migration (`10.8.0.1:47321` previously stored in `PeerRecord.addrs` from manual input, later advertised in `Hello.overlay_addrs`): `update_peer_addrs` must remove `10.8.0.1:47321` from `addrs` so it is never probed as LAN or dialed without VPN (Task 1).
4. File transfer starts during the ≤2 s background Return-to-LAN QUIC probe: `on_network_changed` must re-check `!transfers.has_active()` after the probe handshake completes and abort closing the VPN session if a transfer is now in flight (Task 3).
5. Malformed or IPv6 manual address strings (`"  100.101.102.103  "`, `"[fd7a:115c:a1e0::1]:47321"`, `"fd7a:115c:a1e0::1"`, `""`, `"100.64.0.1:99999"`): `add_address_str` must trim whitespace, reject empty/invalid ports cleanly without mutating `peers.json`, and return the Russian IPv4-only message on bare and bracketed IPv6 (Task 3).

---

### Task 1: Protocol Extensions, `PeerRecord` Overlay Bucket, and Active Transfer Guard

**Files:**
- Modify: `crates/linet-core/src/proto.rs:36-45,138-143,172-223`
- Modify: `crates/linet-core/src/store.rs:11-33,121-145`
- Modify: `crates/linet-core/src/lib.rs:19`
- Modify: `crates/linet-core/src/files.rs:104-109,519-558`
- Modify: `crates/linet-core/src/test_support.rs:58-64`
- Modify: `crates/linet-core/src/client.rs:155-163,356-359,393-396`
- Modify: `crates/linet-ffi/src/lib.rs:212-217`
- Modify: `crates/linet-sim/src/main.rs:55-60`
- Modify: `crates/linetd/src/main.rs:148-153`
- Modify: `crates/linetd/src/daemon.rs:460-468`

**Interfaces:**
- Consumes: existing `Hello`, `Message`, `PeerRecord`, `Transfers`.
- Produces:
  - `Hello.addrs: Vec<String>` and `Hello.overlay_addrs: Vec<String>` (both `#[serde(default, skip_serializing_if = "Vec::is_empty")]`)
  - `Message::PeerAddrs { #[serde(default)] addrs: Vec<String>, #[serde(default)] overlay_addrs: Vec<String> }`
  - `PeerRecord.overlay_addrs: Vec<String>` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`)
  - `linet_core::store::MAX_PEER_ADDRS: usize = 8`
  - `linet_core::is_cgnat(ip: IpAddr) -> bool` (re-exported from `store::is_cgnat`, unwrapping IPv4-mapped IPv6 `::ffff:a.b.c.d` and checking `(o[0] == 100) && (o[1] & 0b1100_0000 == 64)`)
  - `linet_core::store::merge_addrs(target: &mut Vec<String>, active: Option<SocketAddr>, advertised: &[String])`
  - `linet_core::store::update_peer_addrs(peer: &mut PeerRecord, active: Option<(SocketAddr, bool)>, lan_advertised: &[String], overlay_advertised: &[String])`
  - `Transfers::has_active(&self) -> bool`

- [ ] **Step 1: Write failing unit tests in `proto.rs`, `store.rs`, and `files.rs`**

Add to `crates/linet-core/src/proto.rs` (`mod tests`):
```rust
#[test]
fn hello_and_peer_addrs_preserve_wire_compatibility() {
    let legacy = serde_json::json!({
        "id": 1,
        "body": {"t": "hello", "c": {"name": "pc", "kind": "laptop", "proto": 1}}
    });
    let mut buf = Vec::new();
    ciborium::into_writer(&legacy, &mut buf).unwrap();
    let Message::Hello(h) = decode(&buf).unwrap().body else { panic!("expected Hello") };
    assert!(h.addrs.is_empty() && h.overlay_addrs.is_empty());

    let env = Envelope {
        id: 2,
        reply_to: None,
        body: Message::PeerAddrs {
            addrs: vec!["192.168.1.10:47321".into()],
            overlay_addrs: vec!["100.101.102.103:47321".into()],
        },
    };
    let Message::PeerAddrs { addrs, overlay_addrs } = decode(&encode(&env).unwrap()).unwrap().body else {
        panic!("expected PeerAddrs");
    };
    assert_eq!(addrs, vec!["192.168.1.10:47321"]);
    assert_eq!(overlay_addrs, vec!["100.101.102.103:47321"]);
}
```

Add to `crates/linet-core/src/store.rs` (`mod security_tests`):
```rust
#[test]
fn merge_addrs_retains_existing_overlay_when_advertised_is_empty() {
    let mut overlay = vec!["100.101.102.103:47321".to_string()];
    merge_addrs(&mut overlay, None, &[]);
    assert_eq!(overlay, vec!["100.101.102.103:47321"]);

    let many: Vec<String> = (1..=12).map(|i| format!("192.168.1.{i}:47321")).collect();
    let mut lan = vec!["127.0.0.1:47321".into()];
    merge_addrs(&mut lan, Some("192.168.1.50:47321".parse().unwrap()), &many);
    assert_eq!(lan.len(), MAX_PEER_ADDRS);
    assert_eq!(lan[0], "192.168.1.50:47321");
    assert!(!lan.iter().any(|a| a.starts_with("127.")));
}

#[test]
fn reconcile_peer_addrs_moves_ip_between_lan_and_overlay_buckets() {
    let mut peer = PeerRecord {
        fingerprint: Fingerprint([7; 32]),
        name: "pc".into(),
        kind: DeviceKind::Laptop,
        addrs: vec!["10.8.0.1:47321".into(), "100.90.1.2:47321".into(), "192.168.1.5:47321".into()],
        overlay_addrs: vec![],
        paired_at: 1,
        cert: None,
        caps: vec![],
    };
    update_peer_addrs(
        &mut peer,
        Some(("192.168.1.5:47321".parse().unwrap(), false)),
        &["192.168.1.5:47321".into()],
        &["10.8.0.1:47321".into()],
    );
    assert_eq!(peer.addrs, vec!["192.168.1.5:47321"]);
    assert_eq!(peer.overlay_addrs, vec!["10.8.0.1:47321", "100.90.1.2:47321"]);
}
```

Add to `crates/linet-core/src/files.rs` (`mod tests`):
```rust
#[test]
fn has_active_tracks_outgoing_and_incoming_state() {
    let dir = tempfile::tempdir().unwrap();
    let transfers = Transfers::new(dir.path().to_path_buf(), 1024, Arc::new(|_| {}));
    assert!(!transfers.has_active());
    let (tx, _rx) = oneshot::channel();
    transfers.results.lock().unwrap().insert((1, 42), tx);
    assert!(transfers.has_active());
    transfers.results.lock().unwrap().clear();
    assert!(!transfers.has_active());
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p linet-core --locked`
Expected: FAIL to compile (`addrs`, `overlay_addrs`, `Message::PeerAddrs`, `merge_addrs`, `update_peer_addrs`, `has_active` missing).

- [ ] **Step 3: Implement protocol, store helpers, and `Transfers::has_active`**

- In `crates/linet-core/src/proto.rs`: add `addrs` and `overlay_addrs` to `Hello`; append `Message::PeerAddrs { #[serde(default)] addrs: Vec<String>, #[serde(default)] overlay_addrs: Vec<String> }` right before `Unknown`. Update existing `Hello` literals in `test_support.rs`, `client.rs`, `linet-ffi/src/lib.rs`, `linet-sim/src/main.rs`, and `linetd/src/main.rs` (`addrs: vec![], overlay_addrs: vec![]`).
- In `crates/linet-core/src/store.rs` (and re-export `is_cgnat` in `crates/linet-core/src/lib.rs`):
  - Add `#[serde(default, skip_serializing_if = "Vec::is_empty")] pub overlay_addrs: Vec<String>` to `PeerRecord` (update literals in `client.rs` and `daemon.rs`).
  - Implement `pub const MAX_PEER_ADDRS: usize = 8;`, `pub fn is_cgnat(ip: IpAddr) -> bool`, `pub fn merge_addrs(target: &mut Vec<String>, active: Option<SocketAddr>, advertised: &[String])` (keeps valid IPv4 `SocketAddr`s, `active` first, then `advertised`, then existing `target`; filters loopback unless `active` is that loopback; deduplicates in order; truncates to `MAX_PEER_ADDRS`), and `pub fn update_peer_addrs(peer: &mut PeerRecord, active: Option<(SocketAddr, bool)>, lan_advertised: &[String], overlay_advertised: &[String])` (migrates any `is_cgnat` entry from `peer.addrs` into `peer.overlay_addrs`, strips `overlay_advertised` + overlay `active` from `peer.addrs`, strips non-CGNAT `lan_advertised` + LAN `active` from `peer.overlay_addrs`, then merges both buckets).
- In `crates/linet-core/src/files.rs`: add `pub fn has_active(&self) -> bool` returning `self.pending.lock().unwrap().values().any(|o| o.active) || !self.results.lock().unwrap().is_empty()`.

- [ ] **Step 4: Run workspace tests to verify GREEN**

Run: `cargo test --workspace --locked`
Expected: PASS (all existing tests + 4 new tests green).

- [ ] **Step 5: Commit Task 1**

```bash
git add crates/linet-core/ crates/linet-ffi/src/lib.rs crates/linet-sim/src/main.rs crates/linetd/src/main.rs crates/linetd/src/daemon.rs
git commit -m "feat(core): add overlay_addrs to protocol and PeerStore"
```

---

### Task 2: `linetd` Overlay Interface Discovery, Live `PeerAddrs` Broadcast, mDNS Privacy, and `autolock` Isolation

**Files:**
- Modify: `crates/linetd/src/autolock.rs:18-75,78-108`
- Modify: `crates/linetd/src/vnc.rs:355-363`
- Modify: `crates/linetd/src/daemon.rs:214-272,422-440,515-525,613-629`
- Modify: `crates/linetd/src/netwatch.rs:59-143`

**Interfaces:**
- Consumes: `Hello.{addrs, overlay_addrs}`, `Message::PeerAddrs`, `linet_core::is_cgnat` (from Task 1).
- Produces:
  - `autolock::is_tailscale_ula(ip: IpAddr) -> bool` and updated `autolock::is_local_lan_ip(ip: IpAddr) -> bool`
  - `vnc::local_ip_towards(phone: IpAddr) -> Result<IpAddr>` (`pub(crate)`, unwrapping `::ffff:a.b.c.d`)
  - `Daemon::advertised_addrs(&self) -> (Vec<String>, Vec<String>)`
  - `Daemon::server_hello(&self) -> Hello`
  - `Daemon::is_lan_session(&self, session: &Session) -> bool` and `Daemon::has_lan_session(&self) -> bool`

- [ ] **Step 1: Write failing unit tests in `autolock.rs` and `daemon.rs`**

Extend `crates/linetd/src/autolock.rs` (`mod tests`) so `"fd7a:115c:a1e0::1"` and `"fd7a:115c:a1e0:ab12::5"` are in `nope` (`!is_local_lan_ip`), while `"fd12:3456::1"` stays in `ok`.

Add `#[cfg(test)] mod tests` to `crates/linetd/src/daemon.rs`:
```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_ifaces_routes_rfc1918_wg_to_overlay_and_skips_docker() {
        let sample = [
            ("lo", "127.0.0.1".parse().unwrap()),
            ("wlan0", "192.168.1.10".parse().unwrap()),
            ("tailscale0", "100.101.102.103".parse().unwrap()),
            ("wg0", "10.8.0.1".parse().unwrap()),
            ("eth0", "100.64.1.5".parse().unwrap()),
            ("docker0", "172.17.0.1".parse().unwrap()),
            ("tun0", "10.9.0.2".parse().unwrap()),
            ("wlan0", "169.254.1.2".parse().unwrap()),
        ];
        let (lan, overlay) = partition_ifaces(sample, 47321);
        assert_eq!(lan, vec!["192.168.1.10:47321".parse().unwrap()]);
        assert_eq!(
            overlay,
            vec![
                "10.8.0.1:47321".parse().unwrap(),
                "100.64.1.5:47321".parse().unwrap(),
                "100.101.102.103:47321".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn session_via_overlay_ip_is_not_lan_session() {
        let overlay_ips = vec!["10.8.0.1".parse().unwrap(), "100.101.102.103".parse().unwrap()];
        // Self-hosted WireGuard on 10.8.0.0/24 must NOT count as physical LAN
        assert!(!is_lan_session_for(
            "::ffff:10.8.0.2".parse().unwrap(),
            Some("10.8.0.1".parse().unwrap()),
            &overlay_ips,
        ));
        // Tailscale CGNAT must NOT count as physical LAN
        assert!(!is_lan_session_for(
            "100.101.102.104".parse().unwrap(),
            Some("100.101.102.103".parse().unwrap()),
            &overlay_ips,
        ));
        // Home Wi-Fi session while WG/Tailscale interfaces are up DOES count as LAN
        assert!(is_lan_session_for(
            "::ffff:192.168.1.25".parse().unwrap(),
            Some("192.168.1.10".parse().unwrap()),
            &overlay_ips,
        ));
    }
}
```

- [ ] **Step 2: Run `linetd` tests to verify failure**

Run: `cargo test -p linetd --locked`
Expected: FAIL (`partition_ifaces` / `is_lan_session_for` undefined, `fd7a:115c:a1e0::1` accepted as LAN).

- [ ] **Step 3: Implement `autolock`, `daemon`, and `netwatch` overlay logic**

- In `crates/linetd/src/autolock.rs`:
  - Add `pub fn is_tailscale_ula(ip: IpAddr) -> bool` returning `matches!(ip, IpAddr::V6(v6) if v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0])`.
  - Exclude `linet_core::is_cgnat(ip)` and `is_tailscale_ula(ip)` in `is_local_lan_ip`.
  - In `autolock::spawn`, replace both `is_local_lan_ip(s.connection().remote_address().ip())` checks with `daemon.is_lan_session(s)`.
- In `crates/linetd/src/vnc.rs`: make `local_ip_towards` `pub(crate)` and unwrap `IpAddr::V6(v6)` via `v6.to_ipv4_mapped()` before binding.
- In `crates/linetd/src/daemon.rs`:
  - Implement `const IGNORED_VIRTUAL: &[&str] = &["docker", "br-", "veth", "virbr", "vnet", "tun", "tap", "zt"];` and `fn is_overlay_iface(name: &str) -> bool { name.starts_with("tailscale") || name.starts_with("wg") }`.
  - Implement `partition_ifaces<'a>(ifaces: impl IntoIterator<Item = (&'a str, IpAddr)>, port: u16) -> (Vec<SocketAddr>, Vec<SocketAddr>)` (non-loopback, non-link-local IPv4: `is_overlay_iface(name) || linet_core::is_cgnat(ip)` → `overlay`, `IGNORED_VIRTUAL` substring → skip, else → `lan`; sort + dedup both) and `local_interface_addrs(port: u16)` + `overlay_iface_ips() -> Vec<IpAddr>` (all IPs on `is_overlay_iface` or `is_cgnat` or `autolock::is_tailscale_ula`).
  - Add `pub fn advertised_addrs(&self) -> (Vec<String>, Vec<String>)` and `fn server_hello(&self) -> Hello` (cloning `self.hello` with `addrs` and `overlay_addrs`); send `self.server_hello()` in both `Message::PairAccept` and `Message::Hello` replies; in `start_pairing()`, concatenate `lan` + `overlay` (`lan` first) for `Invite::new`.
  - Implement `is_lan_session_for(remote: IpAddr, local: Option<IpAddr>, overlay_ips: &[IpAddr]) -> bool`, `pub fn is_lan_session(&self, session: &Session) -> bool` (resolving `local` via `session.connection().local_ip().or_else(|| crate::vnc::local_ip_towards(remote).ok())`), and `pub fn has_lan_session(&self) -> bool`.
- In `crates/linetd/src/netwatch.rs`:
  - Change `self.daemon.connected()` in `check_trust` (`line 122`) to `self.daemon.has_lan_session()`.
  - Add `last_advertised: (Vec<String>, Vec<String>)` initialized from `daemon.advertised_addrs()` in `NetWatch::new`; on each `TICK` in `spawn`, call `self.maybe_broadcast_addrs().await` which checks if `self.daemon.advertised_addrs()` differs from `self.last_advertised`, updates `self.last_advertised`, and if `self.daemon.connected()`, calls `self.daemon.broadcast(linet_core::Message::PeerAddrs { addrs, overlay_addrs }).await`.

- [ ] **Step 4: Run `linetd` tests and clippy to verify GREEN**

Run: `cargo test -p linetd --locked && cargo clippy -p linetd --all-targets --locked -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit Task 2**

```bash
git add crates/linetd/src/autolock.rs crates/linetd/src/vnc.rs crates/linetd/src/daemon.rs crates/linetd/src/netwatch.rs
git commit -m "feat(linetd): advertise overlay addrs and isolate mDNS/autolock from VPN"
```

---

### Task 3: Transport-Aware `Client`, Socket Rebind, 150 ms Happy Eyeballs, and Safe Return-to-LAN

**Files:**
- Modify: `crates/linet-core/src/client.rs:1-403`
- Modify: `crates/linet-sim/src/main.rs:84-86`
- Modify: `crates/linet-ffi/src/lib.rs:229`

**Interfaces:**
- Consumes: `Hello.{addrs, overlay_addrs}`, `Message::PeerAddrs`, `PeerRecord.overlay_addrs`, `linet_core::is_cgnat`, `store::{merge_addrs, update_peer_addrs}`, `Transfers::has_active` (from Task 1).
- Produces:
  - `#[derive(Debug, Clone, Copy, PartialEq, Eq)] pub struct NetState { pub lan: bool, pub vpn: bool }`
  - `ClientEvent::Connected { peer: PeerRecord, via_vpn: bool }`
  - `Client::is_connected_via_vpn(&self) -> bool`
  - `Client::kick_manual(&self)`
  - `Client::on_network_changed(&self, lan: bool, vpn: bool)` (`async`)
  - `Client::add_address_str(&self, raw: &str) -> Result<SocketAddr>` (`async`)

- [ ] **Step 1: Write failing QUIC & state-machine tests in `crates/linet-core/src/client.rs`**

Add tests in `crates/linet-core/src/client.rs` (`mod tests`):
1. `eligible_addrs_parks_without_timers_when_offline_and_blocks_cgnat_without_vpn` (`#[tokio::test(start_paused = true)]`): seed `PeerRecord` with `addrs: ["192.168.1.10:47321"]`, `overlay_addrs: ["100.101.102.103:47321"]`; call `client.on_network_changed(false, false).await`; assert `client.eligible_addrs(&peer)` is `(vec![], vec![])`; call `client.on_network_changed(true, false).await` and assert `100.101.102.103:47321` is still excluded; call `client.kick_manual()` and assert one-shot `eligible_addrs(&peer)` returns both before resetting to `(lan_only, vec![])` on the next call.
2. `lan_headstart_prefers_lan_over_overlay_and_learns_peer_addrs` (`#[tokio::test]`): spin up two local `transport::server_endpoint`s sharing `server_id` — "LAN" delaying `accept_bi` by `20ms` and "overlay" replying immediately; seed `PeerRecord` with `addrs: [lan_addr]` and `overlay_addrs: [overlay_addr]`; run `client.run(tx)` and assert `ClientEvent::Connected { via_vpn: false, .. }` wins because overlay is staggered by `150ms`; send `Message::PeerAddrs { addrs: vec![lan_addr.to_string()], overlay_addrs: vec!["100.77.88.99:47321".into()] }` from server and assert `client.paired().unwrap().overlay_addrs` contains `"100.77.88.99:47321"`.
3. `return_to_lan_switches_from_vpn_when_lan_answers_and_stays_on_foreign_wifi` (`#[tokio::test]`): connect client via `overlay_addrs` (`ClientEvent::Connected { via_vpn: true, .. }`) while `addrs` holds a closed port (`127.0.0.1:<unused>`); call `client.on_network_changed(true, true).await` and assert the existing `session` stays open (simulating coffee-shop Wi-Fi); then point `addrs` to a live LAN `server_endpoint` with the same `server_id`, call `client.on_network_changed(true, true).await`, and assert client emits `Disconnected` followed by `ClientEvent::Connected { via_vpn: false, .. }`.
4. `return_to_lan_aborts_switch_when_transfer_becomes_active` (`#[tokio::test]`): while connected with `via_vpn == true` and a live LAN server available, insert an in-flight entry in `transfers` (`has_active() == true`), call `client.on_network_changed(true, true).await`, and assert the VPN session is NOT closed.
5. `add_address_str_parses_ipv4_and_rejects_ipv6_and_empty` (`#[tokio::test]`): seed a paired `PeerRecord`; assert `client.add_address_str("  100.101.102.103  ").await.unwrap()` equals `"100.101.102.103:47321".parse().unwrap()` and lands in `overlay_addrs`; assert `client.add_address_str("192.168.1.7:48000").await.unwrap()` lands in `addrs`; assert `"[fd7a:115c:a1e0::1]:47321"` and `"fd7a:115c:a1e0::1"` fail with `"поддерживаются только IPv4-адреса"`; assert `""` and `"100.64.0.1:99999"` return `Err` without altering stored addresses.

- [ ] **Step 2: Run `linet-core` tests to verify failure**

Run: `cargo test -p linet-core --locked`
Expected: FAIL to compile (`on_network_changed`, `kick_manual`, `add_address_str`, `ClientEvent::Connected { peer, via_vpn }` missing).

- [ ] **Step 3: Implement transport-aware `Client` in `crates/linet-core/src/client.rs`**

- Constants: `OVERLAY_STAGGER = Duration::from_millis(150)`, `NET_SETTLE = Duration::from_millis(200)`, `DEAD_PATH_PING = Duration::from_secs(3)`, `LAN_PROBE_TIMEOUT = Duration::from_secs(2)`, `DNS_TIMEOUT = Duration::from_secs(3)`.
- Fields on `Client`: `net_state: Mutex<Option<NetState>>`, `session_via_vpn: AtomicBool`, `force_all: AtomicBool`, `net_seq: AtomicU64`, `probe_lock: tokio::sync::Mutex<()>`.
- Implement `eligible_addrs(&self, peer: &PeerRecord) -> (Vec<SocketAddr>, Vec<SocketAddr>)`:
  - Parse IPv4 `SocketAddr`s from `peer.addrs` (moving any `crate::is_cgnat(a.ip())` into `overlay`) and `peer.overlay_addrs`.
  - Consume `let forced = self.force_all.swap(false, Ordering::AcqRel);`. If `!forced`, apply `*self.net_state.lock().unwrap()`: when `Some(ns)`, clear `lan` unless `ns.lan || !crate::hint::tether_addrs().is_empty()`, and clear `overlay` unless `ns.vpn`.
- Implement `dial_sets(&self, fp: Fingerprint, lan: &[SocketAddr], overlay: &[SocketAddr]) -> Result<(Connection, SocketAddr, bool)>`:
  - If `self.session().is_none()`, bind `std::net::UdpSocket::bind(([0u8; 4], 0))` and call `endpoint.rebind(sock)` before spawning connection tasks.
  - Spawn `lan` tasks immediately (`via_vpn = false`) and `overlay` tasks (`via_vpn = true`, sleeping `OVERLAY_STAGGER` first when `!lan.is_empty()`).
- Update `pair`, `connect`, and `run`:
  - `pair`: split `invite.addrs` by `crate::is_cgnat`, dial via `dial_sets`, then populate `PeerRecord` with `update_peer_addrs(&mut record, Some((addr, via_vpn)), &hello.addrs, &hello.overlay_addrs)`.
  - `connect`: take `(lan, overlay) = self.eligible_addrs(peer)`, dial via `dial_sets`, set `self.session_via_vpn.store(via_vpn, Ordering::Release)`, and persist `update_peer_addrs(p, Some((addr, via_vpn)), &server_hello.addrs, &server_hello.overlay_addrs)` plus `cert`/`caps`.
  - `run`: when `self.eligible_addrs(&peer)` returns `(lan, overlay)` both empty, emit `Disconnected("нет доступной сети".into())` once if `!reported_down`, and park on `tokio::select! { _ = self.kick.notified() => backoff = BACKOFF_MIN, Some(addr) = wait_hint(&peer) => { ... continue; } }` without any `sleep(backoff)` arm! On inbound `Message::PeerAddrs { addrs, overlay_addrs }`, update `PeerStore` via `update_peer_addrs(p, None, &addrs, &overlay_addrs)` and `continue` instead of forwarding to UI. Emit `ClientEvent::Connected { peer: connected_peer, via_vpn: self.is_connected_via_vpn() }`.
- Implement `on_network_changed(&self, lan: bool, vpn: bool)`:
  - Store `Some(NetState { lan, vpn })`, bump `my_seq = self.net_seq.fetch_add(1, Ordering::AcqRel) + 1`, sleep `NET_SETTLE`, and return if `self.net_seq.load(Ordering::Acquire) != my_seq`.
  - Lock `self.probe_lock.lock().await`, re-read `NetState { lan, vpn }`:
    - `None` session → `self.kick(); return;`
    - `self.is_connected_via_vpn() && !vpn` → `session.close("vpn disabled"); self.kick(); return;`
    - `tokio::time::timeout(DEAD_PATH_PING, session.ping()).await.is_err()` → `session.close("network lost"); self.kick(); return;`
    - If `lan && self.is_connected_via_vpn() && !self.transfers.has_active()`: probe non-CGNAT IPv4 `peer.addrs` using a fresh `transport::client_endpoint()` + `client_config(&self.identity, peer.fingerprint)` with `LAN_PROBE_TIMEOUT`; if any LAN address completes TLS handshake, close the probe connection, re-verify `!self.transfers.has_active()` and `self.session().is_some_and(|s| Arc::ptr_eq(&s, &session))`, then `session.close("switch to lan"); self.kick();`.
- Implement `kick_manual(&self)` (`self.force_all.store(true, Ordering::Release); self.kick();`), `add_address(&self, addr: SocketAddr) -> Result<()>` (routing `is_cgnat` to `overlay_addrs`, else `addrs`), and `add_address_str(&self, raw: &str) -> Result<SocketAddr>` (trim, reject empty, reject `[...]` / `IpAddr::V6` / `SocketAddr::V6` with `"поддерживаются только IPv4-адреса (например, 100.x.y.z из Tailscale)"`, parse `SocketAddr::V4`, `Ipv4Addr` + `DEFAULT_PORT`, or `tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host(...))` first IPv4, route to `overlay_addrs` if `is_cgnat(addr.ip())` or `net_state == Some(NetState { lan: false, vpn: true })`, set `force_all = true`, kick).
- Update `ClientEvent::Connected` match arms in `crates/linet-sim/src/main.rs` (`println!("подключено к {}{}", peer.name, if via_vpn { " (VPN)" } else { "" })`) and `crates/linet-ffi/src/lib.rs` (`ClientEvent::Connected { peer, .. }`).

- [ ] **Step 4: Run workspace tests and clippy to verify GREEN**

Run: `cargo test --workspace --locked && cargo clippy --workspace --all-targets --locked -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit Task 3**

```bash
git add crates/linet-core/src/client.rs crates/linet-sim/src/main.rs crates/linet-ffi/src/lib.rs
git commit -m "feat(core): add transport-aware roaming, LAN head-start, and return-to-LAN"
```

---

### Task 4: `linet-ffi` Bindings, Android VPN/LAN `NetworkCallback`s, UI, and Docs

**Files:**
- Modify: `crates/linet-ffi/src/lib.rs:53-59,228-235,280-291`
- Modify: `android/app/src/main/java/org/linet/Linet.kt:16-20,52-57`
- Modify: `android/app/src/main/java/org/linet/LinetService.kt:45-60,99-130,175-205`
- Modify: `android/app/src/main/java/org/linet/MainActivity.kt:98-127,182-224`
- Modify: `android/app/src/test/java/org/linet/CapabilitiesUiTest.kt`
- Modify: `README.md`
- Modify: `docs/DESIGN.md`

**Interfaces:**
- Consumes: `ClientEvent::Connected { peer, via_vpn }`, `Client::on_network_changed`, `Client::kick_manual`, `Client::add_address_str` (from Task 3).
- Produces:
  - `ConnState::Connected { peer: PeerInfo, via_vpn: bool }`
  - `LinetClient::network_changed(&self, lan_available: bool, vpn_available: bool)`
  - `LinetClient::kick(&self)` (calls `kick_manual()`) and `LinetClient::add_address(&self, addr: String) -> Result<()>` (calls `add_address_str`)
  - `Status.Connected(val peer: PeerInfo, val viaVpn: Boolean)`
  - `internal fun peerStatusLabel(connected: Boolean, viaVpn: Boolean): String`

- [ ] **Step 1: Write failing Kotlin unit test in `CapabilitiesUiTest.kt`**

Add to `android/app/src/test/java/org/linet/CapabilitiesUiTest.kt`:
```kotlin
@Test
fun peerStatusLabelDistinguishesLanVpnAndOffline() {
    assertEquals("○ Не в сети", peerStatusLabel(connected = false, viaVpn = false))
    assertEquals("○ Не в сети", peerStatusLabel(connected = false, viaVpn = true))
    assertEquals("● Подключено · LAN", peerStatusLabel(connected = true, viaVpn = false))
    assertEquals("● Подключено · VPN", peerStatusLabel(connected = true, viaVpn = true))
}
```

- [ ] **Step 2: Run Android unit test to verify failure**

Run: `./android/gradlew -Dorg.gradle.java.home=/usr/lib/jvm/java-17-openjdk -p android testDebugUnitTest`
Expected: FAIL (`Unresolved reference: peerStatusLabel`).

- [ ] **Step 3: Update `linet-ffi`, rebuild JNI `.so` + `linet_ffi.kt`, and implement Android service/UI + docs**

- In `crates/linet-ffi/src/lib.rs`:
  - Change `ConnState::Connected` to `Connected { peer: PeerInfo, via_vpn: bool }` and map `ClientEvent::Connected { peer, via_vpn } => ConnState::Connected { peer: (&peer).into(), via_vpn }`.
  - Add `pub fn network_changed(&self, lan_available: bool, vpn_available: bool)` spawning `client.on_network_changed(lan_available, vpn_available)` on `self.rt`.
  - Update `pub fn kick(&self)` to call `self.client.kick_manual()` and `pub fn add_address(&self, addr: String) -> Result<()>` to call `self.rt.block_on(self.client.add_address_str(&addr)).map(|_| ())?`.
- Run `bash scripts/build-android-lib.sh` so `android/app/src/main/jniLibs/arm64-v8a/liblinet_ffi.so` and `android/app/src/main/java/uniffi/linet_ffi/linet_ffi.kt` are regenerated together.
- In `android/app/src/main/java/org/linet/Linet.kt`:
  - Update `Status.Connected(val peer: PeerInfo, val viaVpn: Boolean)` and map `is ConnState.Connected -> Status.Connected(state.peer, state.viaVpn)`.
- In `android/app/src/main/java/org/linet/LinetService.kt`:
  - Maintain synchronized `lanNetworks = HashSet<Network>()` and `vpnNetworks = HashSet<Network>()` via two `NetworkCallback`s:
    - `lanCallback`: `NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_WIFI).addTransportType(NetworkCapabilities.TRANSPORT_ETHERNET).build()`
    - `vpnCallback`: `NetworkRequest.Builder().addTransportType(NetworkCapabilities.TRANSPORT_VPN).removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN).build()`
  - Seed both sets from `connectivity.allNetworks` (`connectivity.getNetworkCapabilities(net)`) in `onCreate` before registering callbacks, then call `onTransportsChanged()`.
  - `onTransportsChanged()` reads `(lan, vpn)` under lock, calls `Linet.client(this).networkChanged(lan, vpn)`, and when `lan && !Linet.client(this).isConnected()`, triggers `Linet.client(this).paired()?.let { peer -> discovery?.findOnce(peer.id) { addr -> Linet.client(this).addAddress(addr) } }`.
  - In `screenOn`: only call `onTransportsChanged()` when `Linet.status.value is Status.Offline && hasAnyTransport()`.
  - In `status` collector (`line 112`): replace `distinctUntilChanged { a, b -> a::class == b::class }` with `distinctUntilChanged { a, b -> a::class == b::class && (a as? Status.Connected)?.viaVpn == (b as? Status.Connected)?.viaVpn }`; in `notification(status)` show `"Подключено к ${status.peer.name} · VPN"` when `status.viaVpn` else `"Подключено к ${status.peer.name}"`.
  - Unregister both `lanCallback` and `vpnCallback` in `onDestroy()`.
- In `android/app/src/main/java/org/linet/MainActivity.kt`:
  - Add `internal fun peerStatusLabel(connected: Boolean, viaVpn: Boolean): String = when { !connected -> "○ Не в сети"; viaVpn -> "● Подключено · VPN"; else -> "● Подключено · LAN" }`.
  - Update `PeerCard(name: String, connected: Boolean, viaVpn: Boolean = false, detail: String?)` to render `Text(peerStatusLabel(connected, viaVpn))` and, when `!connected`, a collapsible `"Указать адрес (Tailscale / IP)"` `OutlinedButton` revealing an `OutlinedTextField` (`label = { Text("100.x.y.z или имя в Tailscale") }`) + `"Сохранить"` button calling `io { Linet.client(context).addAddress(manualAddr) }`, displaying success or `LinetException` message in `info`.
- Update `README.md` (short section/paragraph on Tailscale / WireGuard usage: automatic address sync, Quick Settings tile support, VNC over Tailscale, manual address fallback) and `docs/DESIGN.md` (`Сеть` and `Сообщения` sections: `Hello.addrs`/`overlay_addrs`, `PeerAddrs`, 150 ms LAN priority, Return-to-LAN, mDNS/autolock isolation).

- [ ] **Step 4: Run full verification suite**

Run:
1. `cargo test --workspace --locked`
2. `cargo clippy --workspace --all-targets --locked -- -D warnings`
3. `./android/gradlew -Dorg.gradle.java.home=/usr/lib/jvm/java-17-openjdk -p android testDebugUnitTest assembleDebug`
4. `python3 -B scripts/test-install.py`
Expected: All Rust tests pass, 0 clippy warnings, Gradle `BUILD SUCCESSFUL`, installer tests `OK`.

- [ ] **Step 5: Commit Task 4**

```bash
git add crates/linet-ffi/src/lib.rs android/app/src/main/java/org/linet/ android/app/src/test/java/org/linet/CapabilitiesUiTest.kt README.md docs/DESIGN.md
git commit -m "feat(android): add Tailscale/VPN callbacks, status badge, and manual address input"
```
