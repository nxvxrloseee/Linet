# Portable Linux Core & `linet-ryoku` Split Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Decouple `Linet` from Ryoku into a portable Linux daemon/CLI/Android suite while moving all Ryoku integration and the QML bar plugin into `/home/nxvxrlose/Documents/projects/linet-ryoku`.

**Architecture:** Replace hardcoded `ryoku-shell` and Hyprland assumptions in `linetd` with FreeDesktop `org.freedesktop.login1` (`/org/freedesktop/login1/session/auto`), `/proc` locker detection, optional `LINET_LOCK_*` argv hooks, opt-in LAN-only `--autolock`, and runtime `HYPRLAND_INSTANCE_SIGNATURE` detection. Propagate `Hello.caps` to Android `PeerInfo` so unsupported desktop features (`unlock`) stay hidden, and extract Ryoku assets + QML plugin into a standalone `linet-ryoku` repository using a systemd drop-in.

**Tech Stack:** Rust (`tokio`, `zbus` 5, `clap` 4, `serde`, `uniffi` 0.32), Kotlin / Jetpack Compose / Robolectric (JDK 17), Python 3, systemd user units.

**Spec:** `docs/superpowers/specs/2026-12-03-stage1-portable-linux-design.md`

## Global Constraints

- Base commit is `fix/transfer-reliability` (`a695e1d`); preserve all review fixes already committed in `a695e1d` (`ShareActivity`, `Notifier`, `Vnc`, `Unlocker` removal).
- Wire protocol `linet/1` (`crates/linet-core/src/proto.rs`) remains unchanged; `PeerRecord.caps` in `store.rs` must have `#[serde(default)]` so existing `~/.local/share/linet/peers.json` loads without migration.
- Zero references to `ryoku` in `Linet`'s `crates/`, `scripts/`, or `dist/`.
- `Vnc::start` and `Vnc::guard` must stay fail-closed (`LockState::Locked` and `LockState::Unknown` both forbid/stop capture).
- `LINET_LOCK_STATUS_CMD` and `LINET_LOCK_CMD` must split on ASCII whitespace into `(program, args)` — never invoke `sh -c`.
- Do not restart live `linetd.service` or modify `~/.config` during automated tasks unless explicitly requested by the user.

## Review Focus

1. **Dual-stack IPv4-mapped IPv6 and Tailscale CGNAT (`100.64.0.0/10`) in `--autolock`:** `quinn` dual-stack sockets report IPv4 peers as `::ffff:a.b.c.d`; `is_local_lan_ip` must unwrap IPv4-mapped addresses and reject `100.64.0.0/10` (Tailscale) while accepting RFC1918, IPv4 link-local, and IPv6 link-local/ULA. *(Tested in Task 2)*
2. **Locker process owned by another UID in `/proc`:** Multi-user/greeter sessions may run `swaylock`/`hyprlock` under another UID; `/proc/<pid>/status` matching must check `Uid:` against the current process UID before reporting `LockState::Locked`. *(Tested in Task 1)*
3. **Whitespace-only vs. broken `LINET_LOCK_STATUS_CMD`:** An unset or whitespace-only `LINET_LOCK_STATUS_CMD` must fall through to `login1`, whereas a non-empty command whose executable is missing or exits non-zero must return `LockState::Unknown` (never falling through to `Unlocked`). *(Tested in Task 1)*
4. **Legacy `peers.json` with missing `caps`:** Upgrading an existing installation starts with `caps = []` until first reconnect; `MainActivity` must hide `UnlockCard` on empty `caps` while keeping `LaptopScreenCard` visible when connected and `caps` is empty. *(Tested in Task 4)*
5. **`hyprctl eval` exiting `0` with `"unknown request"` on standard `hyprland.conf`:** `hyprctl eval` exits `0` even without Lua config; `eval_succeeded` must require trimmed stdout `"ok"` so `create_headless` falls back to `hyprctl keyword monitor`. *(Tested in Task 3)*

---

### Task 1: Portable Linux Lock Backend (`login1` + `/proc` + `LINET_LOCK_*` Hooks)

**Files:**
- Modify: `crates/linetd/src/unlock.rs`
- Modify: `crates/linetctl/src/main.rs:100-106`

**Interfaces:**
- Produces in `crates/linetd/src/unlock.rs`:
  - `pub enum LockState { Locked, Unlocked, Unknown }` (unchanged public API)
  - `pub async fn state() -> LockState`
  - `pub async fn status_json() -> String` (`backend` is `"custom"` when `LINET_LOCK_STATUS_CMD` has tokens, else `"login1"`)
  - `pub async fn lock() -> anyhow::Result<()>`
  - `pub async fn request_unlock() -> anyhow::Result<bool>` (desktop-neutral error: `"разблокировка экрана телефоном не поддерживается текущим backend; используйте пароль или системную PAM-аутентификацию"`)
  - Internal helpers: `fn parse_cmd(raw: Option<&str>) -> Option<(String, Vec<String>)>` and `fn proc_status_is_our_locker(status_text: &str, uid: u32) -> bool`

- [ ] **Step 1: Write failing unit tests in `crates/linetd/src/unlock.rs`**

```rust
    #[test]
    fn cmd_env_parsing_ignores_blank_and_splits_argv() {
        assert_eq!(parse_cmd(None), None);
        assert_eq!(parse_cmd(Some("   \t ")), None);
        assert_eq!(
            parse_cmd(Some("ryoku-shell lock status")),
            Some(("ryoku-shell".into(), vec!["lock".into(), "status".into()]))
        );
    }

    #[test]
    fn proc_status_matches_only_same_uid_wayland_lockers() {
        let sample = "Name:\thyprlock\nUmask:\t0022\nUid:\t1000\t1000\t1000\t1000\n";
        assert!(proc_status_is_our_locker(sample, 1000));
        assert!(!proc_status_is_our_locker(sample, 1001));
        let other = "Name:\tkitty\nUid:\t1000\t1000\t1000\t1000\n";
        assert!(!proc_status_is_our_locker(other, 1000));
    }

    #[tokio::test]
    async fn broken_custom_status_command_fails_closed_as_unknown() {
        assert_eq!(
            run_status_cmd("linet-nonexistent-lock-helper-xyz", &[]).await,
            LockState::Unknown
        );
    }
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p linetd unlock::tests --locked`
Expected: FAIL (`parse_cmd`, `proc_status_is_our_locker`, `run_status_cmd` not defined).

- [ ] **Step 3: Implement portable `unlock.rs` and `linetctl lock-status` error context**

In `crates/linetd/src/unlock.rs`:
- Implement `parse_cmd`, `run_status_cmd(prog: &str, args: &[String]) -> LockState` (3s timeout, `kill_on_drop(true)`), and `has_wayland_locker_process()` scanning `/proc/<pid>/status` against `unsafe { libc::geteuid() }` and `["hyprlock", "swaylock", "waylock", "gtklock"]`.
- Add cached system bus connection (`static SYSTEM_BUS: tokio::sync::OnceCell<zbus::Connection>`) and `#[zbus::proxy(interface = "org.freedesktop.login1.Session", default_service = "org.freedesktop.login1", default_path = "/org/freedesktop/login1/session/auto")] trait LoginSession { #[zbus(property)] fn locked_hint(&self) -> zbus::Result<bool>; fn lock(&self) -> zbus::Result<()>; }` built with `zbus::proxy::CacheProperties::No`.
- Wire `state()`: if `parse_cmd(std::env::var("LINET_LOCK_STATUS_CMD").ok().as_deref())` is `Some`, call `run_status_cmd`; else query `LoginSessionProxy::locked_hint()` (`Ok(true)` → `Locked`, `Ok(false)` → if `has_wayland_locker_process()` then `Locked` else `Unlocked`, `Err(_)` → `Unknown`).
- Wire `lock()`: check `state().await` (`Locked` → `Ok(())`, `Unknown` → `bail!("состояние блокировки недоступно; запрос не отправлен")`, `Unlocked` → run `LINET_LOCK_CMD` with 5s timeout if set, else `session_proxy.lock().await`).
- Update `request_unlock()` and `unsupported_unlock_always_fails` assertion to `"не поддерживается текущим backend"`.
- In `crates/linetctl/src/main.rs:103`, change `daemon.lock_status().await?` to `daemon.lock_status().await.context("linetd не отвечает — он запущен?")?`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p linetd unlock::tests --locked && cargo clippy -p linetd -p linetctl --all-targets --locked -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/linetd/src/unlock.rs crates/linetctl/src/main.rs
git commit -m "linetd: универсальный адаптер блокировки через login1 и LINET_LOCK_*"
```

---

### Task 2: Opt-in LAN-Only Autolock

**Files:**
- Modify: `crates/linetd/src/main.rs:48-55, 168-174`
- Modify: `crates/linetd/src/autolock.rs`

**Interfaces:**
- Produces in `crates/linetd/src/autolock.rs`:
  - `pub fn is_local_lan_ip(ip: std::net::IpAddr) -> bool`
  - `pub fn spawn(daemon: Arc<Daemon>)` (ignores sessions where `!is_local_lan_ip(s.connection().remote_address().ip())`)
- CLI flags in `crates/linetd/src/main.rs`:
  - `--autolock` (default `false`: `"Блокировать экран при уходе телефона из локальной сети"`)
  - `--no-autolock` (`#[arg(long, hide = true)]` compatibility alias; spawn when `args.autolock && !args.no_autolock`)

- [ ] **Step 1: Write failing IP classification tests in `crates/linetd/src/autolock.rs`**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    #[test]
    fn lan_filter_accepts_private_lan_and_rejects_tailscale_and_wan() {
        for ok in ["192.168.1.25", "10.0.0.5", "172.16.5.4", "172.31.255.1", "169.254.10.2", "::ffff:192.168.0.2", "fe80::1", "fd12:3456::1"] {
            assert!(is_local_lan_ip(ok.parse::<IpAddr>().unwrap()), "expected LAN: {ok}");
        }
        for nope in ["100.64.0.1", "100.101.102.103", "::ffff:100.90.1.2", "172.32.0.1", "127.0.0.1", "::1", "8.8.8.8", "2606:4700::1"] {
            assert!(!is_local_lan_ip(nope.parse::<IpAddr>().unwrap()), "expected non-LAN: {nope}");
        }
    }
}
```

- [ ] **Step 2: Run test to verify failure**

Run: `cargo test -p linetd autolock::tests --locked`
Expected: FAIL (`is_local_lan_ip` not found).

- [ ] **Step 3: Implement `is_local_lan_ip` and opt-in `--autolock`**

- In `crates/linetd/src/autolock.rs`: unwrap `IpAddr::V6(v6)` via `v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip)`. Return `true` only for `Ipv4Addr::is_private() || Ipv4Addr::is_link_local()` or `Ipv6Addr::is_unicast_link_local() || Ipv6Addr::is_unique_local()`. Filter `daemon.phone_session()` with `.filter(|s| is_local_lan_ip(s.connection().remote_address().ip()))` and update the comment in line 37 from `"Ryoku"` to `"системы"`.
- In `crates/linetd/src/main.rs`: add `autolock: bool`, hide `no_autolock: bool` (and hide `no_unlock: bool`), and spawn `autolock::spawn` only when `args.autolock && !args.no_autolock`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p linetd autolock::tests --locked && cargo clippy -p linetd --all-targets --locked -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/linetd/src/autolock.rs crates/linetd/src/main.rs
git commit -m "linetd: автоблокировка выключена по умолчанию и ограничена LAN"
```

---

### Task 3: Portable Wayland VNC & Desktop Dialog Fallbacks

**Files:**
- Modify: `crates/linetd/src/vnc.rs:55-120, 360-415, 435-485`
- Modify: `crates/linetd/src/notify.rs:220-250`
- Modify: `crates/linetctl/src/main.rs:258-266`

**Interfaces:**
- Produces in `crates/linetd/src/vnc.rs`:
  - `fn is_hyprland() -> bool` (`std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()`)
  - `fn eval_succeeded(exit_ok: bool, stdout: &[u8]) -> bool` (`exit_ok && std::str::from_utf8(stdout).unwrap_or("").trim() == "ok"`)

- [ ] **Step 1: Write failing unit tests in `crates/linetd/src/vnc.rs`**

```rust
    #[test]
    fn hyprctl_eval_requires_explicit_ok_stdout() {
        assert!(super::eval_succeeded(true, b"ok\n"));
        assert!(!super::eval_succeeded(true, b"unknown request\n"));
        assert!(!super::eval_succeeded(false, b"ok\n"));
    }
```

- [ ] **Step 2: Run test to verify failure**

Run: `cargo test -p linetd vnc::tests --locked`
Expected: FAIL (`eval_succeeded` not found).

- [ ] **Step 3: Implement dynamic Hyprland detection, `hyprctl keyword` fallback, and dialog fallbacks**

- In `crates/linetd/src/vnc.rs`:
  - Replace `"Ryoku: показ экрана запрещён..."` with `"показ экрана запрещён при блокировке или неизвестном состоянии сеанса"`.
  - In `start_inner`:
    - If `extend && !is_hyprland()`, `bail!("виртуальный второй монитор поддерживается только в Hyprland")`.
    - Compute `output: Option<String>` = if `extend` { `create_headless(width, height).await?; Some(HEADLESS.into())` } else if `is_hyprland()` { `Some(focused_monitor().await?)` } else { `None` }.
    - Append `keyboard_config(&xkb_dir).await` only when `is_hyprland()`.
    - Pass `--output={output}` and `.env("XKB_CONFIG_EXTRA_PATH", &xkb_dir)` to `wayvnc` only when `output` / `is_hyprland()` apply.
  - In `create_headless`: run `hyprctl eval`; if `!eval_succeeded(out.status.success(), &out.stdout)`, run `hyprctl keyword monitor "{HEADLESS},{w}x{h}@60,auto-right,{scale}"`.
- In `crates/linetd/src/notify.rs` (`prompt`): try `fuzzel`, `rofi`, `wofi` (`["--dmenu", "--prompt", title]`), `zenity`, `kdialog` (`["--title", "Linet", "--inputbox", title]`).
- In `crates/linetctl/src/main.rs` (`pick_files`): try `zenity` first; on `ErrorKind::NotFound`, try `kdialog` (`["--multiple", "--separate-output", "--title", "Отправить на телефон", "--getopenfilename", "."]`).

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test -p linetd --locked && cargo clippy -p linetd -p linetctl --all-targets --locked -- -D warnings`
Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**

```bash
git add crates/linetd/src/vnc.rs crates/linetd/src/notify.rs crates/linetctl/src/main.rs
git commit -m "linetd: переносимый запуск wayvnc, фоллбэк hyprctl keyword и диалогов"
```

---

### Task 4: Capability-Driven Android UI & FFI Manifest Cleanup

**Files:**
- Modify: `crates/linet-core/src/store.rs:11-29, 118-135`
- Modify: `crates/linet-core/src/client.rs:155-163, 241-248`
- Modify: `crates/linetd/src/daemon.rs:451-462, 505-512`
- Modify: `crates/linet-ffi/Cargo.toml:20-31`
- Modify: `crates/linet-ffi/src/lib.rs:34-45`
- Modify: `android/app/src/main/java/uniffi/linet_ffi/linet_ffi.kt` (regenerated)
- Modify: `android/app/src/main/java/org/linet/MainActivity.kt:98-118`
- Create: `android/app/src/test/java/org/linet/CapabilitiesUiTest.kt`

**Interfaces:**
- Produces in `crates/linet-core/src/store.rs`: `PeerRecord { ..., #[serde(default)] pub caps: Vec<String> }`
- Produces in `crates/linet-ffi/src/lib.rs`: `PeerInfo { pub id: String, pub name: String, pub kind: String, pub caps: Vec<String> }`
- Produces in `android/app/src/main/java/org/linet/MainActivity.kt`:
  - `internal fun shouldShowUnlockCard(caps: List<String>): Boolean = "unlock" in caps`
  - `internal fun shouldShowLaptopScreenCard(connected: Boolean, caps: List<String>): Boolean = connected && (caps.isEmpty() || "vnc" in caps)`

- [ ] **Step 1: Write failing Rust and Kotlin unit tests**

In `crates/linet-core/src/store.rs`:
```rust
    #[test]
    fn legacy_peer_json_without_caps_deserializes_to_empty_caps() {
        let raw = r#"[{"fingerprint":"0000000000000000000000000000000000000000000000000000000000000000","name":"pc","kind":"laptop","addrs":[],"paired_at":1}]"#;
        let peers: Vec<PeerRecord> = serde_json::from_str(raw).unwrap();
        assert!(peers[0].caps.is_empty());
    }
```

In `android/app/src/test/java/org/linet/CapabilitiesUiTest.kt`:
```kotlin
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
```

- [ ] **Step 2: Run Rust test to verify failure**

Run: `cargo test -p linet-core legacy_peer_json_without_caps --locked`
Expected: FAIL (`no field caps on type PeerRecord`).

- [ ] **Step 3: Implement `caps` propagation, regenerate UniFFI bindings, and gate cards in `MainActivity.kt`**

- Add `#[serde(default)] pub caps: Vec<String>` to `PeerRecord` in `store.rs`; populate/update `caps` from `hello.caps` in `Client::pair`, `Client::connect` (also trigger store update when `peer.caps != server_hello.caps`), `Daemon::try_pair`, and `Daemon::run_session` (plus `scripts/e2e.sh` unaffected because `#[serde(default)]`).
- Move `tracing-subscriber.workspace = true` under `[target.'cfg(target_os = "android")'.dependencies]` in `crates/linet-ffi/Cargo.toml`.
- Add `pub caps: Vec<String>` to `PeerInfo` in `crates/linet-ffi/src/lib.rs`.
- Regenerate Kotlin bindings (and rebuild Android `.so` if NDK is installed, else host bindgen):
  ```bash
  cargo build -q -p linet-ffi --lib
  cargo run -q -p linet-ffi --features bindgen --bin uniffi-bindgen -- \
      generate --library target/debug/liblinet_ffi.so --language kotlin --no-format \
      --out-dir android/app/src/main/java
  ```
  *(If `$HOME/Android/Sdk/ndk` exists, run `scripts/build-android-lib.sh` so `jniLibs/arm64-v8a/liblinet_ffi.so` stays in sync with `linet_ffi.kt`.)*
- In `MainActivity.kt`: add `shouldShowUnlockCard` and `shouldShowLaptopScreenCard`, extract `val peerCaps = when (val s = status) { is Status.Connected -> s.peer.caps; is Status.Offline -> s.peer.caps; Status.NotPaired -> emptyList() }`, replace `if (status is Status.Connected) LaptopScreenCard()` with `if (shouldShowLaptopScreenCard(status is Status.Connected, peerCaps)) LaptopScreenCard()`, and replace `if (status !is Status.NotPaired) UnlockCard()` with `if (shouldShowUnlockCard(peerCaps)) UnlockCard()`.

- [ ] **Step 4: Run Rust and Android tests**

Run:
```bash
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
JAVA_HOME=/usr/lib/jvm/java-17-openjdk ./android/gradlew -p android testDebugUnitTest
```
Expected: All Rust tests PASS with 0 warnings (including no manifest unused-dep warning on `linet-ffi`), and all Android unit tests PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/linet-core/ crates/linetd/src/daemon.rs crates/linet-ffi/ android/
git commit -m "linet-ffi, android: проброс Hello.caps и скрытие неподдерживаемой разблокировки"
```

---

### Task 5: Extract `linet-ryoku` Companion Repo & Clean `Linet` Installer/Docs

**Files:**
- Create (new repo `/home/nxvxrlose/Documents/projects/linet-ryoku`):
  - `plugin/` (imported from `/home/nxvxrlose/Documents/ryoku-plugins/linet/`)
  - `dist/ryoku-scrcpy.lua` (moved from `Linet/dist/ryoku-scrcpy.lua`)
  - `dist/ryoku.conf` (systemd drop-in for `linetd.service.d/ryoku.conf`)
  - `scripts/setup-ryoku.py`, `scripts/test-setup-ryoku.py`, `scripts/rollback-ryoku.py`, `scripts/install-ryoku-plugin.py`, `scripts/install-ryoku-plugin.sh` (moved from `Linet/scripts/`)
  - `docs/RYOKU.md`, `docs/RYOKU_VERIFICATION.md`, `docs/QYLOCK_PHONE_AUTH.md`, `docs/RYOKU_ADAPTATION_TASK.md` (moved from `Linet/`)
  - `README.md`
- Delete from `Linet`:
  - `dist/ryoku-scrcpy.lua`, `scripts/setup-ryoku.py`, `scripts/test-setup-ryoku.py`, `scripts/rollback-ryoku.py`, `scripts/install-ryoku-plugin.py`, `scripts/install-ryoku-plugin.sh`, `docs/RYOKU.md`, `docs/RYOKU_VERIFICATION.md`, `docs/QYLOCK_PHONE_AUTH.md`, `RYOKU_ADAPTATION_TASK.md`
- Modify in `Linet`:
  - `dist/linetd.service`
  - `scripts/install-user.py`
  - `scripts/test-install.py`
  - `README.md`
  - `docs/DESIGN.md`

**Interfaces:**
- `linet-ryoku/dist/ryoku.conf` sets `PartOf=ryoku-session.target`, `Environment="LINET_LOCK_STATUS_CMD=ryoku-shell lock status"`, and `Environment="LINET_LOCK_CMD=ryoku-shell lock"`.
- `Linet/dist/linetd.service` sets `PartOf=graphical-session.target` and `WantedBy=graphical-session.target` (no `@SESSION_TARGET@`).
- `Linet/scripts/install-user.py` `install(prefix, config, data, home, binaries)` takes 5 arguments (drops `target`).

- [ ] **Step 1: Update `scripts/test-install.py` in `Linet` for portable `graphical-session.target` and run to verify failure**

Update `scripts/test-install.py` line 20 and 27:
```python
    for _ in range(2):
        installer.install(prefix, config, data, home, binaries)
...
    assert 'WantedBy=graphical-session.target' in unit
    assert 'ryoku' not in unit
```
Run: `python3 scripts/test-install.py`
Expected: FAIL (`TypeError: install() missing 1 required positional argument: 'target'`).

- [ ] **Step 2: Initialize `/home/nxvxrlose/Documents/projects/linet-ryoku` and migrate Ryoku files + QML plugin**

- Create `/home/nxvxrlose/Documents/projects/linet-ryoku`, `git init`, copy `/home/nxvxrlose/Documents/ryoku-plugins/linet/` contents into `linet-ryoku/plugin/` (leaving original `~/Documents/ryoku-plugins/linet` untouched until user removes it, or noting it in `README.md`).
- Move the Ryoku files listed above into `linet-ryoku/`.
- Create `linet-ryoku/dist/ryoku.conf`:
  ```ini
  [Unit]
  PartOf=ryoku-session.target

  [Service]
  Environment="LINET_LOCK_STATUS_CMD=ryoku-shell lock status"
  Environment="LINET_LOCK_CMD=ryoku-shell lock"
  ```
- Update `linet-ryoku/scripts/install-ryoku-plugin.sh` so default `source_dir="${1:-$(pwd)/plugin}"`.
- Update `linet-ryoku/scripts/setup-ryoku.py` to also write `$XDG_CONFIG_HOME/systemd/user/linetd.service.d/ryoku.conf` and symlink `$XDG_CONFIG_HOME/systemd/user/ryoku-session.target.wants/linetd.service -> ../linetd.service` (tested in `linet-ryoku/scripts/test-setup-ryoku.py`), and update `rollback-ryoku.py` to use `XDG_CONFIG_HOME` and remove `linetd.service.d/ryoku.conf` + `ryoku-session.target.wants/linetd.service`. Add `linet-ryoku/README.md` and commit initial repo state in `linet-ryoku`.

- [ ] **Step 3: Clean `Linet` (`dist/linetd.service`, `scripts/install-user.py`, `README.md`, `docs/DESIGN.md`) and remove migrated Ryoku files**

- `dist/linetd.service`: `PartOf=graphical-session.target` and `WantedBy=graphical-session.target`.
- `scripts/install-user.py`: drop `target` parameter and `ryoku-session.target` check.
- `git rm` the migrated Ryoku scripts, Lua file, and Ryoku docs from `Linet`.
- Update `README.md` and `docs/DESIGN.md`: describe portable Linux behavior (`login1`, `LINET_LOCK_*` hooks, opt-in `--autolock`, `12 MiB` image / `1 MiB` control frame limits, `4` concurrent transfers per peer, «Показать в папке», confirmed `ShareActivity`, and a brief note pointing Ryoku users to `linet-ryoku`).

- [ ] **Step 4: Run full verification in both repos**

Run:
```bash
python3 scripts/test-install.py
! grep -ri "ryoku" crates/ scripts/ dist/
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
python3 /home/nxvxrlose/Documents/projects/linet-ryoku/scripts/test-setup-ryoku.py
ryoku plugin validate /home/nxvxrlose/Documents/projects/linet-ryoku/plugin
```
Expected: All tests and validators PASS, `grep` finds zero matches in `Linet`'s `crates/`, `scripts/`, and `dist/`.

- [ ] **Step 5: Commit in `Linet`**

```bash
git add -A
git commit -m "Отделена интеграция Ryoku в репо linet-ryoku, базовый Linet отвязан от оболочки"
```
