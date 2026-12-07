//! Что о сетевой игре знают игровые модули: роль устройства [`NetRole`] и условие [`authority`],
//! номера реплицируемых сущностей [`NetId`] и [`Replicated`], метка [`NetDriven`] и регистрация
//! сообщения для пересылки [`ReplicateMessage::replicate_message`].
//!
//! Модуль собирается и в браузере: там сети нет, роль всегда `Offline`, пересылка ничего не делает.
//! Сам транспорт, лобби, снимки и события — в `src/net/` (только нативная сборка).

// В браузере сети нет: номера, формы и регистрация остаются без вызовов.
#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]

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
#[allow(dead_code)]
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

    #[allow(dead_code)]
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

/// Сущность реплицируется: хост шлёт её в снимках, у клиента она стоит по снимкам. Ставит его
/// сама функция спавна сущности (и в одиночной игре: там он ничего не делает). `aux` — уточнение
/// облика для спавна у клиента ([`SpawnReplica::aux`]).
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replicated {
    pub kind: ReplicaKind,
    pub aux: u64,
}

impl Replicated {
    pub fn new(kind: ReplicaKind) -> Self {
        Self { kind, aux: 0 }
    }

    pub fn with(kind: ReplicaKind, aux: u64) -> Self {
        Self { kind, aux }
    }
}

/// Дом жителя в `aux` и обратно.
pub fn house_aux(id: crate::settlements::HouseId) -> u64 {
    (u64::from(id.region.x as i16 as u16) << 48) | (u64::from(id.region.y as i16 as u16) << 32) | (id.index as u64 & 0xFFFF_FFFF)
}

pub fn house_from_aux(aux: u64) -> crate::settlements::HouseId {
    crate::settlements::HouseId {
        region: IVec2::new((aux >> 48) as u16 as i16 as i32, (aux >> 32) as u16 as i16 as i32),
        index: (aux & 0xFFFF_FFFF) as usize,
    }
}

/// Сущность ведёт сеть, а не это устройство: луноход другого игрока, у клиента — и враги, жители,
/// машины Службы. Езда, ИИ и посадка на рельеф её не двигают; положение пишет сеть.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct NetDriven;

/// Владелец лунохода без связи (обрыв, свёрнутое приложение, смена хоста): у хоста луноход стоит, и
/// враги его не выбирают, как подбитого, но без подбития. Через 30 с без возврата луноход убирается.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct Absent;

/// Свой луноход стоит: связь с хостом потеряна или идёт смена хоста (`net::rejoin`). Ввод не пишется.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetHold(pub bool);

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

/// Появление реплицируемой сущности у клиента: что, где и с каким номером хоста. `aux` — уточнение
/// облика: оружие ящика, вид вагона или машины Службы, дом жителя (`region << 16 | index`).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SpawnReplica {
    pub id: u32,
    pub kind: u8,
    pub pos: [f32; 3],
    pub heading: f32,
    pub aux: u64,
}

impl SpawnReplica {
    pub fn position(&self) -> Vec3 {
        Vec3::from_array(self.pos)
    }

    /// Точка появления, если запись можно ставить в мир: координаты конечные и не дальше миллиона
    /// метров, курс конечный. Иначе высота рельефа и поиск путей под точкой считали бы с переполнением,
    /// а `NaN` в повороте разошёлся бы расталкиванием по соседним машинам.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub fn checked_position(&self) -> Option<Vec3> {
        let p = self.position();
        (p.is_finite() && p.abs().max_element() < 1.0e6 && self.heading.is_finite()).then_some(p)
    }
}

/// Функция, которая ставит у клиента сущность вида по [`SpawnReplica`] теми же функциями спавна,
/// что у хоста, и возвращает её. Модуль сущности регистрирует её [`ReplicateMessage::replica_spawner`].
pub type Spawner = fn(&mut World, &SpawnReplica) -> Option<Entity>;

/// Спавн реплицируемых по виду.
#[derive(Resource, Default)]
pub struct ReplicaSpawners(pub Vec<(ReplicaKind, Spawner)>);

impl ReplicaSpawners {
    pub fn get(&self, kind: ReplicaKind) -> Option<Spawner> {
        self.0.iter().find(|(k, _)| *k == kind).map(|(_, f)| *f)
    }
}

/// Регистрация сообщения для пересылки от хоста клиентам (поток «События»).
pub trait ReplicateMessage {
    /// Сообщение `T` хоста пишется и у клиентов: у хоста система в конце кадра читает `T` и шлёт,
    /// у клиента сеть пишет `T` в начале кадра. Регистрировать рядом с `add_run_message`.
    /// В браузере и в одиночной игре ничего не делает.
    fn replicate_message<T: Wire>(&mut self) -> &mut Self;

    /// Как клиент ставит сущности видов `kinds` по событию появления от хоста.
    fn replica_spawner(&mut self, kinds: &[ReplicaKind], spawner: Spawner) -> &mut Self;
}

impl ReplicateMessage for App {
    fn replicate_message<T: Wire>(&mut self) -> &mut Self {
        #[cfg(not(target_arch = "wasm32"))]
        crate::net::events::register::<T>(self);
        self
    }

    fn replica_spawner(&mut self, kinds: &[ReplicaKind], spawner: Spawner) -> &mut Self {
        self.init_resource::<ReplicaSpawners>();
        let mut spawners = self.world_mut().resource_mut::<ReplicaSpawners>();
        for kind in kinds {
            spawners.0.push((*kind, spawner));
        }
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
        let house = crate::settlements::HouseId { region: IVec2::new(-3, 7), index: 12 };
        assert_eq!(house_from_aux(house_aux(house)), house);
    }
}
