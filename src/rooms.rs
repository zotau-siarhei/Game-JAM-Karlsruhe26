//! Игра через сервер комнат (`room-server`): с экрана «Мультиплеер» вошедший через Google игрок
//! создаёт комнату, входит по коду или в быструю игру. Ресурс [`Room`] — что показывать, действия —
//! сообщение [`RoomRequest`].
//!
//! Сеть открывается только по первому действию: при запуске и в одиночной игре её нет. Тогда
//! поднимается общий узел забега [`crate::net::link::NetLink`] со своим ретранслятором, и с него же
//! идёт соединение со службой: ретранслятор пускает только узлы, вошедшие в службу. Первым пакетом
//! службе идёт свежий `id_token` (`google_auth::fresh_id_token`, в своём потоке). Получив
//! `RoomJoined`, хост ждёт игроков, клиент соединяется с хостом по адресу из пакета, и оба
//! открывают лобби (`net::lobby`): дальше забег идёт как при `--join`.
//!
//! Адрес службы — `net::server` (константы сборки или `--server`, `--relay`). Без адреса экран
//! пишет, что сервера нет.
//!
//! Без рук: `SPACE_GUARD_ROOM=create|quick|<код>` — вошедший игрок в меню сам создаёт комнату,
//! идёт в быструю игру или входит по коду. `SPACE_GUARD_DEBUG_ACCOUNT=<метка>` — только для
//! отладки двух копий одного аккаунта: метка уходит службе за `id_token`, и служба, запущенная с
//! `--debug-accounts`, считает копию другим игроком. Обычная служба такой токен не принимает.

use bevy::prelude::*;

use crate::frame::GameSet;

/// Плагин клиента службы комнат.
pub struct RoomsPlugin;

impl Plugin for RoomsPlugin {
    fn build(&self, app: &mut App) {
        #[cfg(not(target_arch = "wasm32"))]
        let room = if app.world().contains_resource::<crate::net::server::Server>() { Room::Idle } else { Room::NoServer };
        #[cfg(target_arch = "wasm32")]
        let room = Room::NoServer;
        app.insert_resource(room)
            .init_resource::<CodeEntry>()
            .add_message::<RoomRequest>()
            .add_message::<LeaveNetwork>();
        #[cfg(not(target_arch = "wasm32"))]
        {
            app.init_resource::<client::Client>()
                .add_systems(OnEnter(crate::run::GameState::Menu), client::leave_on_menu)
                // В начале кадра: посреди `Update` системы с `Res<NetLink>` уже могли пройти проверку условий.
                .add_systems(First, client::leave_on_request)
                .add_systems(
                Update,
                (client::auto_request, client::handle_requests, client::pump)
                    .chain()
                    .in_set(GameSet::Screens)
                    .before(crate::net::direct::NetPoll),
            );
        }
        #[cfg(target_arch = "wasm32")]
        app.add_systems(Update, discard_requests.in_set(GameSet::Presentation));
    }
}

/// Браузер: комнат нет, действия просто читаются.
#[cfg(target_arch = "wasm32")]
fn discard_requests(mut requests: MessageReader<RoomRequest>, mut leave: MessageReader<LeaveNetwork>) {
    requests.read().count();
    leave.read().count();
}

/// Что сейчас с комнатой.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub enum Room {
    /// Адрес службы не задан (или браузерная сборка).
    NoServer,
    Idle,
    Connecting,
    InRoom {
        code: String,
        player: u8,
        host: u8,
        epoch: u16,
        quick: bool,
        difficulty: u8,
        /// Ключ места у службы: с ним игрок возвращается в комнату после обрыва (`Reconnect`).
        token: u64,
    },
    /// Не вышло: строка для экрана.
    Failed(String),
}

/// Действие с комнатой.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub enum RoomRequest {
    Create { difficulty: u8 },
    Join { code: String },
    Quick { difficulty: u8 },
    /// Вернуться на своё место в комнате после обрыва (`net::rejoin`): служба отдаст адрес хоста.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Reconnect,
    Leave,
}

/// Выйти из сетевой игры и комнаты, не уходя в меню (быстрая игра — «играть одному»). Выполняется
/// в начале следующего кадра.
#[derive(Message, Debug, Clone, Copy)]
pub struct LeaveNetwork;

/// Код, который игрок набирает на экране «Войти по коду».
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeEntry(pub String);

/// Длина кода комнаты.
pub const CODE_LENGTH: usize = 4;

/// Годится ли код: 4 знака алфавита кодов (регистр не важен).
pub fn valid_code(code: &str) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::net::protocol::parse_room_code(code).is_some()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = code;
        false
    }
}

/// Строки для экрана.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub const LOST: &str = "CONNECTION TO THE SERVER LOST";
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub const NO_SERVER: &str = "NO CONNECTION TO THE SERVER";

/// Клиент службы: запуск узла, вход, пакеты службы → сессия забега.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod client {
    use std::sync::{Arc, Mutex};

    use bevy::prelude::*;
    use iroh::EndpointAddr;

    use super::{LOST, NO_SERVER, Room, RoomRequest};
    use crate::google_auth::{AuthRequest, SignIn, TokenError};
    use crate::net::direct::{NetRole, NetStatus, Session};
    use crate::net::link::{LinkConfig, NetLink, Relay, ServiceEvent};
    use crate::net::protocol::{FromService, MAX_PLAYERS, RoomError, ServiceError, ToService, parse_room_code};
    use crate::net::server::Server;
    use crate::net::sim::NetSim;
    use crate::run::GameState;

    /// Ответа на вход в комнату ждём не дольше, с: узел мог не подняться (его ошибка идёт в очередь
    /// событий забега, а не службы), и без предела экран так и писал бы «CONNECTING».
    const CONNECT_LIMIT: f32 = 45.0;
    /// Ответов службы за кадр не больше: остальные — в следующих кадрах.
    const EVENTS_PER_FRAME: usize = 32;
    /// Ответ службы не сходится с запросом или вне пределов протокола.
    const BAD_REPLY: &str = "THE SERVER SENT A BAD REPLY";

    /// Где клиент: ждёт `id_token`, ждёт `Welcome`, вошёл в службу.
    #[derive(Resource, Default)]
    pub struct Client {
        /// Соединение со службой открывается (`id_token` или `Hello` в пути).
        connecting: bool,
        /// Свежий `id_token` из потока входа.
        token: Option<Arc<Mutex<Option<Result<String, TokenError>>>>>,
        /// Служба приняла `Hello`.
        welcomed: bool,
        /// Действие, которое уйдёт службе после `Welcome`.
        pending: Option<ToService>,
    }

    impl Client {
        /// Служба приняла вход и соединение с ней открыто.
        pub fn welcomed(&self) -> bool {
            self.welcomed
        }

        /// Вход в службу идёт: ждём `id_token` или ответ на `Hello`.
        pub fn connecting(&self) -> bool {
            self.connecting
        }
    }

    /// Пакет службе по действию игрока.
    fn packet(request: &RoomRequest, room: &Room) -> ToService {
        match request {
            RoomRequest::Reconnect => match room {
                Room::InRoom { code, player, token, .. } => {
                    ToService::Reconnect { code: code.clone(), player: *player, session_token: *token }
                }
                _ => ToService::Leave,
            },
            RoomRequest::Create { difficulty } => ToService::CreateRoom { difficulty: *difficulty },
            RoomRequest::Join { code } => ToService::JoinRoom { code: code.clone() },
            RoomRequest::Quick { difficulty } => ToService::QuickMatch { difficulty: *difficulty },
            RoomRequest::Leave => ToService::Leave,
        }
    }

    /// `SPACE_GUARD_ROOM`: вошедший игрок в меню сам создаёт комнату или входит в неё.
    pub fn auto_request(
        state: Res<State<GameState>>,
        sign_in: Res<SignIn>,
        room: Res<Room>,
        settings: Res<crate::settings::Settings>,
        time: Res<Time<Real>>,
        mut requests: MessageWriter<RoomRequest>,
        mut done: Local<bool>,
    ) {
        if *done || *state.get() != GameState::Menu || *room != Room::Idle || !matches!(*sign_in, SignIn::SignedIn(_)) {
            return;
        }
        let Ok(action) = std::env::var("SPACE_GUARD_ROOM") else {
            *done = true;
            return;
        };
        if time.elapsed_secs() < 1.0 {
            return;
        }
        *done = true;
        let difficulty = settings.difficulty.index() as u8;
        let request = match action.trim() {
            "create" => RoomRequest::Create { difficulty },
            "quick" => RoomRequest::Quick { difficulty },
            code => RoomRequest::Join { code: code.to_string() },
        };
        info!("Комнаты: без рук — {request:?}");
        requests.write(request);
    }

    /// Действия игрока: узел поднимается при первом, вход в службу — после свежего `id_token`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_requests(
        mut commands: Commands,
        mut requests: MessageReader<RoomRequest>,
        mut room: ResMut<Room>,
        mut client: ResMut<Client>,
        server: Option<Res<Server>>,
        link: Option<Res<NetLink>>,
        role: Res<NetRole>,
    ) {
        for request in requests.read() {
            let Some(server) = server.as_deref() else { continue };
            if *request == RoomRequest::Leave {
                if link.is_some() && *role == NetRole::Offline {
                    leave(&mut commands, link.as_deref(), &mut client);
                }
                room.set_if_neq(Room::Idle);
                continue;
            }
            let reconnect = *request == RoomRequest::Reconnect;
            // Сетевая игра уже идёт (лобби, `--host`): комнаты — только из меню; возврат — из забега.
            if (*role != NetRole::Offline) != reconnect || (reconnect && !matches!(*room, Room::InRoom { .. })) {
                continue;
            }
            if !reconnect {
                room.set_if_neq(Room::Connecting);
            }
            client.pending = Some(packet(request, &room));
            if client.welcomed && let Some(link) = link.as_deref() {
                if let Some(packet) = client.pending.take() {
                    link.send_service(packet);
                }
                continue;
            }
            if link.is_none() {
                match start_link(server) {
                    Ok(started) => commands.insert_resource(started),
                    Err(error) => {
                        warn!("Комнаты: {error}");
                        *room = Room::Failed("NETWORK DID NOT START".into());
                        client.pending = None;
                        continue;
                    }
                }
            }
            if client.token.is_none() && !client.connecting {
                client.connecting = true;
                client.token = Some(fetch_token());
            }
        }
    }

    /// Узел забега для комнаты: свежий ключ, свой ретранслятор (его адрес — после `Welcome`), приём
    /// входящих (хост узнаётся только из ответа службы).
    fn start_link(server: &Server) -> Result<NetLink, String> {
        let relay = match server.relay_config() {
            Some((roots, _)) => Relay::Custom { map: iroh::RelayMap::empty(), roots },
            None => Relay::Disabled,
        };
        NetLink::start(LinkConfig { accept: true, relay, sim: NetSim::from_debug(), ..default() })
    }

    /// Свежий `id_token` в своём потоке: запрос к Google блокирует.
    fn fetch_token() -> Arc<Mutex<Option<Result<String, TokenError>>>> {
        let slot = Arc::new(Mutex::new(None));
        let thread_slot = slot.clone();
        let spawned = std::thread::Builder::new().name("rooms-token".into()).spawn(move || {
            let token = crate::google_auth::fresh_id_token();
            if let Ok(mut slot) = thread_slot.lock() {
                *slot = Some(token);
            }
        });
        if spawned.is_err()
            && let Ok(mut slot) = slot.lock()
        {
            *slot = Some(Err(TokenError::Unavailable("поток не запущен".into())));
        }
        slot
    }

    /// Отладочная метка аккаунта (`SPACE_GUARD_DEBUG_ACCOUNT`) за `id_token`.
    fn with_debug_account(token: String) -> String {
        match crate::profile::debug_value("debug.account") {
            Some(label) if !label.trim().is_empty() => {
                warn!("Комнаты: отладочная метка аккаунта «{}» — пустит только служба с --debug-accounts", label.trim());
                format!("{token}#{}", label.trim())
            }
            _ => token,
        }
    }

    /// Выход из сетевой игры: служба узнаёт сразу (`Leave` уходит до закрытия узла), узел закрыт,
    /// роль — одиночная игра.
    pub fn leave(commands: &mut Commands, link: Option<&NetLink>, client: &mut Client) {
        if let Some(link) = link {
            link.send_service(ToService::Leave);
        }
        commands.remove_resource::<NetLink>();
        commands.insert_resource(NetRole::Offline);
        commands.insert_resource(Session::default());
        *client = Client::default();
    }

    /// Возврат в меню из лобби, забега или конца забега — выход из сетевой игры и из комнаты.
    pub fn leave_on_menu(
        mut commands: Commands,
        link: Option<Res<NetLink>>,
        mut client: ResMut<Client>,
        mut room: ResMut<Room>,
    ) {
        if link.is_some() {
            info!("Комнаты: выход из сетевой игры");
            leave(&mut commands, link.as_deref(), &mut client);
        }
        *client = Client::default();
        if matches!(*room, Room::InRoom { .. } | Room::Connecting) {
            *room = Room::Idle;
        }
    }

    /// [`super::LeaveNetwork`]: выход из сети и комнаты.
    pub fn leave_on_request(
        mut commands: Commands,
        mut requests: MessageReader<super::LeaveNetwork>,
        link: Option<Res<NetLink>>,
        mut client: ResMut<Client>,
        mut room: ResMut<Room>,
    ) {
        if requests.read().count() == 0 {
            return;
        }
        info!("Комнаты: выход из сетевой игры");
        leave(&mut commands, link.as_deref(), &mut client);
        *room = Room::Idle;
    }

    /// Всё, что меняет ответ службы.
    #[derive(bevy::ecs::system::SystemParam)]
    pub struct Pump<'w, 's> {
        commands: Commands<'w, 's>,
        room: ResMut<'w, Room>,
        client: ResMut<'w, Client>,
        server: Option<Res<'w, Server>>,
        link: Option<Res<'w, NetLink>>,
        role: Res<'w, NetRole>,
        session: ResMut<'w, Session>,
        state: Res<'w, State<GameState>>,
        next: ResMut<'w, NextState<GameState>>,
        auth: MessageWriter<'w, AuthRequest>,
        settings: ResMut<'w, crate::settings::Settings>,
        switch: MessageWriter<'w, crate::net::migrate::HostSwitch>,
        time: Res<'w, Time<Real>>,
        /// С какого момента экран ждёт ответа службы ([`CONNECT_LIMIT`]).
        connecting_since: Local<'s, Option<f32>>,
    }

    /// Токен готов — `Hello`; события службы — комната, роль и сессия забега.
    pub fn pump(mut pump: Pump) {
        if *pump.room == Room::Connecting {
            let now = pump.time.elapsed_secs();
            let since = *pump.connecting_since.get_or_insert(now);
            if now - since > CONNECT_LIMIT {
                *pump.connecting_since = None;
                warn!("Комнаты: служба не ответила за {CONNECT_LIMIT} с");
                fail(&mut pump, NO_SERVER.into());
                return;
            }
        } else {
            *pump.connecting_since = None;
        }
        let Some(link) = pump.link.as_deref() else { return };
        let token = pump.client.token.as_ref().and_then(|slot| slot.lock().ok()?.take());
        if let Some(token) = token {
            pump.client.token = None;
            match token {
                Ok(token) => {
                    if let Some(server) = pump.server.as_deref() {
                        let device_class = crate::net::device_class(&crate::profile::get().name);
                        info!("Комнаты: id_token получен, вход в службу");
                        link.connect_service(server.service.clone(), with_debug_account(token), device_class);
                    }
                }
                Err(error) => {
                    pump.client.connecting = false;
                    if in_run(*pump.state.get()) {
                        warn!("Комнаты: id_token для возврата не получен: {error:?}");
                        return;
                    }
                    let text = match error {
                        TokenError::SignInRequired => {
                            pump.auth.write(AuthRequest::Rejected);
                            "SIGN IN WITH GOOGLE AGAIN".to_string()
                        }
                        TokenError::Unavailable(error) => {
                            warn!("Комнаты: id_token не получен: {error}");
                            crate::google_auth::NO_CONNECTION.to_string()
                        }
                    };
                    fail(&mut pump, text);
                    return;
                }
            }
        }
        for _ in 0..EVENTS_PER_FRAME {
            let Some(event) = pump.link.as_deref().and_then(NetLink::poll_service) else { break };
            service_event(&mut pump, event);
        }
    }

    /// Не вышло: строка на экран мультиплеера. Из меню узел закрывается; в забеге и лобби — своё.
    fn fail(pump: &mut Pump, text: String) {
        warn!("Комнаты: {text}");
        *pump.room = Room::Failed(text);
        let state = *pump.state.get();
        if state == GameState::Menu {
            leave(&mut pump.commands, pump.link.as_deref(), &mut pump.client);
        } else if state == GameState::Lobby {
            // Лобби без службы: выход в меню, там видна причина (`menu::open_main`).
            pump.next.set(GameState::Menu);
        }
    }

    fn service_event(pump: &mut Pump, event: ServiceEvent) {
        match event {
            ServiceEvent::Welcome => {
                info!("Комнаты: вход в службу принят");
                pump.client.welcomed = true;
                pump.client.connecting = false;
                if let (Some(link), Some(server)) = (pump.link.as_deref(), pump.server.as_deref()) {
                    if let Some((_, relay)) = server.relay_config() {
                        link.add_relay(relay);
                    }
                    if let Some(packet) = pump.client.pending.take() {
                        link.send_service(packet);
                    }
                }
            }
            ServiceEvent::Refused(error) => {
                pump.client.connecting = false;
                if in_run(*pump.state.get()) {
                    warn!("Комнаты: служба не приняла вход: {}", service_error(error));
                    return;
                }
                if error == ServiceError::SignInRequired {
                    pump.auth.write(AuthRequest::Rejected);
                }
                fail(pump, service_error(error).into());
            }
            ServiceEvent::Unreachable(reason) => {
                pump.client.connecting = false;
                warn!("Комнаты: служба недоступна: {reason}");
                if in_run(*pump.state.get()) {
                    return;
                }
                fail(pump, NO_SERVER.into());
            }
            ServiceEvent::Closed(reason) => {
                pump.client.welcomed = false;
                if in_run(*pump.state.get()) {
                    // Забег идёт по уже открытым соединениям.
                    warn!("Комнаты: связь со службой потеряна ({reason}), забег идёт дальше");
                    return;
                }
                warn!("Комнаты: связь со службой потеряна ({reason})");
                fail(pump, LOST.into());
            }
            ServiceEvent::Frame(frame) => service_frame(pump, frame),
        }
    }

    fn service_frame(pump: &mut Pump, frame: FromService) {
        match frame {
            FromService::Welcome => {}
            FromService::RoomJoined { code, player, difficulty, quick, epoch, host, host_addr, session_token } => {
                if in_run(*pump.state.get()) && *pump.role != NetRole::Offline {
                    // Возврат на своё место после обрыва: хост мог смениться (`net::migrate`). Ответ — только
                    // о своей комнате и своём месте: с другими хост и служба разошлись бы.
                    let mine = matches!(&*pump.room, Room::InRoom { code: my_code, player: me, .. } if *my_code == code && *me == player);
                    if !mine {
                        warn!("Комнаты: ответ о возврате не о нашем месте — пропущен");
                        return;
                    }
                    info!("Комнаты: снова в комнате {code}, игрок {player}, хост {host}, эпоха {epoch}");
                    switch_host(pump, epoch, host, host_addr, None);
                    return;
                }
                if *pump.room != Room::Connecting {
                    warn!("Комнаты: RoomJoined без запроса — пропущен");
                    return;
                }
                let valid = parse_room_code(&code).as_deref() == Some(code.as_str())
                    && player < MAX_PLAYERS
                    && host < MAX_PLAYERS
                    && usize::from(difficulty) < crate::difficulty::Difficulty::ALL.len();
                if !valid {
                    fail(pump, BAD_REPLY.into());
                    return;
                }
                joined(pump, code, player, difficulty, quick, epoch, host, &host_addr, session_token);
            }
            FromService::HostChanged { epoch, player: new_host, addr, checkpoint } => {
                info!("Комнаты: служба назначила нового хоста {new_host} (эпоха {epoch})");
                if matches!(*pump.state.get(), GameState::Lobby | GameState::GameOver) {
                    // В лобби или после забега хост ушёл: собираются заново (с экрана конца забега
                    // «ещё раз» ведёт в меню, там видна причина).
                    fail(pump, "THE HOST LEFT THE ROOM".into());
                    return;
                }
                switch_host(pump, epoch, new_host, addr, checkpoint);
            }
            FromService::RoomError(error) => {
                let text = room_error(error).to_string();
                warn!("Комнаты: {text}");
                // Уже в комнате (лобби, забег): отказ в одной просьбе (`RunEnded` после смены хоста, служба
                // занята) место не отнимает — код, место и ключ возврата нужны следующим попыткам `Reconnect`.
                // `NotFound` — места или комнаты больше нет.
                if matches!(*pump.room, Room::InRoom { .. }) && error != RoomError::NotFound {
                    return;
                }
                // Соединение со службой остаётся: можно сразу попробовать снова.
                *pump.room = Room::Failed(text);
            }
            FromService::RoomClosed => fail(pump, "THE ROOM WAITED 30 MINUTES AND CLOSED".into()),
            FromService::Refused(error) => {
                pump.client.welcomed = false;
                if matches!(*pump.state.get(), GameState::Playing | GameState::Paused | GameState::GameOver) {
                    warn!("Комнаты: служба закрыла соединение: {}", service_error(error));
                    return;
                }
                fail(pump, service_error(error).into());
            }
        }
    }

    fn in_run(state: GameState) -> bool {
        matches!(state, GameState::Playing | GameState::Paused | GameState::GameOver)
    }

    /// Хост комнаты сменился (или подтверждён после возврата): дальше — `net::migrate`.
    /// Ответ службы проверяется до того, как что-то меняется: номер хоста вне комнаты или эпоха старше
    /// нашей — смена пропускается целиком. Без адреса чужого хоста переключиться некуда: контрольная
    /// точка тогда не применяется, мир остаётся прежним до ответа на `Reconnect`.
    fn switch_host(pump: &mut Pump, epoch: u16, host: u8, addr: Vec<u8>, checkpoint: Option<Vec<u8>>) {
        if !in_run(*pump.state.get()) {
            return;
        }
        let (me, current_epoch) = match &*pump.room {
            Room::InRoom { player, epoch, .. } => (Some(*player), *epoch),
            _ => (None, epoch),
        };
        // Эпоха у службы растёт с переносом через 0 (`wrapping_add`): старше — «позади» на полкруга.
        if host >= MAX_PLAYERS || epoch.wrapping_sub(current_epoch) >= 0x8000 {
            warn!("Комнаты: смена хоста {host} (эпоха {epoch}, у нас {current_epoch}) пропущена");
            return;
        }
        let addr = postcard::from_bytes::<EndpointAddr>(&addr).ok();
        let mut previous = None;
        if let Room::InRoom { host: current, epoch: current_epoch, .. } = &mut *pump.room {
            previous = Some(*current);
            *current = host;
            *current_epoch = epoch;
        }
        let usable = me == Some(host) || addr.is_some();
        let checkpoint = checkpoint.filter(|_| usable).and_then(|bytes| postcard::from_bytes(&bytes).ok());
        pump.switch.write(crate::net::migrate::HostSwitch { epoch, host, addr, checkpoint, previous });
    }

    /// Игрок в комнате: хост ждёт игроков, клиент соединяется с хостом; оба — в лобби.
    #[allow(clippy::too_many_arguments)]
    fn joined(
        pump: &mut Pump,
        code: String,
        player: u8,
        difficulty: u8,
        quick: bool,
        epoch: u16,
        host: u8,
        host_addr: &[u8],
        token: u64,
    ) {
        let Some(link) = pump.link.as_deref() else { return };
        info!("Комнаты: комната {code}, игрок {player}, хост {host}, эпоха {epoch}, быстрая {quick}");
        if *pump.state.get() != GameState::Menu || *pump.role != NetRole::Offline {
            warn!("Комнаты: RoomJoined не в меню — пропущен");
            return;
        }
        link.set_epoch(epoch);
        if player == host {
            pump.commands.insert_resource(NetRole::Host);
            *pump.session = Session::default();
            pump.session.me = Some(player);
            pump.session.status = NetStatus::Waiting;
            link.set_alive(Some(epoch));
            // Сложность забега — комнаты: в быстрой игре по ней собирались.
            if let Some(level) = crate::difficulty::Difficulty::ALL.get(difficulty as usize) {
                pump.settings.difficulty = *level;
            }
        } else {
            let Ok(addr) = postcard::from_bytes::<EndpointAddr>(host_addr) else {
                fail(pump, "THE SERVER SENT A BAD HOST ADDRESS".into());
                return;
            };
            info!("Комнаты: соединение с хостом {}", crate::net::link::describe(&addr));
            pump.commands.insert_resource(NetRole::Client);
            *pump.session = Session::default();
            pump.session.seat = Some(player);
            pump.session.status = NetStatus::Waiting;
            link.connect(addr);
        }
        *pump.room = Room::InRoom { code, player, host, epoch, quick, difficulty, token };
        pump.next.set(GameState::Lobby);
    }

    pub fn room_error(error: RoomError) -> &'static str {
        match error {
            RoomError::NotFound => "ROOM NOT FOUND",
            RoomError::Full => "THE ROOM IS FULL",
            RoomError::RunInProgress => "THE RUN HAS ALREADY STARTED",
            RoomError::ServerBusy => "SERVER BUSY, TRY LATER",
            RoomError::TooManyRooms => "TOO MANY NEW ROOMS, WAIT A MINUTE",
            RoomError::NotAllowed => "NOT ALLOWED",
        }
    }

    pub fn service_error(error: ServiceError) -> &'static str {
        match error {
            ServiceError::WrongVersion => "UPDATE THE GAME TO PLAY ONLINE",
            ServiceError::SignInRequired => "SIGN IN WITH GOOGLE AGAIN",
            ServiceError::ServerBusy => "SERVER BUSY, TRY LATER",
            ServiceError::Replaced => "SIGNED IN ON ANOTHER DEVICE",
            ServiceError::BadRequest => "THE SERVER REJECTED THE REQUEST",
        }
    }
}
