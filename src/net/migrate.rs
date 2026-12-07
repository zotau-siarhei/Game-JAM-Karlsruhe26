//! Смена хоста (`room-server` 4.x). Решает служба комнат: она назначает хоста и эпоху и шлёт всем
//! `HostChanged` (или `RoomJoined` вернувшемуся) — сюда это приходит сообщением [`HostSwitch`].
//!
//! Новый хост ([`become_host`]):
//! - включает `authority()`: враги, жители и прочие реплицируемые теряют `NetDriven`, ИИ ведёт их от
//!   последних снимков, цели выбирает заново; угроза, волны, тревога и поезд — из последней
//!   контрольной точки (или точки из `YieldHost`);
//! - номера `NetId` и событий — новой эпохи: не пересекаются с прежними;
//! - ждёт возврата остальных (`Rejoin`) до 3 с, мир при этом стоит (`Time<Virtual>` на паузе),
//!   сверху «HOST CHANGE…». У вернувшегося событий может быть больше — он присылает хвост
//!   (`NeedTail` → `Tail`), новый хост применяет его и пересылает всем ([`events::adopt_event`]).
//!
//! Остальные переключаются на нового хоста клиентом: соединяются по адресу от службы и шлют
//! `Rejoin` (`net::rejoin`). Прежний хост, вернувшийся из фона или после обрыва, — так же клиентом
//! ([`become_client`]): его пакеты старой эпохи остальные отбрасывают.
//!
//! Хост, уходящий в фон (`AppLifecycle::Suspended`, звонок — `run::SystemPause`), сразу отдаёт роль:
//! `YieldHost` с контрольной точкой. Проверка без рук — `SPACE_GUARD_NET_YIELD_AT=секунд`.

use bevy::prelude::*;
use iroh::EndpointAddr;

use super::checkpoint::{self, Roster};
use super::direct::{NetControl, NetPoll, NetStatus, RemotePlayer, Session};
use super::events::{self, EventLog, Journal};
use super::link::{NetLink, PeerId};
use super::protocol::ToService;
use super::protocol::play::{Checkpoint, Control};
use super::rejoin::Presence;
use super::replica::{FIRST_COUNTER, Ids};
use super::rover_sync::Remotes;
use super::snapshot::{HostClock, Tracks};
use crate::frame::GameSet;
use crate::netplay::{Absent, NetDriven, NetRole, Replicated};
use crate::player::Player;
use crate::rooms::Room;
use crate::run::GameState;

/// Новый хост ждёт возврата остальных не дольше, с.
const WAIT_REJOINS: f32 = 3.0;
/// Клиент соединяется с новым хостом не сразу: тот должен успеть узнать о своей роли, с.
const CONNECT_DELAY: f32 = 0.3;

/// Служба назначила хоста комнаты (смена или подтверждение после возврата).
#[derive(Message, Debug, Clone)]
pub struct HostSwitch {
    pub epoch: u16,
    pub host: u8,
    pub addr: Option<EndpointAddr>,
    pub checkpoint: Option<Checkpoint>,
    /// Хост до смены (по данным службы у этого устройства).
    pub previous: Option<u8>,
}

/// Смена хоста у этого устройства.
#[derive(Resource, Default, Debug)]
pub struct Migration {
    /// Новый хост ждёт возврата этих игроков до `until`.
    active: bool,
    until: f32,
    waiting: Vec<u8>,
    /// Время забега остановлено сменой.
    paused: bool,
    /// Клиент: соединиться с новым хостом в этот момент.
    connect_at: Option<(f32, EndpointAddr)>,
    /// Клиент: последняя попытка соединиться с хостом и с каким.
    connected_at: Option<(f32, [u8; 32])>,
    yielded: bool,
    /// Новый хост: последнее событие прежней эпохи, которое он видел сам.
    inherited: u32,
    /// Новый хост: у кого попросил хвост журнала (`NeedTail`) и после какого события. Хвост
    /// принимается только от них и один раз.
    asked: Vec<(PeerId, u32)>,
}

impl Migration {
    /// Новый хост ещё собирает игроков (и хвосты их журналов).
    pub fn open(&self) -> bool {
        self.active
    }

    /// Последнее событие прежнего хоста, которое новый видел сам: у кого больше — шлёт хвост.
    pub fn inherited(&self) -> u32 {
        self.inherited
    }

    /// У игрока на соединении `peer` попрошен хвост после события `after`.
    pub fn ask_tail(&mut self, peer: PeerId, after: u32) {
        self.asked.push((peer, after));
    }

    /// Хвост от `peer`: после какого события его просили; `None` — не просили (или уже прислал).
    fn take_tail(&mut self, peer: PeerId) -> Option<u32> {
        let index = self.asked.iter().position(|(asked, _)| *asked == peer)?;
        Some(self.asked.swap_remove(index).1)
    }
}

/// Плагин смены хоста.
pub struct MigratePlugin;

impl Plugin for MigratePlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<HostSwitch>()
            .init_resource::<Migration>()
            .init_resource::<Switches>()
            .init_resource::<Tails>()
            .add_systems(OnEnter(GameState::Menu), forget_migration)
            .add_systems(OnEnter(GameState::Lobby), forget_migration)
            .add_systems(
                Update,
                (
                    (collect_switches, apply_switches).chain(),
                    (collect_tails, adopt_tails).chain(),
                    finish_window,
                    connect_later,
                    yield_host,
                )
                    .chain()
                    .after(NetPoll)
                    .in_set(GameSet::Screens)
                    .run_if(resource_exists::<NetLink>),
            );
    }
}

/// Меню или лобби (и после забега): смена хоста прошлого забега забыта, уход в фон снова отдаёт роль.
fn forget_migration(mut migration: ResMut<Migration>, mut time: ResMut<Time<Virtual>>) {
    if migration.paused {
        time.unpause();
    }
    *migration = Migration::default();
}

#[derive(Resource, Default)]
struct Switches(Vec<HostSwitch>);

/// Новый хост: хвосты чужих журналов.
#[derive(Resource, Default)]
struct Tails(Vec<super::protocol::play::Event>);

fn collect_switches(mut switches: MessageReader<HostSwitch>, mut queue: ResMut<Switches>) {
    queue.0.extend(switches.read().cloned());
}

fn apply_switches(world: &mut World) {
    let switches = std::mem::take(&mut world.resource_mut::<Switches>().0);
    for switch in switches {
        apply_switch(world, switch);
    }
}

fn apply_switch(world: &mut World, switch: HostSwitch) {
    let now = world.resource::<Time<Real>>().elapsed_secs();
    let role = *world.resource::<NetRole>();
    let me = world.resource::<Session>().me;
    world.resource::<NetLink>().set_epoch(switch.epoch);
    if let Some(point) = switch.checkpoint {
        checkpoint::apply(world, point);
    }
    if me == Some(switch.host) {
        if role == NetRole::Host {
            // Хост подтверждён (вернулся в службу, а смены не было): только эпоха.
            world.resource::<NetLink>().set_alive(Some(switch.epoch));
            return;
        }
        info!("Смена хоста: теперь хост — мы (эпоха {})", switch.epoch);
        become_host(world, switch.epoch, switch.previous, now);
        return;
    }
    let Some(addr) = switch.addr else {
        warn!("Смена хоста: служба не дала адреса хоста {}", switch.host);
        return;
    };
    if role == NetRole::Host {
        info!("Смена хоста: хост теперь игрок {}, мы — клиент", switch.host);
        become_client(world);
    }
    let session = world.resource::<Session>();
    if session.host.is_some() && session.host_id == Some(*addr.id.as_bytes()) {
        // Уже соединены с этим хостом.
        return;
    }
    info!("Смена хоста: переключаемся на игрока {} ({})", switch.host, super::link::describe(&addr));
    if let Some(old) = world.resource_mut::<Session>().host.take() {
        world.resource::<NetLink>().disconnect(old, "host changed");
    }
    {
        let mut session = world.resource_mut::<Session>();
        session.rejoin = true;
        session.status = NetStatus::Waiting;
        session.host_id = None;
    }
    world.resource_mut::<Presence>().begin_switch(now);
    let mut migration = world.resource_mut::<Migration>();
    // Соединение с этим хостом уже открывается (повторный ответ службы).
    if migration.connected_at.is_some_and(|(at, id)| now - at < 5.0 && id == *addr.id.as_bytes()) || migration.connect_at.is_some() {
        return;
    }
    migration.connect_at = Some((now + CONNECT_DELAY, addr));
}

/// Устройство становится хостом забега эпохи `epoch`.
pub fn become_host(world: &mut World, epoch: u16, previous: Option<u8>, now: f32) {
    world.insert_resource(NetRole::Host);
    {
        let link = world.resource::<NetLink>();
        link.set_alive(Some(epoch));
        link.set_epoch(epoch);
    }
    {
        let mut ids = world.resource_mut::<Ids>();
        ids.epoch = epoch as u8;
        ids.next = FIRST_COUNTER;
    }
    let inherited = world.resource::<EventLog>().last_seen();
    world.resource_mut::<EventLog>().start_epoch(epoch);
    // Реплицируемые теперь ведёт ИИ этого устройства; чужие луноходы ждут возврата владельцев.
    let mut query = world.query_filtered::<(Entity, Has<Player>), (With<Replicated>, With<NetDriven>)>();
    let driven: Vec<(Entity, bool)> = query.iter(world).collect();
    let mut taken = 0;
    for (entity, rover) in driven {
        if rover {
            world.entity_mut(entity).insert(Absent);
        } else {
            world.entity_mut(entity).remove::<NetDriven>();
            taken += 1;
        }
    }
    world.resource_mut::<Tracks>().0.clear();
    world.resource_mut::<Remotes>().0.clear();
    let roster = world.resource::<Roster>().0.clone();
    let me = world.resource::<Session>().me;
    let mut waiting = Vec::new();
    if let Some(old) = world.resource_mut::<Session>().host.take() {
        // Соединение с прежним хостом больше не нужно.
        world.resource::<NetLink>().disconnect(old, "host changed");
    }
    {
        let mut session = world.resource_mut::<Session>();
        session.rejoin = false;
        session.status = NetStatus::Joined;
        session.host_id = None;
        session.players.clear();
        session.away.clear();
        for entry in roster.iter().filter(|entry| Some(entry.player) != me) {
            let player = RemotePlayer {
                player: entry.player,
                name: entry.name.clone(),
                device_class: entry.device_class,
                session_token: 0,
                ready: true,
                endpoint: entry.endpoint,
            };
            session.away.insert(entry.player, (player, now));
            if Some(entry.player) != previous {
                waiting.push(entry.player);
            }
        }
    }
    let paused = {
        let mut time = world.resource_mut::<Time<Virtual>>();
        let was = time.is_paused();
        time.pause();
        !was
    };
    info!("Смена хоста: взято реплицируемых {taken}, ждём игроков {waiting:?} до {WAIT_REJOINS} с");
    *world.resource_mut::<Migration>() = Migration { active: true, until: now + WAIT_REJOINS, waiting, paused, inherited, ..default() };
    world.resource_mut::<Presence>().switching = true;
}

/// Прежний хост становится клиентом: мир ведёт новый хост, свои реплицируемые — по его снимкам.
pub fn become_client(world: &mut World) {
    world.insert_resource(NetRole::Client);
    world.resource::<NetLink>().set_alive(None);
    let mut query = world.query_filtered::<Entity, (With<Replicated>, Without<NetDriven>, Without<crate::player::LocalPlayer>)>();
    let own: Vec<Entity> = query.iter(world).collect();
    for entity in own {
        world.entity_mut(entity).insert(NetDriven).remove::<Absent>();
    }
    let mut query = world.query_filtered::<Entity, With<Absent>>();
    let absent: Vec<Entity> = query.iter(world).collect();
    for entity in absent {
        world.entity_mut(entity).remove::<Absent>();
    }
    let peers: Vec<_> = world.resource::<Session>().players.keys().copied().collect();
    for peer in peers {
        world.resource::<NetLink>().disconnect(peer, "host changed");
    }
    {
        let mut session = world.resource_mut::<Session>();
        session.players.clear();
        session.away.clear();
    }
    world.resource_mut::<Remotes>().0.clear();
    world.resource_mut::<Tracks>().0.clear();
    *world.resource_mut::<HostClock>() = HostClock::default();
    let mut log = world.resource_mut::<EventLog>();
    log.last_applied = log.last_seen();
    let mut migration = world.resource_mut::<Migration>();
    if migration.paused {
        migration.paused = false;
        migration.active = false;
        world.resource_mut::<Time<Virtual>>().unpause();
    }
}

/// Новый хост: все вернулись или ждать больше нечего — мир снова идёт.
fn finish_window(
    time: Res<Time<Real>>,
    session: Res<Session>,
    mut migration: ResMut<Migration>,
    mut presence: ResMut<Presence>,
    mut virtual_time: ResMut<Time<Virtual>>,
) {
    if !migration.active {
        return;
    }
    let back = migration.waiting.iter().all(|player| session.players.values().any(|p| p.player == *player));
    if !back && time.elapsed_secs() < migration.until {
        return;
    }
    info!("Смена хоста: забег продолжается (вернулись все: {back})");
    migration.active = false;
    presence.switching = false;
    if migration.paused {
        migration.paused = false;
        virtual_time.unpause();
    }
}

/// Клиент: соединение с новым хостом.
fn connect_later(time: Res<Time<Real>>, link: Res<NetLink>, mut migration: ResMut<Migration>) {
    let Some((at, addr)) = migration.connect_at.clone() else { return };
    if time.elapsed_secs() >= at {
        migration.connect_at = None;
        migration.connected_at = Some((at, *addr.id.as_bytes()));
        link.connect(addr);
    }
}

/// Хвосты журналов: клиент отдаёт свой по просьбе нового хоста, новый хост собирает пришедшие.
fn collect_tails(
    role: Res<NetRole>,
    link: Res<NetLink>,
    journal: Res<Journal>,
    mut controls: MessageReader<NetControl>,
    mut tails: ResMut<Tails>,
    mut migration: ResMut<Migration>,
) {
    for message in controls.read() {
        match &message.control {
            Control::NeedTail { after } if *role == NetRole::Client => {
                let tail = journal.after(*after);
                info!("Смена хоста: хост просит хвост после {after} — {} событий", tail.len());
                link.send(message.peer, &Control::Tail(tail));
            }
            Control::Tail(events) if *role == NetRole::Host => {
                // Хвост — только ответ на свою просьбу при смене хоста и только события после запрошенного.
                let Some(after) = migration.take_tail(message.peer) else {
                    warn!("Смена хоста: хвост журнала без просьбы — отброшен");
                    continue;
                };
                tails.0.extend(events.iter().filter(|event| event.event_id > after).cloned());
            }
            _ => {}
        }
    }
}

fn adopt_tails(world: &mut World) {
    let mut tail = std::mem::take(&mut world.resource_mut::<Tails>().0);
    if tail.is_empty() {
        return;
    }
    tail.sort_by_key(|event| event.event_id);
    let count = tail.len();
    let adopted = tail.into_iter().filter(|event| events::adopt_event(world, event.clone())).count();
    info!("Смена хоста: хвост чужого журнала — {count} событий, новых {adopted}");
}

/// Хост уходит в фон или его прерывает звонок: роль — другому сразу, с контрольной точкой.
fn yield_host(world: &mut World) {
    let in_run = matches!(world.resource::<State<GameState>>().get(), GameState::Playing | GameState::Paused);
    if *world.resource::<NetRole>() != NetRole::Host || !matches!(*world.resource::<Room>(), Room::InRoom { .. }) || !in_run {
        return;
    }
    let lifecycle = world
        .resource::<Messages<bevy::window::AppLifecycle>>()
        .iter_current_update_messages()
        .any(|event| *event == bevy::window::AppLifecycle::Suspended);
    let call = !world.resource::<Messages<crate::run::SystemPause>>().is_empty();
    let debug = std::env::var("SPACE_GUARD_NET_YIELD_AT")
        .ok()
        .and_then(|text| text.trim().parse::<f32>().ok())
        .is_some_and(|at| world.resource::<crate::combat::SurvivalTime>().0 >= at);
    if world.resource::<Migration>().yielded || !(lifecycle || call || debug) {
        return;
    }
    world.resource_mut::<Migration>().yielded = true;
    let point = checkpoint::build(world);
    let bytes = postcard::to_stdvec(&point).unwrap_or_default();
    info!("Смена хоста: уходим в фон — роль другому, контрольная точка {} Б", bytes.len());
    world.resource::<NetLink>().send_service(ToService::YieldHost { checkpoint: bytes });
}
