//! Свой корень и сертификат ретранслятора на IP-адрес VPS: без домена и Let's Encrypt.
//!
//! - `make-root <папка>` — корень (ключ и сертификат). Папка остаётся у владельца, вне сервера:
//!   закрытым ключом корня выпускаются сертификаты, а его сертификат зашит в игру.
//! - `issue-cert <IP> --root <папка>` — сертификат ретранслятора на этот IP, подписанный корнем, в
//!   каталог данных сервера (`relay.pem` — цепочка, `relay.key`, рядом копия `root.pem`).
//!
//! Смена IP — новый сертификат тем же корнем, старые версии игры продолжают работать.

use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    SanType, date_time_ymd,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

pub const ROOT_CERT: &str = "root.pem";
pub const ROOT_KEY: &str = "root.key";
pub const RELAY_CERT: &str = "relay.pem";
pub const RELAY_KEY: &str = "relay.key";

/// Текущий год по системным часам: от него сроки сертификатов.
fn this_year() -> i32 {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    1970 + (seconds / 31_556_952) as i32
}

/// SHA-256 сертификата в шестнадцатеричном виде с двоеточиями.
pub fn fingerprint(der: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, der);
    digest.as_ref().iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(":")
}

/// Пишет файл; закрытый ключ — только для владельца. Существующий не перезаписывается.
fn write_new(path: &Path, contents: &str, secret: bool) -> Result<(), String> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if secret {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = secret;
    let mut file = options
        .open(path)
        .map_err(|error| format!("{}: {error} (существующий файл не перезаписывается)", path.display()))?;
    file.write_all(contents.as_bytes()).map_err(|error| format!("{}: {error}", path.display()))
}

/// Корень: ECDSA P-256, срок 30 лет. Возвращает отпечаток его сертификата.
pub fn make_root(dir: &Path) -> Result<String, String> {
    std::fs::create_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let key = KeyPair::generate().map_err(|error| error.to_string())?;
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|error| error.to_string())?;
    params.distinguished_name.push(DnType::CommonName, "Space Guard relay root");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    let year = this_year();
    params.not_before = date_time_ymd(year - 1, 1, 1);
    params.not_after = date_time_ymd(year + 30, 1, 1);
    let cert = params.self_signed(&key).map_err(|error| error.to_string())?;
    write_new(&dir.join(ROOT_KEY), &key.serialize_pem(), true)?;
    write_new(&dir.join(ROOT_CERT), &cert.pem(), false)?;
    Ok(fingerprint(cert.der()))
}

/// Сертификат ретранслятора на `ip`, срок 10 лет: свой корень, браузерных ограничений срока нет.
/// Прежние `relay.pem` и `relay.key` в `data_dir` заменяются.
pub fn issue_cert(root_dir: &Path, data_dir: &Path, ip: IpAddr) -> Result<String, String> {
    let read = |name: &str| {
        std::fs::read_to_string(root_dir.join(name)).map_err(|error| format!("{}: {error}", root_dir.join(name).display()))
    };
    let root_pem = read(ROOT_CERT)?;
    let root_key = KeyPair::from_pem(&read(ROOT_KEY)?).map_err(|error| error.to_string())?;
    let issuer = Issuer::from_ca_cert_pem(&root_pem, root_key).map_err(|error| error.to_string())?;

    let key = KeyPair::generate().map_err(|error| error.to_string())?;
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|error| error.to_string())?;
    params.distinguished_name.push(DnType::CommonName, ip.to_string());
    params.subject_alt_names = vec![SanType::IpAddress(ip)];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let year = this_year();
    params.not_before = date_time_ymd(year - 1, 1, 1);
    params.not_after = date_time_ymd(year + 10, 1, 1);
    let cert = params.signed_by(&key, &issuer).map_err(|error| error.to_string())?;

    std::fs::create_dir_all(data_dir).map_err(|error| format!("{}: {error}", data_dir.display()))?;
    for name in [RELAY_CERT, RELAY_KEY, ROOT_CERT] {
        let _ = std::fs::remove_file(data_dir.join(name));
    }
    write_new(&data_dir.join(RELAY_KEY), &key.serialize_pem(), true)?;
    write_new(&data_dir.join(RELAY_CERT), &format!("{}{root_pem}", cert.pem()), false)?;
    write_new(&data_dir.join(ROOT_CERT), &root_pem, false)?;
    Ok(fingerprint(cert.der()))
}

/// Цепочка сертификатов из PEM-файла.
pub fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs: Result<Vec<_>, _> = CertificateDer::pem_file_iter(path)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .collect();
    let certs = certs.map_err(|error| format!("{}: {error}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("{}: нет сертификатов", path.display()));
    }
    Ok(certs)
}

/// TLS ретранслятора из `relay.pem` и `relay.key` каталога данных.
pub fn relay_tls(data_dir: &Path) -> Result<rustls::ServerConfig, String> {
    let chain = load_certs(&data_dir.join(RELAY_CERT))?;
    let key_path = data_dir.join(RELAY_KEY);
    let key = PrivateKeyDer::from_pem_file(&key_path).map_err(|error| format!("{}: {error}", key_path.display()))?;
    rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|error| error.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn корень_и_сертификат_на_ip_собираются_в_tls() {
        let dir = std::env::temp_dir().join(format!("sg-certs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = make_root(&dir.join("root")).unwrap();
        assert_eq!(root.len(), 32 * 3 - 1);
        assert!(make_root(&dir.join("root")).is_err(), "корень не перезаписывается");
        issue_cert(&dir.join("root"), &dir.join("data"), "127.0.0.1".parse().unwrap()).unwrap();
        assert_eq!(load_certs(&dir.join("data").join(RELAY_CERT)).unwrap().len(), 2, "сертификат и корень");
        relay_tls(&dir.join("data")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("data").join(RELAY_KEY)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
