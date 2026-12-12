//! Клиентская сторона (телефон): сопряжение и поддержание соединения с ноутбуком.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use quinn::{Connection, Endpoint};
use serde_bytes::ByteBuf;
use tokio::sync::{Notify, mpsc};

use crate::files::{SEND_ATTEMPTS, TransferState, TransferUpdate, Transfers};
use crate::identity::{Fingerprint, Identity};
use crate::pairing::{self, Invite};
use crate::proto::{Envelope, Hello, Message};
use crate::session::{Inbound, Session};
use crate::store::{MAX_PEER_ADDRS, PeerRecord, PeerStore, now_unix, update_peer_addrs};
use crate::{frame, transport};

const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const OVERLAY_STAGGER: Duration = Duration::from_millis(150);
const NET_SETTLE: Duration = Duration::from_millis(200);
const DEAD_PATH_PING: Duration = Duration::from_secs(3);
const LAN_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
const BACKOFF_MIN: Duration = Duration::from_secs(2);
/// Потолок паузы между попытками. Во сне телефона таймер всё равно стоит,
/// так что лишних пробуждений это не вызывает.
const BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);

/// Сколько ждать переподключения, чтобы продолжить прерванную отправку.
const RESUME_WAIT: Duration = Duration::from_secs(120);

const IPV4_ONLY_ERR: &str =
    "поддерживаются только IPv4-адреса (например, 100.x.y.z из Tailscale)";

/// Код закрытия QUIC: сервер забыл это устройство.
pub const CLOSE_UNPAIRED: u32 = 1;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NetState {
    pub lan: bool,
    pub vpn: bool,
    pub external_proxy: bool,
}

#[derive(Debug)]
pub enum ClientEvent {
    Connected { peer: PeerRecord, via_vpn: bool },
    Disconnected(String),
    Unpaired,
    Message(Envelope),
}

pub struct Client {
    identity: Identity,
    store: Mutex<PeerStore>,
    hello: Hello,
    endpoint: Mutex<Option<Endpoint>>,
    session: Mutex<Option<Arc<Session>>>,
    session_via_vpn: AtomicBool,
    session_external_proxy: AtomicBool,
    net_state: Mutex<Option<NetState>>,
    force_all: AtomicBool,
    net_seq: AtomicU64,
    probe_lock: tokio::sync::Mutex<()>,
    kick: Notify,
    transfers: Arc<Transfers>,
}

impl Client {
    pub fn new(data_dir: &Path, hello: Hello, transfers: Arc<Transfers>, net_state: Option<NetState>) -> Result<Self> {
        Ok(Self {
            identity: Identity::load_or_create(data_dir)?,
            store: Mutex::new(PeerStore::load(data_dir.join("peers.json"))?),
            hello,
            endpoint: Mutex::new(None),
            session: Mutex::new(None),
            session_via_vpn: AtomicBool::new(false),
            session_external_proxy: AtomicBool::new(false),
            net_state: Mutex::new(net_state),
            force_all: AtomicBool::new(false),
            net_seq: AtomicU64::new(0),
            probe_lock: tokio::sync::Mutex::new(()),
            kick: Notify::new(),
            transfers,
        })
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.identity.fingerprint()
    }

    /// MVP поддерживает одно сопряжённое устройство.
    pub fn paired(&self) -> Option<PeerRecord> {
        self.store.lock().unwrap().peers().first().cloned()
    }

    pub fn session(&self) -> Option<Arc<Session>> {
        self.session.lock().unwrap().clone()
    }

    pub fn is_connected_via_vpn(&self) -> bool {
        self.session().is_some() && self.session_via_vpn.load(Ordering::Acquire)
    }

    /// Прервать паузу между попытками: сеть появилась, экран включился и т. п.
    pub fn kick(&self) {
        self.kick.notify_one();
    }

    /// Ручное переподключение из UI: один раз пробует LAN-адреса независимо от обнаружения LAN; VPN требует активного транспорта.
    pub fn kick_manual(&self) {
        self.force_all.store(true, Ordering::Release);
        self.kick();
    }

    /// Новый адрес ноутбука (например, из mDNS) ставится первым в подходящую корзину.
    pub fn add_address(&self, addr: SocketAddr) -> Result<()> {
        let Some(peer) = self.paired() else { return Ok(()) };
        let to_overlay = crate::is_cgnat(addr.ip());
        self.store.lock().unwrap().update(&peer.fingerprint, |p| {
            let s = addr.to_string();
            if to_overlay {
                p.addrs.retain(|a| a != &s);
                promote(&mut p.overlay_addrs, addr);
            } else {
                p.overlay_addrs.retain(|a| a != &s);
                promote(&mut p.addrs, addr);
            }
        })?;
        self.kick();
        Ok(())
    }

    /// Добавляет IPv4 (`ip`, `ip:port`) или имя хоста (например, MagicDNS в Tailscale) из ручного ввода или NSD.
    pub async fn add_address_str(&self, raw: &str) -> Result<SocketAddr> {
        let addr = parse_or_resolve_v4(raw).await?;
        let to_overlay = crate::is_cgnat(addr.ip())
            || matches!(*self.net_state.lock().unwrap(), Some(NetState { lan: false, vpn: true, .. }));
        if let Some(peer) = self.paired() {
            self.store.lock().unwrap().update(&peer.fingerprint, |p| {
                let s = addr.to_string();
                if to_overlay {
                    p.addrs.retain(|a| a != &s);
                    promote(&mut p.overlay_addrs, addr);
                } else {
                    p.overlay_addrs.retain(|a| a != &s);
                    promote(&mut p.addrs, addr);
                }
            })?;
        }
        self.force_all.store(true, Ordering::Release);
        self.kick();
        Ok(addr)
    }

    /// Publish synchronously so pairing sees the new policy even before Tokio polls the task.
    pub fn on_network_changed(
        self: &Arc<Self>, lan: bool, vpn: bool, external_proxy: bool,
    ) -> impl Future<Output = ()> + Send + 'static {
        let my_seq = {
            let mut state = self.net_state.lock().unwrap();
            *state = Some(NetState { lan, vpn, external_proxy });
            self.net_seq.fetch_add(1, Ordering::AcqRel) + 1
        };
        self.clone().react_to_network(my_seq)
    }

    async fn react_to_network(self: Arc<Self>, my_seq: u64) {
        tokio::time::sleep(NET_SETTLE).await;
        if self.net_seq.load(Ordering::Acquire) != my_seq {
            return;
        }
        let _guard = self.probe_lock.lock().await;
        if self.net_seq.load(Ordering::Acquire) != my_seq {
            return;
        }
        let NetState { lan, vpn, external_proxy } = self
            .net_state
            .lock()
            .unwrap()
            .expect("network state published before scheduling");

        let Some(session) = self.session() else {
            self.kick();
            return;
        };
        let remote_ip = session.connection().remote_address().ip();
        if self.is_connected_via_vpn() && !overlay_session_allowed(remote_ip, vpn, external_proxy) {
            session.close("vpn disabled");
            self.kick();
            return;
        }
        if self.is_connected_via_vpn()
            && !vpn
            && external_proxy
            && crate::is_cgnat(remote_ip)
            && !self.session_external_proxy.load(Ordering::Acquire)
            && !self.transfers.has_active()
        {
            session.close("enable proxy keepalive");
            self.kick();
            return;
        }
        if tokio::time::timeout(DEAD_PATH_PING, session.ping()).await.is_err() {
            session.close("network lost");
            self.kick();
            return;
        }
        if lan
            && self.is_connected_via_vpn()
            && !self.transfers.has_active()
            && let Some(peer) = self.paired()
        {
            let lan_candidates: Vec<SocketAddr> = peer
                .addrs
                .iter()
                .filter_map(|s| s.parse::<SocketAddr>().ok())
                .filter(|sa| sa.is_ipv4() && !crate::is_cgnat(sa.ip()))
                .collect();
            if !lan_candidates.is_empty()
                && self.probe_lan_reachable(peer.fingerprint, &lan_candidates).await
                && !self.transfers.has_active()
                && self.session().is_some_and(|s| Arc::ptr_eq(&s, &session))
            {
                session.close("switch to lan");
                self.kick();
            }
        }
    }

    fn eligible_addrs(&self, peer: &PeerRecord) -> (Vec<SocketAddr>, Vec<SocketAddr>) {
        let mut lan = Vec::new();
        let mut overlay = Vec::new();
        for raw in &peer.addrs {
            let Ok(sa @ SocketAddr::V4(_)) = raw.parse::<SocketAddr>() else { continue };
            if crate::is_cgnat(sa.ip()) {
                if !overlay.contains(&sa) {
                    overlay.push(sa);
                }
            } else if !lan.contains(&sa) {
                lan.push(sa);
            }
        }
        for raw in &peer.overlay_addrs {
            let Ok(sa @ SocketAddr::V4(_)) = raw.parse::<SocketAddr>() else { continue };
            if !overlay.contains(&sa) {
                overlay.push(sa);
            }
        }
        let forced = self.force_all.swap(false, Ordering::AcqRel);
        if let Some(ns) = *self.net_state.lock().unwrap() {
            if !forced && !ns.lan && crate::hint::tether_addrs().is_empty() {
                lan.clear();
            }
            if !ns.vpn {
                // Root mode is guarded only for the Tailscale CGNAT range.
                overlay.retain(|a| ns.external_proxy && crate::is_cgnat(a.ip()));
            }
        }
        (lan, overlay)
    }

    async fn probe_lan_reachable(&self, fp: Fingerprint, addrs: &[SocketAddr]) -> bool {
        let Ok(endpoint) = transport::client_endpoint() else { return false };
        let Ok(config) = transport::client_config(&self.identity, fp, false) else { return false };
        let mut attempts = tokio::task::JoinSet::new();
        for &addr in addrs {
            let (ep, cfg) = (endpoint.clone(), config.clone());
            attempts.spawn(async move {
                let attempt = async {
                    let connecting = ep.connect_with(cfg, addr, crate::SERVER_NAME)?;
                    anyhow::Ok(connecting.await?)
                };
                tokio::time::timeout(LAN_PROBE_TIMEOUT, attempt).await
            });
        }
        let mut ok = false;
        while let Some(res) = attempts.join_next().await {
            if let Ok(Ok(Ok(conn))) = res {
                conn.close(0u32.into(), b"probe");
                ok = true;
                break;
            }
        }
        attempts.abort_all();
        endpoint.close(0u32.into(), b"probe");
        ok
    }

    pub fn unpair(&self) -> Result<()> {
        let mut store = self.store.lock().unwrap();
        let fps: Vec<_> = store.peers().iter().map(|p| p.fingerprint).collect();
        for fp in fps {
            store.remove(&fp)?;
        }
        drop(store);
        if let Some(s) = self.session.lock().unwrap().take() {
            s.close("unpaired");
        }
        Ok(())
    }

    fn endpoint(&self) -> Result<Endpoint> {
        let mut ep = self.endpoint.lock().unwrap();
        if ep.is_none() {
            *ep = Some(transport::client_endpoint()?);
        }
        Ok(ep.clone().unwrap())
    }

    /// Перепривязывает клиентский UDP-сокет (когда активного сеанса нет) и пробует
    /// LAN-адреса сразу, а VPN/overlay-адреса — с форой `OVERLAY_STAGGER` (150 мс).
    async fn dial_sets(
        &self,
        fp: Fingerprint,
        lan: &[SocketAddr],
        overlay: &[SocketAddr],
    ) -> Result<(Connection, SocketAddr, bool, bool)> {
        let endpoint = self.endpoint()?;
        if self.session().is_none()
            && let Ok(sock) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        {
            let _ = endpoint.rebind(sock);
        }
        let use_proxy_profile = self
            .net_state
            .lock()
            .unwrap()
            .is_some_and(|ns| ns.external_proxy && !ns.vpn);
        let lan_config = transport::client_config(&self.identity, fp, false)?;
        let overlay_config = if use_proxy_profile {
            transport::client_config(&self.identity, fp, true)?
        } else {
            lan_config.clone()
        };
        let mut attempts = tokio::task::JoinSet::new();
        let ov_delay = if lan.is_empty() { Duration::ZERO } else { OVERLAY_STAGGER };
        for (&addr, via_vpn, proxy_profile, delay, config) in lan
            .iter()
            .map(|a| (a, false, false, Duration::ZERO, lan_config.clone()))
            .chain(overlay.iter().map(|a| (a, true, use_proxy_profile, ov_delay, overlay_config.clone())))
        {
            let endpoint = endpoint.clone();
            attempts.spawn(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let attempt = async {
                    let connecting = endpoint.connect_with(config, addr, crate::SERVER_NAME)?;
                    anyhow::Ok(connecting.await?)
                };
                match tokio::time::timeout(DIAL_TIMEOUT, attempt).await {
                    Ok(Ok(conn)) => Ok((conn, addr, via_vpn || crate::is_cgnat(addr.ip()), proxy_profile)),
                    Ok(Err(e)) => Err(e.context(format!("{addr}"))),
                    Err(_) => Err(anyhow!("{addr}: таймаут")),
                }
            });
        }
        let mut last_err = anyhow!("нет адресов");
        while let Some(res) = attempts.join_next().await {
            match res? {
                Ok(found) => {
                    attempts.abort_all();
                    return Ok(found);
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    pub async fn pair(&self, invite: &Invite) -> Result<PeerRecord> {
        let mut lan = Vec::new();
        let mut overlay = invite.overlay_addrs.clone();
        for &a in &invite.addrs {
            if overlay.contains(&a) {
                continue;
            }
            if crate::is_cgnat(a.ip()) {
                overlay.push(a);
            } else {
                lan.push(a);
            }
        }
        if let Some(ns) = *self.net_state.lock().unwrap() && !ns.vpn {
            overlay.retain(|a| ns.external_proxy && crate::is_cgnat(a.ip()));
        }
        if lan.is_empty() && overlay.is_empty() {
            bail!("для подключения по Tailscale/VPN включи VPN или режим «Tailscale через root-прокси»");
        }
        let (conn, addr, via_vpn, _) = self.dial_sets(invite.fingerprint, &lan, &overlay).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        let proof = pairing::proof(&invite.secret, &invite.fingerprint, &self.identity.fingerprint());
        let request = Message::PairRequest { hello: self.hello.clone(), proof: ByteBuf::from(proof) };
        frame::write(&mut tx, &Envelope { id: 0, reply_to: None, body: request }).await?;
        let reply = frame::read(&mut rx).await?.context("сервер закрыл соединение")?;
        conn.close(0u32.into(), b"paired");
        let hello = match reply.body {
            Message::PairAccept(hello) => hello,
            Message::PairReject { reason } => bail!("сопряжение отклонено: {reason}"),
            other => bail!("неожиданный ответ: {other:?}"),
        };
        let mut record = PeerRecord {
            fingerprint: invite.fingerprint,
            name: hello.name,
            kind: hello.kind,
            addrs: lan.iter().map(ToString::to_string).collect(),
            overlay_addrs: overlay.iter().map(ToString::to_string).collect(),
            paired_at: now_unix(),
            cert: crate::tls::peer_cert(&conn).map(|c| hex::encode(c.as_ref())),
            caps: hello.caps,
        };
        update_peer_addrs(&mut record, Some((addr, via_vpn)), &hello.addrs, &hello.overlay_addrs);
        self.store.lock().unwrap().upsert(record.clone())?;
        self.kick();
        Ok(record)
    }

    pub fn transfers(&self) -> &Arc<Transfers> {
        &self.transfers
    }

    /// Отправляет файл на ноутбук. Если связь рвётся посреди передачи, ждёт
    /// переподключения и продолжает с места обрыва (до `SEND_ATTEMPTS` раз).
    /// Возвращает id передачи после доставки.
    pub async fn send_file(
        &self,
        file: std::fs::File,
        name: &str,
        size: u64,
        mime: &str,
        purpose: Option<&str>,
    ) -> Result<u64> {
        let id = self.transfers.new_id();
        let update = TransferUpdate {
            id, peer: self.paired().map(|p| p.name).unwrap_or_default(), name: name.into(),
            incoming: false, done: 0, total: size, purpose: purpose.map(Into::into),
            state: TransferState::Progress,
        };
        let result = async {
            for attempt in 1..=SEND_ATTEMPTS {
                let last = attempt == SEND_ATTEMPTS;
                let session = self.wait_session(None).await.context("нет соединения с ноутбуком")?;
                let reader = tokio::fs::File::from_std(file.try_clone()?);
                match self.transfers.send(&session, id, reader, name, size, mime, purpose).await {
                    Ok(()) => return Ok(id),
                    // Сеанс жив — ошибка не от обрыва связи, повтор не поможет.
                    Err(e) if last || session.connection().close_reason().is_none() => return Err(e),
                    Err(e) => {
                        tracing::info!(%name, attempt, "связь оборвалась, продолжу после переподключения: {e:#}");
                        if self.wait_session(Some(&session)).await.is_none() {
                            return Err(e);
                        }
                    }
                }
            }
            unreachable!("последняя попытка всегда возвращает результат")
        }.await;
        if let Err(error) = &result {
            self.transfers.fail_outgoing(update, error);
        }
        result
    }

    /// Ждёт сеанс (новый, если передан старый) до `RESUME_WAIT`.
    async fn wait_session(&self, old: Option<&Arc<Session>>) -> Option<Arc<Session>> {
        let deadline = tokio::time::Instant::now() + RESUME_WAIT;
        loop {
            if let Some(s) = self.session()
                && old.is_none_or(|o| !Arc::ptr_eq(o, &s))
            {
                return Some(s);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            self.kick();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn connect_sets(
        &self,
        peer: &PeerRecord,
        lan: &[SocketAddr],
        overlay: &[SocketAddr],
    ) -> Result<(Arc<Session>, mpsc::Receiver<Inbound>, SocketAddr, bool)> {
        let (conn, addr, via_vpn, external_proxy) = self.dial_sets(peer.fingerprint, lan, overlay).await?;
        self.session_external_proxy.store(external_proxy, Ordering::Release);
        let (mut tx, mut rx) = conn.open_bi().await?;
        let hello = Envelope { id: 0, reply_to: None, body: Message::Hello(self.hello.clone()) };
        frame::write(&mut tx, &hello).await?;
        let reply = frame::read(&mut rx).await?.context("сервер закрыл соединение")?;
        let Message::Hello(server_hello) = reply.body else {
            bail!("ожидался Hello, пришло {:?}", reply.body);
        };
        self.session_via_vpn.store(via_vpn, Ordering::Release);
        let cert = crate::tls::peer_cert(&conn).map(|c| hex::encode(c.as_ref()));
        let caps = server_hello.caps.clone();
        let adv_lan = server_hello.addrs.clone();
        let adv_ov = server_hello.overlay_addrs.clone();
        self.store.lock().unwrap().update(&peer.fingerprint, |p| {
            update_peer_addrs(p, Some((addr, via_vpn)), &adv_lan, &adv_ov);
            p.cert = cert;
            p.caps = caps;
        })?;
        let (session, inbound) = Session::spawn(conn, tx, rx, peer.fingerprint, server_hello, 1);
        Ok((session, inbound, addr, via_vpn))
    }

    /// Бесконечно поддерживает соединение с сопряжённым устройством.
    pub async fn run(&self, events: mpsc::Sender<ClientEvent>) {
        let mut backoff = BACKOFF_MIN;
        let mut reported_down = false;
        loop {
            let Some(peer) = self.paired() else {
                self.kick.notified().await;
                continue;
            };
            let (lan, overlay) = self.eligible_addrs(&peer);
            if lan.is_empty() && overlay.is_empty() {
                if !reported_down {
                    let _ = events
                        .send(ClientEvent::Disconnected("нет доступной сети".into()))
                        .await;
                    reported_down = true;
                }
                tokio::select! {
                    _ = self.kick.notified() => backoff = BACKOFF_MIN,
                    Some(addr) = wait_hint(&peer) => {
                        tracing::info!(%addr, "подсказка адреса от ноутбука");
                        let _ = self.store.lock().unwrap().update(&peer.fingerprint, |p| promote(&mut p.addrs, addr));
                        backoff = BACKOFF_MIN;
                    }
                }
                continue;
            }
            match self.connect_sets(&peer, &lan, &overlay).await {
                Ok((session, mut rx, conn_addr, via_vpn)) => {
                    backoff = BACKOFF_MIN;
                    reported_down = false;
                    *self.session.lock().unwrap() = Some(session.clone());
                    let connected_peer = self.paired().unwrap_or_else(|| peer.clone());
                    let _ = events
                        .send(ClientEvent::Connected { peer: connected_peer, via_vpn })
                        .await;
                    while let Some(inbound) = rx.recv().await {
                        if let Some(env) = self.transfers.handle(&session, inbound) {
                            if let Message::PeerAddrs { addrs, overlay_addrs } = &env.body {
                                let _ = self.store.lock().unwrap().update(&peer.fingerprint, |p| {
                                    update_peer_addrs(
                                        p,
                                        Some((conn_addr, via_vpn)),
                                        addrs,
                                        overlay_addrs,
                                    );
                                });
                                continue;
                            }
                            let _ = events.send(ClientEvent::Message(env)).await;
                        }
                    }
                    self.session.lock().unwrap().take();
                    self.session_via_vpn.store(false, Ordering::Release);
                    let reason = session.connection().close_reason();
                    if let Some(quinn::ConnectionError::ApplicationClosed(c)) = &reason
                        && c.error_code == CLOSE_UNPAIRED.into() {
                            let _ = self.store.lock().unwrap().remove(&peer.fingerprint);
                            let _ = events.send(ClientEvent::Unpaired).await;
                            continue;
                        }
                    let reason = reason.map(|r| r.to_string()).unwrap_or_else(|| "закрыто".into());
                    let _ = events.send(ClientEvent::Disconnected(reason)).await;
                    reported_down = true;
                }
                Err(e) => {
                    tracing::debug!("подключение к {}: {e:#}", peer.name);
                    if !reported_down {
                        let _ = events.send(ClientEvent::Disconnected(format!("{e:#}"))).await;
                        reported_down = true;
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = self.kick.notified() => backoff = BACKOFF_MIN,
                Some(addr) = wait_hint(&peer) => {
                    tracing::info!(%addr, "подсказка адреса от ноутбука");
                    let _ = self.store.lock().unwrap().update(&peer.fingerprint, |p| promote(&mut p.addrs, addr));
                    backoff = BACKOFF_MIN;
                    continue;
                }
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }
}

fn overlay_session_allowed(remote: IpAddr, vpn: bool, external_proxy: bool) -> bool {
    vpn || (external_proxy && crate::is_cgnat(remote))
}

fn promote(addrs: &mut Vec<String>, addr: SocketAddr) {
    let s = addr.to_string();
    addrs.retain(|a| a != &s);
    addrs.insert(0, s);
    addrs.truncate(MAX_PEER_ADDRS);
}

async fn parse_or_resolve_v4(raw: &str) -> Result<SocketAddr> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("укажи IPv4-адрес или имя хоста");
    }
    if s.starts_with('[')
        || s.parse::<SocketAddr>().is_ok_and(|sa| sa.is_ipv6())
        || s.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6())
        || s.matches(':').count() >= 2
    {
        bail!("{IPV4_ONLY_ERR}");
    }
    if let Ok(v4) = s.parse::<SocketAddrV4>() {
        if v4.port() == 0 {
            bail!("некорректный порт");
        }
        return Ok(SocketAddr::V4(v4));
    }
    if let Ok(ip) = s.parse::<Ipv4Addr>() {
        return Ok(SocketAddr::new(IpAddr::V4(ip), crate::DEFAULT_PORT));
    }
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p.parse().context("некорректный порт")?;
            if port == 0 {
                bail!("некорректный порт");
            }
            (h, port)
        }
        None => (s, crate::DEFAULT_PORT),
    };
    if host.is_empty()
        || host.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#' | '@'))
    {
        bail!("некорректный адрес");
    }
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(SocketAddr::new(IpAddr::V4(ip), port));
    }
    let resolved = tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
        .context("таймаут разрешения имени")?
        .with_context(|| format!("не удалось разрешить {host}"))?;
    let mut saw_v6 = false;
    for sa in resolved {
        match sa {
            SocketAddr::V4(v4) => return Ok(SocketAddr::V4(v4)),
            SocketAddr::V6(_) => saw_v6 = true,
        }
    }
    if saw_v6 {
        bail!("{IPV4_ONLY_ERR}");
    }
    bail!("не найден IPv4-адрес для {host}")
}

/// Ждёт подписанную подсказку адреса ноутбука на интерфейсе своей точки доступа.
/// Сокет открыт только пока нет соединения и только если точка доступа включена:
/// в чужих сетях телефон этот порт не слушает.
async fn wait_hint(peer: &PeerRecord) -> Option<SocketAddr> {
    let Some(cert) = peer.cert.as_deref().and_then(|c| hex::decode(c).ok()) else {
        return std::future::pending().await;
    };
    let Some(local) = crate::hint::tether_addrs().into_iter().next() else {
        return std::future::pending().await;
    };
    let socket = match tokio::net::UdpSocket::bind((local, crate::hint::HINT_PORT)).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!("порт подсказок: {e}");
            return std::future::pending().await;
        }
    };
    let mut buf = [0u8; 128];
    loop {
        let Ok((n, src)) = socket.recv_from(&mut buf).await else { continue };
        let SocketAddr::V4(src) = src else { continue };
        if let Some(port) = crate::hint::verify(&buf[..n], *src.ip(), &cert, now_unix()) {
            return Some(SocketAddr::from((*src.ip(), port)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::TransferState;
    use crate::proto::DeviceKind;
    use crate::test_support::TestLink;

    #[tokio::test]
    async fn receiver_rejection_emits_one_terminal_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut link = TestLink::new().await;
        let (tx, mut updates) = mpsc::unbounded_channel();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(move |u| { let _ = tx.send(u); }));
        let client = Client::new(dir.path(), Hello {
            name: "phone".into(), kind: DeviceKind::Phone, proto: crate::PROTO_VERSION, caps: vec![],
            addrs: vec![], overlay_addrs: vec![],
        }, transfers, None).unwrap();
        *client.session.lock().unwrap() = Some(link.sender.clone());
        let receiver = link.receiver.clone();
        let mut events = link.receiver_events.take().unwrap();
        let reject = tokio::spawn(async move {
            let Some(Inbound::Message(env)) = events.recv().await else { panic!("нет предложения") };
            let Message::FileOffer { id, .. } = env.body else { panic!("не FileOffer") };
            receiver.reply(env.id, Message::FileReject { id, reason: "слишком большой файл".into() }).await.unwrap();
        });
        let path = dir.path().join("send.bin");
        std::fs::write(&path, b"data").unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), client.send_file(
            std::fs::File::open(path).unwrap(), "send.bin", 4, "application/octet-stream", None,
        )).await.unwrap();
        assert!(result.is_err());
        reject.await.unwrap();
        let mut failures = 0;
        while let Ok(update) = updates.try_recv() {
            match update.state {
                TransferState::Failed(reason) => {
                    assert!(reason.contains("слишком большой файл"));
                    failures += 1;
                }
                TransferState::Done { .. } => panic!("отклонённая передача завершилась успешно"),
                _ => {},
            }
        }
        assert_eq!(failures, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn no_connection_emits_terminal_failure_after_wait() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut updates) = mpsc::unbounded_channel();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(move |u| { let _ = tx.send(u); }));
        let client = Client::new(dir.path(), Hello {
            name: "phone".into(), kind: DeviceKind::Phone, proto: crate::PROTO_VERSION, caps: vec![],
            addrs: vec![], overlay_addrs: vec![],
        }, transfers, None).unwrap();
        let path = dir.path().join("send.bin");
        std::fs::write(&path, b"data").unwrap();
        assert!(client.send_file(std::fs::File::open(path).unwrap(), "send.bin", 4, "application/octet-stream", None).await.is_err());
        let update = updates.recv().await.unwrap();
        assert!(matches!(update.state, TransferState::Failed(reason) if reason.contains("нет соединения")));
        assert!(updates.try_recv().is_err());
    }

    #[derive(Debug)]
    struct AllowAnyClient;

    impl crate::tls::ClientPolicy for AllowAnyClient {
        fn allow(&self, _: &Fingerprint) -> bool {
            true
        }
    }

    fn test_hello(name: &str) -> Hello {
        Hello {
            name: name.into(),
            kind: DeviceKind::Laptop,
            proto: crate::PROTO_VERSION,
            caps: vec!["ping".into()],
            addrs: vec![],
            overlay_addrs: vec![],
        }
    }

    fn spawn_mock_server(
        server_id: &Identity,
        handshake_delay: Duration,
        accept_delay: Duration,
    ) -> (Endpoint, SocketAddr, mpsc::UnboundedReceiver<Arc<Session>>) {
        let ep = transport::server_endpoint(server_id, Arc::new(AllowAnyClient), 0).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], ep.local_addr().unwrap().port()));
        let (sess_tx, sess_rx) = mpsc::unbounded_channel();
        let runner = ep.clone();
        tokio::spawn(async move {
            while let Some(incoming) = runner.accept().await {
                let sess_tx = sess_tx.clone();
                tokio::spawn(async move {
                    if !accept_delay.is_zero() {
                        tokio::time::sleep(accept_delay).await;
                    }
                    let Ok(conn) = incoming.await else { return };
                    let Some(fp) = crate::tls::peer_fingerprint(&conn) else { return };
                    let Ok((mut tx, mut rx)) = conn.accept_bi().await else { return };
                    let Ok(Some(first)) = frame::read(&mut rx).await else { return };
                    let Message::Hello(client_hello) = first.body else { return };
                    if !handshake_delay.is_zero() {
                        tokio::time::sleep(handshake_delay).await;
                    }
                    let reply = Envelope {
                        id: 0,
                        reply_to: Some(first.id),
                        body: Message::Hello(test_hello("laptop")),
                    };
                    if frame::write(&mut tx, &reply).await.is_err() {
                        return;
                    }
                    let (session, mut inbound) = Session::spawn(conn, tx, rx, fp, client_hello, 2);
                    let _ = sess_tx.send(session);
                    while inbound.recv().await.is_some() {}
                });
            }
        });
        (ep, addr, sess_rx)
    }

    #[tokio::test(start_paused = true)]
    async fn eligible_addrs_parks_without_timers_when_offline_and_blocks_cgnat_without_vpn() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(dir.path(), test_hello("phone"), transfers, None).unwrap());
        let server_id = Identity::generate().unwrap();
        let probe_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe_addr = probe_sock.local_addr().unwrap();

        let peer = PeerRecord {
            fingerprint: server_id.fingerprint(),
            name: "laptop".into(),
            kind: DeviceKind::Laptop,
            addrs: vec![probe_addr.to_string(), "100.90.0.5:47321".into()],
            overlay_addrs: vec!["100.101.102.103:47321".into()],
            paired_at: 1,
            cert: None,
            caps: vec![],
        };
        client.store.lock().unwrap().upsert(peer.clone()).unwrap();

        client.on_network_changed(false, false, false).await;
        if crate::hint::tether_addrs().is_empty() {
            assert_eq!(client.eligible_addrs(&peer), (vec![], vec![]));

            let (tx, mut rx) = mpsc::channel(8);
            let runner = client.clone();
            let run_task = tokio::spawn(async move { runner.run(tx).await });
            let ev = rx.recv().await.unwrap();
            assert!(matches!(ev, ClientEvent::Disconnected(_)));
            tokio::time::advance(Duration::from_secs(600)).await;
            tokio::task::yield_now().await;
            let mut buf = [0u8; 64];
            assert!(probe_sock.try_recv(&mut buf).is_err(), "no packets may be sent while parked offline");
            assert!(rx.try_recv().is_err(), "no repeated Disconnected spam while parked");
            run_task.abort();
        }

        // LAN available, VPN OFF: CGNAT in `addrs` and `overlay_addrs` must both stay blocked.
        client.on_network_changed(true, false, false).await;
        assert_eq!(client.eligible_addrs(&peer), (vec![probe_addr], vec![]));

        // Manual retries must never bypass the VPN gate for overlay addresses.
        client.kick_manual();
        let (forced_lan, forced_overlay) = client.eligible_addrs(&peer);
        assert_eq!(forced_lan, vec![probe_addr]);
        assert!(forced_overlay.is_empty(), "manual retries must not dial overlay addresses without VPN");
        assert_eq!(client.eligible_addrs(&peer), (vec![probe_addr], vec![]));

        client.on_network_changed(false, false, false).await;
        client.kick_manual();
        assert_eq!(client.eligible_addrs(&peer), (vec![probe_addr], vec![]));
        client.add_address_str("100.90.0.5:47321").await.unwrap();
        assert!(client.eligible_addrs(&peer).1.is_empty());

        client.on_network_changed(false, true, false).await;
        assert_eq!(client.eligible_addrs(&peer).1.len(), 2);
    }

    #[tokio::test]
    async fn external_proxy_requires_explicit_opt_in_and_revokes_overlay_access() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(dir.path(), test_hello("phone"), transfers, Some(NetState::default())).unwrap());
        let peer = PeerRecord {
            fingerprint: Fingerprint([7; 32]), name: "pc".into(),
            kind: DeviceKind::Laptop,
            addrs: vec!["100.90.0.5:47321".into()],
            overlay_addrs: vec!["10.8.0.1:47321".into()],
            paired_at: 1, cert: None, caps: vec![],
        };
        assert!(client.eligible_addrs(&peer).1.is_empty());
        client.on_network_changed(false, false, false).await;
        client.kick_manual();
        assert!(client.eligible_addrs(&peer).1.is_empty());
        client.on_network_changed(false, false, true).await;
        assert_eq!(client.eligible_addrs(&peer).1, vec!["100.90.0.5:47321".parse::<SocketAddr>().unwrap()]);
        client.on_network_changed(false, false, false).await;
        client.kick_manual();
        assert!(client.eligible_addrs(&peer).1.is_empty());
    }

    #[tokio::test]
    async fn external_proxy_closes_overlay_session_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(dir.path(), test_hello("phone"), transfers, Some(NetState::default())).unwrap());
        let server_id = Identity::generate().unwrap();
        let (endpoint, addr, _sessions) = spawn_mock_server(&server_id, Duration::ZERO, Duration::ZERO);
        client.store.lock().unwrap().upsert(PeerRecord {
            fingerprint: server_id.fingerprint(), name: "laptop".into(), kind: DeviceKind::Laptop,
            addrs: vec![], overlay_addrs: vec![addr.to_string()], paired_at: 1, cert: None, caps: vec![],
        }).unwrap();
        client.on_network_changed(false, true, true).await;
        let (tx, mut rx) = mpsc::channel(16);
        let runner = client.clone();
        let task = tokio::spawn(async move { runner.run(tx).await });
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(matches!(ev, ClientEvent::Connected { via_vpn: true, .. }));
        let session = client.session().unwrap();
        session.ping().await.unwrap();
        // Non-CGNAT overlay (e.g. RFC 1918 WireGuard or loopback) is not covered by external_proxy
        // once system VPN turns off, so the session must close immediately.
        client.on_network_changed(false, false, true).await;
        assert!(session.connection().close_reason().is_some());
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(matches!(ev, ClientEvent::Disconnected(_)));
        assert!(client.eligible_addrs(&client.paired().unwrap()).1.is_empty());
        task.abort();
        endpoint.close(0u32.into(), b"done");
    }

    #[tokio::test]
    async fn external_proxy_sends_keepalive_while_idle() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Client::new(dir.path(), test_hello("phone"), transfers,
            Some(NetState { external_proxy: true, ..NetState::default() })).unwrap();
        let server_id = Identity::generate().unwrap();
        let (endpoint, addr, _sessions) = spawn_mock_server(&server_id, Duration::ZERO, Duration::ZERO);
        let (conn, _, _, profile) = client.dial_sets(server_id.fingerprint(), &[], &[addr]).await.unwrap();
        assert!(profile);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let before = conn.stats().udp_tx.datagrams;
        tokio::time::sleep(transport::PROXY_KEEPALIVE + Duration::from_secs(2)).await;
        assert!(conn.close_reason().is_none());
        assert!(conn.stats().udp_tx.datagrams > before, "proxy mapping needs outbound keepalive");
        conn.close(0u32.into(), b"done");
        endpoint.close(0u32.into(), b"done");
    }

    #[tokio::test]
    async fn lan_headstart_prefers_lan_over_overlay_and_learns_peer_addrs() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(dir.path(), test_hello("phone"), transfers, None).unwrap());
        let server_id = Identity::generate().unwrap();

        let (lan_ep, lan_addr, mut lan_sessions) =
            spawn_mock_server(&server_id, Duration::from_millis(20), Duration::ZERO);
        let (ov_ep, ov_addr, _ov_sessions) =
            spawn_mock_server(&server_id, Duration::ZERO, Duration::ZERO);

        client.store.lock().unwrap().upsert(PeerRecord {
            fingerprint: server_id.fingerprint(),
            name: "laptop".into(),
            kind: DeviceKind::Laptop,
            addrs: vec![lan_addr.to_string()],
            overlay_addrs: vec![ov_addr.to_string()],
            paired_at: 1,
            cert: None,
            caps: vec![],
        }).unwrap();

        let (tx, mut rx) = mpsc::channel(16);
        let runner = client.clone();
        let run_task = tokio::spawn(async move { runner.run(tx).await });

        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        let ClientEvent::Connected { via_vpn, .. } = ev else { panic!("expected Connected, got {ev:?}") };
        assert!(!via_vpn, "LAN should win with 150ms overlay stagger");
        assert!(!client.is_connected_via_vpn());

        let server_session = tokio::time::timeout(Duration::from_secs(2), lan_sessions.recv())
            .await
            .unwrap()
            .unwrap();
        server_session
            .send(Message::PeerAddrs {
                addrs: vec![lan_addr.to_string()],
                overlay_addrs: vec!["100.77.88.99:47321".into()],
            })
            .await
            .unwrap();
        client.session().unwrap().ping().await.unwrap();

        let updated = client.paired().unwrap();
        assert!(updated.overlay_addrs.contains(&"100.77.88.99:47321".to_string()));
        assert!(rx.try_recv().is_err(), "PeerAddrs must be consumed internally, not forwarded");

        run_task.abort();
        lan_ep.close(0u32.into(), b"done");
        ov_ep.close(0u32.into(), b"done");
    }

    #[tokio::test]
    async fn return_to_lan_switches_from_vpn_when_lan_answers_and_stays_on_foreign_wifi() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(dir.path(), test_hello("phone"), transfers, None).unwrap());
        let server_id = Identity::generate().unwrap();

        // Blackhole UDP socket simulates coffee-shop Wi-Fi where home LAN IP does not answer.
        let blackhole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let blackhole_addr = blackhole.local_addr().unwrap();
        let (ov_ep, ov_addr, _ov_sessions) =
            spawn_mock_server(&server_id, Duration::ZERO, Duration::ZERO);

        client.store.lock().unwrap().upsert(PeerRecord {
            fingerprint: server_id.fingerprint(),
            name: "laptop".into(),
            kind: DeviceKind::Laptop,
            addrs: vec![blackhole_addr.to_string()],
            overlay_addrs: vec![ov_addr.to_string()],
            paired_at: 1,
            cert: None,
            caps: vec![],
        }).unwrap();

        client.on_network_changed(false, true, false).await;
        let (tx, mut rx) = mpsc::channel(16);
        let runner = client.clone();
        let run_task = tokio::spawn(async move { runner.run(tx).await });

        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(matches!(ev, ClientEvent::Connected { via_vpn: true, .. }));
        let vpn_session = client.session().unwrap();

        // Foreign Wi-Fi appears: LAN probe fails, existing VPN session must stay untouched.
        client.on_network_changed(true, true, false).await;
        assert!(vpn_session.connection().close_reason().is_none());
        assert!(client.is_connected_via_vpn());

        // Home Wi-Fi appears: LAN server with pinned cert answers, client upgrades to LAN.
        let (lan_ep, lan_addr, _lan_sessions) =
            spawn_mock_server(&server_id, Duration::ZERO, Duration::ZERO);
        client.store.lock().unwrap().update(&server_id.fingerprint(), |p| {
            p.addrs = vec![lan_addr.to_string()];
        }).unwrap();

        client.on_network_changed(true, true, false).await;
        let mut saw_lan = false;
        for _ in 0..4 {
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
            if let ClientEvent::Connected { via_vpn: false, .. } = ev {
                saw_lan = true;
                break;
            }
        }
        assert!(saw_lan, "expected reconnection over LAN");
        assert!(!client.is_connected_via_vpn());

        run_task.abort();
        lan_ep.close(0u32.into(), b"done");
        ov_ep.close(0u32.into(), b"done");
    }

    #[tokio::test]
    async fn return_to_lan_aborts_switch_when_transfer_becomes_active() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(dir.path(), test_hello("phone"), transfers.clone(), None).unwrap());
        let server_id = Identity::generate().unwrap();

        let (ov_ep, ov_addr, _ov_sessions) =
            spawn_mock_server(&server_id, Duration::ZERO, Duration::ZERO);
        // Delay LAN TLS accept by 200ms so we can start a transfer mid-probe!
        let (lan_ep, lan_addr, _lan_sessions) =
            spawn_mock_server(&server_id, Duration::ZERO, Duration::from_millis(200));

        client.store.lock().unwrap().upsert(PeerRecord {
            fingerprint: server_id.fingerprint(),
            name: "laptop".into(),
            kind: DeviceKind::Laptop,
            addrs: vec![lan_addr.to_string()],
            overlay_addrs: vec![ov_addr.to_string()],
            paired_at: 1,
            cert: None,
            caps: vec![],
        }).unwrap();

        client.on_network_changed(false, true, false).await;
        let (tx, mut rx) = mpsc::channel(16);
        let runner = client.clone();
        let run_task = tokio::spawn(async move { runner.run(tx).await });

        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(matches!(ev, ClientEvent::Connected { via_vpn: true, .. }));
        let vpn_session = client.session().unwrap();

        let c = client.clone();
        let probe_fut = tokio::spawn(async move { c.on_network_changed(true, true, false).await });
        // Wait past 200ms NET_SETTLE so the LAN probe is already in-flight, then mark transfer active.
        tokio::time::sleep(Duration::from_millis(260)).await;
        transfers.set_test_active(true);
        probe_fut.await.unwrap();

        assert!(vpn_session.connection().close_reason().is_none(), "must not drop VPN mid-transfer");
        transfers.set_test_active(false);

        run_task.abort();
        lan_ep.close(0u32.into(), b"done");
        ov_ep.close(0u32.into(), b"done");
    }

    #[tokio::test]
    async fn add_address_str_parses_ipv4_and_rejects_ipv6_and_empty() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Client::new(dir.path(), test_hello("phone"), transfers, None).unwrap();
        let server_id = Identity::generate().unwrap();
        client.store.lock().unwrap().upsert(PeerRecord {
            fingerprint: server_id.fingerprint(),
            name: "laptop".into(),
            kind: DeviceKind::Laptop,
            addrs: vec![],
            overlay_addrs: vec![],
            paired_at: 1,
            cert: None,
            caps: vec![],
        }).unwrap();

        let ts = client.add_address_str("  100.101.102.103  ").await.unwrap();
        assert_eq!(ts, "100.101.102.103:47321".parse().unwrap());
        assert_eq!(client.paired().unwrap().overlay_addrs, vec!["100.101.102.103:47321"]);

        let lan = client.add_address_str("192.168.1.7:48000").await.unwrap();
        assert_eq!(lan, "192.168.1.7:48000".parse().unwrap());
        assert_eq!(client.paired().unwrap().addrs, vec!["192.168.1.7:48000"]);

        for v6 in ["[fd7a:115c:a1e0::1]:47321", "fd7a:115c:a1e0::1", "::1"] {
            let err = client.add_address_str(v6).await.unwrap_err().to_string();
            assert!(err.contains("поддерживаются только IPv4-адреса"), "got: {err}");
        }
        for bad in ["", "   ", "100.64.0.1:99999"] {
            assert!(client.add_address_str(bad).await.is_err(), "expected Err on {bad:?}");
        }
        assert_eq!(client.paired().unwrap().addrs, vec!["192.168.1.7:48000"]);
        assert_eq!(client.paired().unwrap().overlay_addrs, vec!["100.101.102.103:47321"]);
    }

    #[tokio::test]
    async fn lan_connection_does_not_use_proxy_keepalive_even_when_external_proxy_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(
            dir.path(),
            test_hello("phone"),
            transfers,
            Some(NetState { lan: true, vpn: false, external_proxy: true }),
        ).unwrap());
        let server_id = Identity::generate().unwrap();
        let (lan_ep, lan_addr, _sessions) = spawn_mock_server(&server_id, Duration::ZERO, Duration::ZERO);

        let (conn, _, via_vpn, used_proxy_profile) =
            client.dial_sets(server_id.fingerprint(), &[lan_addr], &[]).await.unwrap();
        assert!(!via_vpn);
        assert!(!used_proxy_profile, "LAN session must keep low-power profile without 15s keepalive");
        conn.close(0u32.into(), b"done");

        client.store.lock().unwrap().upsert(PeerRecord {
            fingerprint: server_id.fingerprint(),
            name: "laptop".into(),
            kind: DeviceKind::Laptop,
            addrs: vec![lan_addr.to_string()],
            overlay_addrs: vec![],
            paired_at: 1,
            cert: None,
            caps: vec![],
        }).unwrap();

        let (tx, mut rx) = mpsc::channel(16);
        let runner = client.clone();
        let run_task = tokio::spawn(async move { runner.run(tx).await });
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert!(matches!(ev, ClientEvent::Connected { via_vpn: false, .. }));
        let lan_session = client.session().unwrap();

        // Enabling or re-notifying external_proxy must NOT close an active LAN session.
        client.on_network_changed(true, false, true).await;
        assert!(lan_session.connection().close_reason().is_none(), "LAN session must not be dropped for proxy keepalive");

        run_task.abort();
        lan_ep.close(0u32.into(), b"done");
    }

    #[test]
    fn overlay_session_allowed_scopes_external_proxy_to_cgnat() {
        let wg_ip: IpAddr = "10.8.0.1".parse().unwrap();
        let ts_ip: IpAddr = "100.101.102.103".parse().unwrap();
        assert!(overlay_session_allowed(wg_ip, true, false));
        assert!(!overlay_session_allowed(wg_ip, false, true));
        assert!(!overlay_session_allowed(wg_ip, false, false));
        assert!(overlay_session_allowed(ts_ip, false, true));
        assert!(!overlay_session_allowed(ts_ip, false, false));
    }

    #[tokio::test]
    async fn pair_blocks_cgnat_overlay_when_vpn_and_external_proxy_are_off() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(dir.path(), test_hello("phone"), transfers, Some(NetState::default())).unwrap());
        let invite = Invite::new(
            Fingerprint([9; 32]),
            vec!["100.101.102.103:47321".parse().unwrap()],
            vec![],
        ).unwrap();
        let err = tokio::time::timeout(Duration::from_secs(1), client.pair(&invite))
            .await
            .expect("pair must fail immediately without dialing CGNAT")
            .unwrap_err()
            .to_string();
        assert!(err.contains("VPN") || err.contains("Tailscale"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn stale_network_task_cannot_reenable_wireguard_for_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let transfers = Transfers::new(dir.path().join("inbox"), 1024, Arc::new(|_| {}));
        let client = Arc::new(Client::new(dir.path(), test_hello("phone"), transfers, None).unwrap());
        let stale = client.on_network_changed(false, true, false);
        let latest = client.on_network_changed(true, false, true);
        let wg = "10.8.0.1:47321".parse().unwrap();
        let invite = Invite::new(Fingerprint([9; 32]), vec![], vec![wg]).unwrap();
        let invite = Invite::parse(&invite.to_uri()).unwrap();
        for task in [latest, stale] {
            assert!(client.pair(&invite).await.unwrap_err().to_string().contains("VPN"));
            task.await;
        }
        assert!(!client.net_state.lock().unwrap().unwrap().vpn);
    }
}
