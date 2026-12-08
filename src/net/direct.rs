//! Роли сетевой игры и прямое подключение для разработки: `--host` и `--join=адрес:порт`.
//!
//! Ресурс [`NetRole`]: `Offline` — одиночная игра (сеть не поднимается), `Host` — считает мир,
//! `Client` — ведёт свой луноход и показывает мир хоста. Без флагов роль `Offline` и `NetLink` нет.
//!
//! `--host` (или `--host=порт`: на 7447 может стоять своя служба комнат) поднимает узел на UDP 7447 с отладочным ключом из постоянной строки ([`debug_key`]) и
//! пишет в лог полный адрес узла (`EndpointId@IP:порт`). `--join=IP:порт` собирает адрес хоста из
//! того же ключа, `--join=EndpointId@IP:порт` подключается к узлу с любым ключом. На Android флаги —
//! `adb shell setprop debug.spaceguard.args "--host"`.
//!
//! Рукопожатие по «Управлению»: клиент шлёт `Hello { protocol, name, device_class }`, хост отвечает
//! `Welcome { player, session_token }` или `Refused { reason }` и закрывает соединение. Версию
//! протокола для проверки отказа можно подменить: `SPACE_GUARD_NET_PROTOCOL=0`.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};

use bevy::platform::time::Instant;
use bevy::prelude::*;
use iroh::SecretKey;

use super::link::{LinkConfig, LinkEvent, NetLink, PeerId, Received, Relay, describe, parse_addr};
use super::protocol::MAX_PLAYERS;
use super::protocol::play::{Control, DIRECT_PORT, DeviceClass, PROTOCOL, Refusal};
use super::sim::NetSim;
use crate::frame::GameSet;

pub use crate::netplay::NetRole;

/// Прямое подключение из параметров запуска.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub enum Direct {
    /// Порт узла хоста: 7447 или из `--host=порт`.
    Host(u16),
    /// Строка адреса как есть: `IP:порт` или `EndpointId@IP:порт`.
    Join(String),
}

impl Direct {
    /// `--host`, `--host=порт` или `--join=адрес`; последний флаг важнее.
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Option<Direct> {
        let mut direct = None;
        for arg in args {
            if arg == "--host" {
                direct = Some(Direct::Host(DIRECT_PORT));
            } else if let Some(port) = arg.strip_prefix("--host=") {
                direct = Some(Direct::Host(port.parse().unwrap_or(DIRECT_PORT)));
            } else if let Some(addr) = arg.strip_prefix("--join=") {
                direct = Some(Direct::Join(addr.to_string()));
            }
        }
        direct
    }
}

/// Строка отладочного ключа хоста ровно в 32 байта: ключ ed25519 из любых 32 байт.
const DEBUG_KEY_SEED: &[u8; 32] = b"space-guard/net-coop/debug-host!";

/// Отладочный ключ хоста прямого подключения. Есть только под `--host`: в режиме комнат у каждого
/// запуска свой случайный ключ.
pub fn debug_key() -> SecretKey {
    SecretKey::from_bytes(DEBUG_KEY_SEED)
}

/// Версия протокола в рукопожатии; `net.protocol` подменяет её для проверки отказа.
fn protocol() -> u16 {
    crate::profile::debug_value("net.protocol").and_then(|text| text.trim().parse().ok()).unwrap_or(PROTOCOL)
}

/// Что видит игрок о сетевом сеансе: экран лобби (задача 2.1) возьмёт отсюда.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NetStatus {
    #[default]
    Idle,
    /// Хост ждёт игроков; клиент соединяется.
    Waiting,
    /// Клиент принят хостом.
    Joined,
    /// Не вышло: строка для экрана.
    Failed(String),
}

/// Игрок, принятый хостом.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePlayer {
    pub player: u8,
    pub name: String,
    pub device_class: DeviceClass,
    pub session_token: u64,
    /// Клиент загрузился и стоит в лобби (`Control::Ready`).
    pub ready: bool,
    /// Открытый ключ узла игрока: `Rejoin` принимается только с него.
    pub endpoint: [u8; 32],
}

/// Сетевой сеанс: игроки у хоста, свой номер у клиента.
#[derive(Resource, Debug, Default)]
pub struct Session {
    pub status: NetStatus,
    /// Хост: принятые игроки по собеседнику.
    pub players: HashMap<PeerId, RemotePlayer>,
    /// Клиент: свой номер после `Welcome`; хост — 0.
    pub me: Option<u8>,
    pub session_token: u64,
    /// Клиент: соединение с хостом.
    pub host: Option<PeerId>,
    /// Клиент в комнате службы: своё место от службы, его просим у хоста в `Hello`.
    pub seat: Option<u8>,
    /// Хост: соединения, ещё не приславшие `Hello`, когда открыты и ключ узла.
    pending: HashMap<PeerId, (Instant, iroh::EndpointId)>,
    /// Хост: игроки забега без связи (обрыв, смена хоста) и когда связь пропала (`Time<Real>`, с).
    /// Вернувшийся по `Rejoin` снова в `players`; через 30 с луноход убирается (`net::rejoin`).
    pub away: HashMap<u8, (RemotePlayer, f32)>,
    /// Ключ своего узла.
    pub endpoint: Option<[u8; 32]>,
    /// Клиент: следующее соединение с хостом — возврат в забег (`Rejoin`), а не `Hello`.
    pub rejoin: bool,
    /// Клиент: адрес хоста для переподключения при прямом подключении.
    pub host_addr: Option<iroh::EndpointAddr>,
    /// Клиент: ключ узла хоста, с которым открыто соединение.
    pub host_id: Option<[u8; 32]>,
    /// Хост: старт забега разослан — новых игроков до следующего лобби не принимает.
    pub started: bool,
    /// Клиент: когда отправлен `Hello` (`Time<Real>`, с); ответа нет дольше [`WELCOME_WAIT`] — отказ.
    hello_at: Option<f32>,
}

/// Пакет «Управления» после рукопожатия: лобби, старт, поправки, контрольная точка.
#[derive(Message, Debug, Clone)]
pub struct NetControl {
    pub peer: PeerId,
    pub control: Control,
}

/// Пакет «Событий» или датаграмма: разбирают события (`net::events`), снимки и состояние лунохода.
#[derive(Message, Debug, Clone)]
pub struct NetPacket(pub Received);

/// Соединение закрыто. `player` — номер ушедшего игрока у хоста; у клиента ушёл хост — `None`.
#[allow(dead_code)]
#[derive(Message, Debug, Clone, Copy)]
pub struct PeerLeft {
    pub peer: PeerId,
    pub player: Option<u8>,
}

/// Набор системы, которая разбирает сеть: читатели [`NetControl`], [`NetPacket`] и [`PeerLeft`] стоят после.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NetPoll;

/// Сколько хост ждёт `Hello`.
const HELLO_TIMEOUT: f32 = 5.0;
/// Сколько клиент ждёт ответа на `Hello`, с: хост может стоять на загрузке.
const WELCOME_WAIT: f32 = 20.0;

/// Плагин ролей и прямого подключения.
pub struct DirectPlugin;

impl Plugin for DirectPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<NetRole>()
            .init_resource::<Session>()
            .add_message::<NetControl>()
            .add_message::<NetPacket>()
            .add_message::<PeerLeft>()
            .configure_sets(Update, NetPoll.in_set(GameSet::Screens))
            .add_systems(Startup, start_direct)
            .add_systems(Update, handshake.in_set(NetPoll).run_if(resource_exists::<NetLink>));
    }
}

/// Поднимает сеть по флагам запуска.
fn start_direct(direct: Option<Res<Direct>>, mut commands: Commands, mut session: ResMut<Session>) {
    let Some(direct) = direct else { return };
    let sim = NetSim::from_debug();
    let port = match &*direct {
        Direct::Host(port) => *port,
        Direct::Join(_) => 0,
    };
    let (role, config, target) = match &*direct {
        Direct::Host(port) => {
            let config = LinkConfig {
                bind: Some(SocketAddr::from((Ipv4Addr::UNSPECIFIED, *port))),
                secret_key: Some(debug_key()),
                accept: true,
                relay: Relay::Disabled,
                sim,
            };
            (NetRole::Host, config, None)
        }
        Direct::Join(text) => {
            let Some(addr) = parse_addr(text, debug_key().public()) else {
                warn!("Сеть: адрес --join={text} не разобран (IP:порт или EndpointId@IP:порт), игра без сети");
                return;
            };
            session.host_addr = Some(addr.clone());
            (NetRole::Client, LinkConfig { sim, ..default() }, Some(addr))
        }
    };
    let link = match NetLink::start(config) {
        Ok(link) => link,
        Err(error) => {
            warn!("Сеть: {error}, игра без сети");
            return;
        }
    };
    match target {
        Some(addr) => {
            info!("Сеть: клиент, подключение к {}", describe(&addr));
            link.connect(addr);
        }
        None => {
            info!("Сеть: хост на UDP {port}");
            session.me = Some(0);
        }
    }
    session.status = NetStatus::Waiting;
    commands.insert_resource(role);
    commands.insert_resource(link);
}

/// Рукопожатие и учёт соединений; остальные пакеты расходятся сообщениями [`NetControl`] и [`NetPacket`].
#[allow(clippy::too_many_arguments)]
fn handshake(
    link: Res<NetLink>,
    role: Res<NetRole>,
    mut session: ResMut<Session>,
    net_name: Res<super::NetName>,
    state: Res<State<crate::run::GameState>>,
    (log, time): (Res<super::events::EventLog>, Res<Time<Real>>),
    mut controls: MessageWriter<NetControl>,
    mut packets: MessageWriter<NetPacket>,
    mut left: MessageWriter<PeerLeft>,
) {
    let in_lobby = (*state.get() == crate::run::GameState::Lobby || *state.get() == crate::run::GameState::Loading) && !session.started;
    let in_run = matches!(state.get(), crate::run::GameState::Playing | crate::run::GameState::Paused | crate::run::GameState::GameOver);
    // Клиент возвращается к хосту только в самом забеге (`net::rejoin`); на экране конца забега обрыв —
    // как в лобби: «ещё раз» покажет причину.
    let playing = matches!(state.get(), crate::run::GameState::Playing | crate::run::GameState::Paused);
    let session = &mut *session;
    while let Some(event) = link.poll() {
        match event {
            LinkEvent::Addr(addr) => {
                session.endpoint = Some(*addr.id.as_bytes());
                if *role == NetRole::Host {
                    info!("Сеть: адрес узла хоста: {}", describe(&addr));
                }
            }
            LinkEvent::Failed(error) => {
                warn!("Сеть: узел не поднят: {error}");
                session.status = NetStatus::Failed("NETWORK DID NOT START".into());
            }
            LinkEvent::ConnectFailed { addr, reason } => {
                warn!("Сеть: нет соединения с {}: {reason}", describe(&addr));
                if !playing {
                    // В забеге — повтор (`net::rejoin`).
                    session.status = NetStatus::Failed("NO CONNECTION TO THE HOST".into());
                }
            }
            LinkEvent::Connected { peer, remote, outgoing } => match *role {
                NetRole::Host if !outgoing => {
                    info!("Сеть: входящее соединение от {}", remote.fmt_short());
                    session.pending.insert(peer, (Instant::now(), remote));
                }
                NetRole::Client if outgoing && session.host.is_some() => {
                    // Повторная попытка возврата открылась, когда первая уже открыта: рабочая — первая.
                    link.disconnect(peer, "duplicate");
                }
                NetRole::Client if outgoing => {
                    session.host = Some(peer);
                    session.host_id = Some(*remote.as_bytes());
                    if session.rejoin && let Some(player) = session.me {
                        // Возврат в идущий забег: свой номер и последнее применённое событие.
                        info!("Сеть: возврат к хосту, игрок {player}, последнее событие {}", log.last_applied);
                        link.send(peer, &Control::Rejoin { player, session_token: session.session_token, last_event_id: log.last_applied });
                        continue;
                    }
                    let name = net_name.0.clone();
                    let device_class = super::device_class(&crate::profile::get().name);
                    let player = session.seat;
                    link.send(peer, &Control::Hello { protocol: protocol(), name, device_class, player });
                    session.hello_at = Some(time.elapsed_secs());
                }
                // Чужое соединение: клиенту никто не звонит, хост никому не звонит сам.
                _ => link.disconnect(peer, "unexpected"),
            },
            LinkEvent::Packet(packet) => {
                if packet.channel != super::protocol::play::Channel::Control {
                    // До `Welcome` у клиента и до `Hello` у хоста прочее не принимается.
                    // Клиент: события хоста — и до `Welcome` возврата: журнал идёт по своему потоку и может
                    // обогнать ответ на «Управлении».
                    let accepted = match *role {
                        NetRole::Host => session.players.contains_key(&packet.peer),
                        _ => session.host == Some(packet.peer) && (session.status == NetStatus::Joined || session.rejoin),
                    };
                    if accepted {
                        packets.write(NetPacket(packet));
                    }
                    continue;
                }
                let Some(control) = packet.decode::<Control>() else { continue };
                let rest = match *role {
                    NetRole::Host => host_control(&link, session, packet.peer, control, in_lobby, in_run),
                    _ if session.host == Some(packet.peer) => client_control(session, control),
                    _ => None,
                };
                if let Some(control) = rest {
                    controls.write(NetControl { peer: packet.peer, control });
                }
            }
            LinkEvent::Disconnected { peer, reason } => {
                session.pending.remove(&peer);
                if let Some(player) = session.players.remove(&peer) {
                    info!("Сеть: отключён игрок {} ({reason})", player.player);
                    left.write(PeerLeft { peer, player: Some(player.player) });
                    if in_run && *role == NetRole::Host {
                        // Место держится: игрок может вернуться (`Rejoin`).
                        session.away.insert(player.player, (player, time.elapsed_secs()));
                    }
                }
                if session.host == Some(peer) {
                    left.write(PeerLeft { peer, player: None });
                    session.host = None;
                    session.host_id = None;
                    // Принятый или ещё ждущий ответа на `Hello` (не возврат): связи с хостом больше нет.
                    let joining = session.status == NetStatus::Waiting && !session.rejoin && session.hello_at.is_some();
                    if (session.status == NetStatus::Joined || joining) && !playing {
                        warn!("Сеть: связь с хостом потеряна ({reason})");
                        session.status = NetStatus::Failed("CONNECTION TO THE HOST LOST".into());
                    }
                }
            }
        }
    }
    // Хост молчит на `Hello`: соединение закрыто, на экране — причина.
    if let (Some(host), Some(at)) = (session.host, session.hello_at)
        && *role == NetRole::Client
        && session.status == NetStatus::Waiting
        && time.elapsed_secs() - at > WELCOME_WAIT
    {
        warn!("Сеть: хост не ответил на Hello за {WELCOME_WAIT} с");
        link.disconnect(host, "no welcome");
        session.status = NetStatus::Failed("NO ANSWER FROM THE HOST".into());
        session.hello_at = None;
    }
    // Соединение без `Hello` не держит место.
    session.pending.retain(|peer, (opened, _)| {
        let waiting = opened.elapsed().as_secs_f32() < HELLO_TIMEOUT;
        if !waiting {
            link.send(*peer, &Control::Refused { reason: Refusal::BadRequest });
            link.disconnect(*peer, "no hello");
        }
        waiting
    });
}

/// Хост: `Hello` нового игрока. Пакет принятого игрока возвращается для лобби и забега.
fn host_control(link: &NetLink, session: &mut Session, peer: PeerId, control: Control, in_lobby: bool, in_run: bool) -> Option<Control> {
    let Some((_, remote)) = session.pending.remove(&peer) else {
        // Принятый игрок: остальные пакеты «Управления» — лобби и забег.
        let player = session.players.get_mut(&peer)?;
        match control {
            Control::Ready => player.ready = true,
            // Рукопожатие — только первым пакетом соединения: повторный `Rejoin` заново слал бы журнал и мир.
            Control::Hello { .. } | Control::Rejoin { .. } => {}
            control => return Some(control),
        }
        return None;
    };
    if let Control::Rejoin { player, session_token, last_event_id } = control {
        return rejoin(link, session, peer, remote, player, session_token, last_event_id, in_run);
    }
    let Control::Hello { protocol: theirs, name, device_class, player: seat } = control else {
        refuse(link, peer, Refusal::BadRequest);
        return None;
    };
    // Ник чужого устройства — в тех же рамках, что свой: буквы, цифры, не длиннее предела.
    let name = Some(crate::google_auth::clean_callsign(&name)).filter(|name| !name.is_empty()).unwrap_or_else(|| "PILOT".into());
    if theirs != protocol() {
        info!("Сеть: отказ «{name}»: другая версия протокола ({theirs}, у хоста {})", protocol());
        refuse(link, peer, Refusal::WrongVersion);
        return None;
    }
    if !in_lobby {
        info!("Сеть: отказ «{name}»: забег уже идёт");
        refuse(link, peer, Refusal::RunInProgress);
        return None;
    }
    // Своё место хоста занято: после смены хоста (`net::migrate`) хост — не игрок 0, и место 0 может
    // достаться новому игроку.
    let me = session.me.unwrap_or(0);
    let free = |number: &u8| *number != me && session.players.values().all(|taken| taken.player != *number);
    // Место от службы комнат, если свободно; иначе — первое свободное.
    let wanted = seat.filter(|number| *number < MAX_PLAYERS && free(number));
    let Some(player) = wanted.or_else(|| (0..MAX_PLAYERS).find(free)) else {
        info!("Сеть: отказ «{name}»: уже {MAX_PLAYERS} игрока");
        refuse(link, peer, Refusal::Full);
        return None;
    };
    let session_token = session_token(peer);
    info!("Сеть: подключён игрок {player} «{name}» ({device_class:?})");
    link.send(peer, &Control::Welcome { player, session_token });
    let endpoint = *remote.as_bytes();
    session.players.insert(peer, RemotePlayer { player, name, device_class, session_token, ready: false, endpoint });
    None
}

/// Хост: игрок забега вернулся после обрыва или смены хоста. Принимается, если его место держится
/// (`away`) и соединение — с того же узла: ключ узла подтверждает TLS соединения. Дальше (журнал,
/// состав мира, контрольная точка) — `net::rejoin` по возвращённому пакету.
#[allow(clippy::too_many_arguments)]
fn rejoin(
    link: &NetLink,
    session: &mut Session,
    peer: PeerId,
    remote: iroh::EndpointId,
    player: u8,
    token: u64,
    last_event_id: u32,
    in_run: bool,
) -> Option<Control> {
    let held = session.away.get(&player).is_some_and(|(away, _)| away.endpoint == *remote.as_bytes());
    if !in_run || !held || session.players.values().any(|p| p.player == player) {
        info!("Сеть: возврат игрока {player} не принят (место {held}, забег {in_run})");
        refuse(link, peer, Refusal::RunInProgress);
        return None;
    }
    let (mut back, _) = session.away.remove(&player)?;
    if back.session_token == 0 {
        // Новый хост после смены не знал ключа: берёт ключ игрока.
        back.session_token = token;
    }
    info!("Сеть: игрок {player} «{}» вернулся, последнее событие у него {last_event_id}", back.name);
    link.send(peer, &Control::Welcome { player, session_token: back.session_token });
    // Готов к реваншу он станет, вернувшись в лобби (`Ready`): с готовностью сразу хост начал бы реванш,
    // пока вернувшийся ещё на экране конца забега, и тот пропустил бы старт.
    back.ready = false;
    session.players.insert(peer, back);
    Some(Control::Rejoin { player, session_token: token, last_event_id })
}

fn refuse(link: &NetLink, peer: PeerId, reason: Refusal) {
    link.send(peer, &Control::Refused { reason });
    link.disconnect(peer, refusal_text(reason));
}

/// Клиент: ответ хоста. Пакеты лобби и забега возвращаются дальше.
fn client_control(session: &mut Session, control: Control) -> Option<Control> {
    match control {
        Control::Welcome { player, session_token } => {
            session.hello_at = None;
            info!("Сеть: хост принял, мы — игрок {player}");
            session.me = Some(player);
            session.session_token = session_token;
            session.status = NetStatus::Joined;
            // Возврат в забег: дальше — журнал и состав мира (`net::rejoin`).
            session.rejoin.then_some(Control::Welcome { player, session_token })
        }
        Control::Refused { reason } => {
            session.hello_at = None;
            warn!("Сеть: хост отказал: {}", refusal_text(reason));
            session.status = NetStatus::Failed(refusal_text(reason).to_uppercase());
            None
        }
        other => (session.status == NetStatus::Joined).then_some(other),
    }
}

/// Причина отказа для игрока.
pub fn refusal_text(reason: Refusal) -> &'static str {
    match reason {
        Refusal::WrongVersion => "Another game version",
        Refusal::Full => "The game is full",
        Refusal::RunInProgress => "The run has already started",
        Refusal::BadRequest => "The host did not understand the request",
    }
}

/// Ключ переподключения: игроку знать чужой незачем, угадывать его некому — соединение и так
/// шифровано и подписано ключом узла.
fn session_token(peer: PeerId) -> u64 {
    let mut rng = super::sim::SimRng::from_clock();
    let high = (rng.unit() * (1u32 << 24) as f32) as u64;
    let low = (rng.unit() * (1u32 << 24) as f32) as u64;
    (high << 40) ^ (low << 16) ^ u64::from(peer.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn флаги_прямого_подключения() {
        assert_eq!(Direct::from_args(args(&["game"])), None);
        assert_eq!(Direct::from_args(args(&["game", "--host"])), Some(Direct::Host(7447)));
        assert_eq!(Direct::from_args(args(&["game", "--host=17447"])), Some(Direct::Host(17447)));
        assert_eq!(
            Direct::from_args(args(&["game", "--join=127.0.0.1:7447"])),
            Some(Direct::Join("127.0.0.1:7447".into()))
        );
    }

    #[test]
    fn адрес_хоста_из_отладочного_ключа() {
        let key = debug_key().public();
        let addr = parse_addr("127.0.0.1:7447", key).unwrap();
        assert_eq!(addr.id, key);
        assert_eq!(addr.ip_addrs().next(), Some(&"127.0.0.1:7447".parse().unwrap()));
        let other = SecretKey::from_bytes(&[7; 32]).public();
        assert_eq!(parse_addr(&format!("{other}@10.0.0.2:7447"), key).unwrap().id, other);
        assert!(parse_addr("localhost", key).is_none());
        assert!(NetRole::Offline.authority() && NetRole::Host.authority() && !NetRole::Client.authority());
    }
}
