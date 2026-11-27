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

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bevy::log::warn;
use bevy::prelude::Resource;
use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets};
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, SecretKey, Watcher};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::protocol::play::{Channel, Header, MAX_DATAGRAM, MAX_FRAME, PLAY_ALPN, Packet, decode_body, stream_frame};
use super::sim::{NetSim, SimRng};

/// Keep-alive: NAT держит запись UDP 30–120 с.
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// Без пакетов дольше — соединение закрыто. Обрыв для игры (1,5 с) считает уровень выше.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Соединение и открытие потоков.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Соединение открыто, потоки готовы.
    Connected { peer: PeerId, remote: EndpointId },
    Packet(Received),
    /// Соединение закрыто (собеседником, нами или по таймауту).
    Disconnected { peer: PeerId, reason: String },
}

enum Command {
    Connect(EndpointAddr),
    /// Эпоха — на момент вызова `send`, а не обработки команды.
    Send { peer: PeerId, channel: Channel, kind: u8, epoch: u16, body: Vec<u8> },
    Disconnect { peer: PeerId, reason: String },
}

/// Общее для задач сетевого потока.
struct Shared {
    epoch: AtomicU16,
    sim: Mutex<(NetSim, SimRng)>,
}

impl Shared {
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
    shared: Arc<Shared>,
}

impl NetLink {
    /// Поднимает сетевой поток. Адрес узла придёт событием [`LinkEvent::Addr`], ошибка — [`LinkEvent::Failed`].
    pub fn start(config: LinkConfig) -> Result<NetLink, String> {
        let (commands, inbox) = mpsc::unbounded_channel();
        let (events, outbox) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared { epoch: AtomicU16::new(0), sim: Mutex::new((config.sim, SimRng::from_clock())) });
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("net-link".into())
            .spawn(move || match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(run(config, inbox, events, thread_shared)),
                Err(error) => {
                    let _ = events.send(LinkEvent::Failed(format!("рантайм сети: {error}")));
                }
            })
            .map_err(|error| format!("поток сети: {error}"))?;
        Ok(NetLink { commands, events: Mutex::new(outbox), shared })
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
        self.events.lock().ok()?.try_recv().ok()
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
}

/// Первый байт потока — какой это канал: порядок прихода потоков не важен.
const TAG_CONTROL: u8 = 0;
const TAG_EVENTS: u8 = 1;

async fn bind(config: &LinkConfig) -> Result<Endpoint, String> {
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(KEEP_ALIVE)
        .max_idle_timeout(IDLE_TIMEOUT.try_into().ok())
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

async fn run(
    config: LinkConfig,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<LinkEvent>,
    shared: Arc<Shared>,
) {
    let endpoint = match bind(&config).await {
        Ok(endpoint) => endpoint,
        Err(error) => {
            let _ = events.send(LinkEvent::Failed(error));
            return;
        }
    };
    // Адрес узла: сразу и при каждой смене.
    let mut addr_watch = endpoint.watch_addr();
    let addr_events = events.clone();
    tokio::spawn(async move {
        loop {
            if addr_events.send(LinkEvent::Addr(addr_watch.get())).is_err() || addr_watch.updated().await.is_err() {
                break;
            }
        }
    });
    let (opened_tx, mut opened_rx) = mpsc::unbounded_channel::<Opened>();
    let (gone_tx, mut gone_rx) = mpsc::unbounded_channel::<PeerId>();
    if config.accept {
        let accepting = endpoint.clone();
        let opened_tx = opened_tx.clone();
        tokio::spawn(async move {
            while let Some(incoming) = accepting.accept().await {
                let opened_tx = opened_tx.clone();
                tokio::spawn(async move {
                    match tokio::time::timeout(CONNECT_TIMEOUT, accept_streams(incoming)).await {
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
                                let Some(delay) = shared.stream_delay() else { continue };
                                let writer = if channel == Channel::Control { &open.control } else { &open.events };
                                let _ = writer.send(Write::Frame { at: Instant::now() + delay, frame: stream_frame(&packet) });
                            }
                        }
                    }
                    Command::Disconnect { peer, reason } => {
                        if let Some(open) = peers.get(&peer) {
                            let _ = open.control.send(Write::Close(reason));
                        }
                    }
                }
            }
            Some(opened) = opened_rx.recv() => {
                let peer = PeerId(next_peer);
                next_peer += 1;
                let remote = opened.connection.remote_id();
                let _ = events.send(LinkEvent::Connected { peer, remote });
                peers.insert(peer, start_peer(peer, opened, &events, &shared, gone_tx.clone()));
            }
            Some(peer) = gone_rx.recv() => {
                peers.remove(&peer);
            }
        }
    }
    // `NetLink` удалён: собеседники узнают о закрытии сразу, а не по таймауту.
    endpoint.close().await;
}

/// Исходящее соединение: два потока с метками.
async fn open_streams(endpoint: &Endpoint, addr: EndpointAddr) -> Result<Opened, String> {
    let connection = endpoint.connect(addr, PLAY_ALPN).await.map_err(|error| error.to_string())?;
    let mut control = connection.open_bi().await.map_err(|error| error.to_string())?;
    control.0.write_all(&[TAG_CONTROL]).await.map_err(|error| error.to_string())?;
    let mut events = connection.open_bi().await.map_err(|error| error.to_string())?;
    events.0.write_all(&[TAG_EVENTS]).await.map_err(|error| error.to_string())?;
    Ok(Opened { connection, control, events })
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
        (Some(control), Some(events)) => Ok(Opened { connection, control, events }),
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
    let Opened { connection, control: (control_send, control_recv), events: (events_send, events_recv) } = opened;
    let control = spawn_writer(control_send, Some(connection.clone()));
    let events_writer = spawn_writer(events_send, None);
    spawn_stream_reader(peer, Channel::Control, control_recv, events.clone(), shared.clone());
    spawn_stream_reader(peer, Channel::Events, events_recv, events.clone(), shared.clone());
    spawn_datagram_reader(peer, connection.clone(), events.clone(), shared.clone());
    let watched = connection.clone();
    let closed_events = events.clone();
    tokio::spawn(async move {
        let reason = watched.closed().await.to_string();
        let _ = gone.send(peer);
        let _ = closed_events.send(LinkEvent::Disconnected { peer, reason });
    });
    Peer { connection, control, events: events_writer, seq: [1; 3] }
}

/// Писатель потока: кадры по порядку, каждый не раньше своего `at` (имитация задержки) и не раньше
/// предыдущего. `Close` закрывает соединение, когда записанное дошло (до 1 с).
fn spawn_writer(mut send: SendStream, connection: Option<Connection>) -> mpsc::UnboundedSender<Write> {
    let (writes, mut queue) = mpsc::unbounded_channel::<Write>();
    tokio::spawn(async move {
        while let Some(write) = queue.recv().await {
            match write {
                Write::Frame { at, frame } => {
                    tokio::time::sleep_until(at).await;
                    if send.write_all(&frame).await.is_err() {
                        break;
                    }
                }
                Write::Close(reason) => {
                    let _ = send.finish();
                    let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
                    if let Some(connection) = &connection {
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

/// Пакет из байт, если он текущей эпохи.
fn received(peer: PeerId, channel: Channel, bytes: &[u8], shared: &Shared) -> Option<Received> {
    let (header, body) = Header::split(bytes)?;
    shared.current(&header).then(|| Received { peer, channel, header, body: body.to_vec() })
}

/// Читатель потока. Пакеты читаются сразу, а отдаются игре по одному в порядке потока, каждый не
/// раньше своей задержки имитации: иначе в пачке задержки складывались бы.
fn spawn_stream_reader(
    peer: PeerId,
    channel: Channel,
    mut recv: RecvStream,
    events: mpsc::UnboundedSender<LinkEvent>,
    shared: Arc<Shared>,
) {
    let (delayed, mut queue) = mpsc::unbounded_channel::<(Instant, Received)>();
    let deliver_events = events.clone();
    tokio::spawn(async move {
        while let Some((at, packet)) = queue.recv().await {
            tokio::time::sleep_until(at).await;
            if deliver_events.send(LinkEvent::Packet(packet)).is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some(bytes) = read_frame(&mut recv).await {
            let Some(packet) = received(peer, channel, &bytes, &shared) else { continue };
            let Some(delay) = shared.stream_delay() else { continue };
            if delayed.send((Instant::now() + delay, packet)).is_err() {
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
            match shared.datagram_delay() {
                None => {}
                Some(Duration::ZERO) => {
                    if events.send(LinkEvent::Packet(packet)).is_err() {
                        break;
                    }
                }
                Some(delay) => {
                    let events = events.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = events.send(LinkEvent::Packet(packet));
                    });
                }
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
        let hello = Control::Hello { protocol: PROTOCOL, name: "ANNA".into(), device_class: DeviceClass::Computer };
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
