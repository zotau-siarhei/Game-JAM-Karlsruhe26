//! Сервер Space Guard (`openspec/changes/room-server`): служба комнат и ретранслятор в одном процессе.
//!
//! - `space_guard_server run [--data ПАПКА] [--service АДРЕС] [--https АДРЕС] [--http АДРЕС]
//!   [--quic АДРЕС] [--google-client ID]… [--no-relay] [--debug-accounts]` — служба комнат (UDP 7447) и ретранслятор
//!   (TCP 443, UDP 7842). Каталог данных по умолчанию `/var/lib/space-guard`: ключ службы
//!   `service.key` (создаётся при первом запуске), сертификат ретранслятора `relay.pem`/`relay.key`,
//!   клиенты Google игры — `google-clients.txt` (по строке) или `--google-client`.
//!   `--debug-accounts` — только для отладки двух копий одного аккаунта (`google_id::DebugAccounts`).
//! - `space_guard_server make-root ПАПКА` — свой корень сертификатов (хранить вне сервера).
//! - `space_guard_server issue-cert IP --root ПАПКА [--data ПАПКА]` — сертификат ретранслятора на IP.
//! - `space_guard_server check-account [путь/account.json]` — берёт вход игры с этого компьютера,
//!   получает у Google свежий `id_token` по токену обновления, как игра перед подключением, и проверяет
//!   его так же, как служба. Клиент Google — переменные `SPACE_GUARD_GOOGLE_CLIENT_ID` и
//!   `SPACE_GUARD_GOOGLE_CLIENT_SECRET` или файл `google-auth.txt` в корне репозитория.
//! - `space_guard_server probe ENDPOINT_ID IP:ПОРТ` — тот же вход у запущенной службы: `Hello` со
//!   свежим `id_token`, новая комната, выход. Сквозная проверка службы с настоящим Google.
//! - `space_guard_server --version` — версия сервера и номер протокола.
//!
//! Версия сервера своя, не версии игры: `version` в `server/Cargo.toml`, что в каждой — `server/CHANGELOG.md`.

mod certs;
mod google_id;
#[path = "../../src/net/protocol.rs"]
mod protocol;
mod relay;
mod rooms;
mod service;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

/// Файл клиента Google для отладки (в `.gitignore`).
const CLIENT_FILE: &str = "google-auth.txt";
/// Каталог данных на VPS.
const DEFAULT_DATA: &str = "/var/lib/space-guard";
/// Ключ узла службы: от него `EndpointId`, зашитый в игру.
const SERVICE_KEY: &str = "service.key";
/// Клиенты Google игры, чьи `id_token` принимаются (`aud`).
const GOOGLE_CLIENTS: &str = "google-clients.txt";
/// Версия сервера (`server/Cargo.toml`), своя, не версии игры.
const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "использование:
  space_guard_server run [--data ПАПКА] [--service АДРЕС] [--https АДРЕС] [--http АДРЕС] [--quic АДРЕС] [--google-client ID]... [--no-relay] [--debug-accounts]
  space_guard_server make-root ПАПКА
  space_guard_server issue-cert IP --root ПАПКА [--data ПАПКА]
  space_guard_server check-account [путь/account.json]
  space_guard_server probe ENDPOINT_ID IP:ПОРТ
  space_guard_server --version";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => run(&args[1..]),
        Some("make-root") => match args.get(1) {
            Some(dir) => certs::make_root(Path::new(dir)).map(|fingerprint| {
                println!("корень в {dir}: {}, {}", certs::ROOT_CERT, certs::ROOT_KEY);
                println!("отпечаток корня SHA-256: {fingerprint}");
                println!("{} — в игру, {} — хранить вне сервера", certs::ROOT_CERT, certs::ROOT_KEY);
            }),
            None => Err(USAGE.into()),
        },
        Some("issue-cert") => issue_cert(&args[1..]),
        Some("check-account") => check_account(args.get(1).map(PathBuf::from)),
        Some("probe") => probe(&args[1..]),
        Some("--version" | "-V" | "version") => {
            println!("space_guard_server {VERSION} (протокол {})", protocol::PROTOCOL);
            Ok(())
        }
        _ => Err(USAGE.into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Значение флага `--name ЗНАЧЕНИЕ` (все вхождения).
fn flag_values<'a>(args: &'a [String], name: &str) -> Vec<&'a str> {
    args.windows(2).filter(|pair| pair[0] == name).map(|pair| pair[1].as_str()).collect()
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    flag_values(args, name).last().copied()
}

fn address(args: &[String], name: &str, default: &str) -> Result<SocketAddr, String> {
    flag(args, name).unwrap_or(default).parse().map_err(|error| format!("{name}: {error}"))
}

fn data_dir(args: &[String]) -> PathBuf {
    PathBuf::from(flag(args, "--data").unwrap_or(DEFAULT_DATA))
}

fn issue_cert(args: &[String]) -> Result<(), String> {
    let ip = args.first().ok_or(USAGE)?.parse().map_err(|error| format!("IP: {error}"))?;
    let root = flag(args, "--root").ok_or("нужен --root ПАПКА с корнем (make-root)")?;
    let data = data_dir(args);
    let fingerprint = certs::issue_cert(Path::new(root), &data, ip)?;
    println!("сертификат ретранслятора на {ip} в {}: отпечаток SHA-256 {fingerprint}", data.display());
    Ok(())
}

/// Ключ службы из каталога данных; при первом запуске создаётся (только для владельца).
fn service_key(data: &Path) -> Result<iroh::SecretKey, String> {
    let path = data.join(SERVICE_KEY);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let bytes: [u8; 32] = bytes.try_into().map_err(|_| format!("{}: не 32 байта", path.display()))?;
            restrict(&path);
            Ok(iroh::SecretKey::from_bytes(&bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            use std::io::Write;
            std::fs::create_dir_all(data).map_err(|error| format!("{}: {error}", data.display()))?;
            let key = iroh::SecretKey::generate();
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options
                .open(&path)
                .and_then(|mut file| file.write_all(&key.to_bytes()))
                .map_err(|error| format!("{}: {error}", path.display()))?;
            Ok(key)
        }
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Закрытый ключ читает только владелец: восстановленный из копии файл мог прийти с правами 0644.
fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = std::fs::metadata(path) else { return };
        if meta.permissions().mode() & 0o077 != 0 {
            match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
                Ok(()) => tracing::warn!("{}: права были шире 0600 — поправлены", path.display()),
                Err(error) => tracing::warn!("{}: права шире 0600, поправить не вышло: {error}", path.display()),
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Клиенты Google игры: флаги, файл в каталоге данных, для отладки — клиент из `google-auth.txt`.
fn google_clients(args: &[String], data: &Path) -> Vec<String> {
    let mut clients: Vec<String> = flag_values(args, "--google-client").into_iter().map(str::to_string).collect();
    if let Ok(text) = std::fs::read_to_string(data.join(GOOGLE_CLIENTS)) {
        clients.extend(text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')).map(str::to_string));
    }
    if clients.is_empty()
        && let Some((id, _)) = client()
    {
        clients.push(id);
    }
    clients
}

fn run(args: &[String]) -> Result<(), String> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                // Адреса и ключи узлов iroh пишет на debug/info: в журнал сервера — только warn. Текстовый кадр
                // WebSocket (до проверки допуска) iroh-relay пишет на warn целиком — его не пишем.
                "info,iroh=warn,iroh_relay=warn,iroh_relay::protos::streams=error,iroh_base=warn,noq=warn,noq_proto=warn,portmapper=warn"
                    .into()
            }),
        )
        .init();
    tracing::info!("сервер Space Guard {VERSION}, протокол {}", protocol::PROTOCOL);
    let data = data_dir(args);
    let secret_key = service_key(&data)?;
    let clients = google_clients(args, &data);
    if clients.is_empty() {
        return Err(format!("нет клиентов Google: {GOOGLE_CLIENTS} в {} или --google-client", data.display()));
    }
    let service_addr = address(args, "--service", "0.0.0.0:7447")?;
    let ports = relay::RelayPorts {
        https: address(args, "--https", "0.0.0.0:443")?,
        http: address(args, "--http", "127.0.0.1:3340")?,
        quic: address(args, "--quic", "0.0.0.0:7842")?,
    };
    let no_relay = args.iter().any(|arg| arg == "--no-relay");
    // Только для отладки: две копии игры одного аккаунта — разные игроки (`google_id::DebugAccounts`).
    let debug_accounts = args.iter().any(|arg| arg == "--debug-accounts");

    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(async move {
        let allowed = relay::Allowed::default();
        let relay = if no_relay {
            None
        } else {
            let server = relay::spawn(&data, ports, allowed.clone()).await?;
            let root = certs::load_certs(&data.join(certs::ROOT_CERT))?;
            tracing::info!(
                "ретранслятор: https {:?}, quic {:?}, корень SHA-256 {}",
                server.https_addr(),
                server.quic_addr(),
                certs::fingerprint(root.last().expect("есть"))
            );
            Some(Arc::new(server))
        };
        let relay_bytes = relay.clone().map(|server| Box::new(move || relay::bytes(&server)) as Box<dyn Fn() -> u64 + Send>);
        let endpoint = service::start(service::ServiceConfig {
            secret_key,
            bind: service_addr,
            verifier: {
                let google: Arc<dyn google_id::Verify> = Arc::new(google_id::Google::new(clients.clone()));
                if debug_accounts {
                    tracing::warn!("ОТЛАДКА: --debug-accounts — id_token#метка считается отдельным игроком; не для выкладки");
                    Arc::new(google_id::DebugAccounts(google))
                } else {
                    google
                }
            },
            allowed,
            relay_bytes,
        })
        .await?;
        tracing::info!(
            "служба комнат: EndpointId {}, адрес {:?}, клиентов Google {}",
            endpoint.id(),
            endpoint.bound_sockets(),
            clients.len()
        );
        tokio::signal::ctrl_c().await.map_err(|error| error.to_string())?;
        tracing::info!("остановка");
        endpoint.close().await;
        Ok::<(), String>(())
    })
}

/// Свежий `id_token` по входу игры на этом компьютере, как его получает игра перед подключением.
/// Возвращает токен, идентификатор из `account.json` и клиента Google.
fn account_token(path: Option<PathBuf>) -> Result<(String, String, String), String> {
    let path = path.or_else(default_account_path).ok_or("не найден каталог данных игры")?;
    let stored: Value = serde_json::from_str(
        &std::fs::read_to_string(&path).map_err(|error| format!("{}: {error} — сначала войдите в игре", path.display()))?,
    )
    .map_err(|error| format!("{}: {error}", path.display()))?;
    let refresh_token = stored["refresh_token"].as_str().filter(|token| !token.is_empty()).ok_or("в account.json нет токена обновления")?;
    let (client_id, client_secret) = client().ok_or("нет клиента Google: google-auth.txt или переменные окружения")?;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .into();
    let form = [
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];
    let mut response = agent
        .post("https://oauth2.googleapis.com/token")
        .send_form(form)
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let reply: Value = serde_json::from_str(&response.body_mut().read_to_string().map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    let id_token = reply["id_token"]
        .as_str()
        .ok_or_else(|| format!("Google не дал id_token ({status}): {}", reply["error"]))?;
    Ok((id_token.to_string(), stored["id"].as_str().unwrap_or_default().to_string(), client_id))
}

/// Вход игры → свежий `id_token` → проверка, как у службы комнат.
fn check_account(path: Option<PathBuf>) -> Result<(), String> {
    let (id_token, stored_id, client_id) = account_token(path)?;
    println!("id_token получен по токену обновления");
    let mut keys = google_id::KeyCache::new();
    let identity = keys.verify(&id_token, &[client_id.as_str()]).map_err(|error| format!("id_token отклонён: {error:?}"))?;
    println!("id_token проверен по ключам Google: sub {}", identity.sub);
    let same = stored_id == identity.sub;
    println!("совпадает с идентификатором в account.json: {}", if same { "да" } else { "НЕТ" });
    if same { Ok(()) } else { Err("sub не совпал".into()) }
}

/// Игрок этого компьютера у запущенной службы: `Hello` со свежим `id_token`, новая комната, выход.
fn probe(args: &[String]) -> Result<(), String> {
    use iroh::endpoint::presets;
    use protocol::{DeviceClass, FromService, MAX_FRAME, PROTOCOL, ROOMS_ALPN, ToService, encode_frame};

    let id: iroh::EndpointId = args.first().ok_or(USAGE)?.parse().map_err(|error| format!("EndpointId: {error}"))?;
    let addr: SocketAddr = args.get(1).ok_or(USAGE)?.parse().map_err(|error| format!("адрес: {error}"))?;
    let (id_token, stored_id, _) = account_token(None)?;
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(async move {
        let fail = |error: &dyn std::fmt::Display| error.to_string();
        let endpoint = iroh::Endpoint::builder(presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .map_err(|error| fail(&error))?;
        let service = iroh::EndpointAddr::new(id).with_ip_addr(addr);
        let connection = endpoint.connect(service, ROOMS_ALPN).await.map_err(|error| fail(&error))?;
        let (mut send, mut recv) = connection.open_bi().await.map_err(|error| fail(&error))?;
        let mut exchange = async |packet: ToService| -> Result<FromService, String> {
            send.write_all(&encode_frame(&packet).map_err(|error| fail(&error))?).await.map_err(|error| fail(&error))?;
            let read = async {
                let mut length = [0u8; 4];
                recv.read_exact(&mut length).await.map_err(|error| fail(&error))?;
                let length = u32::from_le_bytes(length) as usize;
                if length > MAX_FRAME {
                    return Err(format!("ответ {length} байт больше предела кадра"));
                }
                let mut body = vec![0u8; length];
                recv.read_exact(&mut body).await.map_err(|error| fail(&error))?;
                protocol::decode(&body).map_err(|error| fail(&error))
            };
            tokio::time::timeout(Duration::from_secs(20), read).await.map_err(|_| "служба не ответила за 20 с".to_string())?
        };
        let hello = ToService::Hello {
            protocol: PROTOCOL,
            id_token,
            device_class: DeviceClass::Computer,
            // Как игра: адрес своего узла; служба сверяет его ключ с ключом соединения.
            addr: postcard::to_stdvec(&endpoint.addr()).map_err(|error| fail(&error))?,
        };
        let welcome = exchange(hello).await?;
        if welcome != FromService::Welcome {
            return Err(format!("вход не принят: {welcome:?}"));
        }
        println!("служба приняла вход (Welcome)");
        match exchange(ToService::CreateRoom { difficulty: 1 }).await? {
            FromService::RoomJoined { code, player, epoch, .. } => {
                println!("комната {code}: игрок {player}, хост, эпоха {epoch} (sub игрока в account.json: {stored_id})");
            }
            other => return Err(format!("комната не создана: {other:?}")),
        }
        let _ = send.write_all(&encode_frame(&ToService::Leave).map_err(|error| fail(&error))?).await;
        let _ = send.finish();
        tokio::time::sleep(Duration::from_millis(200)).await;
        connection.close(0u32.into(), b"probe done");
        endpoint.close().await;
        Ok(())
    })
}

/// `account.json` игры на этом компьютере: рядом с настройками и рекордами (`records::records_path`).
fn default_account_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if cfg!(target_os = "macos") {
        return Some(Path::new(&home).join("Library/Application Support/Space Guard/account.json"));
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(&home).join(".local/share"));
    Some(data.join("space-guard/account.json"))
}

/// Клиент Google: переменные окружения, иначе `google-auth.txt` вверх от текущего каталога.
fn client() -> Option<(String, String)> {
    let file = std::env::current_dir()
        .ok()?
        .ancestors()
        .find_map(|directory| std::fs::read_to_string(directory.join(CLIENT_FILE)).ok())
        .unwrap_or_default();
    let pick = |name: &str| {
        std::env::var(name).ok().filter(|value| !value.is_empty()).or_else(|| {
            file.lines().find_map(|line| {
                let line = line.trim();
                let (key, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
                (key.trim() == name).then(|| value.trim().trim_matches(['\'', '"']).to_string())
            })
        })
    };
    Some((pick("SPACE_GUARD_GOOGLE_CLIENT_ID")?, pick("SPACE_GUARD_GOOGLE_CLIENT_SECRET")?))
}
