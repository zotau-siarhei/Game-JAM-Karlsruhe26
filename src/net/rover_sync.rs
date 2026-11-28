//! Свой луноход у владельца: клиент ведёт свой `LocalPlayer` сам и 30 раз в секунду шлёт хосту
//! `RoverState`; хост ставит по нему луноход клиента и пишет его `PlayerInput`.
//!
//! - Клиент: хвост трёх последних одиночных выстрелов ([`ShotTail`]) повторяется в каждом пакете,
//!   поэтому клик мортиры не теряется при потерях. Поправку хоста `ForceCorrection` владелец вливает
//!   за [`CORRECTION_TIME`] (компонент [`Correction`]), без телепорта.
//! - Хост ([`Remote`]): пакеты не новее последнего отбрасываются (переставленные датаграммы не двигают
//!   луноход назад), сдвиг ограничен `MAX_FORWARD_SPEED × прошедшее время + запас`; обрезанный сдвиг
//!   и сдвиг, который хост сделал сам (поводок, удар), уходят владельцу поправкой. Между пакетами
//!   луноход едет по скорости из пакета не дольше [`EXTRAPOLATE`]. Новые номера выстрелов из хвоста
//!   стреляют по одному за кадр.

use std::collections::{HashMap, VecDeque};

use bevy::prelude::*;

use super::direct::{NetPacket, NetPoll, Session};
use super::link::{Latest, NetLink};
use super::protocol::play::{Control, RoverState, SHOT_TAIL, ShotRecord};
use crate::frame::GameSet;
use crate::netplay::{NetDriven, NetRole};
use crate::player::{InputWrite, LocalPlayer, Player, PlayerInput};
use crate::rover::{MAX_FORWARD_SPEED, Rover, RoverMotion};
use crate::terrain::Terrain;
use crate::weapons::CurrentWeapon;

/// Сколько раз в секунду клиент шлёт состояние своего лунохода.
const SEND_RATE: f32 = 30.0;
/// За сколько владелец вливает поправку хоста, с.
pub const CORRECTION_TIME: f32 = 0.15;
/// Запас к пределу сдвига, м: дрожание времени и посадка на рельеф.
const SHIFT_MARGIN: f32 = 1.5;
/// Во сколько раз сдвиг может обогнать наибольшую скорость (удар, склон).
const SHIFT_SPEED: f32 = 1.25;
/// Между пакетами луноход едет по скорости не дольше, с.
const EXTRAPOLATE: f32 = 0.1;
/// Сдвиг, сделанный хостом самим, от которого владельцу шлётся поправка, м.
const HOST_MOVE: f32 = 0.3;
/// После поправки хост столько держит своё положение: пакеты владельца ещё не знают о ней, с.
const CORRECTION_GRACE: f32 = 0.4;

/// Плагин своего лунохода по сети.
pub struct RoverSyncPlugin;

impl Plugin for RoverSyncPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<ShotTail>()
            .init_resource::<Remotes>()
            .add_systems(
                Update,
                (
                    (receive_states, receive_corrections).after(NetPoll).in_set(GameSet::Screens),
                    drive_remote_rovers.after(crate::player::latch_shots).in_set(InputWrite),
                    (record_shots.after(InputWrite), apply_correction.after(crate::coop::leash)).in_set(GameSet::Input),
                    (send_state, watch_host_moves).in_set(GameSet::Presentation),
                )
                    .run_if(resource_exists::<NetLink>),
            )
            .add_systems(Update, forget_rovers.in_set(GameSet::Reset));
    }
}

/// Новый мир (и следующий забег в той же комнате): прошлые пакеты луноходов забываются. Иначе хост
/// поставил бы луноход клиента на место гибели в прошлом забеге и обрезал бы сдвиг от него, а хвост
/// выстрелов прошлого забега выстрелил бы снова.
fn forget_rovers(mut rebuilt: MessageReader<crate::run::WorldRebuilt>, mut remotes: ResMut<Remotes>, mut tail: ResMut<ShotTail>) {
    if rebuilt.read().last().is_some() {
        remotes.0.clear();
        tail.0.clear();
    }
}

/// Номер `a` новее `b` с переполнением по кругу.
pub fn newer(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) > 0
}

/// Клиент: последние одиночные выстрелы своего лунохода.
#[derive(Resource, Debug, Default)]
pub struct ShotTail(pub VecDeque<ShotRecord>);

impl ShotTail {
    pub fn push(&mut self, shot: ShotRecord) {
        self.0.push_back(shot);
        while self.0.len() > SHOT_TAIL {
            self.0.pop_front();
        }
    }
}

/// Хост: луноход одного удалённого игрока.
#[derive(Debug, Default)]
pub struct Remote {
    latest: Latest,
    /// Последнее принятое: время клиента и положение после обрезки.
    last: Option<(f32, Vec3)>,
    pub state: Option<RoverState>,
    /// Когда принят последний пакет, по реальному времени хоста.
    pub received: f32,
    /// Выстрелы, ещё не сделанные за клиента, и последний сделанный номер.
    shots: VecDeque<ShotRecord>,
    fired: Option<u16>,
    /// Куда хост поставил луноход в этом кадре: сдвиг после — дело хоста (поправка владельцу).
    placed: Option<Vec3>,
    /// До какого времени хост держит своё положение после поправки.
    hold_until: f32,
}

/// Что делать с пришедшим пакетом.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Accepted {
    /// Старый или переставленный пакет: отброшен.
    Stale,
    /// Принят; `Some` — сдвиг обрезан, владельцу шлётся поправка в эту точку.
    Fresh(Option<Vec3>),
}

impl Remote {
    /// Принимает пакет `seq`: старые отбрасываются, сдвиг ограничен прошедшим временем клиента.
    pub fn receive(&mut self, seq: u32, mut state: RoverState, now: f32) -> Accepted {
        if !self.latest.accept(seq) {
            return Accepted::Stale;
        }
        let pos = Vec3::from_array(state.pos);
        let mut clamped = None;
        if let Some((time, last)) = self.last {
            let dt = (state.time - time).max(0.0);
            let allowed = MAX_FORWARD_SPEED * SHIFT_SPEED * dt + SHIFT_MARGIN;
            let shift = (pos - last).with_y(0.0);
            if shift.length() > allowed {
                let fixed = last + shift.normalize() * allowed;
                let fixed = fixed.with_y(pos.y);
                state.pos = fixed.to_array();
                clamped = Some(fixed);
            }
        }
        self.last = Some((state.time, Vec3::from_array(state.pos)));
        for shot in &state.shots {
            let known = self.fired.is_some_and(|fired| !newer(shot.seq, fired))
                || self.shots.iter().any(|queued| queued.seq == shot.seq);
            if !known {
                self.shots.push_back(*shot);
            }
        }
        self.state = Some(state);
        self.received = now;
        Accepted::Fresh(clamped)
    }

    /// Следующий выстрел за клиента: по одному за кадр.
    pub fn next_shot(&mut self) -> Option<ShotRecord> {
        let shot = self.shots.pop_front()?;
        self.fired = Some(shot.seq);
        Some(shot)
    }
}

/// Хост: удалённые луноходы по номеру игрока.
#[derive(Resource, Debug, Default)]
pub struct Remotes(pub HashMap<u8, Remote>);

/// Клиент: поправка хоста, которую луноход вливает за [`CORRECTION_TIME`].
#[derive(Component, Debug, Clone, Copy)]
pub struct Correction {
    offset: Vec3,
    left: f32,
}

fn weapon_index(weapon: CurrentWeapon) -> u8 {
    CurrentWeapon::ALL.iter().position(|w| *w == weapon).unwrap_or(0) as u8
}

fn weapon_from(index: u8) -> CurrentWeapon {
    CurrentWeapon::ALL.get(index as usize).copied().unwrap_or_default()
}

/// Хост: состояния луноходов клиентов.
fn receive_states(
    role: Res<NetRole>,
    session: Res<Session>,
    time: Res<Time<Real>>,
    link: Res<NetLink>,
    mut packets: MessageReader<NetPacket>,
    mut remotes: ResMut<Remotes>,
) {
    if *role != NetRole::Host {
        packets.read().count();
        return;
    }
    let now = time.elapsed_secs();
    for NetPacket(packet) in packets.read() {
        let Some(state) = packet.decode::<RoverState>() else { continue };
        let Some(player) = session.players.get(&packet.peer).map(|p| p.player) else { continue };
        let remote = remotes.0.entry(player).or_default();
        if let Accepted::Fresh(Some(fixed)) = remote.receive(packet.header.seq, state, now) {
            let vel = remote.state.as_ref().map_or([0.0; 3], |s| s.vel);
            link.send(packet.peer, &Control::ForceCorrection { pos: fixed.to_array(), vel });
            remote.hold_until = now + CORRECTION_GRACE;
        }
    }
}

/// Хост: луноходы клиентов стоят по их пакетам, их ввод — из пакетов.
fn drive_remote_rovers(
    role: Res<NetRole>,
    time: Res<Time<Real>>,
    terrain: Res<Terrain>,
    mut remotes: ResMut<Remotes>,
    mut rovers: Query<
        (&Player, &mut Transform, &mut RoverMotion, &mut PlayerInput, &mut CurrentWeapon, Has<crate::netplay::Absent>),
        (With<Rover>, With<NetDriven>),
    >,
) {
    if *role != NetRole::Host {
        return;
    }
    let now = time.elapsed_secs();
    for (player, mut transform, mut motion, mut input, mut weapon, absent) in &mut rovers {
        if absent {
            // Владелец без связи: луноход стоит и не стреляет.
            motion.speed = 0.0;
            input.release();
            continue;
        }
        let Some(remote) = remotes.0.get_mut(&player.0) else { continue };
        let Some(state) = remote.state.clone() else { continue };
        if now >= remote.hold_until {
            let age = (now - remote.received).clamp(0.0, EXTRAPOLATE);
            let mut pos = Vec3::from_array(state.pos) + Vec3::from_array(state.vel).with_y(0.0) * age;
            pos.y = terrain.height_at(pos.x, pos.z) + crate::rover::RIDE_HEIGHT * crate::rover::ROVER_SCALE;
            let up = terrain.normal_at(pos.x, pos.z);
            transform.translation = pos;
            transform.rotation = Quat::from_rotation_arc(Vec3::Y, up) * Quat::from_rotation_y(state.heading);
            motion.heading = state.heading;
            motion.speed = state.speed;
            motion.up = up;
        }
        remote.placed = Some(transform.translation);
        input.throttle = 0.0;
        input.turn = 0.0;
        input.drive = Vec2::ZERO;
        input.firing = state.firing;
        input.repair = state.repairing;
        if let Some(shot) = remote.next_shot() {
            input.aim = Vec3::from_array(shot.aim);
            weapon.set_if_neq(weapon_from(shot.weapon));
            input.shot_seq = shot.seq;
        } else {
            input.aim = Vec3::from_array(state.aim);
            weapon.set_if_neq(weapon_from(state.weapon));
        }
    }
}

/// Хост: если луноход клиента сдвинул сам хост (поводок, удар), владелец получает поправку.
fn watch_host_moves(
    role: Res<NetRole>,
    time: Res<Time<Real>>,
    session: Res<Session>,
    link: Res<NetLink>,
    mut remotes: ResMut<Remotes>,
    rovers: Query<(&Player, &Transform), (With<Rover>, With<NetDriven>)>,
) {
    if *role != NetRole::Host {
        return;
    }
    let now = time.elapsed_secs();
    for (player, transform) in &rovers {
        let Some(remote) = remotes.0.get_mut(&player.0) else { continue };
        let Some(placed) = remote.placed.take() else { continue };
        let moved = (transform.translation - placed).with_y(0.0);
        if moved.length() < HOST_MOVE {
            continue;
        }
        let Some(peer) = session.players.iter().find(|(_, p)| p.player == player.0).map(|(peer, _)| *peer) else {
            continue;
        };
        let vel = remote.state.as_ref().map_or([0.0; 3], |s| s.vel);
        link.send(peer, &Control::ForceCorrection { pos: transform.translation.to_array(), vel });
        remote.hold_until = now + CORRECTION_GRACE;
        remote.last = Some((remote.last.map_or(0.0, |(t, _)| t), transform.translation));
    }
}

/// Клиент: каждый одиночный выстрел своего лунохода — в хвост.
fn record_shots(
    role: Res<NetRole>,
    mut tail: ResMut<ShotTail>,
    rover: Query<(&PlayerInput, &CurrentWeapon), With<LocalPlayer>>,
) {
    if *role != NetRole::Client {
        return;
    }
    let Ok((input, weapon)) = rover.single() else { return };
    if input.shot() {
        tail.push(ShotRecord { seq: input.shot_seq, weapon: weapon_index(*weapon), aim: input.aim.to_array() });
    }
}

/// Клиент: 30 раз в секунду — состояние своего лунохода хосту.
#[allow(clippy::too_many_arguments)]
fn send_state(
    role: Res<NetRole>,
    time: Res<Time<Real>>,
    state: Res<State<crate::run::GameState>>,
    session: Res<Session>,
    link: Res<NetLink>,
    tail: Res<ShotTail>,
    mut wait: Local<f32>,
    rover: Query<(&Transform, &RoverMotion, &PlayerInput, &CurrentWeapon), With<LocalPlayer>>,
) {
    if *role != NetRole::Client || !matches!(state.get(), crate::run::GameState::Playing | crate::run::GameState::Paused) {
        return;
    }
    let (Some(host), Ok((transform, motion, input, weapon))) = (session.host, rover.single()) else { return };
    *wait -= time.delta_secs();
    if *wait > 0.0 {
        return;
    }
    *wait = (*wait + 1.0 / SEND_RATE).max(0.0);
    let forward = Quat::from_rotation_y(motion.heading) * Vec3::NEG_Z;
    link.send(
        host,
        &RoverState {
            time: time.elapsed_secs(),
            pos: transform.translation.to_array(),
            heading: motion.heading,
            speed: motion.speed,
            vel: (forward * motion.speed).to_array(),
            aim: input.aim.to_array(),
            weapon: weapon_index(*weapon),
            firing: input.firing,
            shot_seq: input.shot_seq,
            shots: tail.0.iter().copied().collect(),
            repairing: input.repair,
        },
    );
}

/// Клиент: поправка хоста ложится на свой луноход.
fn receive_corrections(
    role: Res<NetRole>,
    mut controls: MessageReader<super::direct::NetControl>,
    rover: Query<(Entity, &Transform), With<LocalPlayer>>,
    mut commands: Commands,
) {
    if *role != NetRole::Client {
        return;
    }
    for message in controls.read() {
        let Control::ForceCorrection { pos, .. } = message.control else { continue };
        let Ok((entity, transform)) = rover.single() else { continue };
        let offset = (Vec3::from_array(pos) - transform.translation).with_y(0.0);
        commands.entity(entity).insert(Correction { offset, left: CORRECTION_TIME });
    }
}

/// Клиент: поправка вливается в движение своего лунохода за [`CORRECTION_TIME`].
fn apply_correction(
    time: Res<Time>,
    terrain: Res<Terrain>,
    mut rover: Query<(Entity, &mut Transform, &mut Correction), With<LocalPlayer>>,
    mut commands: Commands,
) {
    let dt = time.delta_secs();
    for (entity, mut transform, mut correction) in &mut rover {
        let share = if correction.left <= dt { 1.0 } else { dt / correction.left };
        let step = correction.offset * share;
        correction.offset -= step;
        correction.left -= dt;
        let mut pos = transform.translation + step;
        pos.y = terrain.height_at(pos.x, pos.z) + crate::rover::RIDE_HEIGHT * crate::rover::ROVER_SCALE;
        transform.translation = pos;
        if correction.left <= 0.0 {
            commands.entity(entity).remove::<Correction>();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(time: f32, x: f32, shots: &[u16]) -> RoverState {
        RoverState {
            time,
            pos: [x, 0.0, 0.0],
            shots: shots.iter().map(|seq| ShotRecord { seq: *seq, weapon: 1, aim: [0.0; 3] }).collect(),
            ..default()
        }
    }

    #[test]
    fn переставленные_пакеты_не_двигают_луноход_назад() {
        let mut remote = Remote::default();
        assert_eq!(remote.receive(1, state(0.0, 0.0, &[]), 0.0), Accepted::Fresh(None));
        assert_eq!(remote.receive(3, state(0.066, 0.9, &[]), 0.1), Accepted::Fresh(None));
        // Пакет 2 пришёл после 3: отброшен, луноход остаётся на 0,9 м.
        assert_eq!(remote.receive(2, state(0.033, 0.45, &[]), 0.11), Accepted::Stale);
        assert_eq!(remote.state.as_ref().unwrap().pos[0], 0.9);
    }

    #[test]
    fn прыжок_обрезается_по_прошедшему_времени() {
        let mut remote = Remote::default();
        remote.receive(1, state(0.0, 0.0, &[]), 0.0);
        // За 0,1 с — 50 м: предел 14 × 1,25 × 0,1 + 1,5 = 3,25 м.
        let Accepted::Fresh(Some(fixed)) = remote.receive(2, state(0.1, 50.0, &[]), 0.1) else {
            panic!("прыжок не обрезан");
        };
        assert!((fixed.x - 3.25).abs() < 1e-3, "{fixed}");
        // Честная езда не обрезается.
        assert_eq!(remote.receive(3, state(0.2, 4.5, &[]), 0.2), Accepted::Fresh(None));
    }

    #[test]
    fn выстрел_из_хвоста_один_раз_даже_при_потерях() {
        let mut remote = Remote::default();
        // Пакет с выстрелом 5 потерян, следующий несёт хвост 4, 5.
        remote.receive(1, state(0.0, 0.0, &[4]), 0.0);
        assert_eq!(remote.next_shot().map(|s| s.seq), Some(4));
        remote.receive(3, state(0.06, 0.0, &[4, 5]), 0.06);
        remote.receive(4, state(0.09, 0.0, &[4, 5, 6]), 0.09);
        assert_eq!(remote.next_shot().map(|s| s.seq), Some(5));
        assert_eq!(remote.next_shot().map(|s| s.seq), Some(6));
        assert_eq!(remote.next_shot(), None);
        remote.receive(5, state(0.12, 0.0, &[4, 5, 6]), 0.12);
        assert_eq!(remote.next_shot(), None);
        assert!(newer(0, u16::MAX) && !newer(3, 4));
    }

    #[test]
    fn хвост_держит_три_последних() {
        let mut tail = ShotTail::default();
        for seq in 1..=5 {
            tail.push(ShotRecord { seq, ..default() });
        }
        assert_eq!(tail.0.iter().map(|s| s.seq).collect::<Vec<_>>(), vec![3, 4, 5]);
    }
}
