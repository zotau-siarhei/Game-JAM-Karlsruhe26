//! Сетевая игра: протокол, общий с сервером (`server/` подключает `protocol.rs` через `#[path]`),
//! транспорт [`link::NetLink`], имитация плохой сети [`sim`] и роли с прямым подключением
//! [`direct`]. В браузерной сборке модуля нет.

// Транспорт и роли — основа для задач `net-coop` 2–9: часть API пока не вызывается.
#[allow(dead_code)]
pub mod checkpoint;
pub mod direct;
pub mod events;
#[allow(dead_code)]
pub mod link;
pub mod lobby;
pub mod migrate;
pub mod rejoin;
pub mod replica;
pub mod rover_sync;
pub mod snapshot;
pub mod wire;
// Часть протокола (коды из случайных чисел, предел игроков) нужна только серверу.
#[allow(dead_code)]
pub mod protocol;
pub mod server;
pub mod sim;

/// Сетевая игра целиком: роли и прямое подключение, лобби.
pub struct NetPlugin;

impl bevy::app::Plugin for NetPlugin {
    fn build(&self, app: &mut bevy::app::App) {
        app.init_resource::<replica::Ids>()
            .init_resource::<NetName>()
            .add_systems(bevy::app::Update, IntoScheduleConfigs::in_set(update_net_name, crate::frame::GameSet::Screens))
            .add_systems(
                bevy::app::Update,
                bevy::ecs::schedule::IntoScheduleConfigs::in_set((wire::add_picked_ammo, snapshot::wreck_on_client), crate::frame::GameSet::SimulationShared),
            );
        wire::register(app);
        app.add_plugins((
            direct::DirectPlugin,
            lobby::LobbyPlugin,
            rover_sync::RoverSyncPlugin,
            events::EventsPlugin,
            snapshot::SnapshotPlugin,
            checkpoint::CheckpointPlugin,
            rejoin::RejoinPlugin,
            migrate::MigratePlugin,
        ));
    }
}

use bevy::ecs::schedule::IntoScheduleConfigs;
use protocol::DeviceClass;

/// Имя этого устройства в сетевой игре: сетевой ник вошедшего (`google_auth`), без входа (отладочные
/// `--host`/`--join`) — последнее имя рекордов. Под ним игрока видят в лобби, над луноходом и в таблице.
#[derive(bevy::ecs::resource::Resource, Debug, Default, Clone, PartialEq, Eq)]
pub struct NetName(pub String);

fn update_net_name(
    sign_in: bevy::ecs::system::Res<crate::google_auth::SignIn>,
    records: bevy::ecs::system::Res<crate::run::RecordsTable>,
    settings: bevy::ecs::system::Res<crate::settings::Settings>,
    mut name: bevy::ecs::system::ResMut<NetName>,
) {
    let next = crate::google_auth::callsign(&sign_in).unwrap_or_else(|| records.table(settings.difficulty).last_name.clone());
    if name.0 != next {
        name.0 = next;
    }
}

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
