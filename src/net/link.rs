//! Транспорт сетевой игры: свой поток с рантаймом tokio и узлом iroh, ресурс [`NetLink`] для Bevy.
//!
//! В соединении три канала ([`Channel`]): потоки QUIC «Управление» и «События» (надёжные,
//! упорядоченные, независимые друг от друга) и датаграммы. Каждый пакет — заголовок
//! `{ kind, epoch, seq }` ([`Header`]) и тело в `postcard`. Пакеты старой эпохи отбрасываются здесь
//! же; `seq` у датаграмм получатель сверяет сам ([`Latest`]): снимкам переставленные ещё годятся.
//!
//! Узел без сторонних служб: без обнаружения n0 и без публичных ретрансляторов. Прямое подключение
//! (`--host`, `--join`) — [`Relay::Disabled`]; режим комнаты (`room-server`) включит свой
//! ретранслятор с корнем сертификатов игры — [`Relay::Custom`], остальное то же.
//!
//! Поток Bevy только кладёт команды в канал и забирает события ([`NetLink::poll`]) — сеть кадр
//! не держит. Каналы — `tokio::sync::mpsc`: отправка и `try_recv` у них синхронные.
//!
//! В режиме комнаты тот же узел держит и соединение со службой комнат (ALPN `space-guard/rooms/1`):
//! [`NetLink::connect_service`], [`NetLink::send_service`], события — [`NetLink::poll_service`].
//! Ретранслятор пускает только узлы, вошедшие в службу, поэтому соединение со службой и забег идут
//! с одного ключа. Свой ретранслятор узел получает после `Welcome` ([`NetLink::add_relay`]): иначе
//! первая попытка к ретранслятору получила бы отказ и следующая ждала бы до 16 с. Пока узел хост,
//! сетевой поток сам шлёт службе `Alive` раз в 0,5 с ([`NetLink::set_alive`]) и `UpdateAddr`, когда
//! адрес узла меняется. Путь каждого соединения (ретранслятор или прямой) и RTT — в лог раз в 10 с.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bevy::log::warn;
use bevy::prelude::Resource;
use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets};
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, SecretKey, Watcher};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::protocol::play::{Channel, Header, Kind, MAX_DATAGRAM, MAX_FRAME, PLAY_ALPN, Packet, decode_body, stream_frame};
use super::protocol::{
    DeviceClass, FromService, PROTOCOL, ROOMS_ALPN, ServiceDatagram, ServiceError, ToService, encode_frame,
};
use super::sim::{NetSim, SimRng};

/// Keep-alive: NAT держит запись UDP 30–120 с.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// Без пакетов дольше — соединение закрыто. Обрыв для игры (1,5 с) считает уровень выше.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Соединение и открытие потоков.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Ответ службы на `Hello`: она проверяет `id_token` (ключи Google могут скачиваться).
const WELCOME_TIMEOUT: Duration = Duration::from_secs(10);
/// Keep-alive соединения со службой: NAT держит запись UDP 30–120 с.
const SERVICE_KEEP_ALIVE: Duration = Duration::from_secs(10);
/// `Alive` хоста службе.
const ALIVE_EVERY: Duration = Duration::from_millis(500);
/// Путь соединений и RTT — в лог.
const PATH_LOG_EVERY: Duration = Duration::from_secs(10);
/// Пакетов, ждущих игру (`NetLink::poll`), не больше этого веса (байты тела и 64 на пакет): пока игра
/// стоит (перестройка мира) или не успевает, датаграммы сверх него отбрасываются, а потоки ждут —
/// собеседник упирается в окно QUIC.
const QUEUE_WEIGHT: usize = 4 << 20;
/// Кадров потока, прочитанных и ждущих выдачи игре (имитация задержки), не больше.
const STREAM_BACKLOG: usize = 8;
/// Входящих соединений, ещё открывающих потоки, не больше: лишние отклоняются сразу.
const MAX_ACCEPTING: usize = 8;
/// Открытых игровых соединений не больше: игроков четверо, остальное — возвраты и смены хоста.
const MAX_PEERS: usize = 16;
/// Отключение ждёт дописанное не дольше, потом соединение закрывается без него.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Номер собеседника в этом `NetLink` (не номер игрока): с 1, не повторяется.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeerId(pub u32);

/// Ретранслятор узла.
pub enum Relay {
    /// Только прямые адреса: прямое подключение для разработки.
    Disabled,
    /// Свои ретрансляторы (`room-server`) и корень, которым подписан их сертификат на IP.
    Custom { map: RelayMap, roots: CaTlsConfig },
}

/// Как поднять узел.
pub struct LinkConfig {
    /// Адрес сокета IPv4/IPv6; `None` — все интерфейсы, порт любой.
    pub bind: Option<SocketAddr>,
    /// Ключ узла; `None` — свежий случайный.
    pub secret_key: Option<SecretKey>,
    /// Принимать входящие соединения (хост).
    pub accept: bool,
    pub relay: Relay,
    /// Имитация плохой сети; меняется и на ходу ([`NetLink::set_sim`]).
    pub sim: NetSim,
}

impl Default for LinkConfig {
    fn default() -> Self {
        Self { bind: None, secret_key: None, accept: false, relay: Relay::Disabled, sim: NetSim::OFF }
    }
}

/// Пришедший пакет. Тело разбирает [`Received::decode`].
#[derive(Debug, Clone)]
pub struct Received {
    pub peer: PeerId,
    pub channel: Channel,
    pub header: Header,
    pub body: Vec<u8>,
}

impl Received {
    /// Тело вида `T`; `None` — другой вид или не разобрано.
    pub fn decode<T: Packet>(&self) -> Option<T> {
        decode_body(&self.header, &self.body)
    }
}

/// Что случилось в сети.
#[derive(Debug, Clone)]
pub enum LinkEvent {
    /// Узел поднят или его адрес изменился (нашлись прямые адреса, сменилась сеть).
    Addr(EndpointAddr),
    /// Узел не поднят: сети нет.
    Failed(String),
    /// Исходящее соединение не удалось.
    ConnectFailed { addr: EndpointAddr, reason: String },
    /// Соединение открыто, потоки готовы. `outgoing` — его открыли мы (`connect`).
    Connected { peer: PeerId, remote: EndpointId, outgoing: bool },
    Packet(Received),
    /// Соединение закрыто (собеседником, нами или по таймауту).
    Disconnected { peer: PeerId, reason: String },
}

/// Что случилось с соединением со службой комнат.
#[derive(Debug, Clone, PartialEq)]
pub enum ServiceEvent {
    /// Служба приняла `Hello`: вход проверен.
    Welcome,
    /// Пакет службы после `Welcome`.
    Frame(FromService),
    /// Служба отказала до `Welcome` (другая версия, вход не принят, занята).
    Refused(ServiceError),
    /// Службы не достучаться: нет ответа за 5 с или соединение не открылось.
    Unreachable(String),
    /// Соединение со службой закрыто после `Welcome`.
    Closed(String),
}

enum Command {
    Connect(EndpointAddr),
    ConnectService { addr: EndpointAddr, id_token: String, device_class: DeviceClass },
    SendService(ToService),
    /// Эпоха хоста для `Alive`; `None` — не хост.
    Alive(Option<u16>),
    AddRelay(RelayConfig),
    /// Эпоха — на момент вызова `send`, а не обработки команды.
    Send { peer: PeerId, channel: Channel, kind: u8, epoch: u16, body: Vec<u8> },
    Disconnect { peer: PeerId, reason: String },
    /// Закрыть соединение со службой: игра восстановит его сама (`Reconnect`).
    CloseService,
    /// Закрыть узел: дописать службе последние пакеты (`Leave`), закрыть соединения.
    Shutdown,
}

/// Общее для задач сетевого потока.
struct Shared {
    epoch: AtomicU16,
    sim: Mutex<(NetSim, SimRng)>,
    /// Вес пакетов в очереди к игре ([`QUEUE_WEIGHT`]).
    queued: AtomicUsize,
}

/// Вес пакета в очереди к игре.
fn weight(packet: &Received) -> usize {
    packet.body.len() + 64
}

impl Shared {
    /// Датаграмма встаёт в очередь к игре, если там есть место; иначе — отброшена.
    fn admit(&self, packet: &Received) -> bool {
        let weight = weight(packet);
        if self.queued.load(Ordering::Relaxed) + weight > QUEUE_WEIGHT {
            return false;
        }
        self.queued.fetch_add(weight, Ordering::Relaxed);
        true
    }

    /// Пакет потока ждёт места в очереди к игре: чтение потока при этом стоит.
    async fn wait_room(&self, packet: &Received, events: &mpsc::UnboundedSender<LinkEvent>) {
        let weight = weight(packet);
        while self.queued.load(Ordering::Relaxed) + weight > QUEUE_WEIGHT && !events.is_closed() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.queued.fetch_add(weight, Ordering::Relaxed);
    }

    fn datagram_delay(&self) -> Option<Duration> {
        let mut sim = self.sim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (settings, rng) = &mut *sim;
        settings.datagram(rng)
    }

    fn stream_delay(&self) -> Option<Duration> {
        let mut sim = self.sim.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (settings, rng) = &mut *sim;
        settings.stream(rng)
    }

    /// Пакет не старше текущей эпохи.
    fn current(&self, header: &Header) -> bool {
        header.epoch >= self.epoch.load(Ordering::Relaxed)
    }
}

/// Сетевой узел игры. Пока ресурс жив, живут поток и соединения; удаление закрывает всё.
#[derive(Resource)]
pub struct NetLink {
    commands: mpsc::UnboundedSender<Command>,
    events: Mutex<mpsc::UnboundedReceiver<LinkEvent>>,
    service_events: Mutex<mpsc::UnboundedReceiver<ServiceEvent>>,
    shared: Arc<Shared>,
    /// Сетевой поток закончил работу: узел закрыт, соединения закрыты.
    done: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl NetLink {
    /// Поднимает сетевой поток. Адрес узла придёт событием [`LinkEvent::Addr`], ошибка — [`LinkEvent::Failed`].
    pub fn start(config: LinkConfig) -> Result<NetLink, String> {
        let (commands, inbox) = mpsc::unbounded_channel();
        let (events, outbox) = mpsc::unbounded_channel();
        let (service_events, service_outbox) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            epoch: AtomicU16::new(0),
            sim: Mutex::new((config.sim, SimRng::from_clock())),
            queued: AtomicUsize::new(0),
        });
        let thread_shared = shared.clone();
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("net-link".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime.block_on(run(config, inbox, events, service_events, thread_shared)),
                    Err(error) => {
                        let _ = events.send(LinkEvent::Failed(format!("рантайм сети: {error}")));
                    }
                }
                let _ = done_tx.send(());
            })
            .map_err(|error| format!("поток сети: {error}"))?;
        Ok(NetLink {
            commands,
            events: Mutex::new(outbox),
            service_events: Mutex::new(service_outbox),
            shared,
            done: Mutex::new(done),
        })
    }

    /// Соединиться со службой комнат с этого узла: `Hello` со свежим `id_token` и адресом узла.
    /// Ответ — [`ServiceEvent::Welcome`], отказ или «недоступна».
    pub fn connect_service(&self, addr: EndpointAddr, id_token: String, device_class: DeviceClass) {
        let _ = self.commands.send(Command::ConnectService { addr, id_token, device_class });
    }

    /// Пакет службе комнат; без соединения с ней не уходит.
    pub fn send_service(&self, packet: ToService) {
        let _ = self.commands.send(Command::SendService(packet));
    }

    /// Хост комнаты с эпохой `epoch`: сетевой поток шлёт службе `Alive` раз в 0,5 с. `None` — не хост.
    pub fn set_alive(&self, epoch: Option<u16>) {
        let _ = self.commands.send(Command::Alive(epoch));
    }

    /// Свой ретранслятор: соединения идут через него сразу, а прямой путь подхватывается в фоне.
    pub fn add_relay(&self, relay: RelayConfig) {
        let _ = self.commands.send(Command::AddRelay(relay));
    }

    /// Закрыть соединение со службой (проверка обрыва сети); новое — снова `connect_service`.
    pub fn close_service(&self) {
        let _ = self.commands.send(Command::CloseService);
    }

    /// Закрыть узел сейчас и дождаться, пока сетевой поток допишет службе последние пакеты и
    /// закроет соединения, но не дольше `wait`: окно игры закрывается, процесс сейчас кончится.
    pub fn close_blocking(&self, wait: Duration) {
        let _ = self.commands.send(Command::Shutdown);
        if let Ok(done) = self.done.lock() {
            let _ = done.recv_timeout(wait);
        }
    }

    /// Следующее событие службы комнат или `None`.
    pub fn poll_service(&self) -> Option<ServiceEvent> {
        self.service_events.lock().ok()?.try_recv().ok()
    }

    /// Соединиться с узлом.
    pub fn connect(&self, addr: EndpointAddr) {
        let _ = self.commands.send(Command::Connect(addr));
    }

    /// Пакет собеседнику: канал — по виду пакета.
    pub fn send<T: Packet>(&self, peer: PeerId, packet: &T) {
        match postcard::to_stdvec(packet) {
            Ok(body) => self.send_raw(peer, T::KIND.channel(), T::KIND as u8, body),
            Err(error) => warn!("Сеть: пакет {:?} не собран: {error}", T::KIND),
        }
    }

    /// Готовое тело с заданным видом в заданный канал. Заголовок (эпоха, `seq`) ставит транспорт.
    pub fn send_raw(&self, peer: PeerId, channel: Channel, kind: u8, body: Vec<u8>) {
        let epoch = self.epoch();
        let _ = self.commands.send(Command::Send { peer, channel, kind, epoch, body });
    }

    /// Закрыть соединение после уже отправленных пакетов «Управления» (последний — причина отказа).
    pub fn disconnect(&self, peer: PeerId, reason: &str) {
        let _ = self.commands.send(Command::Disconnect { peer, reason: reason.into() });
    }

    /// Следующее событие сети или `None`.
    pub fn poll(&self) -> Option<LinkEvent> {
        let event = self.events.lock().ok()?.try_recv().ok()?;
        if let LinkEvent::Packet(packet) = &event {
            // Убавляет только этот поток (прибавляет сетевой): ниже нуля не уйдёт.
            let queued = &self.shared.queued;
            queued.fetch_sub(weight(packet).min(queued.load(Ordering::Relaxed)), Ordering::Relaxed);
        }
        Some(event)
    }

    /// Эпоха исходящих пакетов; входящие старше неё отбрасываются.
    pub fn set_epoch(&self, epoch: u16) {
        self.shared.epoch.store(epoch, Ordering::Relaxed);
    }

    pub fn epoch(&self) -> u16 {
        self.shared.epoch.load(Ordering::Relaxed)
    }

    /// Другая имитация сети с этого момента.
    pub fn set_sim(&self, sim: NetSim) {
        if let Ok(mut current) = self.shared.sim.lock() {
            current.0 = sim;
        }
    }
}

/// Фильтр «только новее последнего» по `seq` датаграмм одного вида от одного собеседника.
/// Счётчик отправителя растёт с 1 и за забег не переполняется (30 Гц × 4 года).
#[derive(Debug, Clone, Copy, Default)]
pub struct Latest {
    last: Option<u32>,
}

impl Latest {
    /// Принять `seq`: `false` — пакет не новее уже принятого.
    pub fn accept(&mut self, seq: u32) -> bool {
        if self.last.is_some_and(|last| seq <= last) {
            return false;
        }
        self.last = Some(seq);
        true
    }
}

/// Запись в поток: кадр к моменту `at` или закрытие соединения после всего записанного.
enum Write {
    Frame { at: Instant, frame: Vec<u8> },
    Close(String),
}

/// Открытое соединение в таблице сетевого потока.
struct Peer {
    connection: Connection,
    control: mpsc::UnboundedSender<Write>,
    events: mpsc::UnboundedSender<Write>,
    /// Следующий `seq` по каналам.
    seq: [u32; 3],
}

/// Соединение с открытыми потоками: «Управление» и «События».
struct Opened {
    connection: Connection,
    control: (SendStream, RecvStream),
    events: (SendStream, RecvStream),
    outgoing: bool,
}

/// Первый байт потока — какой это канал: порядок прихода потоков не важен.
const TAG_CONTROL: u8 = 0;
const TAG_EVENTS: u8 = 1;

async fn bind(config: &LinkConfig) -> Result<Endpoint, String> {
    // Собеседник открывает только два двунаправленных потока («Управление» и «События»).
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(KEEP_ALIVE)
        .max_idle_timeout(IDLE_TIMEOUT.try_into().ok())
        .max_concurrent_bidi_streams(2u32.into())
        .max_concurrent_uni_streams(0u32.into())
        .build();
    // `Minimal` — только криптография ring: без обнаружения n0 и без публичных ретрансляторов.
    let mut builder = Endpoint::builder(presets::Minimal).transport_config(transport);
    builder = match &config.relay {
        Relay::Disabled => builder.relay_mode(RelayMode::Disabled),
        Relay::Custom { map, roots } => builder.relay_mode(RelayMode::Custom(map.clone())).ca_tls_config(roots.clone()),
    };
    if let Some(key) = &config.secret_key {
        builder = builder.secret_key(key.clone());
    }
    if config.accept {
        builder = builder.alpns(vec![PLAY_ALPN.to_vec()]);
    }
    if let Some(addr) = config.bind {
        builder = builder
            .clear_ip_transports()
            .bind_addr(addr)
            .map_err(|error| format!("адрес {addr}: {error}"))?;
    }
    builder.bind().await.map_err(|error| error.to_string())
}

/// Соединение со службой комнат после `Welcome`.
struct Service {
    connection: Connection,
    writer: mpsc::UnboundedSender<ToService>,
    writer_task: tokio::task::JoinHandle<()>,
    /// Адрес узла, последним отправленный службе.
    sent_addr: Vec<u8>,
}

async fn run(
    config: LinkConfig,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<LinkEvent>,
    service_events: mpsc::UnboundedSender<ServiceEvent>,
    shared: Arc<Shared>,
) {
    let endpoint = match bind(&config).await {
        Ok(endpoint) => endpoint,
        Err(error) => {
            let _ = events.send(LinkEvent::Failed(error));
            return;
        }
    };
    // Адрес узла: сразу и при каждой смене — игре и службе комнат.
    let mut addr_watch = endpoint.watch_addr();
    let addr_events = events.clone();
    let (addr_tx, mut addr_rx) = mpsc::unbounded_channel::<EndpointAddr>();
    tokio::spawn(async move {
        loop {
            let addr = addr_watch.get();
            let _ = addr_tx.send(addr.clone());
            if addr_events.send(LinkEvent::Addr(addr)).is_err() || addr_watch.updated().await.is_err() {
                break;
            }
        }
    });
    // Свой ретранслятор: подключён ли узел или ретранслятор отказал (вход в службу не пройден).
    let mut relays = endpoint.home_relay_status();
    tokio::spawn(async move {
        let mut last = String::new();
        loop {
            let status: Vec<String> = relays
                .get()
                .iter()
                .map(|relay| match (relay.is_connected(), relay.auth_denied_reason()) {
                    (true, _) => format!("{} подключён", relay.url()),
                    (false, Some(reason)) => format!("{} отказ: {reason}", relay.url()),
                    (false, None) => format!("{} нет связи", relay.url()),
                })
                .collect();
            let line = status.join(", ");
            if !line.is_empty() && line != last {
                bevy::log::info!("Сеть: ретранслятор {line}");
                last = line;
            }
            if relays.updated().await.is_err() {
                break;
            }
        }
    });
    let (service_tx, mut service_rx) = mpsc::unbounded_channel::<(Connection, SendStream, RecvStream)>();
    let mut service: Option<Service> = None;
    let mut alive_epoch: Option<u16> = None;
    let mut alive = tokio::time::interval(ALIVE_EVERY);
    alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let (opened_tx, mut opened_rx) = mpsc::unbounded_channel::<Opened>();
    let (gone_tx, mut gone_rx) = mpsc::unbounded_channel::<PeerId>();
    if config.accept {
        let accepting = endpoint.clone();
        let opened_tx = opened_tx.clone();
        let opening = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            while let Some(incoming) = accepting.accept().await {
                if opening.load(Ordering::Relaxed) >= MAX_ACCEPTING {
                    incoming.refuse();
                    continue;
                }
                opening.fetch_add(1, Ordering::Relaxed);
                let opening = opening.clone();
                let opened_tx = opened_tx.clone();
                tokio::spawn(async move {
                    let result = tokio::time::timeout(CONNECT_TIMEOUT, accept_streams(incoming)).await;
                    opening.fetch_sub(1, Ordering::Relaxed);
                    match result {
                        Ok(Ok(opened)) => {
                            let _ = opened_tx.send(opened);
                        }
                        Ok(Err(error)) => warn!("Сеть: входящее соединение не открыто: {error}"),
                        Err(_) => warn!("Сеть: входящее соединение не открыло потоки за 5 с"),
                    }
                });
            }
        });
    }

    let mut peers: HashMap<PeerId, Peer> = HashMap::new();
    let mut next_peer = 1u32;
    let mut warned_size = false;
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::ConnectService { addr, id_token, device_class } => {
                        if let Some(old) = service.take() {
                            old.connection.close(0u32.into(), b"reconnect");
                        }
                        let endpoint = endpoint.clone();
                        let service_tx = service_tx.clone();
                        let service_events = service_events.clone();
                        tokio::spawn(async move {
                            match open_service(&endpoint, addr, id_token, device_class).await {
                                Ok(opened) => {
                                    let _ = service_tx.send(opened);
                                }
                                Err(event) => {
                                    let _ = service_events.send(event);
                                }
                            }
                        });
                    }
                    Command::SendService(packet) => {
                        if let Some(open) = &service {
                            let _ = open.writer.send(packet);
                        }
                    }
                    Command::Alive(epoch) => alive_epoch = epoch,
                    Command::AddRelay(relay) => {
                        let url = relay.url.clone();
                        endpoint.insert_relay(url, Arc::new(relay)).await;
                    }
                    Command::Connect(addr) => {
                        let endpoint = endpoint.clone();
                        let opened_tx = opened_tx.clone();
                        let events = events.clone();
                        tokio::spawn(async move {
                            let result = tokio::time::timeout(CONNECT_TIMEOUT, open_streams(&endpoint, addr.clone()))
                                .await
                                .unwrap_or_else(|_| Err("5 с без ответа".into()));
                            match result {
                                Ok(opened) => {
                                    let _ = opened_tx.send(opened);
                                }
                                Err(reason) => {
                                    let _ = events.send(LinkEvent::ConnectFailed { addr, reason });
                                }
                            }
                        });
                    }
                    Command::Send { peer, channel, kind, epoch, body } => {
                        let Some(open) = peers.get_mut(&peer) else { continue };
                        let seq = open.seq[channel.index()];
                        open.seq[channel.index()] = seq.wrapping_add(1);
                        let mut packet = Vec::with_capacity(Header::LEN + body.len());
                        Header { kind, epoch, seq }.write(&mut packet);
                        packet.extend_from_slice(&body);
                        match channel {
                            Channel::Datagram => {
                                if packet.len() > MAX_DATAGRAM && !warned_size {
                                    warned_size = true;
                                    warn!("Сеть: датаграмма {} байт больше {MAX_DATAGRAM}", packet.len());
                                }
                                send_datagram(&shared, open.connection.clone(), packet);
                            }
                            Channel::Control | Channel::Events => {
                                // Больше кадра собеседник не прочтёт и перестанет читать поток.
                                if packet.len() > MAX_FRAME {
                                    warn!("Сеть: пакет {} байт больше кадра потока — не отправлен", packet.len());
                                    continue;
                                }
                                let Some(delay) = shared.stream_delay() else { continue };
                                let writer = if channel == Channel::Control { &open.control } else { &open.events };
                                let _ = writer.send(Write::Frame { at: Instant::now() + delay, frame: stream_frame(&packet) });
                            }
                        }
                    }
                    Command::Disconnect { peer, reason } => {
                        if let Some(open) = peers.get(&peer) {
                            // Закрытие ждёт дописанное, но не дольше `CLOSE_WAIT`: собеседник мог перестать читать.
                            let connection = open.connection.clone();
                            let bytes = reason.clone().into_bytes();
                            tokio::spawn(async move {
                                tokio::time::sleep(CLOSE_WAIT).await;
                                connection.close(0u32.into(), &bytes);
                            });
                            let _ = open.control.send(Write::Close(reason));
                        }
                    }
                    Command::CloseService => {
                        if let Some(open) = service.take() {
                            open.connection.close(0u32.into(), b"closed");
                        }
                    }
                    Command::Shutdown => break,
                }
            }
            Some(opened) = opened_rx.recv() => {
                if peers.len() >= MAX_PEERS {
                    opened.connection.close(0u32.into(), b"busy");
                    continue;
                }
                let peer = PeerId(next_peer);
                next_peer += 1;
                let remote = opened.connection.remote_id();
                let outgoing = opened.outgoing;
                let _ = events.send(LinkEvent::Connected { peer, remote, outgoing });
                peers.insert(peer, start_peer(peer, opened, &events, &shared, gone_tx.clone()));
            }
            Some(peer) = gone_rx.recv() => {
                peers.remove(&peer);
            }
            Some((connection, send, recv)) = service_rx.recv() => {
                let sent_addr = postcard::to_stdvec(&endpoint.addr()).unwrap_or_default();
                service = Some(start_service(connection, send, recv, &service_events, sent_addr));
                let _ = service_events.send(ServiceEvent::Welcome);
            }
            Some(addr) = addr_rx.recv() => {
                if let Some(open) = service.as_mut()
                    && let Ok(bytes) = postcard::to_stdvec(&addr)
                    && bytes != open.sent_addr
                {
                    open.sent_addr = bytes.clone();
                    let _ = open.writer.send(ToService::UpdateAddr { addr: bytes });
                }
            }
            _ = alive.tick() => {
                if let (Some(epoch), Some(open)) = (alive_epoch, &service)
                    && open.connection.close_reason().is_none()
                    && let Ok(datagram) = postcard::to_stdvec(&ServiceDatagram::Alive { epoch })
                {
                    let _ = open.connection.send_datagram(datagram.into());
                }
            }
        }
    }
    // `NetLink` удалён: последние пакеты службе (`Leave`) дописываются, собеседники узнают о
    // закрытии сразу, а не по таймауту.
    if let Some(open) = service.take() {
        drop(open.writer);
        let _ = tokio::time::timeout(Duration::from_millis(500), open.writer_task).await;
        open.connection.close(0u32.into(), b"left");
    }
    endpoint.close().await;
}

/// Соединение со службой: поток кадров, `Hello` со свежим `id_token`, ответ `Welcome` или отказ.
async fn open_service(
    endpoint: &Endpoint,
    addr: EndpointAddr,
    id_token: String,
    device_class: DeviceClass,
) -> Result<(Connection, SendStream, RecvStream), ServiceEvent> {
    let unreachable = |error: String| ServiceEvent::Unreachable(error);
    let options = iroh::endpoint::ConnectOptions::new().with_transport_config(
        QuicTransportConfig::builder()
            .keep_alive_interval(SERVICE_KEEP_ALIVE)
            .max_idle_timeout(IDLE_TIMEOUT.try_into().ok())
            .build(),
    );
    let connection = tokio::time::timeout(CONNECT_TIMEOUT, async {
        endpoint.connect_with_opts(addr, ROOMS_ALPN, options).await.map_err(|error| error.to_string())?.await.map_err(|error| error.to_string())
    })
    .await
    .map_err(|_| unreachable("5 с без ответа".into()))?
    .map_err(unreachable)?;
    let (mut send, mut recv) = connection.open_bi().await.map_err(|error| unreachable(error.to_string()))?;
    let hello = ToService::Hello {
        protocol: PROTOCOL,
        id_token,
        device_class,
        addr: postcard::to_stdvec(&endpoint.addr()).unwrap_or_default(),
    };
    let frame = encode_frame(&hello).map_err(|error| unreachable(error.to_string()))?;
    send.write_all(&frame).await.map_err(|error| unreachable(error.to_string()))?;
    let reply = tokio::time::timeout(WELCOME_TIMEOUT, read_service_frame(&mut recv))
        .await
        .map_err(|_| unreachable("нет ответа на Hello".into()))?;
    match reply {
        Some(FromService::Welcome) => Ok((connection, send, recv)),
        Some(FromService::Refused(error)) => Err(ServiceEvent::Refused(error)),
        // Сам ответ в лог не идёт: в нём может быть ключ места в комнате.
        Some(_) => Err(unreachable("ответ на Hello — не Welcome".into())),
        None => Err(unreachable("ответ на Hello не разобран".into())),
    }
}

/// Кадр службы: длина `u32` LE и пакет. `None` — поток закрыт или кадр не разобран.
async fn read_service_frame(recv: &mut RecvStream) -> Option<FromService> {
    let bytes = read_frame(recv).await?;
    super::protocol::decode(&bytes).ok()
}

/// Писатель и читатель соединения со службой.
fn start_service(
    connection: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    service_events: &mpsc::UnboundedSender<ServiceEvent>,
    sent_addr: Vec<u8>,
) -> Service {
    let (writer, mut queue) = mpsc::unbounded_channel::<ToService>();
    let writer_task = tokio::spawn(async move {
        while let Some(packet) = queue.recv().await {
            let Ok(frame) = encode_frame(&packet) else { continue };
            if send.write_all(&frame).await.is_err() {
                return;
            }
        }
        // Очередь закрыта: `NetLink` удалён. Дописать и дождаться, пока служба прочтёт.
        let _ = send.finish();
        let _ = tokio::time::timeout(Duration::from_millis(400), send.stopped()).await;
    });
    let events = service_events.clone();
    let watched = connection.clone();
    tokio::spawn(async move {
        while let Some(packet) = read_service_frame(&mut recv).await {
            if events.send(ServiceEvent::Frame(packet)).is_err() {
                return;
            }
        }
        // Поток кончился или кадр не разобран: соединение больше не годится, игра узнает сразу.
        watched.close(0u32.into(), b"stream");
        let reason = watched.closed().await.to_string();
        let _ = events.send(ServiceEvent::Closed(reason));
    });
    Service { connection, writer, writer_task, sent_addr }
}

/// Исходящее соединение: два потока с метками.
async fn open_streams(endpoint: &Endpoint, addr: EndpointAddr) -> Result<Opened, String> {
    let connection = endpoint.connect(addr, PLAY_ALPN).await.map_err(|error| error.to_string())?;
    let mut control = connection.open_bi().await.map_err(|error| error.to_string())?;
    control.0.write_all(&[TAG_CONTROL]).await.map_err(|error| error.to_string())?;
    let mut events = connection.open_bi().await.map_err(|error| error.to_string())?;
    events.0.write_all(&[TAG_EVENTS]).await.map_err(|error| error.to_string())?;
    Ok(Opened { connection, control, events, outgoing: true })
}

/// Входящее соединение: два потока, канал — по метке.
async fn accept_streams(incoming: iroh::endpoint::Incoming) -> Result<Opened, String> {
    let connection = incoming.await.map_err(|error| error.to_string())?;
    let mut control = None;
    let mut events = None;
    for _ in 0..2 {
        let (send, mut recv) = connection.accept_bi().await.map_err(|error| error.to_string())?;
        let mut tag = [0u8; 1];
        recv.read_exact(&mut tag).await.map_err(|error| error.to_string())?;
        match tag[0] {
            TAG_CONTROL => control = Some((send, recv)),
            TAG_EVENTS => events = Some((send, recv)),
            other => return Err(format!("неизвестный поток {other}")),
        }
    }
    match (control, events) {
        (Some(control), Some(events)) => Ok(Opened { connection, control, events, outgoing: false }),
        _ => Err("нет потока «Управление» или «События»".into()),
    }
}

/// Задачи соединения: два писателя, три читателя и сторож закрытия.
fn start_peer(
    peer: PeerId,
    opened: Opened,
    events: &mpsc::UnboundedSender<LinkEvent>,
    shared: &Arc<Shared>,
    gone: mpsc::UnboundedSender<PeerId>,
) -> Peer {
    let Opened { connection, control: (control_send, control_recv), events: (events_send, events_recv), .. } = opened;
    let control = spawn_writer(control_send, connection.clone(), true);
    let events_writer = spawn_writer(events_send, connection.clone(), false);
    spawn_stream_reader(peer, Channel::Control, control_recv, connection.clone(), events.clone(), shared.clone());
    spawn_stream_reader(peer, Channel::Events, events_recv, connection.clone(), events.clone(), shared.clone());
    spawn_datagram_reader(peer, connection.clone(), events.clone(), shared.clone());
    let watched = connection.clone();
    let closed_events = events.clone();
    tokio::spawn(async move {
        let reason = watched.closed().await.to_string();
        let _ = gone.send(peer);
        let _ = closed_events.send(LinkEvent::Disconnected { peer, reason });
    });
    spawn_path_log(peer, connection.clone());
    Peer { connection, control, events: events_writer, seq: [1; 3] }
}

/// Путь соединения в лог: через 2 с после открытия, затем раз в 10 с и при смене пути.
fn spawn_path_log(peer: PeerId, connection: Connection) {
    tokio::spawn(async move {
        let mut last: Option<bool> = None;
        let mut since_log = Duration::MAX;
        let step = Duration::from_secs(2);
        loop {
            tokio::select! {
                _ = connection.closed() => break,
                _ = tokio::time::sleep(step) => {}
            }
            since_log = since_log.saturating_add(step);
            let paths = connection.paths();
            let Some(selected) = paths.iter().find(|path| path.is_selected()) else { continue };
            let relay = selected.is_relay();
            if last != Some(relay) || since_log >= PATH_LOG_EVERY {
                let kind = if relay { "ретранслятор" } else { "прямой" };
                let others = paths.len().saturating_sub(1);
                bevy::log::info!(
                    "Сеть: путь к собеседнику {}: {kind}, RTT {} мс (ещё путей: {others})",
                    peer.0,
                    selected.rtt().as_millis()
                );
                last = Some(relay);
                since_log = Duration::ZERO;
            }
        }
    });
}

/// Писатель потока: кадры по порядку, каждый не раньше своего `at` (имитация задержки) и не раньше
/// предыдущего. `Close` закрывает соединение, когда записанное дошло (до 1 с), — только у
/// «Управления» (`closes`). Запись, стоящая дольше [`IDLE_TIMEOUT`] (собеседник не читает), и ошибка
/// записи закрывают соединение: без надёжного потока забег не идёт.
fn spawn_writer(mut send: SendStream, connection: Connection, closes: bool) -> mpsc::UnboundedSender<Write> {
    let (writes, mut queue) = mpsc::unbounded_channel::<Write>();
    tokio::spawn(async move {
        while let Some(write) = queue.recv().await {
            match write {
                Write::Frame { at, frame } => {
                    tokio::time::sleep_until(at).await;
                    if !matches!(tokio::time::timeout(IDLE_TIMEOUT, send.write_all(&frame)).await, Ok(Ok(()))) {
                        connection.close(0u32.into(), b"stream");
                        break;
                    }
                }
                Write::Close(reason) => {
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
                    if closes {
                        connection.close(0u32.into(), reason.as_bytes());
                    }
                    break;
                }
            }
        }
    });
    writes
}

/// Кадр потока: длина `u32` LE и пакет. `None` — поток закрыт или кадр больше предела.
async fn read_frame(recv: &mut RecvStream) -> Option<Vec<u8>> {
    let mut length = [0u8; 4];
    recv.read_exact(&mut length).await.ok()?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME {
        warn!("Сеть: кадр {length} байт больше предела");
        return None;
    }
    let mut packet = vec![0u8; length];
    recv.read_exact(&mut packet).await.ok()?;
    Some(packet)
}

/// Пакет из байт, если он текущей эпохи и его вид ходит этим каналом.
fn received(peer: PeerId, channel: Channel, bytes: &[u8], shared: &Shared) -> Option<Received> {
    let (header, body) = Header::split(bytes)?;
    let fits = Kind::from_u8(header.kind).is_some_and(|kind| kind.channel() == channel);
    (fits && shared.current(&header)).then(|| Received { peer, channel, header, body: body.to_vec() })
}

/// Читатель потока. Пакеты читаются сразу, а отдаются игре по одному в порядке потока, каждый не
/// раньше своей задержки имитации: иначе в пачке задержки складывались бы. Прочитанное ждёт игру
/// не больше [`STREAM_BACKLOG`] кадров и [`QUEUE_WEIGHT`] в очереди, дальше чтение стоит. Поток
/// кончился или кадр больше предела — соединение закрывается: без него забег не идёт.
fn spawn_stream_reader(
    peer: PeerId,
    channel: Channel,
    mut recv: RecvStream,
    connection: Connection,
    events: mpsc::UnboundedSender<LinkEvent>,
    shared: Arc<Shared>,
) {
    let (delayed, mut queue) = mpsc::channel::<(Instant, Received)>(STREAM_BACKLOG);
    let deliver_events = events.clone();
    let deliver_shared = shared.clone();
    tokio::spawn(async move {
        while let Some((at, packet)) = queue.recv().await {
            tokio::time::sleep_until(at).await;
            deliver_shared.wait_room(&packet, &deliver_events).await;
            if deliver_events.send(LinkEvent::Packet(packet)).is_err() {
                break;
            }
        }
        // Прочитанное отдано игре (отказ хоста дойдёт раньше закрытия) — теперь закрыть.
        connection.close(0u32.into(), b"stream");
    });
    tokio::spawn(async move {
        while let Some(bytes) = read_frame(&mut recv).await {
            let Some(packet) = received(peer, channel, &bytes, &shared) else { continue };
            let Some(delay) = shared.stream_delay() else { continue };
            if delayed.send((Instant::now() + delay, packet)).await.is_err() {
                break;
            }
        }
    });
}

fn spawn_datagram_reader(
    peer: PeerId,
    connection: Connection,
    events: mpsc::UnboundedSender<LinkEvent>,
    shared: Arc<Shared>,
) {
    tokio::spawn(async move {
        while let Ok(bytes) = connection.read_datagram().await {
            let Some(packet) = received(peer, Channel::Datagram, &bytes, &shared) else { continue };
            let Some(delay) = shared.datagram_delay() else { continue };
            // Игра не успевает разбирать: снимки и состояния устаревают, лишние отбрасываются.
            if !shared.admit(&packet) {
                continue;
            }
            if delay.is_zero() {
                if events.send(LinkEvent::Packet(packet)).is_err() {
                    break;
                }
            } else {
                let events = events.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = events.send(LinkEvent::Packet(packet));
                });
            }
        }
    });
}

/// Датаграмма с имитацией: потеря, задержка (у каждой своя — отсюда перестановка).
fn send_datagram(shared: &Shared, connection: Connection, packet: Vec<u8>) {
    match shared.datagram_delay() {
        None => {}
        Some(Duration::ZERO) => {
            let _ = connection.send_datagram(packet.into());
        }
        Some(delay) => {
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = connection.send_datagram(packet.into());
            });
        }
    }
}

/// Адрес хоста из строки: `IP:порт` (ключ — `debug_key`) или `EndpointId@IP:порт`.
pub fn parse_addr(text: &str, debug_key: EndpointId) -> Option<EndpointAddr> {
    let text = text.trim();
    let (id, addr) = match text.split_once('@') {
        Some((id, addr)) => (id.trim().parse().ok()?, addr),
        None => (debug_key, text),
    };
    let addr: SocketAddr = addr.trim().parse().ok()?;
    Some(EndpointAddr::new(id).with_ip_addr(addr))
}

/// Адрес узла для лога: `EndpointId@адрес` для каждого прямого адреса.
pub fn describe(addr: &EndpointAddr) -> String {
    let ips: Vec<String> = addr.ip_addrs().map(|ip| format!("{}@{ip}", addr.id)).collect();
    if ips.is_empty() { format!("{} (прямых адресов пока нет)", addr.id) } else { ips.join(", ") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::protocol::play::{Control, DeviceClass, Event, PROTOCOL, RoverState};

    fn local() -> LinkConfig {
        LinkConfig { bind: Some("127.0.0.1:0".parse().unwrap()), ..LinkConfig::default() }
    }

    /// Ждёт событие, подходящее под `pick`, до 5 с.
    fn wait<T>(link: &NetLink, mut pick: impl FnMut(LinkEvent) -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            while let Some(event) = link.poll() {
                if let Some(found) = pick(event) {
                    return found;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("событие не пришло за 5 с");
    }

    fn addr_of(link: &NetLink) -> EndpointAddr {
        wait(link, |event| match event {
            LinkEvent::Addr(addr) if addr.ip_addrs().next().is_some() => Some(addr),
            LinkEvent::Failed(error) => panic!("узел не поднят: {error}"),
            _ => None,
        })
    }

    fn connected(link: &NetLink) -> PeerId {
        wait(link, |event| match event {
            LinkEvent::Connected { peer, .. } => Some(peer),
            LinkEvent::ConnectFailed { reason, .. } => panic!("не соединились: {reason}"),
            _ => None,
        })
    }

    fn packet(link: &NetLink) -> Received {
        wait(link, |event| match event {
            LinkEvent::Packet(packet) => Some(packet),
            _ => None,
        })
    }

    /// Пара на localhost: хост и клиент, соединённые друг с другом.
    fn pair() -> (NetLink, PeerId, NetLink, PeerId) {
        let host = NetLink::start(LinkConfig { accept: true, ..local() }).unwrap();
        let client = NetLink::start(local()).unwrap();
        client.connect(addr_of(&host));
        let to_host = connected(&client);
        let to_client = connected(&host);
        (host, to_client, client, to_host)
    }

    #[test]
    fn три_канала_в_обе_стороны() {
        let (host, to_client, client, to_host) = pair();
        let hello = Control::Hello { protocol: PROTOCOL, name: "ANNA".into(), device_class: DeviceClass::Computer, player: None };
        client.send(to_host, &hello);
        let got = packet(&host);
        assert_eq!((got.peer, got.channel), (to_client, Channel::Control));
        assert_eq!(got.decode::<Control>(), Some(hello));

        let event = Event { event_id: 1, message: 3, body: vec![1, 2, 3] };
        host.send(to_client, &event);
        let got = packet(&client);
        assert_eq!(got.channel, Channel::Events);
        assert_eq!(got.decode::<Event>(), Some(event));

        let state = RoverState { time: 2.0, pos: [1.0, 2.0, 3.0], shot_seq: 5, ..Default::default() };
        // Датаграмма может потеряться и на localhost: шлём, пока не придёт.
        let got = (0..50)
            .find_map(|_| {
                client.send(to_host, &state);
                std::thread::sleep(Duration::from_millis(20));
                std::iter::from_fn(|| host.poll()).find_map(|event| match event {
                    LinkEvent::Packet(packet) if packet.channel == Channel::Datagram => Some(packet),
                    _ => None,
                })
            })
            .expect("датаграмма не дошла");
        assert_eq!(got.decode::<RoverState>(), Some(state));
        assert!(got.header.seq >= 1);
    }

    #[test]
    fn старая_эпоха_отбрасывается() {
        let (host, _, client, to_host) = pair();
        host.set_epoch(2);
        client.set_epoch(1);
        client.send(to_host, &Control::Rejoin { player: 1, session_token: 0, last_event_id: 1 });
        client.set_epoch(2);
        client.send(to_host, &Control::Rejoin { player: 1, session_token: 0, last_event_id: 2 });
        let got = packet(&host);
        assert_eq!(got.header.epoch, 2);
        assert_eq!(got.decode::<Control>(), Some(Control::Rejoin { player: 1, session_token: 0, last_event_id: 2 }));
    }

    #[test]
    fn вид_не_своего_канала_отбрасывается() {
        let (host, _, client, to_host) = pair();
        let state = postcard::to_stdvec(&RoverState::default()).unwrap();
        client.send_raw(to_host, Channel::Control, Kind::RoverState as u8, state);
        client.send(to_host, &Control::Ready);
        assert_eq!(packet(&host).decode::<Control>(), Some(Control::Ready));
    }

    #[test]
    fn отказ_доходит_до_закрытия() {
        let (host, to_client, client, _) = pair();
        host.send(to_client, &Control::Refused { reason: crate::net::protocol::play::Refusal::WrongVersion });
        host.disconnect(to_client, "другая версия");
        assert!(matches!(packet(&client).decode::<Control>(), Some(Control::Refused { .. })));
        wait(&client, |event| matches!(event, LinkEvent::Disconnected { .. }).then_some(()));
    }

    #[test]
    fn фильтр_новее_последнего() {
        let mut latest = Latest::default();
        assert!(latest.accept(3));
        assert!(!latest.accept(2));
        assert!(!latest.accept(3));
        assert!(latest.accept(7));
    }
}
