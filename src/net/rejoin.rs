//! Обрыв, возврат и выход игрока (`net-coop` 7.2–7.4, `room-server` 5.1).
//!
//! Клиент:
//! - хоста не слышно дольше [`LOST_AFTER`] — сверху «CONNECTION LOST…», свой луноход стоит
//!   (`netplay::NetHold`); свёрнутое приложение — то же: по возвращении пакеты снова идут;
//! - соединение с хостом закрыто посреди забега — возврат: в комнате службы — `Reconnect` (служба
//!   отдаёт адрес текущего хоста, дальше `net::migrate`), при прямом подключении — снова к тому же
//!   адресу. Соединившись, клиент шлёт `Rejoin { player, session_token, last_event_id }`;
//! - хост принял — журнал пропущенного, состав мира (`snapshot::Resync`) и контрольная точка
//!   применяются под занавесом, звуки этих кадров глушатся ([`mute_replay`]);
//! - при прямом подключении без хоста 5 с — «THE HOST LEFT» и меню; в комнате — смена хоста.
//!
//! Хост:
//! - луноход игрока без связи (нет `RoverState` дольше 1,5 с или соединение закрыто) получает
//!   `netplay::Absent`: стоит, враги его не выбирают;
//! - место держится [`SEAT_HOLD`]: вернувшийся по `Rejoin` получает журнал после своего
//!   последнего события, состав мира и точку; не вернувшийся — луноход убирается, у всех надпись
//!   «<имя> LEFT».
//!
//! Слежка за связью (молчание, `HostLost`, возврат, `Absent`) идёт только в самом забеге (`Playing`,
//! `Paused`): на экране конца забега и в лобби `RoverState` и снимки не ходят. При каждом входе в лобби
//! и меню она начинается заново.
//!
//! Окно игры закрывается — службе уходит `Leave`, соединения закрываются сразу ([`leave_on_exit`]):
//! место не держится 30 с, а хост сменяется без ожидания `Alive`.
//!
//! Проверка без рук: `SPACE_GUARD_NET_CUT=секунда,длина` — на этой секунде забега устройство рвёт все
//! соединения (и со службой) и молчит столько секунд, потом возвращается само;
//! `SPACE_GUARD_NET_QUIT_AT=секунда` — на этой секунде забега окно закрывается.

use std::collections::HashMap;

use bevy::prelude::*;

use super::checkpoint;
use super::direct::{NetControl, NetPacket, NetPoll, NetStatus, Session};
use super::events::{EventLog, EventTypes, Journal};
use super::link::{NetLink, PeerId};
use super::lobby::LobbyView;
use super::protocol::ToService;
use super::protocol::play::{Channel, Control, Event};
use super::rover_sync::Remotes;
use super::snapshot::{HostClock, Resync, Tracks};
use crate::fade::Curtain;
use crate::frame::GameSet;
use crate::netplay::{Absent, NetDriven, NetHold, NetRole};
use crate::player::Player;
use crate::rooms::{Room, RoomRequest};
use crate::rover::Rover;
use crate::run::{GameState, RunWorld};

/// Хоста не слышно дольше — «связь потеряна», с.
pub const LOST_AFTER: f32 = 1.5;
/// В начале забега, пока от собеседника ещё ничего не пришло, — дольше: и хост, и клиент строят
/// мир под занавесом, кадр при этом стоит секунды (на телефоне дольше), с.
const START_GRACE: f32 = 15.0;
/// Место игрока без связи держится, с.
pub const SEAT_HOLD: f32 = 30.0;
/// Прямое подключение: без хоста дольше — «хост вышел», с.
const HOST_GONE: f32 = 5.0;
/// Комната: без хоста дольше (служба недоступна) — тоже конец, с.
const ROOM_HOST_GONE: f32 = 20.0;
/// Повтор попытки вернуться, с: при прямом подключении — к тому же адресу, в комнате — через
/// службу (дольше открытия соединения, иначе к хосту ушли бы два соединения).
const RETRY: f32 = 2.0;
const ROOM_RETRY: f32 = 6.0;
/// Звуки глушатся после возврата, с.
const MUTE: f32 = 1.2;

/// Плагин обрыва и возврата.
pub struct RejoinPlugin;

impl Plugin for RejoinPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Presence>()
            .init_resource::<NetHold>()
            .init_resource::<Notices>()
            .init_resource::<RejoinQueue>()
            .add_systems(Startup, spawn_banner)
            .add_systems(OnEnter(GameState::Menu), forget_presence)
            .add_systems(OnEnter(GameState::Lobby), forget_presence)
            .add_systems(
                Update,
                (
                    (watch_host, (collect_rejoins, serve_rejoins).chain(), mark_absent, drop_away, debug_cut)
                        .after(NetPoll)
                        .in_set(GameSet::Screens)
                        .run_if(resource_exists::<NetLink>),
                    show_banner.in_set(GameSet::Presentation),
                ),
            )
            .add_systems(PostUpdate, mute_replay.before(bevy::audio::AudioPlaybackSystems))
            .add_systems(Last, leave_on_exit.run_if(resource_exists::<NetLink>));
    }
}

/// Связь этого устройства с забегом.
#[derive(Resource, Default, Debug)]
pub struct Presence {
    /// Клиент: когда последний раз пришло что-то от хоста (`Time<Real>`, с).
    heard: f32,
    /// Хоста не слышно дольше [`LOST_AFTER`].
    pub lost: bool,
    /// Идёт смена хоста: до первого снимка нового — «HOST CHANGE…».
    pub switching: bool,
    /// Клиент: соединения с хостом нет с этого момента.
    gone_since: Option<f32>,
    next_try: f32,
    /// Отправлен ли службе `HostLost` за этот обрыв.
    reported: bool,
    /// Звуки глушатся до этого времени; занавес открывается в `reveal`.
    mute_until: f32,
    reveal: Option<f32>,
    /// Проверка обрыва: начало забега, своё молчание до.
    run_since: Option<f32>,
    /// Клиент: в этом забеге от хоста уже что-то пришло; до того — [`START_GRACE`] вместо [`LOST_AFTER`].
    heard_in_run: bool,
    cut_until: Option<f32>,
    cut_done: bool,
}

impl Presence {
    /// Смена хоста: до первого снимка нового — надпись, свой луноход стоит.
    pub fn begin_switch(&mut self, now: f32) {
        self.switching = true;
        // Обрыв — с первого раза: повторный ответ службы с тем же недоступным хостом не продлевает
        // ожидание, и забег кончается по [`ROOM_HOST_GONE`].
        self.gone_since.get_or_insert(now);
        // Адрес хоста уже есть: следующая просьба к службе — только если соединение не откроется.
        self.next_try = now + ROOM_RETRY;
    }

    /// Устройство молчит по проверке обрыва.
    pub fn cut(&self, now: f32) -> bool {
        self.cut_until.is_some_and(|until| now < until)
    }
}

/// Надписи на несколько секунд: «<имя> LEFT».
#[derive(Resource, Default, Debug)]
pub struct Notices(pub Vec<(String, f32)>);

impl Notices {
    pub fn push(&mut self, text: impl Into<String>, now: f32) {
        self.0.push((text.into(), now + 4.0));
    }
}

/// Хост: принятые возвраты, ждущие журнала и состава мира.
#[derive(Resource, Default)]
struct RejoinQueue(Vec<(PeerId, u8, u32)>);

fn in_run(state: &GameState) -> bool {
    matches!(state, GameState::Playing | GameState::Paused | GameState::GameOver)
}

/// Идёт сам забег: луноходы шлют состояние, хост — снимки. Только здесь молчание — обрыв.
fn playing(state: &GameState) -> bool {
    matches!(state, GameState::Playing | GameState::Paused)
}

/// Меню или лобби: связь следующего забега считается заново (запас начала забега, `run_since`).
fn forget_presence(mut presence: ResMut<Presence>, mut hold: ResMut<NetHold>) {
    *presence = Presence::default();
    hold.0 = false;
}

/// Имя игрока из лобби.
pub fn player_name(view: &LobbyView, player: u8) -> String {
    view.lobby.players.iter().find(|p| p.player == player).map_or_else(|| format!("PLAYER {}", player + 1), |p| p.name.clone())
}

/// Клиент: слышно ли хоста, возврат после обрыва, конец без хоста.
#[allow(clippy::too_many_arguments)]
fn watch_host(
    time: Res<Time<Real>>,
    role: Res<NetRole>,
    state: Res<State<GameState>>,
    link: Res<NetLink>,
    room: Res<Room>,
    rooms: Res<crate::rooms::client::Client>,
    view: Res<LobbyView>,
    (mut session, mut presence, mut hold, mut notices): (ResMut<Session>, ResMut<Presence>, ResMut<NetHold>, ResMut<Notices>),
    (mut packets, mut controls): (MessageReader<NetPacket>, MessageReader<NetControl>),
    (mut tracks, mut clock, mut curtain): (ResMut<Tracks>, ResMut<HostClock>, ResMut<Curtain>),
    mut requests: MessageWriter<RoomRequest>,
    mut world: RunWorld,
) {
    let now = time.elapsed_secs();
    if let Some(at) = presence.reveal
        && now >= at
    {
        presence.reveal = None;
        curtain.open(0.5);
    }
    // Экран конца забега — не забег: хост уже может быть в лобби и снимков не шлёт.
    let running = playing(state.get());
    if presence.run_since.is_none() && *state.get() == GameState::Playing {
        presence.run_since = Some(now);
        presence.heard = now;
        presence.heard_in_run = false;
    }
    if *role != NetRole::Client || !running {
        packets.read().count();
        for message in controls.read() {
            // «Вышел» объявляет только хост.
            if let Control::PlayerLeft { player } = message.control
                && *role == NetRole::Client
            {
                notices.push(format!("{} LEFT", player_name(&view, player)), now);
            }
        }
        presence.lost = false;
        hold.set_if_neq(NetHold(presence.switching && running));
        return;
    }
    for NetPacket(packet) in packets.read() {
        if session.host == Some(packet.peer) {
            presence.heard = now;
            presence.heard_in_run = true;
            if packet.channel == Channel::Datagram && presence.switching && session.status == NetStatus::Joined {
                // Первый снимок нового хоста: мир снова идёт.
                info!("Сеть: первый снимок хоста после возврата");
                presence.switching = false;
            }
        }
    }
    for message in controls.read() {
        if session.host != Some(message.peer) {
            continue;
        }
        presence.heard = now;
        match message.control {
            Control::Welcome { .. } => {
                // Возврат принят: буферы прошлых снимков не годятся (другие часы хоста).
                info!("Сеть: хост принял возврат, мир — под занавесом");
                session.rejoin = false;
                tracks.0.clear();
                *clock = HostClock::default();
                presence.gone_since = None;
                presence.reported = false;
                presence.mute_until = now + MUTE;
                presence.reveal = Some(now + 0.8);
                curtain.dim(1.0);
            }
            Control::PlayerLeft { player } => notices.push(format!("{} LEFT", player_name(&view, player)), now),
            _ => {}
        }
    }
    if presence.cut(now) {
        presence.lost = true;
        hold.set_if_neq(NetHold(true));
        return;
    }
    if session.host.is_none() && presence.gone_since.is_none() {
        info!("Сеть: соединения с хостом нет, возврат");
        presence.gone_since = Some(now);
        presence.next_try = now;
    }
    if let NetStatus::Failed(reason) = &session.status
        && session.rejoin
    {
        warn!("Сеть: вернуться не вышло: {reason}");
        notices.push("COULD NOT RETURN TO THE RUN", now);
        session.status = NetStatus::Waiting;
        session.rejoin = false;
        world.open_menu();
        return;
    }
    let quiet = if presence.heard_in_run { LOST_AFTER } else { START_GRACE };
    presence.lost = session.host.is_none() || now - presence.heard > quiet;
    hold.set_if_neq(NetHold(presence.lost || presence.switching));
    let in_room = matches!(*room, Room::InRoom { .. });
    if presence.lost && in_room && !presence.reported && rooms.welcomed() {
        presence.reported = true;
        link.send_service(ToService::HostLost);
    }
    let Some(since) = presence.gone_since else { return };
    if let Some(host) = session.host {
        // Соединение открылось, а ответа на `Rejoin` нет: закрыть и попробовать снова.
        if session.rejoin && now - since > 8.0 && now >= presence.next_try {
            warn!("Сеть: хост не ответил на возврат — новая попытка");
            presence.next_try = now + RETRY;
            link.disconnect(host, "no welcome");
        }
        return;
    }
    let limit = if in_room { ROOM_HOST_GONE } else { HOST_GONE };
    if now - since > limit && !world.busy() {
        warn!("Сеть: хоста нет {limit} с — конец забега");
        notices.push("THE HOST LEFT", now);
        presence.gone_since = None;
        world.open_menu();
        return;
    }
    if now < presence.next_try {
        return;
    }
    presence.next_try = now + if in_room { ROOM_RETRY } else { RETRY };
    session.rejoin = true;
    session.status = NetStatus::Waiting;
    if in_room {
        // Служба отдаст адрес текущего хоста (`RoomJoined` → `net::migrate`).
        if rooms.welcomed() || !rooms.connecting() {
            requests.write(RoomRequest::Reconnect);
        }
    } else if let Some(addr) = session.host_addr.clone() {
        link.connect(addr);
    }
}

/// Хост: `Rejoin`, принятый рукопожатием, — в очередь.
fn collect_rejoins(role: Res<NetRole>, mut controls: MessageReader<NetControl>, mut queue: ResMut<RejoinQueue>) {
    for message in controls.read() {
        if let Control::Rejoin { player, last_event_id, .. } = message.control
            && *role == NetRole::Host
        {
            queue.0.push((message.peer, player, last_event_id));
        }
    }
}

/// Хост: вернувшемуся — хвост у него (если новее), журнал после его последнего события, состав мира и
/// контрольная точка. Всё по порядку: события кадра уйдут ему следом (`flush_events`).
fn serve_rejoins(world: &mut World) {
    let queue = std::mem::take(&mut world.resource_mut::<RejoinQueue>().0);
    for (peer, player, last) in queue {
        let migration = world.resource::<super::migrate::Migration>();
        let migrating = migration.open();
        let mine = if migrating { migration.inherited() } else { world.resource::<EventLog>().last_seen() };
        let missed = world.resource::<Journal>().after(last);
        let list = super::snapshot::resync_list(world);
        let resync = {
            let types = world.resource::<EventTypes>();
            types.index_of::<Resync>().and_then(|index| {
                postcard::to_stdvec(&Resync(list.clone())).ok().map(|body| Event { event_id: 0, message: index, body })
            })
        };
        let point = checkpoint::build(world);
        let ask = last > mine && migrating;
        if ask {
            world.resource_mut::<super::migrate::Migration>().ask_tail(peer, mine);
        }
        let link = world.resource::<NetLink>();
        if ask {
            info!("Сеть: у игрока {player} событий больше ({last} > {mine}) — просим хвост");
            link.send(peer, &Control::NeedTail { after: mine });
        }
        for event in &missed {
            link.send(peer, event);
        }
        if let Some(resync) = &resync {
            link.send(peer, resync);
        }
        link.send(peer, &Control::Checkpoint(point));
        info!("Сеть: игроку {player} — пропущенных событий {}, сущностей {}", missed.len(), list.len());
    }
}

/// Хост: луноход игрока без связи стоит и не выбирается врагами.
#[allow(clippy::type_complexity)]
fn mark_absent(
    mut commands: Commands,
    time: Res<Time<Real>>,
    role: Res<NetRole>,
    session: Res<Session>,
    remotes: Res<Remotes>,
    state: Res<State<GameState>>,
    rovers: Query<(Entity, &Player, Has<Absent>), (With<Rover>, With<NetDriven>)>,
    mut since: Local<HashMap<Entity, f32>>,
) {
    if *role != NetRole::Host {
        return;
    }
    if !playing(state.get()) {
        // Конец забега и лобби: клиент `RoverState` не шлёт, это не обрыв. Следующий забег считает
        // запас начала заново: луноход тот же, а «появление» — новое.
        since.clear();
        for (entity, _, absent) in &rovers {
            if absent {
                commands.entity(entity).try_remove::<Absent>();
            }
        }
        return;
    }
    let now = time.elapsed_secs();
    since.retain(|entity, _| rovers.contains(*entity));
    for (entity, player, absent) in &rovers {
        let connected = session.players.values().any(|p| p.player == player.0);
        // С появления лунохода в забеге: пока его владелец строит мир, `RoverState` не идёт.
        let born = *since.entry(entity).or_insert(now);
        let fresh = match remotes.0.get(&player.0).filter(|remote| remote.received >= born) {
            Some(remote) => now - remote.received < LOST_AFTER,
            None => now - born < START_GRACE,
        };
        let away = !(connected && fresh);
        if away && !absent {
            info!("Сеть: игрок {} без связи — луноход стоит", player.0);
            commands.entity(entity).try_insert(Absent);
        } else if !away && absent {
            info!("Сеть: игрок {} снова на связи", player.0);
            commands.entity(entity).try_remove::<Absent>();
        }
    }
}

/// Хост: место не вернувшегося за 30 с освобождается, его луноход убирается, у всех надпись.
#[allow(clippy::too_many_arguments)]
fn drop_away(
    mut commands: Commands,
    time: Res<Time<Real>>,
    role: Res<NetRole>,
    state: Res<State<GameState>>,
    link: Res<NetLink>,
    view: Res<LobbyView>,
    mut session: ResMut<Session>,
    mut notices: ResMut<Notices>,
    rovers: Query<(Entity, &Player), With<Rover>>,
) {
    if *role != NetRole::Host || !in_run(state.get()) {
        return;
    }
    let now = time.elapsed_secs();
    let expired: Vec<u8> = session.away.iter().filter(|(_, (_, since))| now - since > SEAT_HOLD).map(|(player, _)| *player).collect();
    for player in expired {
        session.away.remove(&player);
        let name = player_name(&view, player);
        info!("Сеть: игрок {player} «{name}» не вернулся за {SEAT_HOLD} с — вышел");
        for (entity, number) in &rovers {
            if number.0 == player {
                commands.entity(entity).try_despawn();
            }
        }
        for peer in session.players.keys() {
            link.send(*peer, &Control::PlayerLeft { player });
        }
        notices.push(format!("{name} LEFT"), now);
    }
}

/// `SPACE_GUARD_NET_CUT=секунда,длина`: устройство рвёт все соединения и молчит.
#[allow(clippy::too_many_arguments)]
fn debug_cut(
    time: Res<Time<Real>>,
    link: Res<NetLink>,
    room: Res<Room>,
    mut session: ResMut<Session>,
    mut presence: ResMut<Presence>,
    mut requests: MessageWriter<RoomRequest>,
    mut exit: MessageWriter<AppExit>,
    mut quit: Local<bool>,
) {
    let now = time.elapsed_secs();
    let Some(since) = presence.run_since else { return };
    // `SPACE_GUARD_NET_QUIT_AT=секунд забега`: окно закрывается само (выход с `Leave`).
    if !*quit
        && let Some(at) = std::env::var("SPACE_GUARD_NET_QUIT_AT").ok().and_then(|text| text.trim().parse::<f32>().ok())
        && now - since >= at
    {
        *quit = true;
        warn!("Сеть: проверка — окно закрывается на {at} с забега");
        exit.write(AppExit::Success);
    }
    if let Some(until) = presence.cut_until
        && now >= until
    {
        presence.cut_until = None;
        link.set_sim(super::sim::NetSim::from_debug());
        info!("Сеть: проверка обрыва — связь снова есть");
        if matches!(*room, Room::InRoom { .. }) {
            requests.write(RoomRequest::Reconnect);
        }
        presence.gone_since = Some(now);
        presence.next_try = now;
        return;
    }
    if presence.cut_done {
        return;
    }
    let Some((at, length)) = crate::profile::debug_value("net.cut").and_then(|text| {
        let (at, length) = text.split_once(',')?;
        Some((at.trim().parse::<f32>().ok()?, length.trim().parse::<f32>().ok()?))
    }) else {
        presence.cut_done = true;
        return;
    };
    if now - since < at {
        return;
    }
    presence.cut_done = true;
    presence.cut_until = Some(now + length);
    warn!("Сеть: проверка обрыва — {length} с без связи");
    link.close_service();
    // Пакеты не ходят ни туда, ни обратно: к молчащему не подключиться и по старому адресу.
    link.set_sim(super::sim::NetSim { rtt_ms: 0.0, jitter_ms: 0.0, loss: 1.0 });
    let peers: Vec<PeerId> = session.players.keys().copied().chain(session.host).collect();
    for peer in peers {
        link.disconnect(peer, "cut");
    }
    session.rejoin = true;
}

/// Надпись сверху: состояние связи и короткие сообщения.
#[derive(Component)]
struct Banner;

fn spawn_banner(mut commands: Commands) {
    commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                top: Val::Percent(16.0),
                width: Val::Percent(100.0),
                justify_content: JustifyContent::Center,
                ..default()
            },
            GlobalZIndex(crate::fade::ABOVE_CURTAIN_Z),
            Pickable::IGNORE,
        ))
        .with_children(|parent| {
            parent.spawn((
                Banner,
                Text::new(""),
                TextFont { font_size: bevy::text::FontSize::Px(30.0), ..default() },
                TextColor(crate::run::TITLE_COLOR),
                TextShadow::default(),
                Visibility::Hidden,
            ));
        });
}

fn show_banner(
    time: Res<Time<Real>>,
    presence: Res<Presence>,
    state: Res<State<GameState>>,
    mut notices: ResMut<Notices>,
    mut banner: Query<(&mut Text, &mut Visibility), With<Banner>>,
) {
    let now = time.elapsed_secs();
    notices.0.retain(|(_, until)| *until > now);
    let running = in_run(state.get());
    let text = if running && presence.switching {
        Some("HOST CHANGE...".to_string())
    } else if running && presence.lost {
        Some("CONNECTION LOST...".to_string())
    } else {
        notices.0.last().map(|(text, _)| text.clone())
    };
    for (mut shown, mut visibility) in &mut banner {
        match &text {
            Some(text) => {
                if shown.0 != *text {
                    shown.0 = text.clone();
                }
                visibility.set_if_neq(Visibility::Inherited);
            }
            None => {
                visibility.set_if_neq(Visibility::Hidden);
            }
        }
    }
}

/// После возврата журнал пропущенного применяется разом: его взрывы и разрушения не звучат.
fn mute_replay(
    mut commands: Commands,
    time: Res<Time<Real>>,
    presence: Res<Presence>,
    fresh: Query<Entity, Added<bevy::audio::AudioPlayer>>,
) {
    if time.elapsed_secs() >= presence.mute_until {
        return;
    }
    for entity in &fresh {
        commands.entity(entity).try_despawn();
    }
}

/// Окно закрывается: службе — `Leave`, соединения закрываются сразу, не по таймауту.
fn leave_on_exit(mut exit: MessageReader<AppExit>, link: Res<NetLink>) {
    if exit.read().count() == 0 {
        return;
    }
    info!("Сеть: выход из игры — уходим из комнаты");
    link.send_service(ToService::Leave);
    link.close_blocking(std::time::Duration::from_millis(800));
}
