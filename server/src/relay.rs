//! Ретранслятор `iroh-relay` внутри процесса сервера: HTTPS (TCP 443) для пакетов пар, которым
//! прямой путь не удался, и проверка адресов QUIC (UDP 7842). Пускает только узлы игроков, вошедших
//! в службу комнат, и держит в каждом соединении не больше 2 Мбит/с. Метрики наружу не отдаются,
//! байты за минуту — в журнал нагрузки.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Arc, RwLock};

use iroh::EndpointId;
use iroh_relay::server::{
    Access, AccessControl, CertConfig, ClientRateLimit, ClientRequest, QuicConfig, RelayConfig, Server, ServerConfig,
    TlsConfig,
};

/// Узлы, которых пускает ретранслятор: их ведёт служба комнат (`Rooms::relay_allowed`).
pub type Allowed = Arc<RwLock<HashSet<EndpointId>>>;

/// Предел входящего трафика одного соединения, байт/с: 2 Мбит/с.
const CLIENT_RX: u32 = 2_000_000 / 8;

/// Порты ретранслятора.
#[derive(Debug, Clone, Copy)]
pub struct RelayPorts {
    pub https: SocketAddr,
    /// HTTP для проверки «captive portal»: снаружи не нужен, по умолчанию только на 127.0.0.1.
    pub http: SocketAddr,
    pub quic: SocketAddr,
}

/// Пускает только узлы из списка службы.
#[derive(Debug, Clone)]
pub struct RoomAccess(pub Allowed);

impl AccessControl for RoomAccess {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let allowed = self.0.read().map(|set| set.contains(&request.endpoint_id())).unwrap_or(false);
        if allowed {
            Access::Allow
        } else {
            Access::Deny {
                reason: Some("Space Guard: sign in to the rooms service first".into()),
            }
        }
    }
}

/// Поднимает ретранслятор с сертификатом из каталога данных.
pub async fn spawn(data_dir: &Path, ports: RelayPorts, allowed: Allowed) -> Result<Server, String> {
    let server_config = crate::certs::relay_tls(data_dir)?;
    let mut relay = RelayConfig::new(ports.http);
    relay.tls = Some(TlsConfig::new(ports.https, CertConfig::Manual { server_config }));
    relay.limits.client_rx = Some(ClientRateLimit::new(NonZeroU32::new(CLIENT_RX).expect("не ноль")));
    relay.access = Arc::new(RoomAccess(allowed));
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    config.quic = Some(QuicConfig::new(ports.quic));
    Server::spawn(config).await.map_err(|error| format!("ретранслятор не запустился: {error}"))
}

/// Байт через ретранслятор с запуска (в обе стороны).
pub fn bytes(server: &Server) -> u64 {
    let metrics = &server.metrics().server;
    metrics.bytes_sent.get() + metrics.bytes_recv.get()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use iroh::endpoint::presets;
    use iroh::{Endpoint, RelayMode, RelayUrl, SecretKey, Watcher};
    use iroh_relay::tls::CaTlsConfig;
    use rustls::pki_types::CertificateDer;

    use super::*;

    /// Что узел видит у ретранслятора: подключён, отказ с причиной или ни то ни другое.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Connected,
        Denied,
        Nothing,
    }

    async fn home_relay(url: RelayUrl, root: CertificateDer<'static>, key: SecretKey) -> Seen {
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .relay_mode(RelayMode::custom([url]))
            .ca_tls_config(CaTlsConfig::custom_roots([root]))
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap();
        let mut status = endpoint.home_relay_status();
        for _ in 0..60 {
            let relays = status.get();
            if relays.iter().any(|relay| relay.is_connected()) {
                return Seen::Connected;
            }
            if relays.iter().any(|relay| relay.auth_denied_reason().is_some()) {
                return Seen::Denied;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Seen::Nothing
    }

    #[tokio::test]
    async fn свой_корень_и_допуск_только_вошедшим() {
        let dir = std::env::temp_dir().join(format!("sg-relay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::certs::make_root(&dir.join("root")).unwrap();
        crate::certs::make_root(&dir.join("other")).unwrap();
        crate::certs::issue_cert(&dir.join("root"), &dir.join("data"), "127.0.0.1".parse().unwrap()).unwrap();
        let root = crate::certs::load_certs(&dir.join("root").join(crate::certs::ROOT_CERT)).unwrap().remove(0);
        let other = crate::certs::load_certs(&dir.join("other").join(crate::certs::ROOT_CERT)).unwrap().remove(0);

        let allowed = Allowed::default();
        let member = SecretKey::generate();
        allowed.write().unwrap().insert(member.public());
        let local = "127.0.0.1:0".parse().unwrap();
        let server = spawn(&dir.join("data"), RelayPorts { https: local, http: local, quic: local }, allowed).await.unwrap();
        let url: RelayUrl = format!("https://{}", server.https_addr().expect("https")).parse().unwrap();

        assert_eq!(home_relay(url.clone(), root.clone(), member.clone()).await, Seen::Connected, "участник проходит");
        assert_eq!(home_relay(url.clone(), root, SecretKey::generate()).await, Seen::Denied, "чужой узел — отказ");
        assert_eq!(home_relay(url, other, member).await, Seen::Nothing, "чужой корень — TLS не сходится");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
