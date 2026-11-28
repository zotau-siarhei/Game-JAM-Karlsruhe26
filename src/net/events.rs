//! События-причины на потоке «События»: `app.replicate_message::<T>()` (`netplay::ReplicateMessage`).
//!
//! Хост в конце кадра (расписание `Last`, набор [`NetSend`]) читает каждое зарегистрированное
//! сообщение `T`, переводит его в форму пакета (`Wire::to_wire`, сущности — номерами `NetId`) и
//! кладёт в [`Outbox`]; [`flush_events`] даёт каждому растущий `event_id` и шлёт всем клиентам.
//! Клиент в начале кадра (`GameSet::Screens` после разбора сети) пишет пришедшие `T` в порядке
//! `event_id` ([`apply_events`]): читатели — звук, эффекты, интерфейс, кратеры — работают у клиента
//! без правок. Номер типа — порядок регистрации: он одинаков у одной версии игры (её сверяет
//! рукопожатие).

use std::any::TypeId;

use bevy::prelude::*;

use super::direct::{NetPacket, NetPoll, Session};
use super::link::NetLink;
use super::protocol::play::{Channel, Event};
use crate::frame::GameSet;
use crate::netplay::{EntityIds, NetRole, Wire};

/// Набор отправки в конце кадра (`Last`): номера, события, снимки.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NetSend {
    /// Номера новым реплицируемым (`replica::assign_ids`): до событий о них.
    Assign,
    /// Каждое `T` в [`Outbox`].
    Collect,
    /// [`flush_events`] и снимки.
    Flush,
}

/// Реестр пересылаемых типов: номер — порядок регистрации.
#[derive(Resource, Default)]
pub struct EventTypes {
    types: Vec<(TypeId, &'static str, fn(&mut World, &[u8]))>,
}

impl EventTypes {
    pub fn index_of<T: 'static>(&self) -> Option<u16> {
        self.types.iter().position(|(id, ..)| *id == TypeId::of::<T>()).map(|i| i as u16)
    }

    #[allow(dead_code)]
    pub fn name(&self, index: u16) -> &'static str {
        self.types.get(index as usize).map_or("?", |(_, name, _)| name)
    }
}

/// Хост: события кадра по порядку, до отправки.
#[derive(Resource, Default)]
pub struct Outbox(pub Vec<(u16, Vec<u8>)>);

impl Outbox {
    /// Событие своей формы ([`RawEvent`]) — в очередь кадра.
    pub fn push<F: RawEvent>(&mut self, types: &EventTypes, form: &F) {
        let Some(index) = types.index_of::<F>() else {
            warn!("Сеть: событие {} не зарегистрировано", std::any::type_name::<F>());
            return;
        };
        match postcard::to_stdvec(form) {
            Ok(body) => self.0.push((index, body)),
            Err(error) => warn!("Сеть: событие {} не собрано: {error}", std::any::type_name::<F>()),
        }
    }
}

/// Событие, которое не сообщение Bevy: появление и исчезновение реплицируемых. Хост кладёт его в
/// [`Outbox`] сам ([`Outbox::push`]), клиент применяет [`RawEvent::apply`] сразу при разборе: следующие
/// события того же кадра уже видят поставленную сущность.
pub trait RawEvent: serde::Serialize + serde::de::DeserializeOwned + Send + Sync + 'static {
    fn apply(self, world: &mut World);
}

/// Регистрация [`RawEvent`]: номер типа в общем реестре, разбор у клиента.
pub fn register_raw<F: RawEvent>(app: &mut App) {
    app.init_resource::<EventTypes>();
    let mut types = app.world_mut().resource_mut::<EventTypes>();
    if types.index_of::<F>().is_none() {
        types.types.push((TypeId::of::<F>(), std::any::type_name::<F>(), decode_raw::<F>));
    }
}

fn decode_raw<F: RawEvent>(world: &mut World, body: &[u8]) {
    match postcard::from_bytes::<F>(body) {
        Ok(form) => form.apply(world),
        Err(_) => warn!("Сеть: событие {} не разобрано", std::any::type_name::<F>()),
    }
}

/// Номер следующего события хоста и счётчик для лога.
#[derive(Resource, Default, Debug)]
pub struct EventLog {
    pub next_id: u32,
    /// Клиент: номер последнего применённого события (для переподключения, задача 7.3).
    pub last_applied: u32,
    pub sent: u64,
}

/// Клиент: события, пришедшие в этом кадре, по порядку.
#[derive(Resource, Default)]
struct Inbox(Vec<Event>);

/// Плагин событий: реестр, отправка и приём.
pub struct EventsPlugin;

impl Plugin for EventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Outbox>()
            .init_resource::<EventLog>()
            .init_resource::<Inbox>()
            .configure_sets(Last, (NetSend::Assign, NetSend::Collect, NetSend::Flush).chain())
            .add_systems(Last, flush_events.in_set(NetSend::Flush).run_if(resource_exists::<NetLink>))
            .add_systems(
                Update,
                (collect_events, apply_events).chain().after(NetPoll).in_set(GameSet::Screens).run_if(resource_exists::<NetLink>),
            );
    }
}

/// Регистрация пересылки `T`: отправка у хоста, разбор у клиента.
pub fn register<T: Wire>(app: &mut App) {
    app.init_resource::<EventTypes>();
    let mut types = app.world_mut().resource_mut::<EventTypes>();
    if types.index_of::<T>().is_some() {
        return;
    }
    let index = types.types.len() as u16;
    types.types.push((TypeId::of::<T>(), std::any::type_name::<T>(), decode::<T>));
    app.add_systems(
        Last,
        (move |role: Res<NetRole>, mut reader: MessageReader<T>, ids: Res<super::replica::Ids>, mut out: ResMut<Outbox>| {
            if *role != NetRole::Host {
                reader.read().count();
                return;
            }
            for message in reader.read() {
                let Some(form) = message.to_wire(&*ids) else { continue };
                match postcard::to_stdvec(&form) {
                    Ok(body) => out.0.push((index, body)),
                    Err(error) => warn!("Сеть: событие {} не собрано: {error}", std::any::type_name::<T>()),
                }
            }
        })
        .in_set(NetSend::Collect)
        .run_if(resource_exists::<NetLink>),
    );
}

/// Клиент: тело события в сообщение `T`.
fn decode<T: Wire>(world: &mut World, body: &[u8]) {
    let Ok(form) = postcard::from_bytes::<T::Form>(body) else {
        warn!("Сеть: событие {} не разобрано", std::any::type_name::<T>());
        return;
    };
    let message = {
        let ids = world.resource::<super::replica::Ids>();
        T::from_wire(form, ids as &dyn EntityIds)
    };
    if let Some(message) = message {
        world.write_message(message);
    }
}

/// Хост: события кадра — всем клиентам по порядку, с растущим `event_id`.
pub fn flush_events(role: Res<NetRole>, link: Res<NetLink>, session: Res<Session>, mut out: ResMut<Outbox>, mut log: ResMut<EventLog>) {
    if *role != NetRole::Host {
        out.0.clear();
        return;
    }
    for (message, body) in out.0.drain(..) {
        log.next_id += 1;
        let event = Event { event_id: log.next_id, message, body };
        for peer in session.players.keys() {
            link.send(*peer, &event);
        }
        log.sent += 1;
    }
}

/// Клиент: события из потока — во входящие кадра.
fn collect_events(role: Res<NetRole>, mut packets: MessageReader<NetPacket>, mut inbox: ResMut<Inbox>) {
    for NetPacket(packet) in packets.read() {
        if *role != NetRole::Client || packet.channel != Channel::Events {
            continue;
        }
        if let Some(event) = packet.decode::<Event>() {
            inbox.0.push(event);
        }
    }
}

/// Клиент: пришедшие события пишутся сообщениями своих типов в порядке `event_id`. Пока свой мир
/// забега не построен (старт от хоста ещё идёт через затемнение), события ждут: иначе перестройка мира
/// стёрла бы поставленное по ним.
fn apply_events(world: &mut World) {
    if world.resource::<Inbox>().0.is_empty() {
        return;
    }
    let in_run = world.get_resource::<State<crate::run::GameState>>().is_none_or(|state| {
        matches!(state.get(), crate::run::GameState::Playing | crate::run::GameState::Paused | crate::run::GameState::GameOver)
    });
    if !in_run || world.get_resource::<crate::run::Transition>().is_some_and(|t| t.busy()) {
        return;
    }
    let events = std::mem::take(&mut world.resource_mut::<Inbox>().0);
    for event in events {
        let decoder = world.resource::<EventTypes>().types.get(event.message as usize).map(|(_, _, decode)| *decode);
        match decoder {
            Some(decode) => decode(world, &event.body),
            None => warn!("Сеть: событие неизвестного типа {}", event.message),
        }
        world.resource_mut::<EventLog>().last_applied = event.event_id;
    }
}

#[cfg(test)]
mod tests {
    use bevy::state::app::StatesPlugin;
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::netplay::{NetId, ReplicateMessage};

    /// Фиктивное сообщение о сущности.
    #[derive(Message, Debug, Clone, Copy, PartialEq)]
    struct Boom {
        at: Vec3,
        who: Entity,
    }

    #[derive(Serialize, Deserialize)]
    struct BoomForm {
        at: [f32; 3],
        who: u32,
    }

    impl Wire for Boom {
        type Form = BoomForm;
        fn to_wire(&self, ids: &dyn EntityIds) -> Option<BoomForm> {
            Some(BoomForm { at: self.at.to_array(), who: ids.net_id(self.who)?.0 })
        }
        fn from_wire(form: BoomForm, ids: &dyn EntityIds) -> Option<Self> {
            Some(Boom { at: Vec3::from_array(form.at), who: ids.entity(NetId(form.who))? })
        }
    }

    #[test]
    fn сообщение_хоста_пишется_у_клиента_с_сущностью_клиента() {
        let mut host = App::new();
        host.add_plugins(StatesPlugin).init_resource::<super::super::replica::Ids>().add_message::<Boom>();
        host.replicate_message::<Boom>();
        let host_entity = host.world_mut().spawn_empty().id();
        host.world_mut().resource_mut::<super::super::replica::Ids>().bind(NetId(40), host_entity);
        // Сборка у хоста — та же система, что в игре; сеть подменена очередью `Outbox`.
        host.insert_resource(NetRole::Host);
        host.world_mut().write_message(Boom { at: Vec3::new(1.0, 2.0, 3.0), who: host_entity });
        // Без `NetLink` системы не идут: собираем вручную тем же кодом.
        let ids = host.world().resource::<super::super::replica::Ids>();
        let form = Boom { at: Vec3::new(1.0, 2.0, 3.0), who: host_entity }.to_wire(ids).unwrap();
        let body = postcard::to_stdvec(&form).unwrap();
        let index = host.world().resource::<EventTypes>().index_of::<Boom>().unwrap();

        let mut client = App::new();
        client.init_resource::<super::super::replica::Ids>().init_resource::<Inbox>().init_resource::<EventLog>().add_message::<Boom>();
        client.replicate_message::<Boom>();
        let client_entity = client.world_mut().spawn_empty().id();
        client.world_mut().resource_mut::<super::super::replica::Ids>().bind(NetId(40), client_entity);
        assert_eq!(client.world().resource::<EventTypes>().index_of::<Boom>(), Some(index));
        client.world_mut().resource_mut::<Inbox>().0.push(Event { event_id: 5, message: index, body });
        apply_events(client.world_mut());
        let messages = client.world().resource::<Messages<Boom>>();
        let got: Vec<Boom> = messages.iter_current_update_messages().copied().collect();
        assert_eq!(got, vec![Boom { at: Vec3::new(1.0, 2.0, 3.0), who: client_entity }]);
        assert_eq!(client.world().resource::<EventLog>().last_applied, 5);
    }
}
