//! Где служба комнат и ретранслятор (`room-server`): ключ службы, её адрес и корень сертификата
//! ретранслятора зашиты константами, поэтому подменить службу нельзя. Пока VPS нет, констант нет и
//! экран мультиплеера пишет, что сервера в сборке нет.
//!
//! Для отладки — флаги запуска или переменные (`profile::debug_value`: на компьютере `SPACE_GUARD_…`,
//! на Android `debug.spaceguard.…`); флаг важнее переменной, переменная — константы:
//! - `--server=IP:порт` или `--server=EndpointId@IP:порт` (`server`) — адрес службы;
//! - `--server-id=EndpointId` (`server.id`) — ключ службы, если его нет в адресе;
//! - `--relay=URL` (`relay`) — ретранслятор, например `https://127.0.0.1:8443`;
//! - `--relay-root=путь.pem` (`relay.root`) — корень, которым подписан сертификат ретранслятора;
//! - `--relay-quic=порт` (`relay.quic`) — UDP-порт проверки адресов QUIC ретранслятора, если не 7842.
//!
//! Локальный сервер (`cd server && cargo run -- run …`, см. `CLAUDE.md`) печатает при запуске свой
//! `EndpointId`, корень лежит в его каталоге данных (`root.pem`).

use std::net::SocketAddr;

use iroh::tls::CaTlsConfig;
use iroh::{EndpointAddr, EndpointId, RelayConfig, RelayUrl};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;

/// Служба комнат этой сборки: `EndpointId@IP:порт`.
pub const SERVICE: Option<&str> = option_env!("SPACE_GUARD_BUILD_SERVER");
/// Ретранслятор этой сборки (сертификат на IP, подписан своим корнем).
pub const RELAY_URL: Option<&str> = option_env!("SPACE_GUARD_BUILD_RELAY");
/// Корень сертификата ретранслятора (PEM).
pub const RELAY_ROOT: Option<&str> = option_env!("SPACE_GUARD_BUILD_RELAY_ROOT");

/// Служба комнат и ретранслятор этой сборки или из флагов отладки.
#[derive(bevy::prelude::Resource, Debug, Clone)]
pub struct Server {
    pub service: EndpointAddr,
    /// Свой ретранслятор и его корень; без него — только прямые пути.
    pub relay: Option<(RelayUrl, Vec<CertificateDer<'static>>)>,
    /// Порт проверки адресов QUIC у ретранслятора; `None` — 7842.
    pub relay_quic: Option<u16>,
}

impl Server {
    /// Из флагов запуска, переменных и констант. `None` — сервера нет.
    pub fn resolve(args: &[String]) -> Result<Option<Server>, String> {
        let flag = |name: &str| {
            let prefix = format!("--{name}=");
            args.iter().rev().find_map(|arg| arg.strip_prefix(&prefix).map(str::to_string))
        };
        let pick = |name: &str, key: &str| flag(name).or_else(|| crate::profile::debug_value(key));
        let address = pick("server", "server");
        let id = pick("server-id", "server.id");
        let relay = pick("relay", "relay");
        let root = pick("relay-root", "relay.root");
        let relay_quic = pick("relay-quic", "relay.quic").and_then(|port| port.trim().parse().ok());
        let (address, id, relay, root_pem) = match address {
            Some(address) => {
                let root_pem = match &root {
                    Some(path) => Some(std::fs::read(path).map_err(|error| format!("корень {path}: {error}"))?),
                    None => RELAY_ROOT.map(|pem| pem.as_bytes().to_vec()),
                };
                (address, id, relay.or(RELAY_URL.map(str::to_string)), root_pem)
            }
            None => match SERVICE {
                Some(address) => (
                    address.to_string(),
                    None,
                    RELAY_URL.map(str::to_string),
                    RELAY_ROOT.map(|pem| pem.as_bytes().to_vec()),
                ),
                None => return Ok(None),
            },
        };
        let service = parse_service(&address, id.as_deref())?;
        let relay = match relay {
            Some(url) => {
                let url: RelayUrl = url.parse().map_err(|error| format!("ретранслятор {url}: {error}"))?;
                let pem = root_pem.ok_or("у ретранслятора нет корня: --relay-root=путь.pem")?;
                Some((url, parse_roots(&pem)?))
            }
            None => None,
        };
        Ok(Some(Server { service, relay, relay_quic }))
    }

    /// Ретранслятор для узла: корни сертификатов и сам он.
    pub fn relay_config(&self) -> Option<(CaTlsConfig, RelayConfig)> {
        let (url, roots) = self.relay.as_ref()?;
        let mut relay = RelayConfig::from(url.clone());
        if let (Some(port), Some(quic)) = (self.relay_quic, relay.quic.as_mut()) {
            quic.port = port;
        }
        Some((CaTlsConfig::custom_roots(roots.iter().cloned()), relay))
    }
}

/// `IP:порт` с ключом отдельно или `EndpointId@IP:порт`.
pub fn parse_service(text: &str, id: Option<&str>) -> Result<EndpointAddr, String> {
    let (id_text, address) = match text.trim().split_once('@') {
        Some((id, address)) => (Some(id.trim()), address.trim()),
        None => (id.map(str::trim), text.trim()),
    };
    let id: EndpointId = id_text
        .ok_or("нет ключа службы: --server-id=EndpointId")?
        .parse()
        .map_err(|error| format!("ключ службы: {error}"))?;
    let address: SocketAddr = address.parse().map_err(|error| format!("адрес службы {address}: {error}"))?;
    Ok(EndpointAddr::new(id).with_ip_addr(address))
}

/// Сертификаты из PEM.
fn parse_roots(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let roots: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<_, _>>()
        .map_err(|error| format!("корень ретранслятора: {error}"))?;
    if roots.is_empty() {
        return Err("корень ретранслятора: в PEM нет сертификатов".into());
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "bead3a02e2a929425b68146a5f386df370d8cf0444be211e0eac2dd5137e1943";

    #[test]
    fn адрес_службы_с_ключом_и_без() {
        let joined = parse_service(&format!("{KEY}@127.0.0.1:7447"), None).unwrap();
        let split = parse_service("127.0.0.1:7447", Some(KEY)).unwrap();
        assert_eq!(joined, split);
        assert_eq!(joined.ip_addrs().next(), Some(&"127.0.0.1:7447".parse().unwrap()));
        assert!(parse_service("127.0.0.1:7447", None).is_err());
        assert!(parse_service("localhost", Some(KEY)).is_err());
    }

    #[test]
    fn флаги_важнее_и_без_сервера_ничего() {
        let args: Vec<String> = [
            "game".to_string(),
            format!("--server={KEY}@127.0.0.1:17447"),
        ]
        .into();
        let server = Server::resolve(&args).unwrap().unwrap();
        assert_eq!(server.service.ip_addrs().next(), Some(&"127.0.0.1:17447".parse().unwrap()));
        assert!(server.relay.is_none());
        let bad: Vec<String> = ["game".to_string(), "--server=127.0.0.1:1".to_string(), "--relay=https://127.0.0.1:8443".to_string()].into();
        assert!(Server::resolve(&bad).is_err(), "без ключа и корня — ошибка");
    }
}
