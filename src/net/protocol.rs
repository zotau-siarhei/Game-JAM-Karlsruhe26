//! Протокол сетевой игры, общий для игры и сервера (`server/` подключает файл через `#[path]`):
//! без Bevy, только `serde`; пакеты — `postcard` в кадрах с длиной.
//!
//! Здесь — служба комнат (`room-server`): игрок держит с ней одно соединение iroh (ALPN
//! [`ROOMS_ALPN`]), первым кадром шлёт [`ToService::Hello`] со свежим `id_token` Google, дальше —
//! действия с комнатами. Хост раз в 0,5 с шлёт датаграмму [`ServiceDatagram::Alive`]. Пакеты самого
//! забега между игроками (`net-coop`) появятся рядом.

use serde::{Deserialize, Serialize};

/// Версия протокола: при несовпадении служба отвечает [`ServiceError::WrongVersion`].
pub const PROTOCOL: u16 = 1;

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
}
