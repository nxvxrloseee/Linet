# Stage 1 Design: Portable Linux Core and `linet-ryoku` Repository Split

**Date:** 2026-12-03  
**Base branch / commit:** `fix/transfer-reliability` (`a695e1d50fbc416fc1deb54d0afb1a202be460fc`, which already includes the code-review fixes for `ShareActivity`, `Notifier`, `Vnc`, `Unlocker`, and `setup-ryoku.py`)

## 1. Context, Intent, and Overall Roadmap

Linet started as a tightly coupled bridge for a single laptop setup (first Hyprland + Caelestia, then Hyprland + Ryoku) paired with an Android phone. In daily practice, the author uses Linet for two core workflows:
1. Fast bidirectional data exchange (files, screenshots, clipboard text and images);
2. Checking on and nudging long-running terminal tasks (`Antigravity CLI`, `Codex`, `pacman`/`sudo` prompts in `kitty`) — both at home (where the laptop stays unlocked) and away from home.

To support these workflows without rewriting the daemon every time a desktop shell changes, the work is divided into **three sequential, independent projects**:
- **Stage 1 (this document):** Extract Ryoku-specific integration into a separate companion repository (`linet-ryoku`), turn `Linet` into a clean "any Linux" application on standard FreeDesktop/systemd interfaces, disable the counterproductive default IP-based `autolock`, and align Android UI capabilities with the laptop's `Hello.caps`. *(Note: commit `a695e1d` already landed the 5 code-review fixes from `1175d3d`, shrinking Stage 1 to pure portability + repo split.)*
- **Stage 2 (separate spec after Stage 1):** Seamless LAN ↔ Tailscale / WireGuard roaming (allow `tailscale*`/`wg*` interfaces, exchange reachable LAN + VPN addresses inside the authenticated QUIC session, and reconnect in the background without requiring screen wake).
- **Stage 3 (separate spec after Stage 2):** Mobile "Terminal Remote" (`kitty @` unix socket + `tmux` fallback for viewing tail output and sending `продолжай`, `Enter`, `y`, or masked `sudo` passwords without spinning up VNC) + mobile "Shelf" (recent transfers, links, and snippets).

---

## 2. Goals, Non-Goals, and Anti-Goals (Stage 1)

### Goals
1. **Zero Ryoku coupling in `Linet`:** Remove all Ryoku-specific scripts, tests, Lua rules, unit targets, `ryoku-shell` calls, and Ryoku docs from `Linet`.
2. **Standalone `linet-ryoku` companion repo:** Create `/home/nxvxrlose/Documents/projects/linet-ryoku` holding the extracted Ryoku integration scripts, tests, `ryoku-scrcpy.lua`, systemd drop-in (`linetd.service.d/ryoku.conf`), Ryoku docs, and the QML bar plugin (`linet-ryoku/plugin/`, imported from `~/Documents/ryoku-plugins/linet`), consuming only public `Linet` contracts (`org.linet.Daemon1`, `linetctl watch`, `LINET_LOCK_*` environment hooks).
3. **Portable Linux lock & session integration:** Use `org.freedesktop.login1` (`/org/freedesktop/login1/session/auto`, `LockedHint` + `Lock()`) plus standalone Wayland locker process detection as the default Linux lock backend, with optional `LINET_LOCK_STATUS_CMD` / `LINET_LOCK_CMD` env overrides for custom shells.
4. **Safe `autolock` defaults:** Disable `autolock` by default (preventing network blips when leaving home from locking an intentionally unlocked home laptop), keeping it only as an explicit `--autolock` flag restricted to private LAN/link-local peer IPs.
5. **Portable Wayland VNC & desktop dialogs:** Support generic `wayvnc` mirroring on any wlroots/Wayland compositor supporting screencopy, activating `hyprctl` virtual output (`extend` — supporting both Lua `hl.monitor` and standard `hyprctl keyword monitor`) and XKB helpers dynamically only when `HYPRLAND_INSTANCE_SIGNATURE` is set; add `wofi`/`kdialog` fallbacks to desktop prompts and file pickers.
6. **Capability-driven Android UI:** Propagate peer `Hello.caps` to Android (`PeerRecord.caps` → `PeerInfo.caps`) and hide `UnlockCard` when the paired laptop does not advertise `"unlock"`.

### Non-Goals
- Re-implementing the `ShareActivity`, `Notifier`, `Vnc`, or `Unlocker` fixes already committed in `a695e1d` (keep `a695e1d`'s implementations intact).
- Implementing authenticated phone unlock for `qylock`/PAM (remains in `linet-ryoku/docs/QYLOCK_PHONE_AUTH.md`).
- Implementing Tailscale/WireGuard roaming (Stage 2) or `kitty`/`tmux` terminal control (Stage 3).
- Supporting X11 screen capture or GNOME/KDE PipeWire RDP/VNC portals (generic `wayvnc` covers Wayland compositors implementing `ext-image-copy-capture-v1` / `wlr-screencopy-unstable-v1`; unsupported compositors return a clean error).

### Anti-Goals
- Breaking wire compatibility of protocol `linet/1` or resetting `~/.local/share/linet` identity, keys, or pairings.
- Leaving hardcoded shell/WM binaries (`ryoku-shell`, `caelestia`) inside `Linet` Rust crates or `install-user.py`.
- Breaking the author's currently running Ryoku desktop installation when moving Ryoku files out of `Linet`.

---

## 3. Constraints

- **Wire compatibility:** New `PeerRecord.caps` in `store.rs` uses `#[serde(default)]`. Protocol messages on the wire (`proto.rs`) are unchanged (`Hello.caps` already exists on the wire).
- **Fail-closed screen capture:** `Vnc::start` and `Vnc::guard` continue to treat `LockState::Locked` and `LockState::Unknown` identically — refusing to start or immediately stopping capture.
- **No shell injection:** `LINET_LOCK_STATUS_CMD` and `LINET_LOCK_CMD` are split into argv tokens without invoking `sh -c`.
- **Android build toolchain:** JDK 17 (`/usr/lib/jvm/java-17-openjdk`) for Gradle unit tests/builds; regenerate UniFFI Kotlin bindings (`linet_ffi.kt`) after adding `caps` to `PeerInfo`.

---

## 4. Approaches Considered

### Approach A (Chosen): Clean FreeDesktop/`login1` Core + External Env/Drop-in Hooks
- `Linet` speaks `org.freedesktop.login1` (`session/auto`) + standard Wayland locker process fallback out of the box, and exposes `LINET_LOCK_STATUS_CMD` / `LINET_LOCK_CMD` env hooks.
- All Ryoku artifacts move to `/home/nxvxrlose/Documents/projects/linet-ryoku`, which installs a systemd user drop-in (`~/.config/systemd/user/linetd.service.d/ryoku.conf`) setting `PartOf=ryoku-session.target`, `LINET_LOCK_STATUS_CMD="ryoku-shell lock status"`, and `LINET_LOCK_CMD="ryoku-shell lock"`, plus `ryoku-session.target.wants/linetd.service`.
- **Trade-off:** Requires initializing the companion `linet-ryoku` repo, in exchange for 100% separation of concerns and zero desktop-rice tech debt inside `Linet`.

### Approach B (Rejected): Multi-Backend Auto-Detection Inside `Linet`
- Move only the QML plugin and `setup-ryoku.py` to `linet-ryoku` while keeping `ryoku-shell` and `ryoku-session.target` probing inside `linetd` and `install-user.py`.
- **Why rejected:** Keeps `Linet` coupled to private CLIs of specific desktop shells and invites endless per-rice branching inside core crates.

---

## 5. Detailed Technical Design

### 5.1 Repository Split (`Linet` vs. `/home/nxvxrlose/Documents/projects/linet-ryoku`)

**Moved from `Linet` to `linet-ryoku` (git-initialized repo):**
- `dist/ryoku-scrcpy.lua` → `linet-ryoku/dist/ryoku-scrcpy.lua`
- `linet-ryoku/dist/ryoku.conf` (new systemd drop-in installed to `$XDG_CONFIG_HOME/systemd/user/linetd.service.d/ryoku.conf`):
  ```ini
  [Unit]
  PartOf=ryoku-session.target

  [Service]
  Environment="LINET_LOCK_STATUS_CMD=ryoku-shell lock status"
  Environment="LINET_LOCK_CMD=ryoku-shell lock"
  ```
- `scripts/setup-ryoku.py` & `scripts/test-setup-ryoku.py` → `linet-ryoku/scripts/` (`setup-ryoku.py` also installs `linetd.service.d/ryoku.conf` and `ryoku-session.target.wants/linetd.service`).
- `scripts/rollback-ryoku.py` → `linet-ryoku/scripts/rollback-ryoku.py` (updated to respect `XDG_CONFIG_HOME` and remove `linetd.service.d/ryoku.conf` and `ryoku-session.target.wants/linetd.service`).
- `scripts/install-ryoku-plugin.py` & `scripts/install-ryoku-plugin.sh` → `linet-ryoku/scripts/`.
- `docs/RYOKU.md`, `docs/RYOKU_VERIFICATION.md`, `docs/QYLOCK_PHONE_AUTH.md`, and `RYOKU_ADAPTATION_TASK.md` → `linet-ryoku/docs/`.
- **QML plugin source (`~/Documents/ryoku-plugins/linet`):** Imported into `linet-ryoku/plugin/` (updating `install-ryoku-plugin.sh` default `source_dir` to `$(dirname "$0")/../plugin` and replacing `~/Documents/ryoku-plugins/linet` with a symlink or removing the duplicate only after user confirmation).

**Kept in `Linet` (portable Linux):**
- `SnapshotJson` D-Bus method, `crates/linetd/src/snapshot.rs`, and `linetctl snapshot` / `linetctl watch` (`crates/linetctl/src/status.rs`) remain in `Linet` as the desktop-agnostic JSON v1 stream for any bar/widget (Waybar, Quickshell, EWW).
- `dist/linetd.service` uses standard `After=graphical-session.target`, `PartOf=graphical-session.target`, and `WantedBy=graphical-session.target` (no `@SESSION_TARGET@` placeholder).
- `scripts/install-user.py` installs binaries to `~/.local/bin`, legacy symlinks in `~/.cargo/bin`, `linetd.service`, `.desktop` entries, Nautilus script, and browser native messaging manifests without querying `ryoku-session.target`. (`scripts/test-install.py` updated accordingly.)

### 5.2 Portable Lock Backend (`crates/linetd/src/unlock.rs`)

*(Builder call: use `org.freedesktop.login1` `/org/freedesktop/login1/session/auto` with `CacheProperties::No`, because `systemd --user` services live outside the login session cgroup so `session/self` fails, and `session/auto` does not emit `PropertiesChanged` signals per `org.freedesktop.login1(5)`.)*

1. **Environment hook priority (`LINET_LOCK_STATUS_CMD` / `LINET_LOCK_CMD`):**
   - Parsed by splitting on ASCII whitespace into `(program, args)` (no shell).
   - If `LINET_LOCK_STATUS_CMD` is set and non-empty: execute with 3s timeout (`kill_on_drop(true)`). Exit 0 + trimmed stdout `"locked"` → `LockState::Locked`; `"unlocked"` → `LockState::Unlocked`; anything else / timeout / error → `LockState::Unknown`. (`backend` in `status_json()` is `"custom"`.)
   - If `LINET_LOCK_CMD` is set and non-empty: `lock()` checks `state().await` (`Locked` → `Ok(())`, `Unknown` → `bail!`, `Unlocked` → run command with 5s timeout).
2. **Default `login1` + Wayland locker fallback (when env vars are unset):**
   - Reuse a lazily initialized system `zbus::Connection` (`tokio::sync::OnceCell`) so the 250ms VNC guard does not open new D-Bus sockets 4 times/sec.
   - Build proxy on `/org/freedesktop/login1/session/auto` (`org.freedesktop.login1.Session`, `CacheProperties::No`) and read boolean property `LockedHint`:
     - `Ok(true)` → `LockState::Locked`.
     - `Ok(false)` → scan `/proc/<pid>/status` in pure Rust (zero subprocesses) for processes with `Uid:` matching `geteuid()` and `Name:` in `["hyprlock", "swaylock", "waylock", "gtklock"]`: if found → `LockState::Locked`, else `LockState::Unlocked`.
     - `Err(_)` → `LockState::Unknown`.
   - `lock()` calls `Session.Lock()` on `/org/freedesktop/login1/session/auto` when `state()` is `Unlocked`.
   - `status_json()` returns `{"schema_version":1,"backend":"login1"|"custom","state":...,"can_lock":state != Unknown,"authenticated_unlock":false}`.
   - `request_unlock()` returns a desktop-neutral message: `"разблокировка экрана телефоном не поддерживается текущим backend; используйте пароль или системную PAM-аутентификацию"`.
   - Keep `--no-unlock` as a hidden compatibility CLI flag on `linetd`.

### 5.3 Opt-in LAN-Only `autolock` (`crates/linetd/src/main.rs`, `autolock.rs`)

- In `Args` (`crates/linetd/src/main.rs`): add `#[arg(long)] autolock: bool` (default `false`) and keep `#[arg(long, hide = true)] no_autolock: bool`; spawn `autolock` **only** when `args.autolock && !args.no_autolock`.
- In `autolock.rs`: only treat a phone session as eligible for proximity autolock if its remote IP (unwrapping IPv4-mapped IPv6) is RFC1918 private IPv4 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), IPv4 link-local (`169.254.0.0/16`), or IPv6 link-local/ULA (`fe80::/10`, `fc00::/7`) — explicitly **excluding** `100.64.0.0/10` (Tailscale / CGNAT) and public IPs.

### 5.4 Portable VNC & Desktop Dialogs (`vnc.rs`, `notify.rs`, `linetctl/src/main.rs`)

- **Hyprland detection in `vnc.rs`:** `fn is_hyprland() -> bool { std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() }`.
  - When `extend == true`: if `!is_hyprland()`, bail immediately with `"виртуальный второй монитор поддерживается только в Hyprland"`.
  - *(Builder call — Lua vs standard `hyprland.conf` compatibility):* In `create_headless`, try `hyprctl eval 'hl.monitor(...)'` first; if stdout does not equal/contain `"ok"` (standard `hyprland.conf` prints `unknown request` while exiting `0`), fall back to `hyprctl keyword monitor "{HEADLESS},{w}x{h}@60,auto-right,{scale}"`.
  - When `extend == false`: if `is_hyprland()`, pass `--output=<focused_monitor>` and `keyboard_config(&xkb_dir)`; otherwise omit `--output` (letting `wayvnc` capture the compositor's default output) and omit `hyprctl` XKB probing.
  - Replace `"Ryoku: показ экрана запрещён..."` error text in `vnc.rs` with desktop-neutral `"показ экрана запрещён при блокировке или неизвестном состоянии сеанса"`.
- **Dialog fallbacks (builder call):**
  - `notify::prompt`: try `fuzzel`, `rofi`, `wofi` (`--dmenu --prompt ...`), `zenity`, `kdialog` (`--title Linet --inputbox <title>`).
  - `linetctl::pick_files`: try `zenity`, then `kdialog` (`--multiple --separate-output --getopenfilename .`).
  - `linetctl` `LockStatus` subcommand: wrap D-Bus call with `.context("linetd не отвечает — он запущен?")`.

### 5.5 Capability-Driven Android UI & Manifest Cleanup (`linet-core`, `linet-ffi`, `android/`)

- Add `#[serde(default)] pub caps: Vec<String>` to `PeerRecord` in `crates/linet-core/src/store.rs`.
- Populate `caps: hello.caps.clone()` in `Client::pair`, update `p.caps = server_hello.caps.clone()` in `Client::connect`, and populate/update `caps` in `Daemon::try_pair` and `Daemon::run_session`.
- Add `pub caps: Vec<String>` to `PeerInfo` in `crates/linet-ffi/src/lib.rs` (`impl From<&PeerRecord> for PeerInfo`) and regenerate `android/app/src/main/java/uniffi/linet_ffi/linet_ffi.kt` via `cargo run -p linet-ffi --features bindgen --bin uniffi-bindgen`.
- Move `tracing-subscriber.workspace = true` under `[target.'cfg(target_os = "android")'.dependencies]` in `crates/linet-ffi/Cargo.toml`.
- In `MainActivity.kt`: show `UnlockCard()` **only** when the paired/connected peer's `caps` contains `"unlock"`; show `LaptopScreenCard()` when `status is Status.Connected && (s.peer.caps.isEmpty() || "vnc" in s.peer.caps)`.

### 5.6 Documentation Cleanup

- Update `README.md` and `docs/DESIGN.md` in `Linet` to describe the portable Linux setup (`login1`, optional `LINET_LOCK_*` hooks, opt-in `--autolock`, `12 MiB` image / `1 MiB` control frame limits, `4` concurrent transfers per peer, «Показать в папке» incoming file action, confirmed `ShareActivity`, and pointer to companion integrations like `linet-ryoku`).

---

## 6. What Is Left to the Builder

- Unit tests for `/proc` locker matching, `LINET_LOCK_STATUS_CMD` parsing, LAN-only `autolock` IP classification, and `PeerRecord.caps` backward-compatible JSON deserialization.
- Not restarting live `linetd.service` or modifying `~/.config` unless explicitly requested during rollout.
