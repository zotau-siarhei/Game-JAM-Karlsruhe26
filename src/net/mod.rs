//! Сетевая игра: протокол, общий с сервером (`server/` подключает `protocol.rs` через `#[path]`),
//! транспорт [`link::NetLink`], имитация плохой сети [`sim`] и роли с прямым подключением
//! [`direct`]. В браузерной сборке модуля нет.

// Транспорт и роли — основа для задач `net-coop` 2–9: часть API пока не вызывается.
#[allow(dead_code)]
pub mod direct;
#[allow(dead_code)]
pub mod link;
// Часть протокола (коды из случайных чисел, предел игроков) нужна только серверу.
#[allow(dead_code)]
pub mod protocol;
pub mod sim;

pub use direct::NetPlugin;

use protocol::DeviceClass;

/// Класс устройства по профилю платформы: по нему выбирается новый хост.
pub fn device_class(profile: &str) -> DeviceClass {
    let phone = profile.starts_with("android") || profile.starts_with("ios") || profile.starts_with("web-mobile");
    match () {
        _ if !phone => DeviceClass::Computer,
        _ if profile.ends_with("-high") => DeviceClass::PhoneHigh,
        _ if profile.ends_with("-low") || profile.starts_with("web-mobile") => DeviceClass::PhoneLow,
        _ => DeviceClass::Phone,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn класс_устройства_по_профилю() {
        assert_eq!(device_class("linux"), DeviceClass::Computer);
        assert_eq!(device_class("android-high"), DeviceClass::PhoneHigh);
        assert_eq!(device_class("ios-phone-low"), DeviceClass::PhoneLow);
        assert_eq!(device_class("android"), DeviceClass::Phone);
    }
}
