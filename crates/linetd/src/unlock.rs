//! Portable Linux lock adapter (`org.freedesktop.login1` + `/proc` lockers + `LINET_LOCK_*` hooks).
//! No unauthenticated unlock path.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;
use tokio::sync::OnceCell;
use zbus::proxy::CacheProperties;

const LOCKERS: &[&str] = &["hyprlock", "swaylock", "waylock", "gtklock"];
static SYSTEM_BUS: OnceCell<zbus::Connection> = OnceCell::const_new();

#[zbus::proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1/session/auto"
)]
trait LoginSession {
    #[zbus(property)]
    fn locked_hint(&self) -> zbus::Result<bool>;
    fn lock(&self) -> zbus::Result<()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Locked,
    Unlocked,
    Unknown,
}

impl LockState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Locked => "locked",
            Self::Unlocked => "unlocked",
            Self::Unknown => "unknown",
        }
    }
}

fn parse_cmd(raw: Option<&str>) -> Option<(String, Vec<String>)> {
    let mut parts = raw?.split_whitespace();
    let prog = parts.next()?.to_string();
    Some((prog, parts.map(str::to_string).collect()))
}

fn parse_status(success: bool, stdout: &[u8]) -> LockState {
    if !success {
        return LockState::Unknown;
    }
    match std::str::from_utf8(stdout).unwrap_or("").trim() {
        "locked" => LockState::Locked,
        "unlocked" => LockState::Unlocked,
        _ => LockState::Unknown,
    }
}

async fn run_status_cmd(prog: &str, args: &[String]) -> LockState {
    let result = tokio::time::timeout(
        Duration::from_secs(3),
        Command::new(prog).args(args).kill_on_drop(true).output(),
    )
    .await;
    match result {
        Ok(Ok(out)) => parse_status(out.status.success(), &out.stdout),
        _ => LockState::Unknown,
    }
}

fn proc_status_is_our_locker(status_text: &str, uid: u32) -> bool {
    let mut is_locker = false;
    let mut same_uid = false;
    for line in status_text.lines() {
        if let Some(name) = line.strip_prefix("Name:") {
            is_locker = LOCKERS.contains(&name.trim());
            if !is_locker {
                return false;
            }
        } else if let Some(uids) = line.strip_prefix("Uid:") {
            same_uid = uids.split_whitespace().take(2).any(|v| v.parse::<u32>() == Ok(uid));
        }
    }
    is_locker && same_uid
}

fn has_wayland_locker_process() -> bool {
    // SAFETY: geteuid() is side-effect free on Unix.
    let uid = unsafe { libc::geteuid() };
    let Ok(entries) = std::fs::read_dir("/proc") else { return false };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        if !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
            return false;
        }
        std::fs::read_to_string(entry.path().join("status"))
            .is_ok_and(|text| proc_status_is_our_locker(&text, uid))
    })
}

async fn login_session() -> zbus::Result<LoginSessionProxy<'static>> {
    let conn = SYSTEM_BUS.get_or_try_init(zbus::Connection::system).await?;
    LoginSessionProxy::builder(conn)
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

pub async fn state() -> LockState {
    if let Some((prog, args)) = parse_cmd(std::env::var("LINET_LOCK_STATUS_CMD").ok().as_deref()) {
        return run_status_cmd(&prog, &args).await;
    }
    let Ok(session) = login_session().await else {
        return LockState::Unknown;
    };
    match tokio::time::timeout(Duration::from_secs(3), session.locked_hint()).await {
        Ok(Ok(true)) => LockState::Locked,
        Ok(Ok(false)) => {
            if has_wayland_locker_process() {
                LockState::Locked
            } else {
                LockState::Unlocked
            }
        }
        _ => LockState::Unknown,
    }
}

pub async fn status_json() -> String {
    let custom = parse_cmd(std::env::var("LINET_LOCK_STATUS_CMD").ok().as_deref()).is_some();
    let state = state().await;
    serde_json::json!({
        "schema_version": 1,
        "backend": if custom { "custom" } else { "login1" },
        "state": state.as_str(),
        "can_lock": state != LockState::Unknown,
        "authenticated_unlock": false,
    })
    .to_string()
}

pub async fn lock() -> Result<()> {
    match state().await {
        LockState::Locked => return Ok(()),
        LockState::Unknown => bail!("состояние блокировки недоступно; запрос не отправлен"),
        LockState::Unlocked => {}
    }
    if let Some((prog, args)) = parse_cmd(std::env::var("LINET_LOCK_CMD").ok().as_deref()) {
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new(prog).args(args).kill_on_drop(true).output(),
        )
        .await??;
        if !output.status.success() {
            bail!("команда блокировки завершилась с ошибкой");
        }
        return Ok(());
    }
    let session = login_session().await.context("login1 недоступен для блокировки")?;
    session.lock().await.context("login1 не принял запрос блокировки")?;
    Ok(())
}

pub async fn request_unlock() -> Result<bool> {
    bail!("разблокировка экрана телефоном не поддерживается текущим backend; используйте пароль или системную PAM-аутентификацию")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_and_unknown_output_are_not_unlocked() {
        assert_eq!(parse_status(false, b"unlocked"), LockState::Unknown);
        for output in [b"".as_slice(), b"error", b"false", b"locked?", b"\xff"] {
            assert_eq!(parse_status(true, output), LockState::Unknown);
        }
        assert_eq!(parse_status(true, b"locked\n"), LockState::Locked);
        assert_eq!(parse_status(true, b"unlocked\n"), LockState::Unlocked);
    }

    #[tokio::test]
    async fn unsupported_unlock_always_fails() {
        assert!(
            request_unlock()
                .await
                .unwrap_err()
                .to_string()
                .contains("не поддерживается текущим backend")
        );
    }

    #[test]
    fn cmd_env_parsing_ignores_blank_and_splits_argv() {
        assert_eq!(parse_cmd(None), None);
        assert_eq!(parse_cmd(Some("   \t ")), None);
        assert_eq!(
            parse_cmd(Some("custom-locker lock status")),
            Some(("custom-locker".into(), vec!["lock".into(), "status".into()]))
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
}
