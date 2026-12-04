//! Список сопряжённых устройств в JSON-файле.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::identity::Fingerprint;
use crate::proto::DeviceKind;

pub const MAX_PEER_ADDRS: usize = 8;

/// Проверяет принадлежность адреса диапазону RFC 6598 CGNAT / Tailscale (`100.64.0.0/10`),
/// включая IPv4-mapped IPv6 (`::ffff:100.x.y.z`).
pub fn is_cgnat(ip: IpAddr) -> bool {
    let v4 = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4,
            None => return false,
        },
    };
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

/// Объединяет список IPv4 `SocketAddr` без дубликатов (до `MAX_PEER_ADDRS`):
/// сначала `active`, затем `advertised` (без loopback, если `active` не loopback),
/// затем прежние элементы `target` (сохраняются, даже если `advertised` пуст).
pub fn merge_addrs(target: &mut Vec<String>, active: Option<SocketAddr>, advertised: &[String]) {
    let allow_adv_loopback = active.is_some_and(|a| a.ip().is_loopback());
    let mut out = Vec::with_capacity(MAX_PEER_ADDRS);
    let mut push = |addr: SocketAddr, allow_loopback: bool| {
        if out.len() >= MAX_PEER_ADDRS {
            return;
        }
        let SocketAddr::V4(v4) = addr else { return };
        if v4.ip().is_loopback() && !allow_loopback {
            return;
        }
        let s = SocketAddr::V4(v4).to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    };
    if let Some(a) = active {
        push(a, true);
    }
    for raw in advertised {
        if let Ok(a) = raw.parse::<SocketAddr>() {
            push(a, allow_adv_loopback);
        }
    }
    for raw in target.iter() {
        if let Ok(a) = raw.parse::<SocketAddr>() {
            push(a, true);
        }
    }
    *target = out;
}

/// Синхронизирует `peer.addrs` (LAN) и `peer.overlay_addrs` (Tailscale/WG),
/// перенося CGNAT и явно классифицированные адреса в нужную корзину без затирания
/// старых `overlay_addrs`, когда VPN временно выключен на сервере.
pub fn update_peer_addrs(
    peer: &mut PeerRecord,
    active: Option<(SocketAddr, bool)>,
    lan_advertised: &[String],
    overlay_advertised: &[String],
) {
    let mut migrated_cgnat = Vec::new();
    peer.addrs.retain(|raw| {
        if let Ok(sa) = raw.parse::<SocketAddr>() && is_cgnat(sa.ip()) {
            migrated_cgnat.push(sa.to_string());
            return false;
        }
        !overlay_advertised.contains(raw)
            && active.is_none_or(|(a, via_vpn)| !(via_vpn && raw == &a.to_string()))
    });
    for c in migrated_cgnat {
        if !peer.overlay_addrs.contains(&c) {
            peer.overlay_addrs.push(c);
        }
    }
    peer.overlay_addrs.retain(|raw| {
        let in_lan_adv = lan_advertised.iter().any(|l| {
            l == raw && l.parse::<SocketAddr>().is_ok_and(|sa| !is_cgnat(sa.ip()))
        });
        let is_lan_active = active.is_some_and(|(a, via_vpn)| !via_vpn && !is_cgnat(a.ip()) && raw == &a.to_string());
        !in_lan_adv && !is_lan_active
    });

    let active_lan = active.and_then(|(a, via_vpn)| (!via_vpn && !is_cgnat(a.ip())).then_some(a));
    let active_overlay = active.and_then(|(a, via_vpn)| (via_vpn || is_cgnat(a.ip())).then_some(a));
    let clean_lan_adv: Vec<String> = lan_advertised
        .iter()
        .filter(|s| s.parse::<SocketAddr>().is_ok_and(|sa| !is_cgnat(sa.ip())))
        .cloned()
        .collect();
    let mut all_overlay_adv = overlay_advertised.to_vec();
    for s in lan_advertised {
        if s.parse::<SocketAddr>().is_ok_and(|sa| is_cgnat(sa.ip())) && !all_overlay_adv.contains(s) {
            all_overlay_adv.push(s.clone());
        }
    }
    merge_addrs(&mut peer.addrs, active_lan, &clean_lan_adv);
    merge_addrs(&mut peer.overlay_addrs, active_overlay, &all_overlay_adv);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerRecord {
    pub fingerprint: Fingerprint,
    pub name: String,
    pub kind: DeviceKind,
    /// Последние известные физические LAN-адреса (для клиента — адреса сервера).
    #[serde(default)]
    pub addrs: Vec<String>,
    /// Последние известные VPN/overlay-адреса (`tailscale*`, `wg*`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlay_addrs: Vec<String>,
    pub paired_at: u64,
    /// DER-сертификат в hex: нужен клиенту, чтобы проверять подписанные подсказки адреса.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert: Option<String>,
    /// Объявленные возможности пира из последнего `Hello`.
    #[serde(default)]
    pub caps: Vec<String>,
}

impl PeerRecord {
    pub fn id(&self) -> String {
        self.fingerprint.device_id()
    }
}

pub struct PeerStore {
    path: PathBuf,
    peers: Vec<PeerRecord>,
}

impl PeerStore {
    pub fn load(path: PathBuf) -> Result<Self> {
        let peers = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("разбор {path:?}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("чтение {path:?}")),
        };
        Ok(Self { path, peers })
    }

    pub fn peers(&self) -> &[PeerRecord] {
        &self.peers
    }

    pub fn get(&self, fp: &Fingerprint) -> Option<&PeerRecord> {
        self.peers.iter().find(|p| &p.fingerprint == fp)
    }

    /// Поиск по короткому id или по его префиксу.
    pub fn find(&self, id: &str) -> Option<&PeerRecord> {
        let mut it = self.peers.iter().filter(|p| p.id().starts_with(id));
        match (it.next(), it.next()) {
            (Some(p), None) => Some(p),
            _ => None,
        }
    }

    pub fn contains(&self, fp: &Fingerprint) -> bool {
        self.get(fp).is_some()
    }

    pub fn upsert(&mut self, rec: PeerRecord) -> Result<()> {
        self.peers.retain(|p| p.fingerprint != rec.fingerprint);
        self.peers.push(rec);
        self.save()
    }

    pub fn update(&mut self, fp: &Fingerprint, f: impl FnOnce(&mut PeerRecord)) -> Result<()> {
        if let Some(p) = self.peers.iter_mut().find(|p| &p.fingerprint == fp) {
            f(p);
            self.save()?;
        }
        Ok(())
    }

    pub fn remove(&mut self, fp: &Fingerprint) -> Result<bool> {
        let before = self.peers.len();
        self.peers.retain(|p| &p.fingerprint != fp);
        let removed = self.peers.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    fn save(&self) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_private(&self.path, &serde_json::to_vec_pretty(&self.peers)?)
    }
}

/// Атомарная запись файла, читаемого только владельцем.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    // Random, exclusively created sibling: no predictable symlink target,
    // same filesystem for atomic replacement. NamedTempFile is 0600 on Unix.
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or_else(|| Path::new(".")))?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).with_context(|| format!("запись {path:?}"))?;
    Ok(())
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(all(test, unix))]
mod security_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    #[test]
    fn private_write_does_not_follow_predictable_temp_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"unchanged").unwrap();
        let path = dir.path().join("peers.json");
        symlink(&victim, path.with_extension("tmp")).unwrap();
        write_private(&path, b"private").unwrap();
        write_private(&path, b"updated").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"unchanged");
        assert_eq!(std::fs::read(&path).unwrap(), b"updated");
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn legacy_peer_json_without_caps_deserializes_to_empty_caps() {
        let raw = r#"[{"fingerprint":"0000000000000000000000000000000000000000000000000000000000000000","name":"pc","kind":"laptop","addrs":[],"paired_at":1}]"#;
        let peers: Vec<PeerRecord> = serde_json::from_str(raw).unwrap();
        assert!(peers[0].caps.is_empty());
        assert!(peers[0].overlay_addrs.is_empty());
    }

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
}
