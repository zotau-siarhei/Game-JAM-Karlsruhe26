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
    /// Номера типов постоянных изменений забега: они ложатся в [`Journal`].
    permanent: Vec<u16>,
}

impl EventTypes {
    /// Постоянное ли изменение мира событие этого типа (кратер, руины, траншея…).
    pub fn is_permanent(&self, index: u16) -> bool {
        self.permanent.contains(&index)
    }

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
    /// Номер последнего выданного события. Новый хост после смены начинает с `эпоха << 24`
    /// ([`EventLog::start_epoch`]): его номера больше всех номеров прежнего хоста.
    pub next_id: u32,
    /// Клиент: номер последнего применённого события (для переподключения, задача 7.3).
    pub last_applied: u32,
    pub sent: u64,
}

impl EventLog {
    /// Последнее событие, которое это устройство видело: выдало (хост) или применило (клиент).
    pub fn last_seen(&self) -> u32 {
        self.next_id.max(self.last_applied)
    }

    /// Устройство стало хостом эпохи `epoch`: номера дальше всех прежних.
    pub fn start_epoch(&mut self, epoch: u16) {
        self.next_id = self.last_seen().max(u32::from(epoch as u8) << 24);
        self.last_applied = self.next_id;
    }
}

/// Журнал постоянных изменений забега: у хоста — выданные, у клиента — применённые события
/// постоянных типов ([`EventTypes::is_permanent`]): кратеры, траншеи, обвалы, лава, руины, пути,
/// дома регионов. По нему хост досылает вернувшемуся игроку пропущенное, а новый хост после смены
/// получает хвост, которого не видел. Мимолётного (выстрелы, гибель, реплики) и снимков в нём нет.
#[derive(Resource, Default, Debug)]
pub struct Journal {
    /// По возрастанию номера.
    pub events: Vec<Event>,
    ids: std::collections::HashSet<u32>,
    /// Байт тел событий: для лога.
    pub bytes: usize,
}

impl Journal {
    /// Записать событие на его место по номеру; уже записанное не повторяется.
    pub fn push(&mut self, event: Event) {
        if !self.ids.insert(event.event_id) {
            return;
        }
        self.bytes += event.body.len() + 8;
        let at = self.events.partition_point(|e| e.event_id < event.event_id);
        self.events.insert(at, event);
    }

    pub fn contains(&self, event_id: u32) -> bool {
        self.ids.contains(&event_id)
    }

    /// События новее `after`, по порядку.
    pub fn after(&self, after: u32) -> Vec<Event> {
        let start = self.events.partition_point(|event| event.event_id <= after);
        self.events[start..].to_vec()
    }

    pub fn clear(&mut self) {
        self.events.clear();
        self.ids.clear();
        self.bytes = 0;
    }
}

/// Отметить тип `T` постоянным изменением забега: его события ложатся в [`Journal`].
pub fn journal<T: 'static>(app: &mut App) {
    let mut types = app.world_mut().resource_mut::<EventTypes>();
    if let Some(index) = types.index_of::<T>()
        && !types.permanent.contains(&index)
    {
        types.permanent.push(index);
    }
}

/// Клиент применяет события из журнала после возврата: звуки этих кадров глушатся, мир — под
/// занавесом (`net::rejoin`). Пишет сюда [`apply_events`], читает `net::rejoin`.
#[derive(Resource, Default, Debug)]
pub struct Replayed(pub u32);

/// Клиент: события, пришедшие в этом кадре, по порядку.
#[derive(Resource, Default)]
struct Inbox(Vec<Event>);

/// Плагин событий: реестр, отправка и приём.
pub struct EventsPlugin;

impl Plugin for EventsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Outbox>()
            .init_resource::<EventLog>()
            .init_resource::<Journal>()
            .init_resource::<Replayed>()
            .init_resource::<Inbox>()
            .configure_sets(Last, (NetSend::Assign, NetSend::Collect, NetSend::Flush).chain())
            // Меню — сети нет: номера событий следующей комнаты начнутся у её хоста с нуля, и старый
            // `last_applied` отбросил бы их как повторы.
            .add_systems(OnEnter(crate::run::GameState::Menu), |mut log: ResMut<EventLog>, mut inbox: ResMut<Inbox>| {
                *log = EventLog::default();
                inbox.0.clear();
            })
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

/// Хост: события кадра — всем клиентам по порядку, с растущим `event_id`; постоянные — в журнал.
pub fn flush_events(
    role: Res<NetRole>,
    link: Res<NetLink>,
    session: Res<Session>,
    types: Res<EventTypes>,
    (state, next): (Option<Res<State<crate::run::GameState>>>, Option<Res<NextState<crate::run::GameState>>>),
    mut out: ResMut<Outbox>,
    mut log: ResMut<EventLog>,
    mut journal: ResMut<Journal>,
) {
    // Вне мира забега (лобби, в том числе кадр возврата в него после забега) событий нет: клиент,
    // уже стоящий в лобби, применил бы их к следующему забегу.
    let in_run = match (state, next) {
        (Some(state), Some(next)) => crate::run::coming_state(&state, &next).in_run(),
        _ => true,
    };
    if *role != NetRole::Host || !in_run {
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
        if types.is_permanent(message) {
            journal.push(event);
        }
    }
}

/// Хост: событие из чужого журнала (хвост после смены хоста) — применить у себя, переслать всем и
/// записать в журнал с прежним номером. Игроки, у которых оно уже есть, пропустят его по номеру.
pub fn adopt_event(world: &mut World, event: Event) -> bool {
    if world.resource::<Journal>().contains(event.event_id) || !world.resource::<EventTypes>().is_permanent(event.message) {
        return false;
    }
    let decoder = world.resource::<EventTypes>().types.get(event.message as usize).map(|(_, _, decode)| *decode);
    if let Some(decode) = decoder {
        decode(world, &event.body);
    }
    if let Some(link) = world.get_resource::<NetLink>() {
        for peer in world.resource::<Session>().players.keys() {
            link.send(*peer, &event);
        }
    }
    world.resource_mut::<Journal>().push(event);
    true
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
    let state = world.get_resource::<State<crate::run::GameState>>().map(|state| *state.get());
    let in_run = state.is_none_or(|state| state.in_run());
    let busy = world.get_resource::<crate::run::Transition>().is_some_and(|t| t.busy());
    if !in_run {
        // В лобби события — только прошлого забега, дошедшие после его конца: в следующем они легли бы
        // на новый мир. События следующего хост шлёт, когда старт уже идёт (переход).
        if state == Some(crate::run::GameState::Lobby) && !busy {
            world.resource_mut::<Inbox>().0.clear();
        }
        return;
    }
    if busy {
        return;
    }
    let events = std::mem::take(&mut world.resource_mut::<Inbox>().0);
    for event in events {
        // Повтор (журнал после возврата, хвост после смены хоста) — уже применено.
        // Номер 0 — состав мира для вернувшегося (`snapshot::Resync`): всегда и без номера.
        // Повтор постоянного узнаётся по журналу: хвост прежней эпохи после смены хоста может прийти
        // и после событий новой; мимолётное — по номеру.
        let numbered = event.event_id != 0;
        let permanent = world.resource::<EventTypes>().is_permanent(event.message);
        let seen = if permanent {
            world.resource::<Journal>().contains(event.event_id)
        } else {
            event.event_id <= world.resource::<EventLog>().last_applied
        };
        if numbered && seen {
            continue;
        }
        let decoder = world.resource::<EventTypes>().types.get(event.message as usize).map(|(_, _, decode)| *decode);
        match decoder {
            Some(decode) => decode(world, &event.body),
            None => warn!("Сеть: событие неизвестного типа {}", event.message),
        }
        if !numbered {
            continue;
        }
        let mut log = world.resource_mut::<EventLog>();
        log.last_applied = log.last_applied.max(event.event_id);
        if permanent {
            world.resource_mut::<Replayed>().0 += 1;
            world.resource_mut::<Journal>().push(event);
        }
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
        client.init_resource::<super::super::replica::Ids>().init_resource::<Inbox>().init_resource::<EventLog>().init_resource::<Journal>().init_resource::<Replayed>().add_message::<Boom>();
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

    /// Постоянное событие-«взрыв» без сущностей.
    #[derive(Message, Debug, Clone, Copy, PartialEq)]
    struct Crater(f32);

    impl Wire for Crater {
        type Form = f32;
        fn to_wire(&self, _: &dyn EntityIds) -> Option<f32> {
            Some(self.0)
        }
        fn from_wire(form: f32, _: &dyn EntityIds) -> Option<Self> {
            Some(Crater(form))
        }
    }

    fn device(applied: &[u32]) -> App {
        let mut app = App::new();
        app.init_resource::<super::super::replica::Ids>()
            .init_resource::<Inbox>()
            .init_resource::<EventLog>()
            .init_resource::<Journal>()
            .init_resource::<Replayed>()
            .add_message::<Crater>();
        app.replicate_message::<Crater>();
        journal::<Crater>(&mut app);
        for id in applied {
            app.world_mut().resource_mut::<Journal>().push(event(*id));
        }
        app.world_mut().resource_mut::<EventLog>().last_applied = applied.iter().copied().max().unwrap_or(0);
        app
    }

    fn event(id: u32) -> Event {
        Event { event_id: id, message: 0, body: postcard::to_stdvec(&(id as f32)).unwrap() }
    }

    fn craters(app: &App) -> Vec<f32> {
        app.world().resource::<Messages<Crater>>().iter_current_update_messages().map(|c| c.0).collect()
    }

    #[test]
    fn хвост_журнала_доходит_до_нового_хоста_и_до_всех() {
        // Прежний хост успел разослать события 1–5: новый хост видел 1–3, игрок A — все, игрок B — 1–4.
        let mut host = device(&[1, 2, 3]);
        let a = device(&[1, 2, 3, 4, 5]);
        let mut b = device(&[1, 2, 3, 4]);
        host.world_mut().resource_mut::<EventLog>().start_epoch(2);
        let new_epoch = 2 << 24 | 1;
        // A вернулся: у него больше — хвост после последнего события прежнего хоста у нового хоста.
        let tail = a.world().resource::<Journal>().after(3);
        assert_eq!(tail.iter().map(|e| e.event_id).collect::<Vec<_>>(), vec![4, 5]);
        let adopted: Vec<bool> = tail.iter().map(|e| adopt_event(host.world_mut(), e.clone())).collect();
        assert_eq!(adopted, vec![true, true]);
        assert_eq!(craters(&host), vec![4.0, 5.0], "новый хост применил хвост");
        assert!(!adopt_event(host.world_mut(), event(5)), "повтор не применяется");
        // B получает от нового хоста его событие новой эпохи и пересланный хвост — в любом порядке.
        b.world_mut().resource_mut::<Inbox>().0.extend([event(new_epoch), event(4), event(5)]);
        apply_events(b.world_mut());
        assert_eq!(craters(&b), vec![new_epoch as f32, 5.0], "у B — новое и пропущенное, без повтора 4");
        let ids: Vec<u32> = b.world().resource::<Journal>().events.iter().map(|e| e.event_id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5, new_epoch], "журнал по порядку номеров");
        // Вернувшемуся позже хост отдаёт и хвост, и новое.
        let host_ids: Vec<u32> = host.world().resource::<Journal>().after(2).iter().map(|e| e.event_id).collect();
        assert_eq!(host_ids, vec![3, 4, 5]);
    }
}
