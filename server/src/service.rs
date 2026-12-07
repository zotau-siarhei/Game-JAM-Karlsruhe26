//! Служба комнат по сети: узел iroh с постоянным ключом (ALPN `space-guard/rooms/1`). Каждый игрок
//! держит одно соединение: надёжный поток с кадрами [`ToService`]/[`FromService`] и датаграммы
//! `Alive` от хоста. Первый кадр — `Hello` с `id_token`: его проверяет [`Verify`], игрок дальше
//! известен по `sub`. Всю логику ведёт один «актёр» с [`Rooms`]; соединения шлют ему события.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::sync::atomic::{AtomicUsize, Ordering};

use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, VarInt, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tracing::{info, warn};

use crate::google_id::{IdError, Verify};
use crate::protocol::{
    DeviceClass, FromService, MAX_FRAME, PROTOCOL, ROOMS_ALPN, ServiceDatagram, ServiceError, ToService, decode,
    encode_frame,
};
use crate::relay::Allowed;
use crate::rooms::{MAX_ADDR, Out, Rooms, SessionId};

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

/// Соединений всего не больше: дальше новые сразу получают отказ QUIC.
const MAX_CONNECTIONS: usize = 1000;
/// Соединений до входа (`Hello` и проверка `id_token`) одновременно не больше.
const MAX_PENDING: usize = 64;
/// Кадр `Hello`: `id_token` Google (1–2 КБ) и адрес узла ([`MAX_ADDR`]).
const MAX_HELLO: usize = 32 * 1024;
/// Очередь событий актёру: полна — читатели соединений ждут (QUIC придерживает отправителя).
const EVENT_QUEUE: usize = 1024;
/// Ответов в очереди одного соединения не больше — и по числу, и по байтам: клиент, который не читает
/// ответы, закрывается, а не копит их в памяти службы.
const OUTBOX: usize = 64;
const OUTBOX_BYTES: usize = 4 * MAX_FRAME;
/// Запись одного ответа не дольше.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Кадров от игрока за [`RATE_WINDOW`] не больше (честная игра шлёт единицы), байт — не больше
/// [`RATE_BYTES`] (контрольная точка при смене хоста — до 1 МиБ).
const RATE_WINDOW: Duration = Duration::from_secs(10);
const RATE_FRAMES: u32 = 100;
const RATE_BYTES: usize = 4 * MAX_FRAME;
/// `Alive` одного соединения передаётся актёру не чаще (игра шлёт раз в 0,5 с); при полной очереди ждёт,
/// а не теряется — иначе под нагрузкой служба сменила бы живого хоста.
const ALIVE_GAP: Duration = Duration::from_millis(100);

/// Что актёр велит соединению: готовый кадр или закрытие с причиной.
enum Directive {
    Send(Vec<u8>),
    Close(ServiceError),
}

/// Очередь ответов соединения у актёра.
struct Outbox {
    directives: mpsc::Sender<Directive>,
    /// Байт в очереди: писатель вычитает записанное.
    queued: Arc<AtomicUsize>,
    connection: Connection,
}

impl Outbox {
    /// Кадр в очередь; очередь полна — клиент не читает ответы, соединение закрывается.
    fn send(&self, packet: &FromService) {
        let Ok(frame) = encode_frame(packet) else { return };
        if frame.len() > MAX_FRAME + 4 {
            warn!("ответ {} байт больше предела кадра — не отправлен", frame.len());
            return;
        }
        let queued = self.queued.fetch_add(frame.len(), Ordering::Relaxed) + frame.len();
        if queued > OUTBOX_BYTES || self.directives.try_send(Directive::Send(frame)).is_err() {
            self.connection.close(2u32.into(), b"too slow");
        }
    }

    /// Причина и закрытие; если писатель занят медленным клиентом, соединение закрывается через 3 с само.
    fn close(&self, reason: ServiceError) {
        let _ = self.directives.try_send(Directive::Close(reason));
        let connection = self.connection.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            connection.close(1u32.into(), b"closed");
        });
    }
}

/// Событие соединения для актёра.
enum Event {
    Connected {
        endpoint: EndpointId,
        sub: String,
        device: DeviceClass,
        addr: Vec<u8>,
        outbox: Outbox,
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
        // Игрок открывает один двунаправленный поток; лишние потоки и их буферы не нужны.
        .max_concurrent_bidi_streams(VarInt::from_u32(1))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        // Буферы на соединение: кадр до 1 МиБ проходит частями, память на игрока ограничена.
        .stream_receive_window(VarInt::from_u32(256 * 1024))
        .receive_window(VarInt::from_u32(512 * 1024))
        .send_window(2 * 1024 * 1024)
        .datagram_receive_buffer_size(Some(16 * 1024))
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

    let (events, inbox) = mpsc::channel(EVENT_QUEUE);
    tokio::spawn(run_actor(inbox, config.allowed, config.relay_bytes));
    let verifier = config.verifier;
    let accepting = endpoint.clone();
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let pending = Arc::new(Semaphore::new(MAX_PENDING));
    tokio::spawn(async move {
        let mut refused = 0u64;
        while let Some(incoming) = accepting.accept().await {
            // Сначала места: без них соединение отклоняется сразу, ещё до рукопожатия QUIC.
            let (Ok(slot), Ok(entry)) = (connections.clone().try_acquire_owned(), pending.clone().try_acquire_owned()) else {
                incoming.refuse();
                refused += 1;
                if refused.is_power_of_two() {
                    warn!("служба занята: соединений отклонено {refused}");
                }
                continue;
            };
            let events = events.clone();
            let verifier = verifier.clone();
            tokio::spawn(async move {
                let _slot = slot;
                match tokio::time::timeout(HELLO_TIMEOUT, incoming).await {
                    Ok(Ok(connection)) => serve(connection, events, verifier, entry).await,
                    Ok(Err(error)) => warn!("соединение не установлено: {error}"),
                    Err(_) => {}
                }
            });
        }
    });
    Ok(endpoint)
}

/// Читает кадр не больше `limit`: длина `u32` LE и тело. Возвращает пакет и длину тела.
async fn read_frame(recv: &mut RecvStream, limit: usize) -> Result<(ToService, usize), String> {
    let mut length = [0u8; 4];
    recv.read_exact(&mut length).await.map_err(|error| error.to_string())?;
    let length = u32::from_le_bytes(length) as usize;
    if length > limit {
        return Err(format!("кадр {length} байт больше предела"));
    }
    let mut body = vec![0u8; length];
    recv.read_exact(&mut body).await.map_err(|error| error.to_string())?;
    let packet = decode(&body).map_err(|error| error.to_string())?;
    Ok((packet, length))
}

async fn write_frame(send: &mut SendStream, packet: &FromService) -> Result<(), String> {
    let frame = encode_frame(packet).map_err(|error| error.to_string())?;
    send.write_all(&frame).await.map_err(|error| error.to_string())
}

/// Адрес узла годится: разбирается, не длиннее [`MAX_ADDR`] и принадлежит этому соединению —
/// иначе игрок мог бы отдать другим чужой узел вместо себя.
fn own_addr(addr: &[u8], endpoint: EndpointId) -> bool {
    addr.len() <= MAX_ADDR && postcard::from_bytes::<EndpointAddr>(addr).is_ok_and(|parsed| parsed.id == endpoint)
}

/// Счёт кадров игрока за окно [`RATE_WINDOW`].
struct Rate {
    since: Instant,
    frames: u32,
    bytes: usize,
}

impl Rate {
    fn new() -> Self {
        Self { since: Instant::now(), frames: 0, bytes: 0 }
    }

    /// `false` — игрок шлёт больше, чем бывает в игре.
    fn allow(&mut self, bytes: usize) -> bool {
        if self.since.elapsed() >= RATE_WINDOW {
            *self = Self::new();
        }
        self.frames += 1;
        self.bytes += bytes;
        self.frames <= RATE_FRAMES && self.bytes <= RATE_BYTES
    }
}

/// Отказ: причина (не дольше 2 с — клиент мог не читать), затем закрытие.
async fn refuse(connection: &Connection, send: &mut SendStream, reason: ServiceError) {
    let _ = tokio::time::timeout(Duration::from_secs(2), write_frame(send, &FromService::Refused(reason))).await;
    let _ = send.finish();
    // Дать кадру уйти до закрытия соединения.
    let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
    connection.close(1u32.into(), b"refused");
}

/// Вход: поток, `Hello` и проверка `id_token` — всё вместе не дольше [`HELLO_TIMEOUT`].
/// `Ok` — `sub` и пакет `Hello`; `Err` — причина отказа (`None` — молча закрыть).
async fn sign_in(
    connection: &Connection,
    verifier: Arc<dyn Verify>,
    entry: OwnedSemaphorePermit,
) -> Result<(SendStream, RecvStream, String, DeviceClass, Vec<u8>), (Option<SendStream>, ServiceError)> {
    let endpoint = connection.remote_id();
    let (send, mut recv) = connection.accept_bi().await.map_err(|_| (None, ServiceError::BadRequest))?;
    let hello = read_frame(&mut recv, MAX_HELLO).await;
    let Ok((ToService::Hello { protocol, id_token, device_class, addr }, _)) = hello else {
        return Err((Some(send), ServiceError::BadRequest));
    };
    if protocol != PROTOCOL {
        return Err((Some(send), ServiceError::WrongVersion));
    }
    if !own_addr(&addr, endpoint) {
        return Err((Some(send), ServiceError::BadRequest));
    }
    // Проверка блокирует поток (ключи Google по HTTPS); одновременно их не больше [`MAX_PENDING`]: место входа
    // держит сама проверка и освобождает, только когда она закончилась, даже если вход уже вышел по таймауту.
    let verified = tokio::task::spawn_blocking(move || {
        let _entry = entry;
        verifier.verify(&id_token)
    })
    .await;
    match verified {
        Ok(Ok(sub)) => Ok((send, recv, sub, device_class, addr)),
        Ok(Err(IdError::KeysUnavailable(error))) => {
            warn!("ключи Google недоступны: {error}");
            Err((Some(send), ServiceError::ServerBusy))
        }
        Ok(Err(_)) => Err((Some(send), ServiceError::SignInRequired)),
        Err(_) => Err((Some(send), ServiceError::ServerBusy)),
    }
}

/// Одно соединение игрока: `Hello`, проверка входа, затем пакеты в обе стороны.
async fn serve(connection: Connection, events: mpsc::Sender<Event>, verifier: Arc<dyn Verify>, entry: OwnedSemaphorePermit) {
    let endpoint = connection.remote_id();
    let signed = match tokio::time::timeout(HELLO_TIMEOUT, sign_in(&connection, verifier, entry)).await {
        Ok(result) => result,
        Err(_) => Err((None, ServiceError::BadRequest)),
    };
    let (mut send, mut recv, sub, device, addr) = match signed {
        Ok(signed) => signed,
        Err((Some(mut send), reason)) => {
            refuse(&connection, &mut send, reason).await;
            return;
        }
        Err((None, _)) => {
            connection.close(1u32.into(), b"no hello");
            return;
        }
    };
    let (directives_tx, mut directives) = mpsc::channel(OUTBOX);
    let queued = Arc::new(AtomicUsize::new(0));
    let outbox = Outbox { directives: directives_tx, queued: queued.clone(), connection: connection.clone() };
    let (reply, session) = oneshot::channel();
    let connected = Event::Connected { endpoint, sub, device, addr, outbox, reply };
    if events.send(connected).await.is_err() {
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
            let mut rate = Rate::new();
            loop {
                let packet = match read_frame(&mut recv, MAX_FRAME).await {
                    Ok((packet, length)) if rate.allow(length) => packet,
                    Ok(_) => {
                        warn!("игрок шлёт больше предела — соединение закрыто");
                        connection.close(3u32.into(), b"too many requests");
                        break;
                    }
                    Err(_) => {
                        connection.close(0u32.into(), b"stream ended");
                        break;
                    }
                };
                if let ToService::UpdateAddr { addr } = &packet
                    && !own_addr(addr, endpoint)
                {
                    connection.close(1u32.into(), b"bad address");
                    break;
                }
                if events.send(Event::Packet(session, packet)).await.is_err() {
                    break;
                }
            }
        })
    };
    let datagrams = {
        let events = events.clone();
        let connection = connection.clone();
        tokio::spawn(async move {
            let mut last = None::<Instant>;
            while let Ok(datagram) = connection.read_datagram().await {
                if last.is_some_and(|at| at.elapsed() < ALIVE_GAP) {
                    continue;
                }
                if let Ok(ServiceDatagram::Alive { epoch }) = postcard::from_bytes(&datagram) {
                    last = Some(Instant::now());
                    if events.send(Event::Alive(session, epoch)).await.is_err() {
                        break;
                    }
                }
            }
        })
    };
    let writer = {
        let connection = connection.clone();
        tokio::spawn(async move {
            while let Some(directive) = directives.recv().await {
                match directive {
                    Directive::Send(frame) => {
                        let written = tokio::time::timeout(WRITE_TIMEOUT, send.write_all(&frame)).await;
                        queued.fetch_sub(frame.len(), Ordering::Relaxed);
                        if !matches!(written, Ok(Ok(()))) {
                            connection.close(2u32.into(), b"write failed");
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
    let _ = events.send(Event::Disconnected(session)).await;
}

/// Актёр: владеет комнатами, раздаёт ответы, обновляет допуск ретранслятора, пишет нагрузку.
async fn run_actor(mut inbox: mpsc::Receiver<Event>, allowed: Allowed, relay_bytes: Option<Box<dyn Fn() -> u64 + Send>>) {
    let mut rooms = Rooms::new(rand::random::<u64>);
    let mut outboxes: HashMap<SessionId, Outbox> = HashMap::new();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut load_log = tokio::time::interval(LOAD_LOG);
    load_log.tick().await;
    let mut host_changes = 0u64;
    let mut relay_total = relay_bytes.as_ref().map_or(0, |bytes| bytes());

    loop {
        let out = tokio::select! {
            // Таймер первым: под потоком событий проверки хостов и мест не откладываются. Но уже пришедшее
            // разбирается до суда: после остановки процесса `Alive` в очереди раньше, чем суд о потере хоста.
            biased;
            _ = tick.tick() => {
                for _ in 0..EVENT_QUEUE {
                    let Ok(event) = inbox.try_recv() else { break };
                    let out = handle_event(&mut rooms, &mut outboxes, event);
                    deliver(&outboxes, out);
                }
                rooms.tick(Instant::now())
            }
            event = inbox.recv() => {
                let Some(event) = event else { break };
                handle_event(&mut rooms, &mut outboxes, event)
            }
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
        deliver(&outboxes, out);
        // Допуск ретранслятора переписывается, только если состав узлов изменился.
        let now_allowed = rooms.relay_allowed();
        if allowed.read().is_ok_and(|set| *set != now_allowed)
            && let Ok(mut set) = allowed.write()
        {
            *set = now_allowed;
        }
    }
}

/// Ответы — в очереди соединений.
fn deliver(outboxes: &HashMap<SessionId, Outbox>, out: Vec<Out>) {
    for out in out {
        match out {
            Out::Send(session, packet) => {
                if let Some(outbox) = outboxes.get(&session) {
                    outbox.send(&packet);
                }
            }
            Out::Close(session, reason) => {
                if let Some(outbox) = outboxes.get(&session) {
                    outbox.close(reason);
                }
            }
        }
    }
}

/// Событие соединения → действия комнат.
fn handle_event(rooms: &mut Rooms, outboxes: &mut HashMap<SessionId, Outbox>, event: Event) -> Vec<Out> {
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
            Vec::new()
        }
        Event::Disconnected(session) => {
            rooms.disconnect(session, now);
            outboxes.remove(&session);
            Vec::new()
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
                addr: postcard::to_stdvec(&endpoint.addr()).unwrap(),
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
        let host_addr: EndpointAddr = postcard::from_bytes(&host_addr).unwrap();
        assert_eq!(host_addr.id, host.endpoint.id(), "клиент узнаёт адрес хоста");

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
    async fn чужой_адрес_и_огромный_hello_отклоняются() {
        let (service, allowed) = service().await;
        // Адрес другого узла вместо своего.
        let other = SecretKey::generate().public();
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
            protocol: PROTOCOL,
            id_token: "test:spoof".into(),
            device_class: DeviceClass::Computer,
            addr: postcard::to_stdvec(&EndpointAddr::new(other)).unwrap(),
        };
        send.write_all(&encode_frame(&hello).unwrap()).await.unwrap();
        let mut spoof = Player { endpoint, connection, send, recv };
        assert_eq!(spoof.receive().await, FromService::Refused(ServiceError::BadRequest));
        // Кадр `Hello` больше предела: отказ, без чтения тела.
        let mut big = Player::connect(&service, &format!("test:{}", "x".repeat(MAX_HELLO)), PROTOCOL).await;
        assert_eq!(big.receive().await, FromService::Refused(ServiceError::BadRequest));
        assert!(!allowed.read().unwrap().contains(&other), "чужой узел не попал в допуск");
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
