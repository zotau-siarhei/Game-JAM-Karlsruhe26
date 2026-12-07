//! Снимки мира и реплицируемые сущности.
//!
//! Хост:
//! - в конце кадра ([`assign_ids`], `NetSend::Assign`) даёт номер `NetId` каждой новой сущности с
//!   `Replicated` и шлёт клиентам событие появления [`Appear`] — до событий кадра о ней;
//! - исчезнувшую сущность ([`report_gone`], после сбора событий кадра: `Died` о ней уходит раньше)
//!   объявляет событием [`Gone`];
//! - 20 раз в секунду ([`send_snapshots`]) собирает каждому клиенту снимок по его интересу
//!   ([`interest`]: до 180 м — каждый снимок, 180–350 м — 4 раза в секунду, дальше — нет) и режет
//!   его на самодостаточные датаграммы (`protocol::play::split_snapshot`).
//!
//! Клиент:
//! - [`Appear`] ставит сущность функцией спавна её модуля (`netplay::ReplicaSpawners`), с меткой
//!   `NetDriven`: ИИ и езда её не двигают; [`Gone`] убирает её в конце кадра (`Last`), чтобы читатели
//!   `Died` этого кадра ещё застали её компоненты;
//! - снимки ложатся в буфер [`Track`] по времени хоста; [`follow_snapshots`] ставит сущность в момент
//!   «сейчас − задержка» ([`HostClock`]: два интервала снимков плюс разброс прихода, 100–250 мс), при
//!   нехватке снимков — экстраполяция до 200 мс; расхождение с новыми снимками гасится за ~150 мс,
//!   дальше 4 м — телепорт. Здоровье и флаги — из последнего снимка.

use std::collections::{HashMap, VecDeque};

use bevy::ecs::system::SystemState;
use bevy::prelude::*;

use super::direct::{NetPacket, NetPoll, Session};
use super::events::{EventTypes, NetSend, Outbox, RawEvent, register_raw};
use super::link::NetLink;
use super::protocol::play::{
    Channel, EntityState, RoverExtra, SNAPSHOT_RATE, Snapshot, dequantize_angle, dequantize_pos, dequantize_vel, flags,
    quantize_angle, quantize_pos, quantize_vel, split_snapshot,
};
use super::replica::Ids;
use crate::combat::Health;
use crate::frame::GameSet;
use crate::netplay::{EntityIds, NetDriven, NetId, NetRole, ReplicaKind, ReplicaSpawners, Replicated, SpawnReplica};
use crate::player::{InputWrite, Player, PlayerInput};
use crate::rover::RoverMotion;
use crate::run::GameState;
use crate::terrain::Terrain;
use crate::weapons::CurrentWeapon;

/// Ближе — каждый снимок, м.
pub const NEAR: f32 = 180.0;
/// Ближе — 4 раза в секунду (мини-карта), дальше — не шлётся, м.
pub const FAR: f32 = 350.0;
/// Дальний пояс — каждый этот снимок: 20 / 5 = 4 Гц.
const FAR_EVERY: u32 = 5;
/// Пределы задержки показа, с.
const DELAY: (f32, f32) = (0.1, 0.25);
/// Экстраполяция без снимков не дольше, с.
const EXTRAPOLATE: f32 = 0.2;
/// Расхождение гасится с такой постоянной времени, с.
const SMOOTH: f32 = 0.05;
/// Расхождение больше — телепорт, м.
const TELEPORT: f32 = 4.0;
/// Разброс прихода забывается с такой постоянной времени, с: за 2 с — почти до нуля.
const SPREAD_DECAY: f32 = 0.5;
/// Часы хоста оцениваются по снимкам за столько последних секунд своего времени, с.
const CLOCK_WINDOW: f64 = 2.0;
/// Приходов в окне часов не больше: 2 с × 20 снимков × частей с запасом.
const CLOCK_SAMPLES: usize = 512;
/// Реплицируемых у клиента не больше: врагов, жителей и ящиков в забеге — сотни.
const MAX_REPLICAS: usize = 4096;
/// Координаты из пакета по модулю меньше, м: дальше мира нет.
const WORLD_LIMIT: f32 = 1.0e6;
/// Снимок с часами хоста дальше оценки вперёд — ошибочный, с: иначе его тик навсегда стал бы
/// «последним» у сущностей, и здоровье с флагами больше не менялись бы.
const CLOCK_AHEAD: f64 = 30.0;

/// Плагин снимков и реплицируемых.
pub struct SnapshotPlugin;

impl Plugin for SnapshotPlugin {
    fn build(&self, app: &mut App) {
        register_raw::<Appear>(app);
        register_raw::<Gone>(app);
        register_raw::<Resync>(app);
        app.init_resource::<Tracks>()
            .init_resource::<HostClock>()
            .init_resource::<SendState>()
            .init_resource::<SnapshotStats>()
            .add_systems(
                Last,
                (
                    assign_ids.in_set(NetSend::Assign),
                    report_gone.in_set(NetSend::Flush).before(super::events::flush_events),
                    send_snapshots.in_set(NetSend::Flush).after(super::events::flush_events),
                    despawn_gone,
                )
                    .run_if(resource_exists::<NetLink>),
            )
            .add_systems(
                Update,
                (
                    (reset_replicas.in_set(GameSet::Reset), receive_snapshots.after(NetPoll).in_set(GameSet::Screens)),
                    follow_snapshots.after(crate::player::latch_shots).in_set(InputWrite),
                    log_traffic.in_set(GameSet::Presentation),
                )
                    .run_if(resource_exists::<NetLink>),
            );
    }
}

/// Событие появления реплицируемой сущности.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Appear(pub SpawnReplica);

/// Событие исчезновения реплицируемой сущности.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Gone(pub u32);

/// Состав мира хоста для вернувшегося игрока (`net::rejoin`): все живые реплицируемые, кроме
/// луноходов. Клиент ставит недостающие и убирает те, которых у хоста больше нет. Шлётся только ему,
/// с номером события 0: применяется всегда и номер последнего события не двигает.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Resync(pub Vec<SpawnReplica>);

impl RawEvent for Resync {
    fn apply(self, world: &mut World) {
        let wanted: std::collections::HashSet<u32> = self.0.iter().map(|spawn| spawn.id).collect();
        let stale: Vec<NetId> = {
            let mut query = world.query::<(&NetId, Has<Player>)>();
            query.iter(world).filter(|(id, rover)| !*rover && !wanted.contains(&id.0)).map(|(id, _)| *id).collect()
        };
        let fresh: Vec<(u32, u8)> = self.0.iter().filter(|s| world.resource::<Ids>().entity(NetId(s.id)).is_none()).map(|s| (s.id, s.kind)).collect();
        let (gone, appeared) = (stale.len(), fresh.len());
        debug!("Сеть: состав мира — новые (номер, вид): {fresh:?}, убраны: {stale:?}");
        for id in stale {
            Gone(id.0).apply(world);
        }
        for spawn in self.0 {
            Appear(spawn).apply(world);
        }
        info!("Сеть: состав мира от хоста — убрано {gone}, поставлено {appeared}");
    }
}

/// Хост: состав мира для [`Resync`] — что сейчас видят клиенты, кроме луноходов.
pub fn resync_list(world: &mut World) -> Vec<SpawnReplica> {
    let mut query = world.query_filtered::<(&NetId, &Replicated, &GlobalTransform, Has<crate::interceptor::Gadfly>), Without<Player>>();
    query
        .iter(world)
        .map(|(id, replicated, transform, gadfly)| {
            let kind = if gadfly && replicated.kind == ReplicaKind::Interceptor { ReplicaKind::Gadfly } else { replicated.kind };
            let (_, rotation, pos) = transform.to_scale_rotation_translation();
            SpawnReplica { id: id.0, kind: kind as u8, pos: pos.to_array(), heading: heading_of(rotation), aux: replicated.aux }
        })
        .collect()
}

/// Клиент: сущность исчезла у хоста и уберётся в конце кадра.
#[derive(Component)]
struct Leaving;

impl RawEvent for Appear {
    fn apply(self, world: &mut World) {
        let spawn = self.0;
        let id = NetId(spawn.id);
        // Номера луноходов — по игрокам: их ставит лобби, не событие.
        let rover = spawn.id & 0x00FF_FFFF < super::replica::FIRST_COUNTER;
        let place = spawn.pos.iter().all(|x| x.is_finite() && x.abs() < WORLD_LIMIT) && spawn.heading.is_finite();
        if rover || !place || world.resource::<Ids>().entity(id).is_some() {
            return;
        }
        if world.resource::<Ids>().len() >= MAX_REPLICAS {
            warn!("Сеть: реплицируемых уже {MAX_REPLICAS} — новая не ставится");
            return;
        }
        let Some(kind) = ReplicaKind::from_u8(spawn.kind) else { return };
        let Some(spawner) = world.get_resource::<ReplicaSpawners>().and_then(|s| s.get(kind)) else {
            warn!("Сеть: нет спавна для {kind:?}");
            return;
        };
        let Some(entity) = spawner(world, &spawn) else { return };
        if let Ok(mut e) = world.get_entity_mut(entity) {
            e.insert((id, NetDriven));
        }
        world.resource_mut::<Ids>().bind(id, entity);
    }
}

impl RawEvent for Gone {
    fn apply(self, world: &mut World) {
        let id = NetId(self.0);
        // Свой луноход ведёт это устройство: его не убирает и хост.
        let local = world.resource::<Ids>().entity(id).is_some_and(|entity| world.get::<crate::player::LocalPlayer>(entity).is_some());
        if local {
            return;
        }
        let Some(entity) = world.resource_mut::<Ids>().unbind(id) else { return };
        world.resource_mut::<Tracks>().0.remove(&id);
        if let Ok(mut e) = world.get_entity_mut(entity) {
            e.insert(Leaving);
        }
    }
}

/// Мир перестроен: номера и буферы прошлого мира забываются, остаются только луноходы.
fn reset_replicas(
    mut rebuilt: MessageReader<crate::run::WorldRebuilt>,
    mut ids: ResMut<Ids>,
    mut tracks: ResMut<Tracks>,
    mut clock: ResMut<HostClock>,
) {
    if rebuilt.read().last().is_some() {
        ids.reset();
        tracks.0.retain(|id, _| id.0 & 0x00FF_FFFF < super::replica::FIRST_COUNTER);
        *clock = HostClock::default();
    }
}

/// Номер лунохода игрока: постоянный, одинаковый у всех устройств и при любой эпохе хоста.
pub fn rover_id(player: Player) -> NetId {
    NetId::new(0, u32::from(player.0))
}

/// Номера новым реплицируемым. Луноходы получают номер по игроку и у клиента (их ставит лобби),
/// остальное — только хост, с событием появления.
#[allow(clippy::too_many_arguments)]
fn assign_ids(
    mut commands: Commands,
    role: Res<NetRole>,
    state: Res<State<GameState>>,
    next: Res<NextState<GameState>>,
    mut ids: ResMut<Ids>,
    types: Res<EventTypes>,
    mut out: ResMut<Outbox>,
    fresh: Query<(Entity, &Replicated, &GlobalTransform, Option<&Player>, Has<crate::interceptor::Gadfly>), Without<NetId>>,
) {
    // Сущности мира лобби (возврат после забега перестраивает мир в кадре заказа) номеров не получают.
    if !crate::run::coming_state(&state, &next).in_run() {
        return;
    }
    let mut issued = 0;
    for (entity, replicated, transform, player, gadfly) in &fresh {
        if let Some(player) = player {
            let id = rover_id(*player);
            commands.entity(entity).insert(id);
            ids.bind(id, entity);
            continue;
        }
        if *role != NetRole::Host {
            continue;
        }
        let id = ids.issue();
        commands.entity(entity).insert(id);
        ids.bind(id, entity);
        let kind = if gadfly && replicated.kind == ReplicaKind::Interceptor { ReplicaKind::Gadfly } else { replicated.kind };
        let (_, rotation, pos) = transform.to_scale_rotation_translation();
        out.push(
            &types,
            &Appear(SpawnReplica { id: id.0, kind: kind as u8, pos: pos.to_array(), heading: heading_of(rotation), aux: replicated.aux }),
        );
        issued += 1;
    }
    if issued > 0 {
        debug!("Сеть: новых реплицируемых {issued}, всего {}", ids.len());
    }
}

/// Курс по повороту: ноль — нос на −Z.
pub fn heading_of(rotation: Quat) -> f32 {
    let forward = rotation * Vec3::NEG_Z;
    (-forward.x).atan2(-forward.z)
}

/// Хост: исчезнувшие реплицируемые — событием, после событий кадра о них.
fn report_gone(
    role: Res<NetRole>,
    mut removed: RemovedComponents<NetId>,
    mut ids: ResMut<Ids>,
    types: Res<EventTypes>,
    mut out: ResMut<Outbox>,
) {
    for entity in removed.read() {
        let Some(id) = ids.unbind_entity(entity) else { continue };
        if *role == NetRole::Host {
            out.push(&types, &Gone(id.0));
        }
    }
}

/// Клиент: сущности, исчезнувшие у хоста, — в конце кадра.
fn despawn_gone(mut commands: Commands, gone: Query<Entity, With<Leaving>>) {
    for entity in &gone {
        commands.entity(entity).try_despawn();
    }
}

/// Хост: когда слать следующий снимок и прошлые положения для скорости.
#[derive(Resource, Default)]
struct SendState {
    wait: f32,
    count: u32,
    last: HashMap<NetId, (Vec3, f32)>,
}

/// Счётчик байт снимков для лога раз в 10 с.
#[derive(Resource, Default)]
pub struct SnapshotStats {
    pub bytes: u64,
    pub parts: u64,
    pub received: u64,
    /// Клиент: кадры сущностей, стоявших дольше экстраполяции без снимков, и телепорты.
    pub stalls: u64,
    pub teleports: u64,
    /// Клиент: показов сущностей (сущность × кадр), а не кадров.
    pub shown: u64,
    timer: f32,
    /// Кадров за 10 с и самый долгий кадр, с.
    frames: u64,
    longest: f32,
}

/// Слать ли сущность на расстоянии `distance` в снимке номер `index`.
pub fn interest(distance: f32, index: u32) -> bool {
    if distance < NEAR {
        true
    } else if distance < FAR {
        index.is_multiple_of(FAR_EVERY)
    } else {
        false
    }
}

/// Хост: снимок каждому клиенту по его интересу, 20 раз в секунду.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn send_snapshots(
    role: Res<NetRole>,
    state: Res<State<GameState>>,
    time: Res<Time<Real>>,
    link: Res<NetLink>,
    session: Res<Session>,
    mut send: ResMut<SendState>,
    mut stats: ResMut<SnapshotStats>,
    entities: Query<(
        &NetId,
        &Replicated,
        &GlobalTransform,
        Option<&Health>,
        Has<crate::coop::Downed>,
        Has<crate::repair::Repairing>,
        Option<&PlayerInput>,
        Option<&CurrentWeapon>,
        Option<&Player>,
    )>,
) {
    if *role != NetRole::Host || !matches!(state.get(), GameState::Playing | GameState::Paused | GameState::GameOver) {
        return;
    }
    send.wait -= time.delta_secs();
    if send.wait > 0.0 {
        return;
    }
    send.wait = (send.wait + 1.0 / SNAPSHOT_RATE).max(0.0);
    send.count = send.count.wrapping_add(1);
    let now = time.elapsed_secs();
    let tick = (time.elapsed_secs_f64() * 1000.0) as u32;
    let mut all: Vec<(Vec3, EntityState)> = Vec::with_capacity(entities.iter().len());
    let mut rovers: HashMap<u8, Vec3> = HashMap::new();
    let mut last = std::mem::take(&mut send.last);
    for (id, replicated, transform, health, downed, repairing, input, weapon, player) in &entities {
        let (_, rotation, pos) = transform.to_scale_rotation_translation();
        let vel = match last.get(id) {
            Some((before, at)) if now > *at => (pos - *before) / (now - at),
            _ => Vec3::ZERO,
        };
        send.last.insert(*id, (pos, now));
        if let Some(player) = player {
            rovers.insert(player.0, pos);
        }
        let mut flag = 0;
        if downed {
            flag |= flags::DOWNED;
        }
        if repairing {
            flag |= flags::REPAIRING;
        }
        if input.is_some_and(|i| i.firing) {
            flag |= flags::FIRING;
        }
        let health = health.map_or(255, |h| (h.current / h.max.max(1e-3) * 255.0).round().clamp(0.0, 255.0) as u8);
        let rover = player.zip(input).map(|(_, input)| RoverExtra {
            weapon: weapon.map_or(0, |w| weapon_index(*w)),
            // Прицел — от лунохода: центр квантования ещё не известен.
            aim: quantize_pos(input.aim.to_array(), pos.to_array()),
            shot_seq: input.shot_seq,
        });
        all.push((
            pos,
            EntityState {
                id: id.0,
                kind: replicated.kind as u8,
                pos: [0; 3],
                heading: quantize_angle(heading_of(rotation)),
                vel: quantize_vel(vel.to_array()),
                health,
                flags: flag,
                rover,
            },
        ));
    }
    last.clear();
    for (peer, player) in &session.players {
        let Some(center) = rovers.get(&player.player).copied() else { continue };
        let center_a = center.to_array();
        let chosen: Vec<EntityState> = all
            .iter()
            .filter(|(pos, _)| interest(pos.with_y(0.0).distance(center.with_y(0.0)), send.count))
            .map(|(pos, state)| {
                let mut state = *state;
                state.pos = quantize_pos(pos.to_array(), center_a);
                if let Some(rover) = &mut state.rover {
                    let aim = dequantize_pos(rover.aim, pos.to_array());
                    rover.aim = quantize_pos(aim, center_a);
                }
                state
            })
            .collect();
        for part in split_snapshot(tick, center_a, &chosen) {
            stats.bytes += postcard::experimental::serialized_size(&part).unwrap_or(0) as u64 + 7;
            stats.parts += 1;
            link.send(*peer, &part);
        }
    }
}

fn weapon_index(weapon: CurrentWeapon) -> u8 {
    CurrentWeapon::ALL.iter().position(|w| *w == weapon).unwrap_or(0) as u8
}

fn weapon_from(index: u8) -> CurrentWeapon {
    CurrentWeapon::ALL.get(index as usize).copied().unwrap_or_default()
}

/// Раз в 10 с — байты снимков в лог.
fn log_traffic(
    time: Res<Time<Real>>,
    role: Res<NetRole>,
    mut stats: ResMut<SnapshotStats>,
    ids: Res<Ids>,
    rovers: Query<(&Player, &GlobalTransform), With<crate::rover::Rover>>,
    window: Option<Single<&Window, With<bevy::window::PrimaryWindow>>>,
) {
    stats.timer += time.delta_secs();
    stats.frames += 1;
    stats.longest = stats.longest.max(time.delta_secs());
    if stats.timer < 10.0 {
        return;
    }
    let seconds = std::mem::take(&mut stats.timer);
    let focused = window.is_some_and(|w| w.focused);
    info!(
        "Сеть: кадров за {seconds:.1} с — {} ({:.0} в секунду), самый долгий {:.0} мс, окно {}",
        stats.frames,
        stats.frames as f32 / seconds,
        stats.longest * 1000.0,
        if focused { "в фокусе" } else { "не в фокусе" }
    );
    stats.frames = 0;
    stats.longest = 0.0;
    let mut places: Vec<(u8, Vec3)> = rovers.iter().map(|(p, t)| (p.0, t.translation())).collect();
    places.sort_by_key(|(p, _)| *p);
    let places: Vec<String> = places.iter().map(|(p, at)| format!("{p}: {:.1} {:.1}", at.x, at.z)).collect();
    info!("Сеть: луноходы — {}", places.join(", "));
    match *role {
        NetRole::Host => info!(
            "Сеть: снимки — {} Б за 10 с ({:.1} КБ/с), частей {}, реплицируемых {} (луноходов {})",
            stats.bytes,
            stats.bytes as f32 / 10240.0,
            stats.parts,
            ids.len(),
            ids.rovers()
        ),
        NetRole::Client => info!(
            "Сеть: принято частей снимков за 10 с — {}, сущностей {} (луноходов {}); показов сущностей {}, из них стоя без снимков {}, телепортов {}",
            stats.received,
            ids.len(),
            ids.rovers(),
            stats.shown,
            stats.stalls,
            stats.teleports
        ),
        NetRole::Offline => {}
    }
    stats.bytes = 0;
    stats.parts = 0;
    stats.received = 0;
    stats.stalls = 0;
    stats.teleports = 0;
    stats.shown = 0;
}

/// Клиент: оценка часов хоста и задержки показа.
#[derive(Resource, Debug, Default, Clone)]
pub struct HostClock {
    /// Время хоста минус своё при самом быстром приходе за [`CLOCK_WINDOW`], с.
    offset: Option<f64>,
    /// Насколько снимки приходят позже самого быстрого, с: растёт сразу, забывается за ~2 с.
    spread: f32,
    /// Недавние приходы: своё время и «время хоста минус своё».
    recent: VecDeque<(f64, f64)>,
}

impl HostClock {
    /// Снимок с временем хоста `host` пришёл в своё время `local`.
    ///
    /// Своё время — начало кадра, поэтому снимки, пришедшие за долгий кадр (игра стояла секунды),
    /// выглядят пришедшими раньше, чем на деле. Самый быстрый приход за всё время такой выброс
    /// запомнил бы навсегда: показ ушёл бы в будущее хоста, и всё стояло бы без снимков до конца
    /// забега. Окно в [`CLOCK_WINDOW`] его забывает.
    pub fn observe(&mut self, host: f64, local: f64) {
        let d = host - local;
        self.recent.push_back((local, d));
        while self.recent.front().is_some_and(|(at, _)| *at < local - CLOCK_WINDOW) || self.recent.len() > CLOCK_SAMPLES {
            self.recent.pop_front();
        }
        let offset = self.recent.iter().map(|(_, d)| *d).fold(d, f64::max);
        self.offset = Some(offset);
        self.spread = self.spread.max((offset - d) as f32);
    }

    /// Время хоста `host` намного впереди оценки часов ([`CLOCK_AHEAD`]).
    pub fn far_ahead(&self, host: f64, local: f64) -> bool {
        self.offset.is_some_and(|offset| host - local - offset > CLOCK_AHEAD)
    }

    /// Разброс забывается.
    pub fn decay(&mut self, dt: f32) {
        self.spread *= (-dt / SPREAD_DECAY).exp();
    }

    /// Задержка показа: два интервала снимков плюс разброс, в пределах 100–250 мс.
    pub fn delay(&self) -> f32 {
        (2.0 / SNAPSHOT_RATE + self.spread).clamp(DELAY.0, DELAY.1)
    }

    /// Какое время хоста показывать сейчас.
    pub fn render_time(&self, local: f64) -> Option<f64> {
        Some(local + self.offset? - f64::from(self.delay()))
    }
}

/// Один снимок сущности в буфере.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    /// Время хоста, с.
    pub t: f64,
    pub pos: Vec3,
    pub heading: f32,
    pub vel: Vec3,
}

/// Буфер снимков одной сущности по времени хоста.
#[derive(Debug, Default, Clone)]
pub struct Track {
    samples: VecDeque<Sample>,
    /// Расхождение показанного с буфером: гасится за ~150 мс.
    error: Vec3,
    /// Здоровье и флаги последнего по времени снимка.
    pub health: u8,
    pub flags: u8,
    pub rover: Option<RoverExtra>,
    /// Прицел лунохода из последнего снимка, в координатах мира.
    pub aim: Vec3,
    latest: f64,
    /// Сколько раз расхождение оказалось больше [`TELEPORT`].
    pub teleports: u32,
}

impl Track {
    /// Положение и курс в момент хоста `t`: между снимками — линейно, после последнего —
    /// экстраполяция до [`EXTRAPOLATE`], до первого — первый.
    pub fn at(&self, t: f64) -> Option<(Vec3, f32)> {
        let first = self.samples.front()?;
        if t <= first.t {
            return Some((first.pos, first.heading));
        }
        for pair in self.samples.iter().zip(self.samples.iter().skip(1)) {
            let (a, b) = pair;
            if t <= b.t {
                let k = ((t - a.t) / (b.t - a.t).max(1e-6)) as f32;
                return Some((a.pos.lerp(b.pos, k), lerp_angle(a.heading, b.heading, k)));
            }
        }
        let last = self.samples.back()?;
        let ahead = ((t - last.t) as f32).min(EXTRAPOLATE);
        Some((last.pos + last.vel * ahead, last.heading))
    }

    /// Новый снимок: переставленный ложится на своё место, повтор отбрасывается. Если он меняет
    /// показ в момент `shown_at`, разница уходит в расхождение и гасится плавно.
    pub fn push(&mut self, sample: Sample, shown_at: Option<f64>) {
        if self.samples.iter().any(|s| (s.t - sample.t).abs() < 1e-4) {
            return;
        }
        let before = shown_at.and_then(|t| self.at(t));
        let index = self.samples.iter().position(|s| s.t > sample.t).unwrap_or(self.samples.len());
        self.samples.insert(index, sample);
        while self.samples.len() > 32 {
            self.samples.pop_front();
        }
        if let (Some((before, _)), Some(t)) = (before, shown_at)
            && let Some((after, _)) = self.at(t)
        {
            self.error += before - after;
            if self.error.length() > TELEPORT {
                self.error = Vec3::ZERO;
                self.teleports += 1;
            }
        }
    }

    /// Показ стоит: снимков новее момента `t` нет дольше экстраполяции.
    pub fn stalled(&self, t: f64) -> bool {
        self.samples.back().is_some_and(|last| t - last.t > f64::from(EXTRAPOLATE))
    }

    /// Показанное положение в момент `t` с гаснущим расхождением; `dt` — шаг кадра.
    pub fn shown(&mut self, t: f64, dt: f32) -> Option<(Vec3, f32)> {
        self.error *= (-dt / SMOOTH).exp();
        // Снимки старше показа больше не нужны, кроме одного перед ним.
        while self.samples.len() > 2 && self.samples[1].t < t {
            self.samples.pop_front();
        }
        self.at(t).map(|(pos, heading)| (pos + self.error, heading))
    }
}

fn lerp_angle(a: f32, b: f32, k: f32) -> f32 {
    let d = (b - a + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
    a + d * k
}

/// Клиент: буферы снимков по номеру.
#[derive(Resource, Default)]
pub struct Tracks(pub HashMap<NetId, Track>);

/// Клиент: части снимков — в буферы сущностей.
fn receive_snapshots(
    role: Res<NetRole>,
    time: Res<Time<Real>>,
    mut packets: MessageReader<NetPacket>,
    mut clock: ResMut<HostClock>,
    mut tracks: ResMut<Tracks>,
    mut stats: ResMut<SnapshotStats>,
    ids: Res<Ids>,
) {
    let local = time.elapsed_secs_f64();
    clock.decay(time.delta_secs());
    for NetPacket(packet) in packets.read() {
        if *role != NetRole::Client || packet.channel != Channel::Datagram {
            continue;
        }
        let Some(snapshot) = packet.decode::<Snapshot>() else { continue };
        // Центр квантования — число в пределах мира: иначе положения всех сущностей части — `NaN`.
        if !snapshot.center.iter().all(|x| x.is_finite() && x.abs() < WORLD_LIMIT) {
            continue;
        }
        let host = f64::from(snapshot.tick) / 1000.0;
        if clock.far_ahead(host, local) {
            continue;
        }
        stats.received += 1;
        clock.observe(host, local);
        let shown_at = clock.render_time(local);
        apply_snapshot(&snapshot, host, shown_at, &ids, &mut tracks);
    }
}

/// Снимок — в буферы известных сущностей.
pub fn apply_snapshot(snapshot: &Snapshot, host: f64, shown_at: Option<f64>, ids: &Ids, tracks: &mut Tracks) {
    for state in &snapshot.entities {
        let id = NetId(state.id);
        if ids.entity(id).is_none() {
            continue;
        }
        let track = tracks.0.entry(id).or_default();
        track.push(
            Sample {
                t: host,
                pos: Vec3::from_array(dequantize_pos(state.pos, snapshot.center)),
                heading: dequantize_angle(state.heading),
                vel: Vec3::from_array(dequantize_vel(state.vel)),
            },
            shown_at,
        );
        if host >= track.latest {
            track.latest = host;
            track.health = state.health;
            track.flags = state.flags;
            track.rover = state.rover;
            if let Some(rover) = &state.rover {
                track.aim = Vec3::from_array(dequantize_pos(rover.aim, snapshot.center));
            }
        }
    }
}

/// Что стоит по рельефу с наклоном: машины. Остальное (жители, ящики, дроны, босс) — прямо.
fn tilts(kind: ReplicaKind) -> bool {
    matches!(
        kind,
        ReplicaKind::Rover
            | ReplicaKind::RamShooter
            | ReplicaKind::Mortar
            | ReplicaKind::HeavyTank
            | ReplicaKind::LaserTank
            | ReplicaKind::Interceptor
            | ReplicaKind::Service
    )
}

/// Клиент: сущности, которые ведёт сеть, стоят по буферу снимков; здоровье, подбитие и флаги — из
/// последнего снимка, в том числе у своего лунохода. Чужой луноход стреляет у клиента сам по
/// прицелу, оружию и номеру выстрела из снимка: облик без урона.
#[allow(clippy::type_complexity)]
fn follow_snapshots(
    mut commands: Commands,
    role: Res<NetRole>,
    time: Res<Time<Real>>,
    clock: Res<HostClock>,
    terrain: Res<Terrain>,
    mut tracks: ResMut<Tracks>,
    mut stats: ResMut<SnapshotStats>,
    mut entities: Query<(
        Entity,
        &NetId,
        &Replicated,
        &mut Transform,
        Option<&mut Health>,
        Has<NetDriven>,
        Has<crate::coop::Downed>,
        Option<&mut PlayerInput>,
        Option<&mut CurrentWeapon>,
        Option<&mut RoverMotion>,
        Option<&mut crate::vehicle::GroundVehicle>,
    )>,
) {
    if *role != NetRole::Client {
        return;
    }
    let Some(t) = clock.render_time(time.elapsed_secs_f64()) else { return };
    let dt = time.delta_secs();
    for (entity, id, replicated, mut transform, health, driven, downed, input, weapon, motion, vehicle) in &mut entities {
        let Some(track) = tracks.0.get_mut(id) else { continue };
        if let Some(mut health) = health {
            let current = f32::from(track.health) / 255.0 * health.max;
            // Потеря здоровья скорость не режет: у хоста потолок падает только от тарана
            // перехватчика, клиент узнаёт его событием (`interceptor::ram_own_on_client`).
            if (health.current - current).abs() > 1e-3 {
                health.current = current;
            }
        }
        let is_downed = track.flags & flags::DOWNED != 0;
        if replicated.kind == ReplicaKind::Rover && is_downed != downed {
            if is_downed {
                commands.entity(entity).try_insert(crate::coop::Downed { revive: 0.0 });
            } else {
                commands.entity(entity).try_remove::<crate::coop::Downed>();
            }
        }
        if !driven {
            // Свой луноход ведёт владелец.
            continue;
        }
        stats.shown += 1;
        stats.stalls += u64::from(track.stalled(t));
        stats.teleports += u64::from(std::mem::take(&mut track.teleports));
        let Some((pos, heading)) = track.shown(t, dt) else { continue };
        let before = transform.translation;
        transform.translation = pos;
        let yaw = Quat::from_rotation_y(heading);
        transform.rotation = if tilts(replicated.kind) {
            Quat::from_rotation_arc(Vec3::Y, terrain.normal_at(pos.x, pos.z)) * yaw
        } else {
            yaw
        };
        let speed = if dt > 0.0 { (pos - before).with_y(0.0).dot(yaw * Vec3::NEG_Z) / dt } else { 0.0 };
        if let Some(mut motion) = motion {
            motion.heading = heading;
            motion.speed = speed;
            motion.up = terrain.normal_at(pos.x, pos.z);
        }
        if let Some(mut vehicle) = vehicle {
            vehicle.heading = heading;
            vehicle.speed = speed;
        }
        if let (Some(mut input), Some(rover)) = (input, track.rover) {
            input.firing = track.flags & flags::FIRING != 0;
            input.aim = track.aim;
            if super::rover_sync::newer(rover.shot_seq, input.shot_seq) {
                input.shot_seq = rover.shot_seq;
            }
            if let Some(mut weapon) = weapon {
                weapon.set_if_neq(weapon_from(rover.weapon));
            }
        }
    }
}

/// Ставит сущность по событию появления через системные параметры модуля: удобная обёртка для
/// функций спавна.
pub fn with_params<P: bevy::ecs::system::SystemParam + 'static, R>(
    world: &mut World,
    f: impl for<'w, 's> FnOnce(bevy::ecs::system::SystemParamItem<'w, 's, P>) -> R,
) -> R {
    let mut state = SystemState::<P>::new(world);
    let result = f(state.get_mut(world).expect("параметры спавна реплики"));
    state.apply(world);
    result
}

/// Клиент: погибшая у хоста машина разлетается кусками, как у хоста (`enemy::remove_dead_enemies`,
/// `service::service_deaths` идут в `Cleanup`/`Death`, у клиента их нет). Взрыв приходит сам.
#[allow(clippy::type_complexity)]
pub fn wreck_on_client(
    role: Res<NetRole>,
    mut died: MessageReader<crate::combat::Died>,
    machines: Query<
        &Transform,
        (
            With<NetDriven>,
            Or<(With<crate::enemy::Enemy>, With<crate::service::ServiceVehicle>)>,
            Without<crate::boss::Boss>,
        ),
    >,
    mut breaker: crate::fragments::Breaker,
) {
    if *role != NetRole::Client {
        died.clear();
        return;
    }
    for death in died.read() {
        if let Ok(transform) = machines.get(death.entity) {
            crate::fragments::wreck_vehicle(&mut breaker, death.entity, transform, 1.0);
        }
    }
}

/// Сущность, только что поставленная функцией спавна у клиента: с `Replicated`, ещё без номера
/// (все прежние получили номер сразу при появлении), не луноход.
pub fn fresh_replica(world: &mut World) -> Option<Entity> {
    let mut query = world.query_filtered::<Entity, (With<Replicated>, Without<NetId>, Without<Player>)>();
    query.iter(world).last()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: f64, x: f32) -> Sample {
        Sample { t, pos: Vec3::new(x, 0.0, 0.0), heading: 0.0, vel: Vec3::new(10.0, 0.0, 0.0) }
    }

    #[test]
    fn фильтр_интереса() {
        assert!(interest(10.0, 3));
        assert!(interest(179.0, 1));
        assert!(!interest(200.0, 1) && interest(200.0, 5));
        assert_eq!((0..20).filter(|i| interest(300.0, *i)).count(), 4);
        assert!(!interest(400.0, 5));
    }

    #[test]
    fn переставленные_и_потерянные_снимки() {
        let mut track = Track::default();
        track.push(sample(0.0, 0.0), None);
        track.push(sample(0.1, 1.0), None);
        // Снимок 0,05 пришёл после 0,1 — ложится между ними.
        track.push(sample(0.05, 0.5), None);
        assert_eq!(track.at(0.075).unwrap().0.x, 0.75);
        // Снимки 0,15 и 0,2 потеряны: экстраполяция по скорости, не дальше 200 мс.
        assert!((track.at(0.15).unwrap().0.x - 1.5).abs() < 1e-4);
        assert!((track.at(1.0).unwrap().0.x - 3.0).abs() < 1e-4);
        // Курс — по кратчайшей дуге.
        assert!((lerp_angle(3.0, -3.0, 0.5).abs() - std::f32::consts::PI).abs() < 0.01);
    }

    #[test]
    fn новый_снимок_не_дёргает_показ() {
        let mut track = Track::default();
        track.push(sample(0.0, 0.0), None);
        track.push(sample(0.1, 1.0), None);
        // Показ в 0,15 — экстраполяция до 1,5; приходит снимок 0,15 с 1,2 м: показ не прыгает.
        let before = track.shown(0.15, 0.0).unwrap().0.x;
        track.push(sample(0.15, 1.2), Some(0.15));
        let after = track.shown(0.15, 0.0).unwrap().0.x;
        assert!((before - after).abs() < 1e-4, "{before} → {after}");
        // За 150 мс расхождение почти погасло.
        for _ in 0..9 {
            track.shown(0.15, 1.0 / 60.0);
        }
        assert!((track.shown(0.15, 1.0 / 60.0).unwrap().0.x - 1.2).abs() < 0.02);
        // Скачок больше 4 м — телепорт.
        track.push(sample(0.2, 50.0), Some(0.2));
        assert!(track.error.length() < 1e-4);
    }

    #[test]
    fn задержка_растёт_при_джиттере_и_возвращается() {
        let mut clock = HostClock::default();
        for i in 0..20 {
            clock.observe(i as f64 * 0.05, i as f64 * 0.05 + 0.06);
        }
        assert!((clock.delay() - 0.1).abs() < 1e-4);
        // Скачок джиттера: снимок на 120 мс позже обычного.
        clock.observe(1.0, 1.0 + 0.06 + 0.12);
        assert!((clock.delay() - 0.22).abs() < 1e-3, "{}", clock.delay());
        for _ in 0..120 {
            clock.decay(1.0 / 60.0);
        }
        assert!(clock.delay() < 0.12);
        // Показ — в прошлом хоста на задержку.
        let t = clock.render_time(2.0).unwrap();
        assert!((t - (2.0 - 0.06 - f64::from(clock.delay()))).abs() < 1e-6);
    }

    #[test]
    fn долгий_кадр_не_уводит_показ_в_будущее() {
        let mut clock = HostClock::default();
        // Хост впереди на 10 с, снимки идут 60 мс.
        let mut local = 0.0;
        while local < 3.0 {
            clock.observe(local + 10.0 - 0.06, local);
            local += 0.05;
        }
        // Кадр стоял 2,5 с: снимки за это время прочитаны со временем начала кадра.
        for i in 0..50 {
            clock.observe(local + 10.0 - 0.06 + f64::from(i) * 0.05, local);
        }
        local += 2.5;
        // Дальше снимки снова идут ровно; через окно показ — снова на задержку позади хоста.
        let end = local + CLOCK_WINDOW + 0.5;
        while local < end {
            clock.observe(local + 10.0 - 0.06, local);
            clock.decay(0.05);
            local += 0.05;
        }
        let t = clock.render_time(local).unwrap();
        let latest_host = local - 0.05 + 10.0 - 0.06;
        assert!(t < latest_host, "показ {t} впереди снимков {latest_host}");
        assert!(latest_host - t < 0.3, "показ отстал: {}", latest_host - t);
    }
}
