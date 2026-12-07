//! Комнаты службы: вход игроков, коды, быстрая игра, выбор хоста по эпохам, места на время обрыва,
//! пределы. Чистая логика без сети: время приходит снаружи, ответы — список [`Out`], поэтому всё
//! проверяется тестами. Сеть — `service.rs`.
//!
//! Игрок известен по `sub` Google (проверен до [`Rooms::connect`]); ключ узла iroh — транспорт: он
//! нужен ретранслятору ([`Rooms::relay_allowed`]) и новый на каждый запуск игры.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use iroh::EndpointId;

use crate::protocol::{
    CODE_LENGTH, DeviceClass, FromService, MAX_FRAME, MAX_PLAYERS, RoomError, ServiceError, ToService, parse_room_code,
    room_code_from,
};

/// Хост без `Alive` дольше этого — потерян, служба назначает другого.
pub const HOST_TIMEOUT: Duration = Duration::from_secs(2);
/// Место игрока, потерявшего связь, держится столько.
pub const SEAT_HOLD: Duration = Duration::from_secs(30);
/// Перерыв между `tick` дольше — служба сама стояла.
pub const STALL: Duration = Duration::from_secs(1);
/// Комната в лобби живёт столько.
pub const LOBBY_LIFETIME: Duration = Duration::from_secs(30 * 60);
/// Комнат на сервере не больше.
pub const MAX_ROOMS: usize = 500;
/// Новых комнат в минуту с одного аккаунта не больше.
pub const CREATIONS_PER_MINUTE: usize = 5;
/// Неудачных входов по коду за минуту у аккаунта не больше: дальше — «не найдено» без поиска, код не подобрать.
pub const FAILED_JOINS_PER_MINUTE: usize = 10;
/// Адрес узла игрока (`EndpointAddr` в `postcard`): ключ и все его адреса — у машины с десятками сетей
/// это несколько КБ. Длиннее служба не принимает (`service.rs`).
pub const MAX_ADDR: usize = 8 * 1024;

/// Номер соединения со службой.
pub type SessionId = u64;

/// Что отправить в соединения после действия.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    Send(SessionId, FromService),
    /// Сообщить причину и закрыть соединение.
    Close(SessionId, ServiceError),
}

/// Соединение вошедшего игрока.
struct Session {
    endpoint: EndpointId,
    sub: String,
    device: DeviceClass,
    addr: Vec<u8>,
    /// Комната и номер игрока в ней.
    seat: Option<(String, u8)>,
}

/// Место игрока в комнате; держится [`SEAT_HOLD`] после обрыва.
struct Seat {
    sub: String,
    endpoint: EndpointId,
    device: DeviceClass,
    addr: Vec<u8>,
    token: u64,
    session: Option<SessionId>,
    left_at: Option<Instant>,
    /// Хост замолчал (нет `Alive`): соединение может ещё числиться живым до таймаута QUIC, но
    /// новым хостом его не назначают, пока от него не придёт хоть что-то.
    silent: bool,
}

struct Room {
    difficulty: u8,
    quick: bool,
    created: Instant,
    /// С каких пор комната в лобби: создана или хост вернулся после забега ([`LOBBY_LIFETIME`]).
    lobby_since: Instant,
    running: bool,
    epoch: u16,
    /// Номер хоста; `None` — хост ушёл, а замены пока нет.
    host: Option<u8>,
    host_alive: Instant,
    seats: BTreeMap<u8, Seat>,
}

impl Room {
    fn connected(&self) -> impl Iterator<Item = (u8, SessionId)> + '_ {
        self.seats.iter().filter_map(|(player, seat)| Some((*player, seat.session?)))
    }

    /// Хост на связи: в лобби без хоста новому игроку не к кому соединяться.
    fn host_online(&self) -> bool {
        self.host.and_then(|host| self.seats.get(&host)).is_some_and(|seat| seat.session.is_some())
    }

    fn free_place(&self) -> Option<u8> {
        (0..MAX_PLAYERS).find(|player| !self.seats.contains_key(player))
    }

    fn host_addr(&self) -> Vec<u8> {
        self.host
            .and_then(|host| self.seats.get(&host))
            .map(|seat| seat.addr.clone())
            .unwrap_or_default()
    }
}

/// Нагрузка для журнала.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Load {
    pub rooms: usize,
    pub players: usize,
    pub sessions: usize,
}

/// Все комнаты и соединения службы.
pub struct Rooms {
    sessions: HashMap<SessionId, Session>,
    by_sub: HashMap<String, SessionId>,
    rooms: HashMap<String, Room>,
    creations: HashMap<String, Vec<Instant>>,
    /// Неудачные входы по коду за последнюю минуту, по `sub`.
    failed_joins: HashMap<String, Vec<Instant>>,
    next_session: SessionId,
    random: Box<dyn FnMut() -> u64 + Send>,
    /// Смен хоста с запуска: в журнал идёт разница за минуту.
    pub host_changes: u64,
    /// Прошлый `tick`: служба, сама стоявшая дольше [`STALL`], не судит о потере хостов.
    last_tick: Option<Instant>,
}

impl Rooms {
    /// `random` — источник случайных чисел для кодов и токенов мест.
    pub fn new(random: impl FnMut() -> u64 + Send + 'static) -> Self {
        Self {
            sessions: HashMap::new(),
            by_sub: HashMap::new(),
            rooms: HashMap::new(),
            creations: HashMap::new(),
            failed_joins: HashMap::new(),
            next_session: 1,
            random: Box::new(random),
            host_changes: 0,
            last_tick: None,
        }
    }

    /// Игрок вошёл: `id_token` уже проверен. Прежнее соединение того же аккаунта закрывается.
    pub fn connect(&mut self, endpoint: EndpointId, sub: String, device: DeviceClass, addr: Vec<u8>, now: Instant) -> (SessionId, Vec<Out>) {
        let mut out = Vec::new();
        if let Some(old) = self.by_sub.get(&sub).copied() {
            out.push(Out::Close(old, ServiceError::Replaced));
            self.detach(old, now);
        }
        let session = self.next_session;
        self.next_session += 1;
        self.by_sub.insert(sub.clone(), session);
        self.sessions.insert(session, Session { endpoint, sub, device, addr, seat: None });
        out.push(Out::Send(session, FromService::Welcome));
        (session, out)
    }

    /// Соединение закрылось: место в комнате держится [`SEAT_HOLD`].
    pub fn disconnect(&mut self, session: SessionId, now: Instant) {
        self.detach(session, now);
    }

    /// Убирает соединение; место игрока остаётся ждать возврата.
    fn detach(&mut self, session: SessionId, now: Instant) {
        let Some(gone) = self.sessions.remove(&session) else {
            return;
        };
        if self.by_sub.get(&gone.sub) == Some(&session) {
            self.by_sub.remove(&gone.sub);
        }
        if let Some((code, player)) = gone.seat
            && let Some(seat) = self.rooms.get_mut(&code).and_then(|room| room.seats.get_mut(&player))
            && seat.session == Some(session)
        {
            seat.session = None;
            seat.left_at = Some(now);
        }
    }

    /// Датаграмма `Alive` от хоста.
    /// От игрока что-то пришло: он на связи.
    fn heard(&mut self, session: SessionId) {
        let Some((code, player)) = self.sessions.get(&session).and_then(|s| s.seat.clone()) else {
            return;
        };
        if let Some(seat) = self.rooms.get_mut(&code).and_then(|room| room.seats.get_mut(&player))
            && seat.session == Some(session)
        {
            seat.silent = false;
        }
    }

    pub fn alive(&mut self, session: SessionId, epoch: u16, now: Instant) {
        self.heard(session);
        let Some((code, player)) = self.sessions.get(&session).and_then(|s| s.seat.clone()) else {
            return;
        };
        if let Some(room) = self.rooms.get_mut(&code)
            && room.host == Some(player)
            && room.epoch == epoch
        {
            room.host_alive = now;
        }
    }

    /// Пакет игрока.
    pub fn handle(&mut self, session: SessionId, packet: ToService, now: Instant) -> Vec<Out> {
        if !self.sessions.contains_key(&session) {
            return Vec::new();
        }
        self.heard(session);
        let error = |error: RoomError| vec![Out::Send(session, FromService::RoomError(error))];
        match packet {
            ToService::Hello { .. } => vec![Out::Close(session, ServiceError::BadRequest)],
            ToService::UpdateAddr { addr } => {
                let seat = self.sessions.get(&session).and_then(|s| s.seat.clone());
                if let Some((code, player)) = seat
                    && let Some(seat) = self.rooms.get_mut(&code).and_then(|room| room.seats.get_mut(&player))
                {
                    seat.addr = addr.clone();
                }
                if let Some(s) = self.sessions.get_mut(&session) {
                    s.addr = addr;
                }
                Vec::new()
            }
            ToService::CreateRoom { difficulty } => {
                if let Some(refused) = self.creation_refused(session, now) {
                    return error(refused);
                }
                let mut out = self.leave(session, now);
                out.extend(self.create(session, difficulty, false, now));
                out
            }
            ToService::QuickMatch { difficulty } => {
                let open = self
                    .rooms
                    .iter()
                    .filter(|(_, room)| room.quick && !room.running && room.difficulty == difficulty && room.host_online())
                    .filter(|(_, room)| room.seats.len() < MAX_PLAYERS as usize)
                    .max_by_key(|(_, room)| (room.seats.len(), std::cmp::Reverse(room.created)))
                    .map(|(code, _)| code.clone());
                if open.is_none()
                    && let Some(refused) = self.creation_refused(session, now)
                {
                    return error(refused);
                }
                let mut out = self.leave(session, now);
                match open {
                    Some(code) => out.extend(self.join(session, &code)),
                    None => out.extend(self.create(session, difficulty, true, now)),
                }
                out
            }
            ToService::JoinRoom { code } => {
                let sub = self.sessions[&session].sub.clone();
                let failed = self.failed_joins.entry(sub.clone()).or_default();
                failed.retain(|at| now.duration_since(*at) < Duration::from_secs(60));
                if failed.len() >= FAILED_JOINS_PER_MINUTE {
                    return error(RoomError::NotFound);
                }
                let Some(code) = parse_room_code(&code) else {
                    failed.push(now);
                    return error(RoomError::NotFound);
                };
                if !self.rooms.contains_key(&code) {
                    failed.push(now);
                    return error(RoomError::NotFound);
                }
                let mut out = self.leave(session, now);
                let joined = self.join(session, &code);
                // Любой отказ (полна, идёт забег, хоста нет) — тоже неудачная попытка.
                if joined.iter().any(|out| matches!(out, Out::Send(_, FromService::RoomError(_)))) {
                    self.failed_joins.entry(sub).or_default().push(now);
                }
                out.extend(joined);
                out
            }
            ToService::Reconnect { code, player, session_token } => self.reconnect(session, &code, player, session_token, now),
            ToService::RunStarted => match self.hosted_room(session) {
                Some(code) => {
                    if let Some(room) = self.rooms.get_mut(&code) {
                        room.running = true;
                    }
                    Vec::new()
                }
                None => error(RoomError::NotAllowed),
            },
            ToService::RunEnded => match self.hosted_room(session) {
                Some(code) => {
                    if let Some(room) = self.rooms.get_mut(&code)
                        && room.running
                    {
                        room.running = false;
                        room.lobby_since = now;
                    }
                    Vec::new()
                }
                None => error(RoomError::NotAllowed),
            },
            ToService::YieldHost { checkpoint } => match self.hosted_room(session) {
                Some(code) => self.migrate(&code, now, Some(checkpoint)),
                None => error(RoomError::NotAllowed),
            },
            // Подсказка клиента: решает служба по `Alive`.
            ToService::HostLost => Vec::new(),
            ToService::Leave => self.leave(session, now),
        }
    }

    /// Комната, где это соединение — хост.
    fn hosted_room(&self, session: SessionId) -> Option<String> {
        let (code, player) = self.sessions.get(&session)?.seat.clone()?;
        (self.rooms.get(&code)?.host == Some(player)).then_some(code)
    }

    /// Почему игроку сейчас нельзя создать комнату: сервер полон или он создал 5 за минуту.
    fn creation_refused(&self, session: SessionId, now: Instant) -> Option<RoomError> {
        if self.rooms.len() >= MAX_ROOMS {
            return Some(RoomError::ServerBusy);
        }
        let sub = &self.sessions.get(&session)?.sub;
        let recent = self.creations.get(sub).map_or(0, |recent| {
            recent.iter().filter(|at| now.duration_since(**at) < Duration::from_secs(60)).count()
        });
        (recent >= CREATIONS_PER_MINUTE).then_some(RoomError::TooManyRooms)
    }

    /// Новая комната с игроком-хостом. Пределы проверены [`Self::creation_refused`].
    fn create(&mut self, session: SessionId, difficulty: u8, quick: bool, now: Instant) -> Vec<Out> {
        let sub = self.sessions[&session].sub.clone();
        let recent = self.creations.entry(sub).or_default();
        recent.retain(|at| now.duration_since(*at) < Duration::from_secs(60));
        recent.push(now);
        let code = loop {
            let random: [u32; CODE_LENGTH] = std::array::from_fn(|_| (self.random)() as u32);
            let code = room_code_from(random);
            if !self.rooms.contains_key(&code) {
                break code;
            }
        };
        self.rooms.insert(
            code.clone(),
            Room {
                difficulty,
                quick,
                created: now,
                lobby_since: now,
                running: false,
                epoch: 1,
                host: Some(0),
                host_alive: now,
                seats: BTreeMap::new(),
            },
        );
        self.seat(session, &code, 0)
    }

    fn join(&mut self, session: SessionId, code: &str) -> Vec<Out> {
        let error = |error: RoomError| vec![Out::Send(session, FromService::RoomError(error))];
        let Some(room) = self.rooms.get(code) else {
            return error(RoomError::NotFound);
        };
        if room.running {
            return error(RoomError::RunInProgress);
        }
        // Лобби, где хост оборвался и ещё не вернулся: соединяться не с кем.
        if !room.host_online() {
            return error(RoomError::NotFound);
        }
        let Some(player) = room.free_place() else {
            return error(RoomError::Full);
        };
        self.seat(session, code, player)
    }

    /// Сажает игрока на место и отвечает `RoomJoined`.
    fn seat(&mut self, session: SessionId, code: &str, player: u8) -> Vec<Out> {
        let token = (self.random)();
        let Some(me) = self.sessions.get_mut(&session) else {
            return Vec::new();
        };
        me.seat = Some((code.to_string(), player));
        let seat = Seat {
            sub: me.sub.clone(),
            endpoint: me.endpoint,
            device: me.device,
            addr: me.addr.clone(),
            token,
            session: Some(session),
            left_at: None,
            silent: false,
        };
        let room = self.rooms.get_mut(code).expect("комната есть");
        room.seats.insert(player, seat);
        vec![Out::Send(session, joined(code, room, player))]
    }

    fn reconnect(&mut self, session: SessionId, code: &str, player: u8, token: u64, now: Instant) -> Vec<Out> {
        let not_found = vec![Out::Send(session, FromService::RoomError(RoomError::NotFound))];
        let Some(code) = parse_room_code(code) else {
            return not_found;
        };
        let (sub, endpoint, device, addr) = {
            let me = &self.sessions[&session];
            (me.sub.clone(), me.endpoint, me.device, me.addr.clone())
        };
        let Some(seat) = self.rooms.get(&code).and_then(|room| room.seats.get(&player)) else {
            return not_found;
        };
        if seat.token != token || seat.sub != sub {
            return not_found;
        }
        // Место, которое это соединение уже держит в другой комнате (или другое в этой), освобождается:
        // иначе за ушедшим игроком навсегда осталось бы «живое» место.
        let mut out = Vec::new();
        if self.sessions[&session].seat.as_ref().is_some_and(|held| *held != (code.clone(), player)) {
            out.extend(self.leave(session, now));
        }
        let Some(seat) = self.rooms.get(&code).and_then(|room| room.seats.get(&player)) else {
            return not_found;
        };
        if let Some(old) = seat.session
            && old != session
        {
            out.push(Out::Close(old, ServiceError::Replaced));
            if let Some(old) = self.sessions.get_mut(&old) {
                old.seat = None;
            }
        }
        let room = self.rooms.get_mut(&code).expect("комната есть");
        let seat = room.seats.get_mut(&player).expect("место есть");
        seat.session = Some(session);
        seat.left_at = None;
        seat.silent = false;
        seat.endpoint = endpoint;
        seat.device = device;
        seat.addr = addr;
        if let Some(me) = self.sessions.get_mut(&session) {
            me.seat = Some((code.clone(), player));
        }
        out.push(Out::Send(session, joined(&code, room, player)));
        out
    }

    /// Игрок вышел из комнаты сам: место освобождается сразу; ушёл хост — сразу новый.
    fn leave(&mut self, session: SessionId, now: Instant) -> Vec<Out> {
        let Some((code, player)) = self.sessions.get_mut(&session).and_then(|s| s.seat.take()) else {
            return Vec::new();
        };
        let Some(room) = self.rooms.get_mut(&code) else {
            return Vec::new();
        };
        room.seats.remove(&player);
        if room.seats.is_empty() {
            self.rooms.remove(&code);
            return Vec::new();
        }
        if room.host == Some(player) {
            room.host = None;
            return self.migrate(&code, now, None);
        }
        Vec::new()
    }

    /// Новый хост: лучший по классу устройства среди тех, кто на связи, кроме прежнего; при равенстве —
    /// меньший номер. Эпоха растёт, все в комнате получают `HostChanged`. Замены нет — ничего.
    fn migrate(&mut self, code: &str, now: Instant, checkpoint: Option<Vec<u8>>) -> Vec<Out> {
        let Some(room) = self.rooms.get_mut(code) else {
            return Vec::new();
        };
        let Some(next) = room
            .seats
            .iter()
            .filter(|(player, seat)| seat.session.is_some() && !seat.silent && Some(**player) != room.host)
            .min_by_key(|(player, seat)| (seat.device, **player))
            .map(|(player, _)| *player)
        else {
            return Vec::new();
        };
        room.epoch = room.epoch.wrapping_add(1);
        room.host = Some(next);
        room.host_alive = now;
        self.host_changes += 1;
        let addr = room.seats[&next].addr.clone();
        // Точка, с которой `HostChanged` не влез бы в кадр, не отправляется: смена хоста идёт без неё.
        let checkpoint = checkpoint.filter(|point| point.len() + addr.len() + 64 <= MAX_FRAME);
        let changed = FromService::HostChanged { epoch: room.epoch, player: next, addr, checkpoint };
        room.connected().map(|(_, session)| Out::Send(session, changed.clone())).collect()
    }

    /// Раз в доли секунды: потерянные хосты, истёкшие места, старые лобби, пустые комнаты.
    pub fn tick(&mut self, now: Instant) -> Vec<Out> {
        let mut out = Vec::new();
        // Служба сама стояла (машина под нагрузкой): `Alive` хостов могли не дойти по её вине —
        // время ожидания сдвигается на простой.
        let stalled = self.last_tick.map_or(Duration::ZERO, |last| now.duration_since(last)).saturating_sub(STALL);
        self.last_tick = Some(now);
        if !stalled.is_zero() {
            for room in self.rooms.values_mut() {
                room.host_alive += stalled;
            }
        }
        let codes: Vec<String> = self.rooms.keys().cloned().collect();
        for code in codes {
            let room = self.rooms.get_mut(&code).expect("комната есть");
            room.seats.retain(|_, seat| seat.left_at.is_none_or(|left| now.duration_since(left) < SEAT_HOLD));
            if room.host.is_some_and(|host| !room.seats.contains_key(&host)) {
                room.host = None;
            }
            if room.seats.is_empty() {
                self.rooms.remove(&code);
                continue;
            }
            if !room.running && now.duration_since(room.lobby_since) >= LOBBY_LIFETIME {
                let room = self.rooms.remove(&code).expect("комната есть");
                for (_, session) in room.connected() {
                    if let Some(s) = self.sessions.get_mut(&session) {
                        s.seat = None;
                    }
                    out.push(Out::Send(session, FromService::RoomClosed));
                }
                continue;
            }
            if room.host.is_none() || now.duration_since(room.host_alive) > HOST_TIMEOUT {
                if let Some(seat) = room.host.and_then(|host| room.seats.get_mut(&host)) {
                    seat.silent = true;
                }
                out.extend(self.migrate(&code, now, None));
            }
        }
        self.creations
            .retain(|_, recent| recent.iter().any(|at| now.duration_since(*at) < Duration::from_secs(60)));
        self.failed_joins
            .retain(|_, recent| recent.iter().any(|at| now.duration_since(*at) < Duration::from_secs(60)));
        out
    }

    /// Узлы, которых пускает ретранслятор: вошедшие в службу и места в комнатах (вернувшийся после
    /// обрыва переподключается к хосту через ретранслятор раньше, чем к службе).
    pub fn relay_allowed(&self) -> HashSet<EndpointId> {
        let sessions = self.sessions.values().map(|s| s.endpoint);
        let seats = self.rooms.values().flat_map(|room| room.seats.values().map(|seat| seat.endpoint));
        sessions.chain(seats).collect()
    }

    pub fn load(&self) -> Load {
        Load {
            rooms: self.rooms.len(),
            players: self.rooms.values().map(|room| room.seats.len()).sum(),
            sessions: self.sessions.len(),
        }
    }
}

/// `RoomJoined` для игрока `player`.
fn joined(code: &str, room: &Room, player: u8) -> FromService {
    FromService::RoomJoined {
        code: code.to_string(),
        player,
        difficulty: room.difficulty,
        quick: room.quick,
        epoch: room.epoch,
        host: room.host.unwrap_or(player),
        host_addr: room.host_addr(),
        session_token: room.seats[&player].token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn endpoint(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    struct World {
        rooms: Rooms,
        start: Instant,
    }

    impl World {
        fn new() -> Self {
            let mut counter = 0u64;
            Self {
                rooms: Rooms::new(move || {
                    counter = counter.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    counter >> 11
                }),
                start: Instant::now(),
            }
        }

        fn at(&self, seconds: f32) -> Instant {
            self.start + Duration::from_secs_f32(seconds)
        }

        fn player(&mut self, n: u8, device: DeviceClass) -> SessionId {
            let (session, out) = self.rooms.connect(endpoint(n), format!("sub{n}"), device, vec![n], self.start);
            assert!(out.contains(&Out::Send(session, FromService::Welcome)));
            session
        }

        fn send(&mut self, session: SessionId, packet: ToService, seconds: f32) -> Vec<Out> {
            let now = self.at(seconds);
            self.rooms.handle(session, packet, now)
        }
    }

    /// Код комнаты из ответа `RoomJoined`.
    fn joined_code(out: &[Out]) -> (String, u8, u64) {
        out.iter()
            .find_map(|out| match out {
                Out::Send(_, FromService::RoomJoined { code, player, session_token, .. }) => {
                    Some((code.clone(), *player, *session_token))
                }
                _ => None,
            })
            .expect("RoomJoined")
    }

    #[test]
    fn создание_и_вход_по_коду() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let guest = world.player(2, DeviceClass::Phone);
        let (code, player, _) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        assert_eq!(player, 0);
        let out = world.send(guest, ToService::JoinRoom { code: code.to_lowercase() }, 0.1);
        let Out::Send(_, FromService::RoomJoined { player, host, host_addr, .. }) = &out[0] else {
            panic!("{out:?}");
        };
        assert_eq!((*player, *host, host_addr.as_slice()), (1, 0, &[1u8][..]));
    }

    #[test]
    fn неверный_код_полная_комната_и_забег() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        let stranger = world.player(9, DeviceClass::Phone);
        assert_eq!(
            world.send(stranger, ToService::JoinRoom { code: "ZZZZ".into() }, 0.0),
            vec![Out::Send(stranger, FromService::RoomError(RoomError::NotFound))]
        );
        for n in 2..=4 {
            let guest = world.player(n, DeviceClass::Phone);
            joined_code(&world.send(guest, ToService::JoinRoom { code: code.clone() }, 0.0));
        }
        assert_eq!(
            world.send(stranger, ToService::JoinRoom { code: code.clone() }, 0.0),
            vec![Out::Send(stranger, FromService::RoomError(RoomError::Full))]
        );
        let host2 = world.player(10, DeviceClass::Computer);
        let (code2, ..) = joined_code(&world.send(host2, ToService::CreateRoom { difficulty: 1 }, 0.0));
        world.send(host2, ToService::RunStarted, 0.0);
        assert_eq!(
            world.send(stranger, ToService::JoinRoom { code: code2 }, 0.0),
            vec![Out::Send(stranger, FromService::RoomError(RoomError::RunInProgress))]
        );
    }

    #[test]
    fn быстрая_игра_собирает_в_одну_комнату() {
        let mut world = World::new();
        let first = world.player(1, DeviceClass::Phone);
        let second = world.player(2, DeviceClass::Phone);
        let other = world.player(3, DeviceClass::Phone);
        let (code1, player1, _) = joined_code(&world.send(first, ToService::QuickMatch { difficulty: 1 }, 0.0));
        let (code2, player2, _) = joined_code(&world.send(second, ToService::QuickMatch { difficulty: 1 }, 0.1));
        let (code3, ..) = joined_code(&world.send(other, ToService::QuickMatch { difficulty: 2 }, 0.2));
        assert_eq!((code1.as_str(), player1, player2), (code2.as_str(), 0, 1));
        assert_ne!(code3, code1, "другая сложность — другая комната");
    }

    #[test]
    fn после_забега_комната_снова_открыта_для_быстрой_игры() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let mate = world.player(2, DeviceClass::Computer);
        let (code, ..) = joined_code(&world.send(host, ToService::QuickMatch { difficulty: 0 }, 0.0));
        joined_code(&world.send(mate, ToService::QuickMatch { difficulty: 0 }, 0.1));
        world.send(host, ToService::RunStarted, 1.0);
        let late = world.player(3, DeviceClass::Computer);
        let (other, ..) = joined_code(&world.send(late, ToService::QuickMatch { difficulty: 0 }, 2.0));
        assert_ne!(other, code, "в идущий забег быстрая игра не ставит");
        world.send(late, ToService::Leave, 2.5);
        // Забег шёл 40 минут: лобби после него живёт заново, а не закрывается сразу.
        let back = 40.0 * 60.0;
        assert_eq!(world.send(mate, ToService::RunEnded, back), vec![Out::Send(mate, FromService::RoomError(RoomError::NotAllowed))]);
        assert!(world.send(host, ToService::RunEnded, back).is_empty());
        world.rooms.alive(host, 1, world.at(back + 0.5));
        assert!(world.rooms.tick(world.at(back + 1.0)).is_empty(), "лобби не закрыто");
        let (again, player, _) = joined_code(&world.send(late, ToService::QuickMatch { difficulty: 0 }, back + 1.5));
        assert_eq!((again.as_str(), player), (code.as_str(), 2), "быстрая игра — в лобби после забега");
    }

    #[test]
    fn в_лобби_без_хоста_не_входят() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let (code, ..) = joined_code(&world.send(host, ToService::QuickMatch { difficulty: 1 }, 0.0));
        world.rooms.disconnect(host, world.at(0.5));
        let late = world.player(2, DeviceClass::Computer);
        let (other, player, _) = joined_code(&world.send(late, ToService::QuickMatch { difficulty: 1 }, 1.0));
        assert_ne!(other, code, "быстрая игра не ставит в комнату с оборванным хостом");
        assert_eq!(player, 0, "новый игрок — хост своей комнаты");
        let third = world.player(3, DeviceClass::Computer);
        let out = world.send(third, ToService::JoinRoom { code }, 1.5);
        assert!(matches!(&out[..], [Out::Send(_, FromService::RoomError(RoomError::NotFound))]), "{out:?}");
    }

    #[test]
    fn потеря_хоста_назначает_лучшего_и_эпоха_растёт_на_один() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Phone);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        let weak = world.player(2, DeviceClass::PhoneLow);
        let strong = world.player(3, DeviceClass::Computer);
        world.send(weak, ToService::JoinRoom { code: code.clone() }, 0.0);
        world.send(strong, ToService::JoinRoom { code }, 0.0);
        world.send(host, ToService::RunStarted, 0.0);
        let now = world.at(1.5);
        world.rooms.alive(host, 1, now);
        assert!(world.rooms.tick(world.at(3.0)).is_empty(), "Alive был 1,5 с назад");
        let out = world.rooms.tick(world.at(3.6));
        assert_eq!(out.len(), 3, "HostChanged всем троим: {out:?}");
        for out in &out {
            let Out::Send(_, FromService::HostChanged { epoch, player, addr, .. }) = out else {
                panic!("{out:?}");
            };
            assert_eq!((*epoch, *player, addr.as_slice()), (2, 2, &[3u8][..]));
        }
        assert_eq!(world.rooms.host_changes, 1);
        // Новый хост жив — больше смен нет.
        let now = world.at(4.0);
        world.rooms.alive(strong, 2, now);
        assert!(world.rooms.tick(world.at(5.0)).is_empty());
    }

    #[test]
    fn замолчавший_хост_не_становится_хостом_снова() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let second = world.player(2, DeviceClass::Computer);
        let third = world.player(3, DeviceClass::Computer);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        world.send(second, ToService::JoinRoom { code: code.clone() }, 0.0);
        world.send(third, ToService::JoinRoom { code }, 0.0);
        // Хост убит: соединение ещё числится, но `Alive` нет — хостом становится игрок 1.
        for k in 1..=10 {
            world.rooms.tick(world.at(k as f32 * 0.25));
        }
        assert_eq!(world.rooms.host_changes, 1);
        // Новый хост вышел: роль — игроку 2, а не замолчавшему 0.
        let out = world.send(second, ToService::Leave, 2.6);
        assert!(
            out.iter().all(|out| matches!(out, Out::Send(_, FromService::HostChanged { player: 2, .. }))) && !out.is_empty(),
            "{out:?}"
        );
    }

    #[test]
    fn служба_после_своей_остановки_не_меняет_хоста_сразу() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let guest = world.player(2, DeviceClass::Computer);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        world.send(guest, ToService::JoinRoom { code }, 0.0);
        assert!(world.rooms.tick(world.at(0.25)).is_empty());
        // Служба стояла 3 с: `Alive` хоста ещё в очереди — смены нет.
        assert!(world.rooms.tick(world.at(3.25)).is_empty(), "служба сама стояла");
        let now = world.at(3.3);
        world.rooms.alive(host, 1, now);
        assert!(world.rooms.tick(world.at(3.5)).is_empty());
        // Хост и правда замолчал: через 2 с после последнего `Alive` — смена.
        for k in 0..12 {
            world.rooms.tick(world.at(3.75 + k as f32 * 0.25));
        }
        assert_eq!(world.rooms.host_changes, 1);
    }

    #[test]
    fn уход_в_фон_меняет_хоста_сразу_с_контрольной_точкой() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let guest = world.player(2, DeviceClass::Phone);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        world.send(guest, ToService::JoinRoom { code }, 0.0);
        let out = world.send(host, ToService::YieldHost { checkpoint: vec![7, 7] }, 0.5);
        assert!(out.iter().all(|out| matches!(
            out,
            Out::Send(_, FromService::HostChanged { player: 1, epoch: 2, checkpoint: Some(c), .. }) if c == &vec![7, 7]
        )));
        assert_eq!(out.len(), 2);
        // Прежний хост с прежней эпохой больше не хост: его Alive не продлевает ничего.
        assert_eq!(
            world.send(host, ToService::RunStarted, 0.6),
            vec![Out::Send(host, FromService::RoomError(RoomError::NotAllowed))]
        );
    }

    #[test]
    fn один_оставшийся_становится_хостом() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let guest = world.player(2, DeviceClass::PhoneLow);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        world.send(guest, ToService::JoinRoom { code }, 0.0);
        world.rooms.disconnect(host, world.at(1.0));
        let out = world.rooms.tick(world.at(2.5));
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], Out::Send(s, FromService::HostChanged { player: 1, .. }) if *s == guest));
    }

    #[test]
    fn возврат_на_место_после_обрыва() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let guest = world.player(2, DeviceClass::Phone);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        let (_, player, token) = joined_code(&world.send(guest, ToService::JoinRoom { code: code.clone() }, 0.0));
        world.rooms.disconnect(guest, world.at(1.0));
        // Чужой токен не подходит.
        let (back, _) = world.rooms.connect(endpoint(2), "sub2".into(), DeviceClass::Phone, vec![22], world.at(5.0));
        assert_eq!(
            world.send(back, ToService::Reconnect { code: code.clone(), player, session_token: token ^ 1 }, 5.0),
            vec![Out::Send(back, FromService::RoomError(RoomError::NotFound))]
        );
        let (_, again, _) = joined_code(&world.send(back, ToService::Reconnect { code: code.clone(), player, session_token: token }, 5.0));
        assert_eq!(again, player);
        // Место держится 30 с: через 31 с после обрыва другого игрока оно уже свободно.
        world.rooms.disconnect(back, world.at(6.0));
        let now = world.at(6.0);
        world.rooms.alive(host, 1, now);
        world.rooms.tick(world.at(37.0));
        let (late, _) = world.rooms.connect(endpoint(2), "sub2".into(), DeviceClass::Phone, vec![2], world.at(38.0));
        assert_eq!(
            world.send(late, ToService::Reconnect { code, player, session_token: token }, 38.0),
            vec![Out::Send(late, FromService::RoomError(RoomError::NotFound))]
        );
    }

    #[test]
    fn возврат_в_другую_комнату_освобождает_прежнее_место() {
        let mut world = World::new();
        let host_a = world.player(1, DeviceClass::Computer);
        let host_b = world.player(3, DeviceClass::Computer);
        let guest = world.player(2, DeviceClass::Phone);
        let (code_a, ..) = joined_code(&world.send(host_a, ToService::CreateRoom { difficulty: 1 }, 0.0));
        let (code_b, ..) = joined_code(&world.send(host_b, ToService::CreateRoom { difficulty: 1 }, 0.0));
        let (_, player, token) = joined_code(&world.send(guest, ToService::JoinRoom { code: code_a.clone() }, 0.0));
        // Обрыв: место в A держится. Новым соединением гость садится в B, а потом возвращается в A по токену.
        world.rooms.disconnect(guest, world.at(1.0));
        let (back, _) = world.rooms.connect(endpoint(2), "sub2".into(), DeviceClass::Phone, vec![2], world.at(2.0));
        joined_code(&world.send(back, ToService::JoinRoom { code: code_b }, 2.0));
        joined_code(&world.send(back, ToService::Reconnect { code: code_a, player, session_token: token }, 3.0));
        // Ушёл совсем: через 30 с за ним не остаётся ни одного места — ни в A, ни «живого» в B.
        world.rooms.disconnect(back, world.at(4.0));
        for host in [host_a, host_b] {
            world.rooms.alive(host, 1, world.at(40.0));
        }
        world.rooms.tick(world.at(40.0));
        assert_eq!(world.rooms.load().players, 2, "остались только хосты");
    }

    #[test]
    fn подбор_кода_ограничен() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        let guest = world.player(2, DeviceClass::Phone);
        for _ in 0..FAILED_JOINS_PER_MINUTE {
            let reply = world.send(guest, ToService::JoinRoom { code: "ZZZZ".into() }, 1.0);
            assert_eq!(reply, vec![Out::Send(guest, FromService::RoomError(RoomError::NotFound))]);
        }
        // Предел исчерпан: даже верный код — «не найдено», пока не пройдёт минута.
        let reply = world.send(guest, ToService::JoinRoom { code: code.clone() }, 2.0);
        assert_eq!(reply, vec![Out::Send(guest, FromService::RoomError(RoomError::NotFound))]);
        world.rooms.alive(host, 1, world.at(62.0));
        joined_code(&world.send(guest, ToService::JoinRoom { code }, 62.0));
    }

    #[test]
    fn второй_вход_тем_же_аккаунтом_закрывает_первый() {
        let mut world = World::new();
        let first = world.player(1, DeviceClass::Computer);
        let (second, out) = world.rooms.connect(endpoint(7), "sub1".into(), DeviceClass::Phone, vec![], world.start);
        assert_eq!(out[0], Out::Close(first, ServiceError::Replaced));
        assert_ne!(first, second);
        assert_eq!(world.rooms.load().sessions, 1);
    }

    #[test]
    fn пределы_комнат_и_созданий() {
        let mut world = World::new();
        let player = world.player(1, DeviceClass::Computer);
        for i in 0..CREATIONS_PER_MINUTE {
            joined_code(&world.send(player, ToService::CreateRoom { difficulty: 1 }, i as f32));
        }
        assert_eq!(
            world.send(player, ToService::CreateRoom { difficulty: 1 }, 10.0),
            vec![Out::Send(player, FromService::RoomError(RoomError::TooManyRooms))]
        );
        joined_code(&world.send(player, ToService::CreateRoom { difficulty: 1 }, 61.0));
        // Прежняя комната игрока закрывается при создании новой: на сервере одна.
        assert_eq!(world.rooms.load().rooms, 1);
    }

    #[test]
    fn лобби_живёт_30_минут() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        for minute in 1..30 {
            let now = world.at(minute as f32 * 60.0);
            world.rooms.alive(host, 1, now);
            world.rooms.tick(now);
        }
        assert_eq!(world.rooms.load().rooms, 1);
        let out = world.rooms.tick(world.at(30.0 * 60.0 + 1.0));
        assert_eq!(out, vec![Out::Send(host, FromService::RoomClosed)]);
        assert_eq!(world.rooms.load().rooms, 0);
    }

    #[test]
    fn ретранслятор_пускает_вошедших_и_места() {
        let mut world = World::new();
        let host = world.player(1, DeviceClass::Computer);
        let (code, ..) = joined_code(&world.send(host, ToService::CreateRoom { difficulty: 1 }, 0.0));
        let guest = world.player(2, DeviceClass::Phone);
        world.send(guest, ToService::JoinRoom { code }, 0.0);
        world.rooms.disconnect(guest, world.at(1.0));
        let allowed = world.rooms.relay_allowed();
        assert!(allowed.contains(&endpoint(1)) && allowed.contains(&endpoint(2)), "место держится");
        assert!(!allowed.contains(&endpoint(3)));
    }
}
