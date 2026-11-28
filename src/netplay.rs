//! Что о сетевой игре знают игровые модули: роль устройства [`NetRole`] и условие [`authority`],
//! номера реплицируемых сущностей [`NetId`] и [`Replicated`], метка [`NetDriven`] и регистрация
//! сообщения для пересылки [`ReplicateMessage::replicate_message`].
//!
//! Модуль собирается и в браузере: там сети нет, роль всегда `Offline`, пересылка ничего не делает.
//! Сам транспорт, лобби, снимки и события — в `src/net/` (только нативная сборка).

use bevy::prelude::*;

/// Роль устройства в сетевой игре.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetRole {
    /// Одиночная игра: сети нет.
    #[default]
    Offline,
    /// Считает мир для всех.
    Host,
    /// Ведёт свой луноход, мир приходит от хоста.
    Client,
}

impl NetRole {
    /// Решает ли устройство исход боя: в одиночной игре и у хоста.
    pub fn authority(self) -> bool {
        self != NetRole::Client
    }

    /// Сетевая игра: хост или клиент.
    pub fn online(self) -> bool {
        self != NetRole::Offline
    }
}

/// Условие запуска: устройство решает исход боя (`Offline` или `Host`). Без ресурса — одиночная игра.
pub fn authority(role: Option<Res<NetRole>>) -> bool {
    role.is_none_or(|role| role.authority())
}

/// Условие запуска: устройство — клиент сетевой игры.
pub fn client(role: Option<Res<NetRole>>) -> bool {
    role.is_some_and(|role| *role == NetRole::Client)
}

/// Условие запуска: идёт сетевая игра (хост или клиент).
pub fn online(role: Option<Res<NetRole>>) -> bool {
    role.is_some_and(|role| role.online())
}

/// Номер реплицируемой сущности в забеге: старшие 8 бит — эпоха хоста, младшие 24 — счётчик.
/// Новый хост после миграции (`room-server`) выдаёт номера своей эпохи и не занимает чужих.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NetId(pub u32);

impl NetId {
    pub fn new(epoch: u8, counter: u32) -> Self {
        Self((u32::from(epoch) << 24) | (counter & 0x00FF_FFFF))
    }

    pub fn epoch(self) -> u8 {
        (self.0 >> 24) as u8
    }
}

/// Что за реплицируемая сущность: по нему клиент ставит её облик и знает, что в снимке.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ReplicaKind {
    Rover = 0,
    RamShooter = 1,
    Mortar = 2,
    HeavyTank = 3,
    LaserTank = 4,
    Interceptor = 5,
    Gadfly = 6,
    Boss = 7,
    Service = 8,
    Car = 9,
    Crate = 10,
    Medkit = 11,
    Resident = 12,
}

impl ReplicaKind {
    pub const ALL: [ReplicaKind; 13] = [
        ReplicaKind::Rover,
        ReplicaKind::RamShooter,
        ReplicaKind::Mortar,
        ReplicaKind::HeavyTank,
        ReplicaKind::LaserTank,
        ReplicaKind::Interceptor,
        ReplicaKind::Gadfly,
        ReplicaKind::Boss,
        ReplicaKind::Service,
        ReplicaKind::Car,
        ReplicaKind::Crate,
        ReplicaKind::Medkit,
        ReplicaKind::Resident,
    ];

    pub fn from_u8(value: u8) -> Option<ReplicaKind> {
        ReplicaKind::ALL.get(value as usize).copied()
    }
}

/// Сущность реплицируется: хост шлёт её в снимках, у клиента она стоит по снимкам.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replicated {
    pub kind: ReplicaKind,
}

/// Сущность ведёт сеть, а не это устройство: луноход другого игрока, у клиента — и враги, жители,
/// машины Службы. Езда, ИИ и посадка на рельеф её не двигают; положение пишет сеть.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct NetDriven;

/// Связь номеров сети с сущностями этого устройства: у хоста номер — свой, у клиента — сущность,
/// поставленная по номеру хоста.
pub trait EntityIds {
    fn net_id(&self, entity: Entity) -> Option<NetId>;
    fn entity(&self, id: NetId) -> Option<Entity>;
}

/// Сообщение, которое пересылается по сети: своя форма без `Entity` и типов Bevy (`Vec3` — массив),
/// сущности — номерами [`NetId`]. `None` в `to_wire` — сообщение не о реплицируемом и не пересылается,
/// в `from_wire` — сущности у клиента нет.
pub trait Wire: Message + Sized {
    type Form: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static;
    fn to_wire(&self, ids: &dyn EntityIds) -> Option<Self::Form>;
    fn from_wire(form: Self::Form, ids: &dyn EntityIds) -> Option<Self>;
}

/// `Vec3` в форму пакета и обратно.
pub fn v3(v: Vec3) -> [f32; 3] {
    v.to_array()
}

pub fn vec3(a: [f32; 3]) -> Vec3 {
    Vec3::from_array(a)
}

/// Команда в форму пакета и обратно.
pub fn team_u8(team: crate::combat::Team) -> u8 {
    use crate::combat::Team::*;
    match team {
        Player => 0,
        Enemy => 1,
        Service => 2,
        Neutral => 3,
    }
}

pub fn team_from(value: u8) -> crate::combat::Team {
    use crate::combat::Team::*;
    match value {
        0 => Player,
        1 => Enemy,
        2 => Service,
        _ => Neutral,
    }
}

/// Регистрация сообщения для пересылки от хоста клиентам (поток «События»).
pub trait ReplicateMessage {
    /// Сообщение `T` хоста пишется и у клиентов: у хоста система в конце кадра читает `T` и шлёт,
    /// у клиента сеть пишет `T` в начале кадра. Регистрировать рядом с `add_run_message`.
    /// В браузере и в одиночной игре ничего не делает.
    fn replicate_message<T: Wire>(&mut self) -> &mut Self;
}

impl ReplicateMessage for App {
    fn replicate_message<T: Wire>(&mut self) -> &mut Self {
        #[cfg(not(target_arch = "wasm32"))]
        crate::net::events::register::<T>(self);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn номер_несёт_эпоху() {
        let id = NetId::new(3, 0x1234);
        assert_eq!(id.epoch(), 3);
        assert_eq!(id.0 & 0xFFFFFF, 0x1234);
        assert!(NetRole::Offline.authority() && NetRole::Host.authority() && !NetRole::Client.authority());
        for kind in ReplicaKind::ALL {
            assert_eq!(ReplicaKind::from_u8(kind as u8), Some(kind));
        }
    }
}
