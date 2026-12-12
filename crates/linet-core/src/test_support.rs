//! Изолированные mTLS/QUIC-сеансы для регрессионных тестов, без D-Bus и рабочего демона.

use std::sync::Arc;

use crate::files::Transfers;
use crate::{DeviceKind, Envelope, Hello, Identity, Inbound, Message, Session, frame, transport};
use tokio::sync::mpsc;

#[derive(Debug)]
struct AllowClient;

impl crate::tls::ClientPolicy for AllowClient {
    fn allow(&self, _: &crate::Fingerprint) -> bool {
        true
    }
}

pub(crate) struct TestLink {
    pub sender: Arc<Session>,
    pub receiver: Arc<Session>,
    pub sender_events: Option<mpsc::Receiver<Inbound>>,
    pub receiver_events: Option<mpsc::Receiver<Inbound>>,
    endpoints: [quinn::Endpoint; 2],
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl TestLink {
    pub async fn new() -> Self {
        let server_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let server = transport::server_endpoint(&server_id, Arc::new(AllowClient), 0).unwrap();
        let client = transport::client_endpoint().unwrap();
        let addr = ([127, 0, 0, 1], server.local_addr().unwrap().port()).into();
        let config = transport::client_config(&client_id, server_id.fingerprint(), false).unwrap();
        let (client_conn, server_conn) = tokio::join!(
            async {
                client
                    .connect_with(config, addr, crate::SERVER_NAME)
                    .unwrap()
                    .await
                    .unwrap()
            },
            async { server.accept().await.unwrap().await.unwrap() },
        );
        let (mut client_tx, client_rx) = client_conn.open_bi().await.unwrap();
        frame::write(
            &mut client_tx,
            &Envelope {
                id: 0,
                reply_to: None,
                body: Message::Ping,
            },
        )
        .await
        .unwrap();
        let (server_tx, mut server_rx) = server_conn.accept_bi().await.unwrap();
        frame::read(&mut server_rx).await.unwrap().unwrap();
        let hello = |name: &str| Hello {
            name: name.into(),
            kind: DeviceKind::Phone,
            proto: crate::PROTO_VERSION,
            caps: vec![],
            addrs: vec![],
            overlay_addrs: vec![],
        };
        let (sender, sender_events) = Session::spawn(
            client_conn,
            client_tx,
            client_rx,
            server_id.fingerprint(),
            hello("receiver"),
            1,
        );
        let (receiver, receiver_events) = Session::spawn(
            server_conn,
            server_tx,
            server_rx,
            client_id.fingerprint(),
            hello("sender"),
            2,
        );
        Self {
            sender,
            receiver,
            sender_events: Some(sender_events),
            receiver_events: Some(receiver_events),
            endpoints: [server, client],
            tasks: vec![],
        }
    }

    pub fn pump(&mut self, outgoing: Arc<Transfers>, incoming: Arc<Transfers>) {
        for (session, mut events, transfers) in [
            (
                self.sender.clone(),
                self.sender_events.take().unwrap(),
                outgoing,
            ),
            (
                self.receiver.clone(),
                self.receiver_events.take().unwrap(),
                incoming,
            ),
        ] {
            self.tasks.push(tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    transfers.handle(&session, event);
                }
            }));
        }
    }
}

impl Drop for TestLink {
    fn drop(&mut self) {
        for endpoint in &self.endpoints {
            endpoint.close(0u32.into(), b"test finished");
        }
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[tokio::test]
async fn hybrid_only_rejects_classical_quic_client() {
    use crate::tls::{PinnedServerVerifier, provider};
    use quinn::crypto::rustls::QuicClientConfig;
    use rustls::crypto::aws_lc_rs::kx_group::X25519;

    let groups = &provider().kx_groups;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);

    let server_id = Identity::generate().unwrap();
    let client_id = Identity::generate().unwrap();
    let server = transport::server_endpoint(&server_id, Arc::new(AllowClient), 0).unwrap();
    let client = transport::client_endpoint().unwrap();
    let addr = ([127, 0, 0, 1], server.local_addr().unwrap().port()).into();
    let mut classical = rustls::crypto::aws_lc_rs::default_provider();
    classical.kx_groups = vec![X25519];
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(classical))
        .with_protocol_versions(&[&rustls::version::TLS13]).unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServerVerifier::new(server_id.fingerprint())))
        .with_client_auth_cert(vec![client_id.cert()], client_id.key()).unwrap();
    tls.alpn_protocols = vec![crate::ALPN.to_vec()];
    let config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
    let attempt = client.connect_with(config, addr, crate::SERVER_NAME).unwrap();
    let (outbound, inbound) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(attempt, async { server.accept().await.unwrap().await })
    }).await.unwrap();
    assert!(outbound.is_err());
    let reason = inbound.unwrap_err().to_string();
    assert!(reason.contains("NoKxGroupsInCommon"), "{reason}");
}
