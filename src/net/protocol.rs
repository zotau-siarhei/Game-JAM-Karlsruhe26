//! Протокол сетевой игры, общий для игры и сервера (`server/` подключает файл через `#[path]`):
//! без Bevy, только `serde`; пакеты — `postcard` в кадрах с длиной.
//!
//! Здесь — служба комнат (`room-server`): игрок держит с ней одно соединение iroh (ALPN
//! [`ROOMS_ALPN`]), первым кадром шлёт [`ToService::Hello`] со свежим `id_token` Google, дальше —
//! действия с комнатами. Хост раз в 0,5 с шлёт датаграмму [`ServiceDatagram::Alive`].
//!
//! Пакеты самого забега между игроками (`net-coop`) — модуль [`play`].

use serde::{Deserialize, Serialize};

/// Версия протокола: при несовпадении служба отвечает [`ServiceError::WrongVersion`].
pub const PROTOCOL: u16 = 4;

/// ALPN службы комнат.
pub const ROOMS_ALPN: &[u8] = b"space-guard/rooms/1";

/// Игроков в комнате не больше.
pub const MAX_PLAYERS: u8 = 4;

/// Наибольший кадр: контрольная точка в [`ToService::YieldHost`] — самый большой пакет службы.
pub const MAX_FRAME: usize = 1 << 20;

/// Алфавит кодов комнат: 30 знаков без похожих — нет `O 0 I 1`, а ещё `L` (как 1) и `U` (как V).
pub const CODE_ALPHABET: &[u8; 30] = b"23456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Длина кода комнаты.
pub const CODE_LENGTH: usize = 4;

/// Код комнаты из ввода игрока: регистр не важен, пробелы по краям отбрасываются. `None` — не код.
pub fn parse_room_code(text: &str) -> Option<String> {
    let code = text.trim().to_ascii_uppercase();
    (code.len() == CODE_LENGTH && code.bytes().all(|byte| CODE_ALPHABET.contains(&byte))).then_some(code)
}

/// Код комнаты из [`CODE_LENGTH`] случайных чисел (каждое берётся по модулю алфавита).
pub fn room_code_from(random: [u32; CODE_LENGTH]) -> String {
    random
        .iter()
        .map(|value| CODE_ALPHABET[*value as usize % CODE_ALPHABET.len()] as char)
        .collect()
}

/// Класс устройства: по нему служба выбирает нового хоста — сначала компьютер, потом сильный
/// телефон. Порядок вариантов и есть порядок выбора.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DeviceClass {
    Computer,
    PhoneHigh,
    Phone,
    PhoneLow,
}

/// Пакет игрока службе комнат (надёжный поток).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ToService {
    /// Первый пакет. `addr` — адрес узла игрока (`iroh::EndpointAddr` в `postcard`): его служба
    /// отдаёт другим, когда игрок — хост. Служба его не разбирает.
    Hello {
        protocol: u16,
        id_token: String,
        device_class: DeviceClass,
        addr: Vec<u8>,
    },
    /// Адрес узла изменился (iroh нашёл прямые адреса или сменилась сеть).
    UpdateAddr { addr: Vec<u8> },
    /// Новая комната с кодом; игрок — её хост. `difficulty` — номер уровня (0 — лёгкая).
    CreateRoom { difficulty: u8 },
    /// Войти в комнату по коду.
    JoinRoom { code: String },
    /// Быстрая игра: открытая комната той же сложности или новая.
    QuickMatch { difficulty: u8 },
    /// Вернуться на своё место после обрыва (место держится 30 с).
    Reconnect { code: String, player: u8, session_token: u64 },
    /// Хост начал забег: комната больше не принимает новых игроков.
    RunStarted,
    /// Хост уходит в фон или на звонок: служба сразу назначает другого. `checkpoint` — последняя
    /// контрольная точка мира, служба передаёт её новому хосту.
    YieldHost { checkpoint: Vec<u8> },
    /// Клиент потерял связь с хостом. Подсказка: решает служба сама, по `Alive`.
    HostLost,
    /// Игрок вышел из комнаты.
    Leave,
    /// Хост снова в лобби после забега (или стал хостом в лобби): комната снова открыта для быстрой
    /// игры, срок лобби считается заново.
    RunEnded,
}

/// Ответ службы (надёжный поток).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum FromService {
    /// `Hello` принят: игрок вошёл через Google, `id_token` проверен.
    Welcome,
    /// Соединение не принято или закрывается.
    Refused(ServiceError),
    /// Игрок в комнате. `host_addr` — адрес хоста, к которому соединяться (у самого хоста — свой).
    RoomJoined {
        code: String,
        player: u8,
        difficulty: u8,
        quick: bool,
        epoch: u16,
        host: u8,
        host_addr: Vec<u8>,
        session_token: u64,
    },
    /// Действие с комнатой не удалось; соединение остаётся.
    RoomError(RoomError),
    /// Новый хост с эпохой `epoch`. `checkpoint` — из `YieldHost` прежнего хоста, если он ушёл сам.
    HostChanged {
        epoch: u16,
        player: u8,
        addr: Vec<u8>,
        checkpoint: Option<Vec<u8>>,
    },
    /// Комната закрыта: 30 минут простояла в лобби.
    RoomClosed,
}

/// Почему служба не принимает соединение.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceError {
    /// Другая версия протокола: нужна новая версия игры.
    WrongVersion,
    /// `id_token` не принят: войти через Google снова.
    SignInRequired,
    /// Сервер занят или не может проверить вход (нет ключей Google).
    ServerBusy,
    /// Тем же аккаунтом вошли с другого устройства.
    Replaced,
    /// Первый пакет не `Hello` или кадр не разобран.
    BadRequest,
}

/// Почему действие с комнатой не удалось.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomError {
    NotFound,
    Full,
    RunInProgress,
    /// На сервере предельное число комнат.
    ServerBusy,
    /// Больше 5 новых комнат в минуту с одного аккаунта.
    TooManyRooms,
    /// Действие хоста не от хоста или вне комнаты.
    NotAllowed,
}

/// Датаграмма игрока службе.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceDatagram {
    /// Хост жив; `epoch` — его эпоха (старый хост с прежней эпохой не считается).
    Alive { epoch: u16 },
}

/// Кадр: длина `u32` (little-endian) и пакет в `postcard`.
pub fn encode_frame<T: Serialize>(packet: &T) -> Result<Vec<u8>, postcard::Error> {
    let body = postcard::to_stdvec(packet)?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// Пакет из тела кадра (без длины).
pub fn decode<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T, postcard::Error> {
    postcard::from_bytes(body)
}

/// Пакеты забега между игроками (`net-coop`): хост и клиенты держат одно соединение iroh (ALPN
/// [`play::PLAY_ALPN`]) с тремя каналами — потоки «Управление» и «События» и датаграммы.
/// Каждый пакет — заголовок [`play::Header`] и тело в `postcard`; в потоках перед пакетом длина `u32`.
///
/// Сервер пакетов игроков не разбирает (они идут через ретранслятор зашифрованными), поэтому модуль
/// ему не нужен.
#[allow(dead_code)]
pub mod play {
    use serde::de::DeserializeOwned;
    use serde::{Deserialize, Serialize};

    pub use super::{DeviceClass, PROTOCOL};

    /// ALPN забега между игроками.
    pub const PLAY_ALPN: &[u8] = b"space-guard/play/1";

    /// UDP-порт хоста при прямом подключении (`--host`).
    pub const DIRECT_PORT: u16 = 7447;

    /// Наибольший кадр потока: контрольная точка и досылка журнала при переподключении.
    pub const MAX_FRAME: usize = 1 << 20;

    /// Наибольшая датаграмма: часть снимка помещается в один пакет QUIC с запасом на заголовки.
    pub const MAX_DATAGRAM: usize = 1100;

    /// Канал соединения.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum Channel {
        /// Надёжный поток: рукопожатие, лобби, старт, контрольная точка, поправки, переподключение.
        Control,
        /// Надёжный упорядоченный поток событий-причин в порядке кадров хоста.
        Events,
        /// Ненадёжные датаграммы: снимки хоста и состояние своего лунохода от клиента.
        Datagram,
    }

    impl Channel {
        pub const ALL: [Channel; 3] = [Channel::Control, Channel::Events, Channel::Datagram];

        /// Номер для счётчиков `seq`.
        pub fn index(self) -> usize {
            self as usize
        }
    }

    /// Что в теле пакета (поле `kind` заголовка).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[repr(u8)]
    pub enum Kind {
        Control = 1,
        Event = 2,
        RoverState = 3,
        Snapshot = 4,
    }

    impl Kind {
        pub fn from_u8(value: u8) -> Option<Kind> {
            Some(match value {
                1 => Kind::Control,
                2 => Kind::Event,
                3 => Kind::RoverState,
                4 => Kind::Snapshot,
                _ => return None,
            })
        }

        /// Канал, которым идёт пакет этого вида.
        pub fn channel(self) -> Channel {
            match self {
                Kind::Control => Channel::Control,
                Kind::Event => Channel::Events,
                Kind::RoverState | Kind::Snapshot => Channel::Datagram,
            }
        }
    }

    /// Заголовок каждого пакета: 7 байт little-endian перед телом.
    /// - `kind` — вид тела ([`Kind`]);
    /// - `epoch` — эпоха хоста: пакеты старой эпохи отбрасываются (миграция хоста в `room-server`);
    /// - `seq` — номер пакета отправителя в этом канале: у датаграмм отсекает старые и переставленные.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Header {
        pub kind: u8,
        pub epoch: u16,
        pub seq: u32,
    }

    impl Header {
        pub const LEN: usize = 7;

        pub fn write(&self, out: &mut Vec<u8>) {
            out.push(self.kind);
            out.extend_from_slice(&self.epoch.to_le_bytes());
            out.extend_from_slice(&self.seq.to_le_bytes());
        }

        /// Заголовок и тело пакета; `None` — пакет короче заголовка.
        pub fn split(packet: &[u8]) -> Option<(Header, &[u8])> {
            if packet.len() < Self::LEN {
                return None;
            }
            let header = Header {
                kind: packet[0],
                epoch: u16::from_le_bytes([packet[1], packet[2]]),
                seq: u32::from_le_bytes([packet[3], packet[4], packet[5], packet[6]]),
            };
            Some((header, &packet[Self::LEN..]))
        }
    }

    /// Пакет с известным видом: по нему транспорт выбирает канал, а получатель проверяет `kind`.
    pub trait Packet: Serialize + DeserializeOwned {
        const KIND: Kind;
    }

    /// Заголовок и тело пакета подряд (без длины кадра).
    pub fn encode_packet<T: Packet>(epoch: u16, seq: u32, packet: &T) -> Result<Vec<u8>, postcard::Error> {
        let mut out = Vec::with_capacity(64);
        Header { kind: T::KIND as u8, epoch, seq }.write(&mut out);
        postcard::to_io(packet, &mut out)?;
        Ok(out)
    }

    /// Тело пакета вида `T`; `None` — другой вид или тело не разобрано.
    pub fn decode_body<T: Packet>(header: &Header, body: &[u8]) -> Option<T> {
        (header.kind == T::KIND as u8).then(|| postcard::from_bytes(body).ok()).flatten()
    }

    /// Кадр потока: длина `u32` LE и пакет (заголовок с телом).
    pub fn stream_frame(packet: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(4 + packet.len());
        frame.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        frame.extend_from_slice(packet);
        frame
    }

    /// Пакет «Управления».
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
    pub enum Control {
        /// Первый пакет клиента. `name` — имя из рекордов, `device_class` — для выбора нового хоста,
        /// `player` — место, которое дала служба комнат (`room-server`): хост даёт этот номер, если он
        /// свободен. При прямом подключении — `None`, номер выбирает хост.
        Hello { protocol: u16, name: String, device_class: DeviceClass, player: Option<u8> },
        /// Хост принял игрока: его номер (хост — 0) и ключ для переподключения.
        Welcome { player: u8, session_token: u64 },
        /// Хост не принял игрока и закрывает соединение.
        Refused { reason: Refusal },
        /// Список игроков лобби (задача 2.1).
        Lobby(Lobby),
        /// Начало забега у всех (задача 2.2).
        StartRun { seed: u64, difficulty: u8, players: Vec<LobbyPlayer> },
        /// Хост сам сдвинул луноход игрока (обрезка, взрыв, обвал): владелец вливает это в скорость
        /// (задача 3.4).
        ForceCorrection { pos: [f32; 3], vel: [f32; 3] },
        /// Контрольная точка раз в 2 с (задача 7.1).
        Checkpoint(Checkpoint),
        /// Переподключение после обрыва (задача 7.3).
        Rejoin { player: u8, session_token: u64, last_event_id: u32 },
        /// Клиент загрузился и стоит в лобби: только теперь хост может начать забег.
        Ready,
        /// Забег кончился у хоста (погиб последний луноход): у всех экран конца забега с этим временем
        /// и счётом игроков хоста (`player_stats`).
        RunOver { survival_time: f32, stats: Stats },
        /// Новый хост после смены: у вернувшегося событий больше — пусть пришлёт те, что новее `after`.
        NeedTail { after: u32 },
        /// Ответ на `NeedTail`: события своего журнала новее запрошенного, с прежними номерами.
        Tail(Vec<Event>),
        /// Игрок не вернулся за 30 с: его луноход убран.
        PlayerLeft { player: u8 },
    }

    impl Packet for Control {
        const KIND: Kind = Kind::Control;
    }

    /// Почему хост не принял игрока.
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Refusal {
        /// Другая версия протокола.
        WrongVersion,
        /// Уже 4 игрока.
        Full,
        /// Забег уже идёт: новые игроки собираются только в лобби.
        RunInProgress,
        /// Первый пакет не `Hello` или не разобран.
        BadRequest,
    }

    /// Лобби: игроки и выбранная хостом сложность. Наполнит задача 2.1.
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
    pub struct Lobby {
        pub difficulty: u8,
        pub players: Vec<LobbyPlayer>,
    }

    /// Игрок в лобби.
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
    pub struct LobbyPlayer {
        pub player: u8,
        pub name: String,
        pub device_class: DeviceClass,
        /// Загрузка у игрока кончилась.
        pub ready: bool,
    }

    /// Контрольная точка мира раз в 2 с (задача 7.1): то, что считает только хост и что нужно
    /// новому хосту после смены и вернувшемуся игроку. Положения — в снимках, постоянные изменения —
    /// в журнале событий.
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
    pub struct Checkpoint {
        /// Время хоста, мс (`Time<Real>`).
        pub tick: u32,
        pub survival_time: f32,
        /// Угроза: секунды забега и разрушения (`waves::Threat`).
        pub threat: [f32; 2],
        /// Номер последней волны и передышка до следующей, с; `None` — враги волны ещё выходят.
        pub wave: u32,
        pub lull: Option<f32>,
        /// Тревога: очки, затишье и накопленное к спаду, с (`alarm::Alarm`).
        pub alarm: [f32; 3],
        /// Через сколько секунд следующий поезд (`trains`).
        pub train: Option<f32>,
        /// Последнее событие, выданное хостом.
        pub last_event_id: u32,
        /// Игроки забега: новый хост узнаёт по ним вернувшихся.
        pub players: Vec<RosterEntry>,
        /// Живые реплицируемые: номер, вид, здоровье, флаги.
        pub entities: Vec<CheckpointEntity>,
        /// Счёт игроков (`player_stats`): новый хост после смены продолжает с него.
        pub stats: Stats,
    }

    /// Счёт игроков забега (`player_stats` игры) по номерам игроков: в `RunOver` и контрольной точке.
    pub type Stats = [StatsLine; 4];

    /// Счёт одного игрока: урон врагам, полученный урон и лечение (единицы здоровья), убийства по
    /// типам врагов, время в строю, с. `present` — игрок был в забеге.
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
    pub struct StatsLine {
        pub present: bool,
        pub dealt: f32,
        pub taken: f32,
        pub healed: f32,
        pub kills: [u16; 7],
        pub alive: f32,
    }

    /// Игрок в контрольной точке. `endpoint` — открытый ключ его узла: новый хост пускает `Rejoin`
    /// только с него (ключ подтверждает TLS соединения).
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
    pub struct RosterEntry {
        pub player: u8,
        pub name: String,
        pub device_class: DeviceClass,
        pub endpoint: [u8; 32],
    }

    /// Реплицируемая сущность в контрольной точке.
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct CheckpointEntity {
        pub id: u32,
        pub kind: u8,
        pub health: u8,
        pub flags: u8,
    }

    /// Событие-причина на потоке «События». `message` — номер типа сообщения из
    /// `replicate_message::<T>()`, `body` — само сообщение в `postcard`; реестр типов заведёт задача 5.1.
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
    pub struct Event {
        pub event_id: u32,
        pub message: u16,
        pub body: Vec<u8>,
    }

    impl Packet for Event {
        const KIND: Kind = Kind::Event;
    }

    /// Одиночный выстрел клиента: номер `shot_seq`, оружие и точка прицела в момент нажатия.
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
    pub struct ShotRecord {
        pub seq: u16,
        pub weapon: u8,
        pub aim: [f32; 3],
    }

    /// Сколько последних выстрелов повторяется в каждом `RoverState`: клик не теряется при потерях.
    pub const SHOT_TAIL: usize = 3;

    /// Состояние своего лунохода от клиента, 30 раз в секунду датаграммой. Номер пакета — `seq` заголовка.
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
    pub struct RoverState {
        /// Время клиента, с: хост ограничивает сдвиг по прошедшему времени.
        pub time: f32,
        pub pos: [f32; 3],
        /// Курс корпуса (`RoverMotion::heading`), рад, и скорость вдоль него, м/с.
        pub heading: f32,
        pub speed: f32,
        pub vel: [f32; 3],
        /// Точка прицела: башня и зажатый огонь.
        pub aim: [f32; 3],
        pub weapon: u8,
        /// Огонь зажат (пулемёт, лазер).
        pub firing: bool,
        /// Счётчик одиночных выстрелов: хост стреляет за клиента по каждому новому номеру.
        pub shot_seq: u16,
        /// Последние [`SHOT_TAIL`] выстрелов, старые раньше.
        pub shots: Vec<ShotRecord>,
        pub repairing: bool,
    }

    impl Packet for RoverState {
        const KIND: Kind = Kind::RoverState;
    }

    /// Шаг квантования положения в снимке, м.
    pub const POS_STEP: f32 = 0.05;
    /// Шаг квантования скорости, м/с: `i8` даёт ±32 м/с.
    pub const VEL_STEP: f32 = 0.25;
    /// Снимков в секунду.
    pub const SNAPSHOT_RATE: f32 = 20.0;

    /// Флаги сущности в снимке.
    pub mod flags {
        pub const DOWNED: u8 = 1;
        pub const BURNING: u8 = 2;
        pub const REPAIRING: u8 = 4;
        pub const FIRING: u8 = 8;
    }

    /// Сущность в снимке: около 15 байт.
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct EntityState {
        /// `NetId`.
        pub id: u32,
        /// `ReplicaKind`.
        pub kind: u8,
        /// Положение от центра квантования, шаг [`POS_STEP`].
        pub pos: [i16; 3],
        /// Курс: оборот на 256 долей.
        pub heading: u8,
        /// Скорость, шаг [`VEL_STEP`]: для экстраполяции.
        pub vel: [i8; 3],
        /// Доля здоровья: 255 — полное.
        pub health: u8,
        pub flags: u8,
        /// Только у лунохода: оружие, прицел и одиночные выстрелы.
        pub rover: Option<RoverExtra>,
    }

    /// Луноход в снимке: по нему клиент стреляет за чужой луноход сам (облик без урона).
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct RoverExtra {
        pub weapon: u8,
        /// Точка прицела от центра квантования, шаг [`POS_STEP`].
        pub aim: [i16; 3],
        /// `PlayerInput::shot_seq`.
        pub shot_seq: u16,
    }

    /// Часть снимка хоста, самодостаточная датаграмма: тик и центр квантования в каждой части.
    /// Тик — время хоста в миллисекундах (`Time<Real>`): клиент кладёт снимки в буфер по нему.
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
    pub struct Snapshot {
        pub tick: u32,
        pub center: [f32; 3],
        pub entities: Vec<EntityState>,
    }

    /// Положение в шаги от центра; дальше ±1638 м обрезается.
    pub fn quantize_pos(pos: [f32; 3], center: [f32; 3]) -> [i16; 3] {
        std::array::from_fn(|i| ((pos[i] - center[i]) / POS_STEP).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16)
    }

    pub fn dequantize_pos(pos: [i16; 3], center: [f32; 3]) -> [f32; 3] {
        std::array::from_fn(|i| center[i] + pos[i] as f32 * POS_STEP)
    }

    pub fn quantize_vel(vel: [f32; 3]) -> [i8; 3] {
        std::array::from_fn(|i| (vel[i] / VEL_STEP).round().clamp(-127.0, 127.0) as i8)
    }

    pub fn dequantize_vel(vel: [i8; 3]) -> [f32; 3] {
        std::array::from_fn(|i| vel[i] as f32 * VEL_STEP)
    }

    /// Угол, рад, в долю оборота `u8` и обратно.
    pub fn quantize_angle(angle: f32) -> u8 {
        ((angle / std::f32::consts::TAU).rem_euclid(1.0) * 256.0).round() as u32 as u8
    }

    pub fn dequantize_angle(value: u8) -> f32 {
        value as f32 / 256.0 * std::f32::consts::TAU
    }

    /// Режет сущности снимка на самодостаточные части не длиннее [`MAX_DATAGRAM`] с заголовком.
    pub fn split_snapshot(tick: u32, center: [f32; 3], entities: &[EntityState]) -> Vec<Snapshot> {
        // Тик, центр и длина списка с запасом на варинты; заголовок пакета — 7 байт.
        const FIXED: usize = Header::LEN + 5 + 12 + 3;
        let mut parts = Vec::new();
        let mut current = Vec::new();
        let mut size = FIXED;
        for entity in entities {
            let len = postcard::experimental::serialized_size(entity).unwrap_or(24);
            if size + len > MAX_DATAGRAM && !current.is_empty() {
                parts.push(Snapshot { tick, center, entities: std::mem::take(&mut current) });
                size = FIXED;
            }
            size += len;
            current.push(*entity);
        }
        if !current.is_empty() || parts.is_empty() {
            parts.push(Snapshot { tick, center, entities: current });
        }
        parts
    }

    impl Packet for Snapshot {
        const KIND: Kind = Kind::Snapshot;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn код_без_учёта_регистра() {
        assert_eq!(parse_room_code("kx7q").as_deref(), Some("KX7Q"));
        assert_eq!(parse_room_code(" KX7Q ").as_deref(), Some("KX7Q"));
    }

    #[test]
    fn похожие_знаки_и_длина_отклоняются() {
        for bad in ["KO7Q", "K07Q", "KI7Q", "K17Q", "KL7Q", "KU7Q", "KX7", "KX7QA", ""] {
            assert_eq!(parse_room_code(bad), None, "{bad}");
        }
        assert_eq!(CODE_ALPHABET.len(), 30);
    }

    #[test]
    fn код_из_случайных_чисел_разбирается() {
        let code = room_code_from([0, 29, 30, 1_000_003]);
        assert_eq!(parse_room_code(&code).as_deref(), Some(code.as_str()));
    }

    #[test]
    fn кадр_туда_и_обратно() {
        let packet = ToService::Hello {
            protocol: PROTOCOL,
            id_token: "token".into(),
            device_class: DeviceClass::Phone,
            addr: vec![1, 2, 3],
        };
        let frame = encode_frame(&packet).unwrap();
        let length = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
        assert_eq!(length, frame.len() - 4);
        assert_eq!(decode::<ToService>(&frame[4..]).unwrap(), packet);
    }

    #[test]
    fn компьютер_лучший_хост() {
        let mut classes = [DeviceClass::PhoneLow, DeviceClass::Computer, DeviceClass::Phone, DeviceClass::PhoneHigh];
        classes.sort();
        assert_eq!(classes[0], DeviceClass::Computer);
    }

    #[test]
    fn пакеты_игроков_туда_и_обратно() {
        use play::*;
        fn roundtrip<T: Packet + PartialEq + std::fmt::Debug>(packet: T) {
            let bytes = encode_packet(3, 77, &packet).unwrap();
            let frame = stream_frame(&bytes);
            let length = u32::from_le_bytes(frame[..4].try_into().unwrap()) as usize;
            assert_eq!(length, frame.len() - 4);
            let (header, body) = Header::split(&frame[4..]).unwrap();
            assert_eq!(header, Header { kind: T::KIND as u8, epoch: 3, seq: 77 });
            assert_eq!(decode_body::<T>(&header, body).unwrap(), packet);
        }
        let player = LobbyPlayer { player: 1, name: "ANNA".into(), device_class: DeviceClass::PhoneHigh, ready: true };
        for control in [
            Control::Hello { protocol: PROTOCOL, name: "ANNA".into(), device_class: DeviceClass::Computer, player: Some(2) },
            Control::RunOver { survival_time: 93.5, stats: Default::default() },
            Control::Welcome { player: 2, session_token: u64::MAX },
            Control::Refused { reason: Refusal::WrongVersion },
            Control::Lobby(Lobby { difficulty: 1, players: vec![player.clone()] }),
            Control::StartRun { seed: 42, difficulty: 2, players: vec![player] },
            Control::ForceCorrection { pos: [1.0, -2.5, 3.0], vel: [0.0, 9.5, -1.0] },
            Control::Checkpoint(Checkpoint { tick: 9, survival_time: 61.5, lull: Some(3.0), ..Default::default() }),
            Control::Rejoin { player: 3, session_token: 5, last_event_id: 1000 },
            Control::NeedTail { after: 70 },
            Control::Tail(vec![Event { event_id: 71, message: 0, body: vec![9] }]),
            Control::PlayerLeft { player: 2 },
        ] {
            roundtrip(control);
        }
        roundtrip(Event { event_id: 7, message: 12, body: vec![1, 2, 3] });
        roundtrip(RoverState {
            time: 1.5,
            pos: [1.0, 2.0, 3.0],
            heading: 0.5,
            shot_seq: 4,
            shots: vec![ShotRecord { seq: 4, weapon: 1, aim: [3.0, 0.0, 1.0] }],
            firing: true,
            ..Default::default()
        });
        roundtrip(Snapshot { tick: 100, center: [10.0, 0.0, -5.0], entities: vec![EntityState { id: 9, ..Default::default() }; 50] });
    }

    /// Счёт четырёх игроков с убийствами всех типов: самый длинный.
    fn full_stats() -> play::Stats {
        let line = play::StatsLine { present: true, dealt: 123456.0, taken: 9999.0, healed: 888.0, kills: [300; 7], alive: 1800.0 };
        [line; 4]
    }

    #[test]
    fn конец_забега_несёт_счёт_игроков() {
        use play::*;
        let stats = full_stats();
        let bytes = encode_packet(1, 1, &Control::RunOver { survival_time: 61.0, stats }).unwrap();
        let (header, body) = Header::split(&bytes).unwrap();
        assert_eq!(decode_body::<Control>(&header, body), Some(Control::RunOver { survival_time: 61.0, stats }));
        assert!(bytes.len() < 200, "конец забега {} байт", bytes.len());
    }

    #[test]
    fn контрольная_точка_90_сущностей_меньше_килобайта() {
        use play::*;
        let players = (0..4)
            .map(|player| RosterEntry { player, name: "ANNA".into(), device_class: DeviceClass::Phone, endpoint: [200; 32] })
            .collect();
        // Номера новой эпохи (старшие биты) — самые длинные в `postcard`.
        let entities = (0..90).map(|i| CheckpointEntity { id: (3 << 24) | (16 + i), kind: 12, health: 200, flags: 9 }).collect();
        let point = Checkpoint {
            tick: u32::MAX,
            survival_time: 1234.5,
            threat: [1200.0, 340.0],
            wave: 31,
            lull: Some(12.0),
            alarm: [33.0, 4.0, 1.0],
            train: Some(40.0),
            last_event_id: 3 << 24 | 4000,
            players,
            entities,
            stats: full_stats(),
        };
        let bytes = encode_packet(1, 1, &Control::Checkpoint(point)).unwrap();
        assert!(bytes.len() < 1100, "контрольная точка {} байт", bytes.len());
    }

    #[test]
    fn снимок_90_сущностей_туда_и_обратно_с_ошибкой_меньше_5_см() {
        use play::*;
        let center = [120.0, 4.0, -300.0];
        let truth: Vec<([f32; 3], f32)> = (0..90)
            .map(|i| {
                let a = i as f32 * 0.7;
                ([center[0] + a.cos() * (i as f32 * 3.7), 4.0 + (i % 7) as f32 * 1.3, center[2] + a.sin() * 300.0], a)
            })
            .collect();
        let entities: Vec<EntityState> = truth
            .iter()
            .enumerate()
            .map(|(i, (pos, heading))| EntityState {
                id: i as u32 + 16,
                kind: (i % 13) as u8,
                pos: quantize_pos(*pos, center),
                heading: quantize_angle(*heading),
                vel: quantize_vel([9.0, 0.0, -3.0]),
                health: 200,
                flags: flags::FIRING,
                rover: (i < 4).then_some(RoverExtra { weapon: 2, aim: [10, 0, -10], shot_seq: 7 }),
            })
            .collect();
        let parts = split_snapshot(77, center, &entities);
        assert!(parts.len() >= 2, "90 сущностей не входят в одну датаграмму");
        let mut seen = 0;
        // Потеря одной части не мешает разобрать остальные: каждая — свой пакет.
        for (index, part) in parts.iter().enumerate() {
            let bytes = encode_packet(1, index as u32 + 1, part).unwrap();
            assert!(bytes.len() <= MAX_DATAGRAM, "часть {} байт", bytes.len());
            if index == 0 {
                continue;
            }
            let (header, body) = Header::split(&bytes).unwrap();
            let back = decode_body::<Snapshot>(&header, body).unwrap();
            assert_eq!(back.tick, 77);
            for entity in &back.entities {
                let (pos, _) = truth[(entity.id - 16) as usize];
                let got = dequantize_pos(entity.pos, back.center);
                let error = (0..3).map(|i| (got[i] - pos[i]).powi(2)).sum::<f32>().sqrt();
                assert!(error < 0.05, "ошибка {error} м");
                seen += 1;
            }
        }
        assert_eq!(seen, 90 - parts[0].entities.len());
        assert!((dequantize_vel(quantize_vel([9.0, 0.0, -3.0]))[0] - 9.0).abs() < 0.13);
        assert_eq!(quantize_angle(dequantize_angle(200)), 200);
    }

    #[test]
    fn чужой_вид_пакета_не_разбирается() {
        use play::*;
        let bytes = encode_packet(0, 1, &Event { event_id: 1, message: 0, body: vec![] }).unwrap();
        let (header, body) = Header::split(&bytes).unwrap();
        assert!(decode_body::<Control>(&header, body).is_none());
        assert_eq!(Kind::from_u8(header.kind).map(Kind::channel), Some(Channel::Events));
        assert!(Header::split(&bytes[..3]).is_none());
    }
}
