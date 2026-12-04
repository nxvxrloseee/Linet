//! Автоблокировка: телефон ушёл из локальной сети — ноутбук заблокировался.
//!
//! Пока ты работаешь за ноутбуком, телефон не трогаем вовсе. Только когда ввода
//! нет дольше `IDLE_AFTER`, ноутбук раз в `PROBE_EVERY` пингует телефон; не ответил
//! (вне локальной сети, выключен) — экран блокируется. Если телефона в локальной сети
//! не было уже в момент, когда ты отошёл, ничего не делаем.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::daemon::Daemon;
use crate::unlock;

const IDLE_AFTER: Duration = Duration::from_secs(60);
const PROBE_EVERY: Duration = Duration::from_secs(20);

pub fn is_tailscale_ula(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v6) if v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0])
}

pub fn is_local_lan_ip(ip: IpAddr) -> bool {
    if linet_core::is_cgnat(ip) || is_tailscale_ula(ip) {
        return false;
    }
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unicast_link_local() || v6.is_unique_local(),
    }
}

pub fn spawn(daemon: Arc<Daemon>) {
    let mut idle = crate::idle::watch(IDLE_AFTER);
    tokio::spawn(async move {
        loop {
            if idle.wait_for(|i| *i).await.is_err() {
                return;
            }
            let Some(phone) = daemon
                .phone_session()
                .filter(|s| daemon.is_lan_session(s))
                .map(|s| s.peer())
            else {
                // Отошёл без телефона в локальной сети — блокировать не из-за чего.
                let _ = idle.wait_for(|i| !*i).await;
                continue;
            };
            loop {
                tokio::select! {
                    res = idle.wait_for(|i| !*i) => {
                        if res.is_err() { return; }
                        break;
                    }
                    _ = tokio::time::sleep(PROBE_EVERY) => {}
                }
                // Экран уже заблокирован (например, по таймеру системы) — проверять незачем.
                if unlock::state().await != unlock::LockState::Unlocked {
                    break;
                }
                let alive = match daemon.session_of(&phone) {
                    Some(s) if daemon.is_lan_session(&s) => {
                        s.ping().await.is_ok()
                    }
                    _ => false,
                };
                if !alive {
                    tracing::info!("телефон пропал из локальной сети, блокирую экран");
                    if let Err(e) = unlock::lock().await {
                        tracing::warn!("автоблокировка: {e:#}");
                    }
                    break;
                }
            }
            let _ = idle.wait_for(|i| !*i).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    #[test]
    fn lan_filter_accepts_private_lan_and_rejects_tailscale_and_wan() {
        for ok in [
            "192.168.1.25",
            "10.0.0.5",
            "172.16.5.4",
            "172.31.255.1",
            "169.254.10.2",
            "::ffff:192.168.0.2",
            "fe80::1",
            "fd12:3456::1",
        ] {
            assert!(is_local_lan_ip(ok.parse::<IpAddr>().unwrap()), "expected LAN: {ok}");
        }
        for nope in [
            "100.64.0.1",
            "100.101.102.103",
            "::ffff:100.90.1.2",
            "fd7a:115c:a1e0::1",
            "fd7a:115c:a1e0:ab12::5",
            "172.32.0.1",
            "127.0.0.1",
            "::1",
            "8.8.8.8",
            "2606:4700::1",
        ] {
            assert!(!is_local_lan_ip(nope.parse::<IpAddr>().unwrap()), "expected non-LAN: {nope}");
        }
    }
}
