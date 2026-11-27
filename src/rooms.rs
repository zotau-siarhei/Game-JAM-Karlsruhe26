//! Клиент службы комнат (`room-server`): с экрана «Мультиплеер» вошедший через Google игрок создаёт
//! комнату, входит по коду или в быструю игру. Ресурс [`Room`] — что показывать, действия —
//! сообщение [`RoomRequest`].
//!
//! Сеть живёт в своём потоке с рантаймом tokio и открывается только по первому действию: при запуске
//! и в одиночной игре её нет. Первым пакетом службе идёт свежий `id_token` (`google_auth::fresh_id_token`).
//! Хост раз в 0,5 с шлёт датаграмму `Alive`. Сам сетевой забег (лобби с игроками, старт) — `net-coop`.
//!
//! Адрес службы — `EndpointId@IP:порт`: переменная `SPACE_GUARD_SERVER` (компьютер) или [`SERVER`]
//! (сборка для VPS). Без адреса экран пишет, что сервера нет.

use bevy::prelude::*;

use crate::frame::GameSet;

/// Служба комнат на VPS: `EndpointId@IP:порт`. Пока VPS нет — `None`.
pub const SERVER: Option<&str> = None;

/// Плагин клиента службы комнат.
pub struct RoomsPlugin;

impl Plugin for RoomsPlugin {
    fn build(&self, app: &mut App) {
        let room = if server_text().is_some() { Room::Idle } else { Room::NoServer };
        app.insert_resource(room)
            .init_resource::<CodeEntry>()
            .add_message::<RoomRequest>()
            .add_systems(Update, (handle_requests, pump).chain().in_set(GameSet::Presentation));
        #[cfg(not(target_arch = "wasm32"))]
        app.init_resource::<link::Link>();
    }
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
    Leave,
}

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

/// Адрес службы: переменная окружения на компьютере важнее вшитого.
fn server_text() -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    return None;
    #[cfg(not(target_arch = "wasm32"))]
    {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(value) = std::env::var("SPACE_GUARD_SERVER")
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_string());
        }
        SERVER.map(str::to_string)
    }
}

fn handle_requests(
    mut requests: MessageReader<RoomRequest>,
    mut room: ResMut<Room>,
    #[cfg(not(target_arch = "wasm32"))] mut link: ResMut<link::Link>,
) {
    for request in requests.read() {
        if *room == Room::NoServer {
            continue;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if *request != RoomRequest::Leave {
                room.set_if_neq(Room::Connecting);
            } else {
                room.set_if_neq(Room::Idle);
            }
            link.send(request.clone());
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (request, &mut room);
    }
}

/// Переносит состояние из сетевого потока в ресурс.
fn pump(
    mut room: ResMut<Room>,
    #[cfg(not(target_arch = "wasm32"))] link: Res<link::Link>,
) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(next) = link.take() {
        room.set_if_neq(next);
    }
    #[cfg(target_arch = "wasm32")]
    let _ = &mut room;
}

/// Сеть: поток с tokio, соединение со службой, кадры и `Alive`.
#[cfg(not(target_arch = "wasm32"))]
mod link {
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bevy::prelude::*;
    use iroh::endpoint::{Connection, QuicTransportConfig, RecvStream, SendStream, presets};
    use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode};
    use tokio::sync::mpsc;

    use super::{Room, RoomRequest};
    use crate::google_auth::TokenError;
    use crate::net::protocol::{
        DeviceClass, FromService, MAX_FRAME, PROTOCOL, ROOMS_ALPN, RoomError, ServiceDatagram, ServiceError,
        ToService, decode, encode_frame,
    };

    /// Сетевой поток: заводится при первом действии.
    #[derive(Resource, Default)]
    pub struct Link {
        commands: Option<mpsc::UnboundedSender<RoomRequest>>,
        slot: Arc<Mutex<Option<Room>>>,
    }

    impl Link {
        pub fn send(&mut self, request: RoomRequest) {
            if self.commands.is_none() {
                let (commands, inbox) = mpsc::unbounded_channel();
                let slot = self.slot.clone();
                let started = std::thread::Builder::new().name("rooms-net".into()).spawn(move || {
                    match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                        Ok(runtime) => runtime.block_on(run(inbox, slot)),
                        Err(error) => {
                            warn!("Комнаты: рантайм сети не запустился: {error}");
                            publish(&slot, Room::Failed("NETWORK DID NOT START".into()));
                        }
                    }
                });
                if let Err(error) = started {
                    warn!("Комнаты: поток сети не запустился: {error}");
                    return;
                }
                self.commands = Some(commands);
            }
            if let Some(commands) = &self.commands {
                let _ = commands.send(request);
            }
        }

        pub fn take(&self) -> Option<Room> {
            self.slot.lock().ok()?.take()
        }
    }

    fn publish(slot: &Mutex<Option<Room>>, room: Room) {
        if let Ok(mut slot) = slot.lock() {
            *slot = Some(room);
        }
    }

    /// `EndpointId@IP:порт`.
    fn parse_server(text: &str) -> Option<(EndpointId, SocketAddr)> {
        let (id, addr) = text.split_once('@')?;
        Some((id.trim().parse().ok()?, addr.trim().parse().ok()?))
    }

    /// Соединение со службой: поток для своих кадров и очередь пришедших.
    struct Session {
        _endpoint: Endpoint,
        connection: Connection,
        send: SendStream,
    }

    enum Event {
        Request(Option<RoomRequest>),
        Frame(Option<FromService>),
        Alive,
    }

    async fn next_frame(frames: &mut Option<mpsc::UnboundedReceiver<FromService>>) -> Option<FromService> {
        match frames {
            Some(frames) => frames.recv().await,
            None => std::future::pending().await,
        }
    }

    async fn run(mut requests: mpsc::UnboundedReceiver<RoomRequest>, slot: Arc<Mutex<Option<Room>>>) {
        let mut session: Option<Session> = None;
        let mut frames: Option<mpsc::UnboundedReceiver<FromService>> = None;
        let mut room = Room::Idle;
        let mut alive = tokio::time::interval(Duration::from_millis(500));
        loop {
            let event = tokio::select! {
                request = requests.recv() => Event::Request(request),
                frame = next_frame(&mut frames) => Event::Frame(frame),
                _ = alive.tick() => Event::Alive,
            };
            match event {
                Event::Request(None) => break,
                Event::Request(Some(request)) => {
                    let packet = match request {
                        RoomRequest::Create { difficulty } => ToService::CreateRoom { difficulty },
                        RoomRequest::Join { code } => ToService::JoinRoom { code },
                        RoomRequest::Quick { difficulty } => ToService::QuickMatch { difficulty },
                        RoomRequest::Leave => ToService::Leave,
                    };
                    if packet == ToService::Leave {
                        room = Room::Idle;
                        publish(&slot, room.clone());
                        if let Some(open) = session.as_mut() {
                            let _ = write(&mut open.send, &packet).await;
                        }
                        continue;
                    }
                    if session.is_none() {
                        match connect().await {
                            Ok((open, incoming)) => {
                                session = Some(open);
                                frames = Some(incoming);
                            }
                            Err(message) => {
                                room = Room::Failed(message);
                                publish(&slot, room.clone());
                                continue;
                            }
                        }
                    }
                    let sent = match session.as_mut() {
                        Some(open) => write(&mut open.send, &packet).await,
                        None => Err(()),
                    };
                    if sent.is_err() {
                        session = None;
                        frames = None;
                        room = Room::Failed(LOST.into());
                        publish(&slot, room.clone());
                    }
                }
                Event::Frame(Some(packet)) => {
                    room = apply(room, packet);
                    publish(&slot, room.clone());
                }
                Event::Frame(None) => {
                    session = None;
                    frames = None;
                    if !matches!(room, Room::Idle | Room::Failed(_)) {
                        room = Room::Failed(LOST.into());
                        publish(&slot, room.clone());
                    }
                }
                Event::Alive => {
                    if let (Some(open), Room::InRoom { player, host, epoch, .. }) = (&session, &room)
                        && player == host
                        && let Ok(datagram) = postcard::to_stdvec(&ServiceDatagram::Alive { epoch: *epoch })
                    {
                        let _ = open.connection.send_datagram(datagram.into());
                    }
                }
            }
        }
    }

    const LOST: &str = "CONNECTION TO THE SERVER LOST";

    /// Состояние после пакета службы.
    fn apply(room: Room, packet: FromService) -> Room {
        match packet {
            FromService::Welcome => room,
            FromService::RoomJoined { code, player, difficulty, quick, epoch, host, .. } => {
                info!("Комнаты: комната {code}, игрок {player}, хост {host}, эпоха {epoch}");
                Room::InRoom { code, player, host, epoch, quick, difficulty }
            }
            FromService::HostChanged { epoch, player: new_host, .. } => match room {
                Room::InRoom { code, player, quick, difficulty, .. } => {
                    info!("Комнаты: новый хост {new_host}, эпоха {epoch}");
                    Room::InRoom { code, player, host: new_host, epoch, quick, difficulty }
                }
                other => other,
            },
            FromService::RoomError(error) => Room::Failed(room_error(error).into()),
            FromService::RoomClosed => Room::Failed("THE ROOM WAITED 30 MINUTES AND CLOSED".into()),
            FromService::Refused(error) => Room::Failed(service_error(error).into()),
        }
    }

    fn room_error(error: RoomError) -> &'static str {
        match error {
            RoomError::NotFound => "ROOM NOT FOUND",
            RoomError::Full => "THE ROOM IS FULL",
            RoomError::RunInProgress => "THE RUN HAS ALREADY STARTED",
            RoomError::ServerBusy => "SERVER BUSY, TRY LATER",
            RoomError::TooManyRooms => "TOO MANY NEW ROOMS, WAIT A MINUTE",
            RoomError::NotAllowed => "NOT ALLOWED",
        }
    }

    fn service_error(error: ServiceError) -> &'static str {
        match error {
            ServiceError::WrongVersion => "UPDATE THE GAME TO PLAY ONLINE",
            ServiceError::SignInRequired => "SIGN IN WITH GOOGLE AGAIN",
            ServiceError::ServerBusy => "SERVER BUSY, TRY LATER",
            ServiceError::Replaced => "SIGNED IN ON ANOTHER DEVICE",
            ServiceError::BadRequest => "THE SERVER REJECTED THE REQUEST",
        }
    }

    async fn write(send: &mut SendStream, packet: &ToService) -> Result<(), ()> {
        let frame = encode_frame(packet).map_err(|_| ())?;
        send.write_all(&frame).await.map_err(|_| ())
    }

    async fn read_frame(recv: &mut RecvStream) -> Option<FromService> {
        let mut length = [0u8; 4];
        recv.read_exact(&mut length).await.ok()?;
        let length = u32::from_le_bytes(length) as usize;
        if length > MAX_FRAME {
            return None;
        }
        let mut body = vec![0u8; length];
        recv.read_exact(&mut body).await.ok()?;
        decode(&body).ok()
    }

    /// Класс устройства по профилю платформы: по нему служба выбирает нового хоста.
    pub(super) fn device_class(profile: &str) -> DeviceClass {
        let phone = profile.starts_with("android") || profile.starts_with("ios") || profile.starts_with("web-mobile");
        match () {
            _ if !phone => DeviceClass::Computer,
            _ if profile.ends_with("-high") => DeviceClass::PhoneHigh,
            _ if profile.ends_with("-low") || profile.starts_with("web-mobile") => DeviceClass::PhoneLow,
            _ => DeviceClass::Phone,
        }
    }

    /// Свежий `id_token`, свой узел iroh, соединение и `Hello`. Ответ — `Welcome` или причина отказа.
    async fn connect() -> Result<(Session, mpsc::UnboundedReceiver<FromService>), String> {
        let Some((service_id, service_addr)) = super::server_text().as_deref().and_then(parse_server) else {
            return Err("BAD SERVER ADDRESS".into());
        };
        let id_token = match tokio::task::spawn_blocking(crate::google_auth::fresh_id_token).await {
            Ok(Ok(token)) => token,
            Ok(Err(TokenError::SignInRequired)) => return Err("SIGN IN WITH GOOGLE AGAIN".into()),
            Ok(Err(TokenError::Unavailable(error))) => {
                warn!("Комнаты: id_token не получен: {error}");
                return Err("NO CONNECTION TO GOOGLE".into());
            }
            Err(_) => return Err("NO CONNECTION TO GOOGLE".into()),
        };
        let transport = QuicTransportConfig::builder()
            .keep_alive_interval(Duration::from_secs(10))
            .max_idle_timeout(Duration::from_secs(30).try_into().ok())
            .build();
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .transport_config(transport)
            .bind()
            .await
            .map_err(|error| {
                warn!("Комнаты: узел не поднят: {error}");
                "NETWORK DID NOT START".to_string()
            })?;
        let target = EndpointAddr::new(service_id).with_ip_addr(service_addr);
        let no_server = |error: String| {
            warn!("Комнаты: служба {service_addr} недоступна: {error}");
            "NO CONNECTION TO THE SERVER".to_string()
        };
        let connection = tokio::time::timeout(Duration::from_secs(5), endpoint.connect(target, ROOMS_ALPN))
            .await
            .map_err(|_| no_server("5 с без ответа".into()))?
            .map_err(|error| no_server(error.to_string()))?;
        let (mut send, mut recv) = connection.open_bi().await.map_err(|error| no_server(error.to_string()))?;
        let device_class = device_class(&crate::profile::get().name);
        let hello = ToService::Hello {
            protocol: PROTOCOL,
            id_token,
            device_class,
            addr: postcard::to_stdvec(&endpoint.addr()).unwrap_or_default(),
        };
        write(&mut send, &hello).await.map_err(|_| no_server("Hello не ушёл".into()))?;
        let welcome = tokio::time::timeout(Duration::from_secs(15), read_frame(&mut recv))
            .await
            .map_err(|_| no_server("нет ответа на Hello".into()))?;
        match welcome {
            Some(FromService::Welcome) => {}
            Some(FromService::Refused(error)) => return Err(service_error(error).into()),
            other => return Err(no_server(format!("ответ на Hello: {other:?}"))),
        }
        info!("Комнаты: вход в службу {service_addr} принят");
        let (incoming, frames) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(packet) = read_frame(&mut recv).await {
                if incoming.send(packet).is_err() {
                    break;
                }
            }
        });
        Ok((Session { _endpoint: endpoint, connection, send }, frames))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::link::device_class;
    use crate::net::protocol::DeviceClass;

    #[test]
    fn класс_устройства_по_профилю() {
        assert_eq!(device_class("linux"), DeviceClass::Computer);
        assert_eq!(device_class("android-high"), DeviceClass::PhoneHigh);
        assert_eq!(device_class("ios-phone-low"), DeviceClass::PhoneLow);
        assert_eq!(device_class("android"), DeviceClass::Phone);
    }
}
