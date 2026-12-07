//! Где служба комнат и ретранслятор (`room-server`): ключ службы, её адрес и корень сертификата
//! ретранслятора зашиты константами, поэтому подменить службу нельзя. Сервер — VPS 194.154.24.5 в Docker
//! (`server/docker/`, выкладка — `scripts/deploy-docker.sh`). Сборка для другого сервера (своя сеть) —
//! переменные `SPACE_GUARD_BUILD_SERVER`, `SPACE_GUARD_BUILD_RELAY`, `SPACE_GUARD_BUILD_RELAY_ROOT` при сборке:
//! с первой из них константы VPS не берутся вовсе.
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

/// Служба комнат на VPS: `EndpointId@IP:порт`. `EndpointId` — от `service.key` в `data/` сервера (копия —
/// у владельца вне сервера): новый ключ — новая сборка игры.
const VPS_SERVICE: &str = "be862c6869855d0c650934cb41cafc83266e96be8e01e2cfabcc66fa15d24c05@194.154.24.5:5052";
/// Ретранслятор на VPS: HTTPS на 5051 (443 там занят), сертификат на IP, подписан корнем [`VPS_ROOT`].
/// Порты 5051/tcp, 5052/udp и 5053/udp открыты владельцем у хостинга; внутри контейнера — 8443, 7447, 7842.
const VPS_RELAY: &str = "https://194.154.24.5:5051";
/// UDP-порт проверки адресов QUIC ретранслятора VPS.
const VPS_RELAY_QUIC: u16 = 5053;
/// Корень сертификата ретранслятора VPS (`root.pem` из `make-root`; `root.key` — только у владельца, вне
/// репозитория), действует до 2056 года.
const VPS_ROOT: &str = include_str!("relay-root.pem");

/// Сервер, вшитый при сборке переменными; без `SPACE_GUARD_BUILD_SERVER` — VPS.
const BUILD_SERVICE: Option<&str> = option_env!("SPACE_GUARD_BUILD_SERVER");
const BUILD_RELAY: Option<&str> = option_env!("SPACE_GUARD_BUILD_RELAY");
const BUILD_RELAY_ROOT: Option<&str> = option_env!("SPACE_GUARD_BUILD_RELAY_ROOT");

/// Служба комнат этой сборки: `EndpointId@IP:порт`.
pub const SERVICE: Option<&str> = match BUILD_SERVICE {
    Some(service) => Some(service),
    None => Some(VPS_SERVICE),
};
/// Ретранслятор этой сборки (сертификат на IP, подписан своим корнем).
pub const RELAY_URL: Option<&str> = match BUILD_SERVICE {
    Some(_) => BUILD_RELAY,
    None => Some(VPS_RELAY),
};
/// Корень сертификата ретранслятора (PEM).
pub const RELAY_ROOT: Option<&str> = match BUILD_SERVICE {
    Some(_) => BUILD_RELAY_ROOT,
    None => Some(VPS_ROOT),
};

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
        // Флаг важнее; у VPS порт проверки адресов QUIC не 7842.
        let relay_quic = pick("relay-quic", "relay.quic")
            .and_then(|port| port.trim().parse().ok())
            .or(if address.is_none() && BUILD_SERVICE.is_none() { Some(VPS_RELAY_QUIC) } else { None });
        let (address, id, relay, root_pem) = match address {
            // Отладочный сервер: ретранслятор VPS ему чужой — только из флагов или переменных сборки.
            Some(address) => {
                let root_pem = match &root {
                    Some(path) => Some(std::fs::read(path).map_err(|error| format!("корень {path}: {error}"))?),
                    None => BUILD_RELAY_ROOT.map(|pem| pem.as_bytes().to_vec()),
                };
                (address, id, relay.or(BUILD_RELAY.map(str::to_string)), root_pem)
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
                // С `http`/`ws` iroh идёт к ретранслятору без TLS, и корень ничего не удостоверяет.
                if url.scheme() != "https" {
                    return Err(format!("ретранслятор {url}: нужен https://"));
                }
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
        let plain: Vec<String> = ["game".to_string(), format!("--server={KEY}@127.0.0.1:1"), "--relay=http://127.0.0.1:8443".to_string()].into();
        assert!(Server::resolve(&plain).unwrap_err().contains("https"), "ретранслятор без TLS — ошибка");
    }

    #[test]
    fn без_флагов_vps() {
        if BUILD_SERVICE.is_some() {
            return;
        }
        let server = Server::resolve(&["game".to_string()]).unwrap().expect("VPS зашит");
        assert_eq!(server.service.ip_addrs().next(), Some(&"194.154.24.5:5052".parse().unwrap()));
        let (url, roots) = server.relay.as_ref().expect("ретранслятор VPS");
        assert_eq!(url.to_string(), "https://194.154.24.5:5051/");
        assert_eq!(server.relay_quic, Some(5053));
        assert_eq!(roots.len(), 1);
        assert!(server.relay_config().is_some());
    }
}
