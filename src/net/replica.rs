//! Реплицируемые сущности: номера `NetId` у хоста, связь `NetId → Entity` у клиента.
//!
//! Хост в конце кадра ([`assign_ids`], `NetSend::Assign`) даёт номер каждой новой сущности, которую видят
//! клиенты: луноходам — постоянный по номеру игрока, остальным — по счётчику с [`FIRST_COUNTER`].

use std::collections::HashMap;

use bevy::prelude::*;

use crate::netplay::{EntityIds, NetId};

/// Луноходам — номера 0–3 по игроку, остальным — с этого.
pub const FIRST_COUNTER: u32 = 16;

/// Связь номеров с сущностями этого устройства.
#[derive(Resource, Debug)]
pub struct Ids {
    by_entity: HashMap<Entity, NetId>,
    by_id: HashMap<NetId, Entity>,
    /// Хост: следующий номер.
    pub next: u32,
    /// Эпоха хоста: старшие 8 бит номера.
    pub epoch: u8,
}

impl Default for Ids {
    fn default() -> Self {
        Self { by_entity: HashMap::new(), by_id: HashMap::new(), next: FIRST_COUNTER, epoch: 0 }
    }
}

impl Ids {
    pub fn bind(&mut self, id: NetId, entity: Entity) {
        if let Some(old) = self.by_id.insert(id, entity) {
            self.by_entity.remove(&old);
        }
        self.by_entity.insert(entity, id);
    }

    /// Новый номер хоста.
    pub fn issue(&mut self) -> NetId {
        let id = NetId::new(self.epoch, self.next);
        self.next += 1;
        id
    }

    pub fn unbind_entity(&mut self, entity: Entity) -> Option<NetId> {
        let id = self.by_entity.remove(&entity)?;
        self.by_id.remove(&id);
        Some(id)
    }

    pub fn unbind(&mut self, id: NetId) -> Option<Entity> {
        let entity = self.by_id.remove(&id)?;
        self.by_entity.remove(&entity);
        Some(entity)
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Из них луноходов: их номера переживают перестройку мира (луноходы — не `RunScoped`).
    pub fn rovers(&self) -> usize {
        self.by_id.keys().filter(|id| id.0 & 0x00FF_FFFF < FIRST_COUNTER).count()
    }

    /// Новый мир: остаются только луноходы.
    pub fn reset(&mut self) {
        self.by_id.retain(|id, _| id.0 & 0x00FF_FFFF < FIRST_COUNTER);
        let kept: HashMap<Entity, NetId> = self.by_id.iter().map(|(id, e)| (*e, *id)).collect();
        self.by_entity = kept;
        self.next = FIRST_COUNTER;
    }
}

impl EntityIds for Ids {
    fn net_id(&self, entity: Entity) -> Option<NetId> {
        self.by_entity.get(&entity).copied()
    }

    fn entity(&self, id: NetId) -> Option<Entity> {
        self.by_id.get(&id).copied()
    }
}
