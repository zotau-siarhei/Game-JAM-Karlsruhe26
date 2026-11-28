//! Служба комнат по сети: узел iroh с постоянным ключом (ALPN `space-guard/rooms/1`). Каждый игрок
//! держит одно соединение: надёжный поток с кадрами [`ToService`]/[`FromService`] и датаграммы
//! `Alive` от хоста. Первый кадр — `Hello` с `id_token`: его проверяет [`Verify`], игрок дальше
//! известен по `sub`. Всю логику ведёт один «актёр» с [`Rooms`]; соединения шлют ему события.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointId, RelayMode, SecretKey};
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::google_id::{IdError, Verify};
use crate::protocol::{
    DeviceClass, FromService, MAX_FRAME, PROTOCOL, ROOMS_ALPN, ServiceDatagram, ServiceError, ToService, decode,
    encode_frame,
};
use crate::relay::Allowed;
use crate::rooms::{Out, Rooms, SessionId};

/// Простой соединения дольше этого — обрыв. Игра шлёт keep-alive раз в 10 с.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Keep-alive службы: NAT держит запись UDP 30–120 с.
const KEEP_ALIVE: Duration = Duration::from_secs(10);
/// На `Hello` и его проверку — не дольше.
const HELLO_TIMEOUT: Duration = Duration::from_secs(15);
/// Шаг проверки хостов и мест.
const TICK: Duration = Duration::from_millis(250);
/// Журнал нагрузки — раз в столько.
const LOAD_LOG: Duration = Duration::from_secs(60);

/// Что актёр велит соединению.
enum Directive {
    Send(FromService),
    Close(ServiceError),
}

/// Событие соединения для актёра.
enum Event {
    Connected {
        endpoint: EndpointId,
        sub: String,
        device: DeviceClass,
        addr: Vec<u8>,
        outbox: mpsc::UnboundedSender<Directive>,
        reply: oneshot::Sender<SessionId>,
    },
    Packet(SessionId, ToService),
    Alive(SessionId, u16),
    Disconnected(SessionId),
}

/// Настройки службы.
pub struct ServiceConfig {
    pub secret_key: SecretKey,
    pub bind: SocketAddr,
    pub verifier: Arc<dyn Verify>,
    /// Узлы для ретранслятора: служба обновляет их после каждого события.
    pub allowed: Allowed,
    /// Байт через ретранслятор с запуска (для журнала нагрузки).
    pub relay_bytes: Option<Box<dyn Fn() -> u64 + Send>>,
}

/// Поднимает узел службы и начинает принимать игроков. Возвращает узел (его `addr()` — адрес службы).
pub async fn start(config: ServiceConfig) -> Result<Endpoint, String> {
    let transport = QuicTransportConfig::builder()
        .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().map_err(|_| "таймаут простоя")?))
        .keep_alive_interval(KEEP_ALIVE)
        .build();
    let endpoint = Endpoint::builder(presets::Minimal)
        .secret_key(config.secret_key)
        .alpns(vec![ROOMS_ALPN.to_vec()])
        // Службу находят по адресу из игры, ретранслятор ей не нужен.
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr(config.bind)
        .map_err(|error| format!("адрес службы {}: {error}", config.bind))?
        .transport_config(transport)
        .bind()
        .await
        .map_err(|error| format!("служба не запустилась: {error}"))?;

    let (events, inbox) = mpsc::unbounded_channel();
    tokio::spawn(run_actor(inbox, config.allowed, config.relay_bytes));
    let verifier = config.verifier;
    let accepting = endpoint.clone();
    tokio::spawn(async move {
        while let Some(incoming) = accepting.accept().await {
            let events = events.clone();
            let verifier = verifier.clone();
            tokio::spawn(async move {
                match incoming.await {
                    Ok(connection) => serve(connection, events, verifier).await,
                    Err(error) => warn!("соединение не установлено: {error}"),
                }
            });
        }
    });
    Ok(endpoint)
}

/// Читает кадр: длина `u32` LE и тело.
async fn read_frame(recv: &mut RecvStream) -> Result<ToService, String> {
    let mut length = [0u8; 4];
    recv.read_exact(&mut length).await.map_err(|error| error.to_string())?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(format!("кадр {length} байт больше предела"));
    }
    let mut body = vec![0u8; length];
    recv.read_exact(&mut body).await.map_err(|error| error.to_string())?;
    decode(&body).map_err(|error| error.to_string())
}

async fn write_frame(send: &mut SendStream, packet: &FromService) -> Result<(), String> {
    let frame = encode_frame(packet).map_err(|error| error.to_string())?;
    send.write_all(&frame).await.map_err(|error| error.to_string())
}

/// Отказ до входа: причина, затем закрытие.
async fn refuse(connection: &Connection, send: &mut SendStream, reason: ServiceError) {
    let _ = write_frame(send, &FromService::Refused(reason)).await;
    let _ = send.finish();
    // Дать кадру уйти до закрытия соединения.
    let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
    connection.close(1u32.into(), b"refused");
}

/// Одно соединение игрока: `Hello`, проверка входа, затем пакеты в обе стороны.
async fn serve(connection: Connection, events: mpsc::UnboundedSender<Event>, verifier: Arc<dyn Verify>) {
    let endpoint = connection.remote_id();
    let Ok(Ok((mut send, mut recv))) = tokio::time::timeout(HELLO_TIMEOUT, connection.accept_bi()).await else {
        connection.close(1u32.into(), b"no stream");
        return;
    };
    let hello = tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut recv)).await;
    let Ok(Ok(ToService::Hello { protocol, id_token, device_class, addr })) = hello else {
        refuse(&connection, &mut send, ServiceError::BadRequest).await;
        return;
    };
    if protocol != PROTOCOL {
        refuse(&connection, &mut send, ServiceError::WrongVersion).await;
        return;
    }
    let verified = tokio::task::spawn_blocking(move || verifier.verify(&id_token)).await;
    let sub = match verified {
        Ok(Ok(sub)) => sub,
        Ok(Err(IdError::KeysUnavailable(error))) => {
            warn!("ключи Google недоступны: {error}");
            refuse(&connection, &mut send, ServiceError::ServerBusy).await;
            return;
        }
        Ok(Err(_)) => {
            refuse(&connection, &mut send, ServiceError::SignInRequired).await;
            return;
        }
        Err(_) => {
            refuse(&connection, &mut send, ServiceError::ServerBusy).await;
            return;
        }
    };

    let (outbox, mut directives) = mpsc::unbounded_channel();
    let (reply, session) = oneshot::channel();
    let connected = Event::Connected { endpoint, sub, device: device_class, addr, outbox, reply };
    if events.send(connected).is_err() {
        return;
    }
    let Ok(session) = session.await else {
        return;
    };

    // Чтение кадров — своя задача: чтение посреди кадра нельзя прерывать `select!`.
    let reader = {
        let events = events.clone();
        let connection = connection.clone();
        tokio::spawn(async move {
            loop {
                match read_frame(&mut recv).await {
                    Ok(packet) => {
                        if events.send(Event::Packet(session, packet)).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        connection.close(0u32.into(), b"stream ended");
                        break;
                    }
                }
            }
        })
    };
    let datagrams = {
        let events = events.clone();
        let connection = connection.clone();
        tokio::spawn(async move {
            while let Ok(datagram) = connection.read_datagram().await {
                if let Ok(ServiceDatagram::Alive { epoch }) = postcard::from_bytes(&datagram)
                    && events.send(Event::Alive(session, epoch)).is_err()
                {
                    break;
                }
            }
        })
    };
    let writer = {
        let connection = connection.clone();
        tokio::spawn(async move {
            while let Some(directive) = directives.recv().await {
                match directive {
                    Directive::Send(packet) => {
                        if write_frame(&mut send, &packet).await.is_err() {
                            break;
                        }
                    }
                    Directive::Close(reason) => {
                        refuse(&connection, &mut send, reason).await;
                        break;
                    }
                }
            }
        })
    };

    connection.closed().await;
    reader.abort();
    datagrams.abort();
    writer.abort();
    let _ = events.send(Event::Disconnected(session));
}

/// Актёр: владеет комнатами, раздаёт ответы, обновляет допуск ретранслятора, пишет нагрузку.
async fn run_actor(
    mut inbox: mpsc::UnboundedReceiver<Event>,
    allowed: Allowed,
    relay_bytes: Option<Box<dyn Fn() -> u64 + Send>>,
) {
    let mut rooms = Rooms::new(rand::random::<u64>);
    let mut outboxes: HashMap<SessionId, mpsc::UnboundedSender<Directive>> = HashMap::new();
    let mut tick = tokio::time::interval(TICK);
    let mut load_log = tokio::time::interval(LOAD_LOG);
    load_log.tick().await;
    let mut host_changes = 0u64;
    let mut relay_total = relay_bytes.as_ref().map_or(0, |bytes| bytes());

    loop {
        let out = tokio::select! {
            // Сначала события: после остановки процесса `Alive` в очереди раньше, чем суд о потере хоста.
            biased;
            event = inbox.recv() => {
                let Some(event) = event else { break };
                let now = Instant::now();
                match event {
                    Event::Connected { endpoint, sub, device, addr, outbox, reply } => {
                        let (session, out) = rooms.connect(endpoint, sub, device, addr, now);
                        outboxes.insert(session, outbox);
                        let _ = reply.send(session);
                        out
                    }
                    Event::Packet(session, packet) => rooms.handle(session, packet, now),
                    Event::Alive(session, epoch) => {
                        rooms.alive(session, epoch, now);
                        continue;
                    }
                    Event::Disconnected(session) => {
                        rooms.disconnect(session, now);
                        outboxes.remove(&session);
                        Vec::new()
                    }
                }
            }
            _ = tick.tick() => rooms.tick(Instant::now()),
            _ = load_log.tick() => {
                let load = rooms.load();
                let relay = relay_bytes.as_ref().map_or(0, |bytes| bytes());
                info!(
                    "нагрузка: комнат {}, игроков {}, соединений {}, смен хоста {}, ретранслятор {} КБ",
                    load.rooms,
                    load.players,
                    load.sessions,
                    rooms.host_changes - host_changes,
                    relay.saturating_sub(relay_total) / 1024,
                );
                host_changes = rooms.host_changes;
                relay_total = relay;
                continue;
            }
        };
        for out in out {
            let (session, directive) = match out {
                Out::Send(session, packet) => (session, Directive::Send(packet)),
                Out::Close(session, reason) => (session, Directive::Close(reason)),
            };
            if let Some(outbox) = outboxes.get(&session) {
                let _ = outbox.send(directive);
            }
        }
        if let Ok(mut set) = allowed.write() {
            *set = rooms.relay_allowed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{RoomError, ServiceDatagram};

    /// Вход для тестов: `test:<sub>` принимается, остальное — нет.
    struct TestTokens;

    impl Verify for TestTokens {
        fn verify(&self, token: &str) -> Result<String, IdError> {
            token.strip_prefix("test:").map(str::to_string).ok_or(IdError::BadSignature)
        }
    }

    async fn service() -> (Endpoint, Allowed) {
        let allowed = Allowed::default();
        let endpoint = start(ServiceConfig {
            secret_key: SecretKey::generate(),
            bind: "127.0.0.1:0".parse().unwrap(),
            verifier: Arc::new(TestTokens),
            allowed: allowed.clone(),
            relay_bytes: None,
        })
        .await
        .unwrap();
        (endpoint, allowed)
    }

    /// Игрок: свой узел, соединение и поток к службе.
    struct Player {
        endpoint: Endpoint,
        connection: Connection,
        send: SendStream,
        recv: RecvStream,
    }

    impl Player {
        async fn connect(service: &Endpoint, token: &str, protocol: u16) -> Self {
            let endpoint = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .clear_ip_transports()
                .bind_addr("127.0.0.1:0")
                .unwrap()
                .bind()
                .await
                .unwrap();
            let connection = endpoint.connect(service.addr(), ROOMS_ALPN).await.unwrap();
            let (mut send, recv) = connection.open_bi().await.unwrap();
            let hello = ToService::Hello {
                protocol,
                id_token: token.into(),
                device_class: DeviceClass::Computer,
                addr: endpoint.id().as_bytes().to_vec(),
            };
            send.write_all(&encode_frame(&hello).unwrap()).await.unwrap();
            Self { endpoint, connection, send, recv }
        }

        async fn send(&mut self, packet: ToService) {
            let frame = crate::protocol::encode_frame(&packet).unwrap();
            self.send.write_all(&frame).await.unwrap();
        }

        async fn receive(&mut self) -> FromService {
            let mut length = [0u8; 4];
            tokio::time::timeout(Duration::from_secs(10), self.recv.read_exact(&mut length))
                .await
                .expect("ответ службы")
                .unwrap();
            let mut body = vec![0u8; u32::from_le_bytes(length) as usize];
            self.recv.read_exact(&mut body).await.unwrap();
            decode(&body).unwrap()
        }
    }

    #[tokio::test]
    async fn вход_комната_и_смена_хоста_по_сети() {
        let (service, allowed) = service().await;
        let mut host = Player::connect(&service, "test:host", PROTOCOL).await;
        assert_eq!(host.receive().await, FromService::Welcome);
        let mut guest = Player::connect(&service, "test:guest", PROTOCOL).await;
        assert_eq!(guest.receive().await, FromService::Welcome);
        let ids = allowed.read().unwrap().clone();
        assert!(ids.contains(&host.endpoint.id()) && ids.contains(&guest.endpoint.id()), "ретранслятор пустит вошедших");

        host.send(ToService::CreateRoom { difficulty: 1 }).await;
        let FromService::RoomJoined { code, player: 0, .. } = host.receive().await else { panic!("комната") };
        guest.send(ToService::JoinRoom { code: code.to_lowercase() }).await;
        let FromService::RoomJoined { player: 1, host: 0, host_addr, .. } = guest.receive().await else { panic!("вход") };
        assert_eq!(host_addr, host.endpoint.id().as_bytes().to_vec(), "клиент узнаёт адрес хоста");

        // Хост жив, пока шлёт Alive.
        for _ in 0..6 {
            let alive = postcard::to_stdvec(&ServiceDatagram::Alive { epoch: 1 }).unwrap();
            host.connection.send_datagram(alive.into()).unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        // Замолчал — через 2 с хост гость, эпоха 2.
        let changed = guest.receive().await;
        assert!(matches!(changed, FromService::HostChanged { epoch: 2, player: 1, .. }), "{changed:?}");
        let changed = host.receive().await;
        assert!(matches!(changed, FromService::HostChanged { epoch: 2, player: 1, .. }), "{changed:?}");

        guest.send(ToService::JoinRoom { code: "ZZZZ".into() }).await;
        assert_eq!(guest.receive().await, FromService::RoomError(RoomError::NotFound));
    }

    #[tokio::test]
    async fn чужой_токен_и_версия_отклоняются() {
        let (service, allowed) = service().await;
        let mut forged = Player::connect(&service, "forged", PROTOCOL).await;
        assert_eq!(forged.receive().await, FromService::Refused(ServiceError::SignInRequired));
        let mut old = Player::connect(&service, "test:old", PROTOCOL + 1).await;
        assert_eq!(old.receive().await, FromService::Refused(ServiceError::WrongVersion));
        assert!(allowed.read().unwrap().is_empty(), "ретранслятор не пускает невошедших");
    }

    #[tokio::test]
    async fn второе_устройство_того_же_аккаунта_вытесняет_первое() {
        let (service, _) = service().await;
        let mut first = Player::connect(&service, "test:same", PROTOCOL).await;
        assert_eq!(first.receive().await, FromService::Welcome);
        let mut second = Player::connect(&service, "test:same", PROTOCOL).await;
        assert_eq!(second.receive().await, FromService::Welcome);
        assert_eq!(first.receive().await, FromService::Refused(ServiceError::Replaced));
    }
}
