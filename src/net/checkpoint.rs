//! Контрольная точка забега (задача 7.1): раз в 2 с хост шлёт по «Управлению» то, что считает
//! только он: время забега, угрозу и директор волн, тревогу, таймер поезда, здоровье и флаги каждого
//! `NetId`, список игроков с ключами их узлов и номер последнего события. Положения — в снимках,
//! постоянные изменения — в журнале событий (`events::Journal`).
//!
//! Клиент применяет точку сразу: его угроза, волны и тревога совпадают с хостом, и, став хостом после
//! смены (`net::migrate`), он продолжает с ними. Последняя точка — ресурс [`LastCheckpoint`], список
//! игроков — [`Roster`]. Хост, уходящий в фон, отдаёт точку службе в `YieldHost` ([`build`]).

use bevy::prelude::*;

use super::direct::{NetControl, NetPoll, Session};
use super::events::{EventLog, Journal};
use super::link::NetLink;
use super::lobby::LobbyView;
use super::protocol::play::{Checkpoint, CheckpointEntity, Control, RosterEntry, flags};
use crate::frame::GameSet;
use crate::netplay::{NetId, NetRole, Replicated};
use crate::run::GameState;

/// Как часто хост шлёт точку, с.
pub const EVERY: f32 = 2.0;

/// Последняя контрольная точка: у хоста — отправленная, у клиента — пришедшая.
#[derive(Resource, Default, Debug, Clone)]
pub struct LastCheckpoint(pub Option<Checkpoint>);

/// Игроки забега с ключами узлов (из последней точки; у хоста — свои).
#[derive(Resource, Default, Debug, Clone)]
pub struct Roster(pub Vec<RosterEntry>);

/// Клиент: точка, пришедшая в этом кадре, ждёт применения.
#[derive(Resource, Default)]
struct Incoming(Option<Checkpoint>);

/// Плагин контрольной точки.
pub struct CheckpointPlugin;

impl Plugin for CheckpointPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<LastCheckpoint>()
            .init_resource::<Roster>()
            .init_resource::<Incoming>()
            .add_systems(
                Update,
                (
                    (receive, apply_incoming).chain().after(NetPoll).in_set(GameSet::Screens),
                    send_checkpoint.in_set(GameSet::Presentation),
                )
                    .run_if(resource_exists::<NetLink>),
            )
            .add_systems(Update, forget.in_set(GameSet::Reset));
    }
}

/// Новый мир: точки прошлого забега и журнал забываются.
fn forget(
    mut rebuilt: MessageReader<crate::run::WorldRebuilt>,
    mut last: ResMut<LastCheckpoint>,
    mut journal: ResMut<Journal>,
) {
    if rebuilt.read().last().is_some() {
        last.0 = None;
        journal.clear();
    }
}

/// Собрать контрольную точку из мира этого устройства.
pub fn build(world: &mut World) -> Checkpoint {
    let tick = (world.resource::<Time<Real>>().elapsed_secs_f64() * 1000.0) as u32;
    let survival_time = world.get_resource::<crate::combat::SurvivalTime>().map_or(0.0, |t| t.0);
    let (threat, wave, lull) = crate::waves::save_net(world);
    let alarm = world.get_resource::<crate::alarm::Alarm>().map_or([0.0; 3], |a| a.net_state());
    let train = crate::trains::save_net(world);
    let last_event_id = world.resource::<EventLog>().last_seen();
    let players = roster(world);
    let mut query = world.query::<(&NetId, &Replicated, Option<&crate::combat::Health>, Has<crate::coop::Downed>, Has<crate::repair::Repairing>)>();
    let entities = query
        .iter(world)
        .map(|(id, replicated, health, downed, repairing)| CheckpointEntity {
            id: id.0,
            kind: replicated.kind as u8,
            health: health.map_or(255, |h| (h.current / h.max.max(1e-3) * 255.0).round().clamp(0.0, 255.0) as u8),
            flags: if downed { flags::DOWNED } else { 0 } | if repairing { flags::REPAIRING } else { 0 },
        })
        .collect();
    let stats = world.get_resource::<crate::player_stats::PlayerStats>().copied().unwrap_or_default().to_wire();
    Checkpoint { tick, survival_time, threat, wave, lull, alarm, train, last_event_id, players, entities, stats }
}

/// Игроки забега: у хоста — он сам, подключённые и те, чьё место держится; у клиента — из точки.
fn roster(world: &World) -> Vec<RosterEntry> {
    if *world.resource::<NetRole>() != NetRole::Host {
        return world.resource::<Roster>().0.clone();
    }
    let session = world.resource::<Session>();
    let view = world.resource::<LobbyView>();
    let me = session.me.unwrap_or(0);
    let mut list: Vec<RosterEntry> = Vec::new();
    let mine = view.lobby.players.iter().find(|p| p.player == me);
    list.push(RosterEntry {
        player: me,
        name: mine.map_or_else(String::new, |p| p.name.clone()),
        device_class: super::device_class(&crate::profile::get().name),
        endpoint: session.endpoint.unwrap_or_default(),
    });
    let remote = session.players.values().chain(session.away.values().map(|(p, _)| p));
    for player in remote {
        list.push(RosterEntry { player: player.player, name: player.name.clone(), device_class: player.device_class, endpoint: player.endpoint });
    }
    list.sort_by_key(|entry| entry.player);
    list
}

/// Хост: раз в 2 с — точка всем; раз в 10 с — размер журнала в лог.
fn send_checkpoint(world: &mut World, mut wait: Local<f32>, mut logged: Local<f32>) {
    if *world.resource::<NetRole>() != NetRole::Host
        || !matches!(world.resource::<State<GameState>>().get(), GameState::Playing | GameState::Paused | GameState::GameOver)
    {
        return;
    }
    let dt = world.resource::<Time<Real>>().delta_secs();
    *wait -= dt;
    *logged += dt;
    if *logged >= 10.0 {
        *logged = 0.0;
        let journal = world.resource::<Journal>();
        info!("Сеть: журнал — {} событий, {} Б", journal.events.len(), journal.bytes);
    }
    if *wait > 0.0 {
        return;
    }
    *wait = EVERY;
    let point = build(world);
    world.resource_mut::<Roster>().0 = point.players.clone();
    let session = world.resource::<Session>();
    let link = world.resource::<NetLink>();
    for peer in session.players.keys() {
        link.send(*peer, &Control::Checkpoint(point.clone()));
    }
    world.resource_mut::<LastCheckpoint>().0 = Some(point);
}

/// Клиент: точка хоста ждёт применения до конца разбора сети.
fn receive(role: Res<NetRole>, mut controls: MessageReader<NetControl>, mut incoming: ResMut<Incoming>) {
    for message in controls.read() {
        if let Control::Checkpoint(point) = &message.control
            && *role == NetRole::Client
        {
            incoming.0 = Some(point.clone());
        }
    }
}

fn apply_incoming(world: &mut World) {
    let Some(point) = world.resource_mut::<Incoming>().0.take() else { return };
    let in_run = matches!(world.resource::<State<GameState>>().get(), GameState::Playing | GameState::Paused | GameState::GameOver);
    if !in_run || world.resource::<crate::run::Transition>().busy() {
        return;
    }
    apply(world, point);
}

/// Все числа точки — конечные, время, угроза, тревога и счёт — неотрицательные, игроков не больше
/// четырёх с номерами мест. Иначе точка не применяется: бесконечный таймер тревоги зациклил бы её спад.
fn sane(point: &Checkpoint) -> bool {
    let fine = |x: &f32| x.is_finite() && *x >= 0.0;
    let stats = point.stats.iter().all(|line| [line.dealt, line.taken, line.healed, line.alive].iter().all(fine));
    let max = super::protocol::MAX_PLAYERS;
    let players = point.players.len() <= usize::from(max) && point.players.iter().all(|entry| entry.player < max);
    let timers = point.lull.iter().chain(&point.train).all(|x| x.is_finite());
    [point.survival_time].iter().chain(&point.threat).chain(&point.alarm).all(fine) && timers && stats && players
}

/// Точка хоста — в мир этого устройства: время, угроза, волны, тревога, поезд; список игроков.
pub fn apply(world: &mut World, point: Checkpoint) {
    if !sane(&point) {
        warn!("Сеть: контрольная точка с недопустимыми числами — пропущена");
        return;
    }
    if let Some(mut survival) = world.get_resource_mut::<crate::combat::SurvivalTime>() {
        survival.0 = point.survival_time;
    }
    crate::waves::load_net(world, point.threat, point.wave, point.lull);
    if let Some(mut alarm) = world.get_resource_mut::<crate::alarm::Alarm>() {
        alarm.set_net_state(point.alarm);
    }
    crate::trains::load_net(world, point.train);
    if let Some(mut stats) = world.get_resource_mut::<crate::player_stats::PlayerStats>() {
        *stats = crate::player_stats::PlayerStats::from_wire(&point.stats);
    }
    forget_left_rovers(world, &point.players);
    world.resource_mut::<Roster>().0 = point.players.clone();
    world.resource_mut::<LastCheckpoint>().0 = Some(point);
}

/// Луноходы игроков, которых нет в составе хоста, убираются: их уход (`Gone`) мог прийти, пока этого
/// устройства не было на связи, а состав мира при возврате (`snapshot::Resync`) луноходов не касается.
/// Только если свой номер в составе есть: пустой или чужой список ничего не убирает.
fn forget_left_rovers(world: &mut World, players: &[RosterEntry]) {
    let me = world.resource::<Session>().me;
    if !players.iter().any(|entry| Some(entry.player) == me) {
        return;
    }
    let mut query = world.query_filtered::<&crate::player::Player, (With<crate::rover::Rover>, With<NetId>)>();
    let left: Vec<u8> = query.iter(world).map(|player| player.0).filter(|p| Some(*p) != me && players.iter().all(|e| e.player != *p)).collect();
    for player in left {
        info!("Сеть: игрока {player} нет в составе хоста — его луноход убран");
        super::events::RawEvent::apply(super::snapshot::Gone(super::snapshot::rover_id(crate::player::Player(player)).0), world);
    }
}
