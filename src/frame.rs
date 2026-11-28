//! Порядок кадра: наборы систем `Update`, в которые каждый плагин ставит свои системы.
//!
//! Наборы идут цепочкой, между ними применяются отложенные команды:
//!
//! ```text
//! Screens → Reset → Input → Simulation → SimulationShared → Damage → ApplyDamage → Death → Cleanup
//!   → Streaming → Presentation
//! ```
//!
//! Наборы от `Input` до `Cleanup` — игровая симуляция: они работают только в
//! `GameState::Playing`. В меню, на паузе и на экране конца забега мир стоит, а экраны, сброс,
//! подгрузка мира, интерфейс, эффекты и звук продолжают работать. В сетевой игре пауза мира не
//! останавливает: симуляция идёт и в `GameState::Paused`.
//!
//! Сетевая игра (`net-coop`): исход боя решает хост. `Simulation`, `ApplyDamage`, `Death` и `Cleanup`
//! работают только при `netplay::authority` (одиночная игра и хост). `SimulationShared` — то, что нужно
//! и клиенту: выталкивание своего лунохода, полёт видимых снарядов без взрыва, оседание домов, лужи.
//! В `Damage` системы, которые превращают взрывы и попадания в урон и разрушение, стоят под
//! `authority` сами; кратеры (`craters::dig_craters`) и читатели рельефа после него — у всех: клиент
//! роет по `Explosion` от хоста. Сообщение `Damage`, написанное у клиента, никого не ранит.

use bevy::prelude::*;

use crate::run::{GameState, WorldRebuilt};

/// Место системы в кадре.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GameSet {
    /// Экраны и переходы забега: меню, пауза, конец забега, рестарт. Работает всегда.
    /// Здесь `RunWorld::reset` перестраивает мир и шлёт `WorldRebuilt`.
    Screens,
    /// Сброс состояния по `WorldRebuilt` и `RunStarted`. Работает всегда, в том же кадре, что
    /// и перестройка мира.
    Reset,
    /// Ввод игрока: езда, выбор оружия, спуск, ремонт. Только в забеге.
    Input,
    /// Игровая логика: враги, волны, снаряды, поезда, жители, таймеры. Только в забеге и только у
    /// хоста (`netplay::authority`).
    Simulation,
    /// Логика, которая нужна и клиенту сетевой игры: выталкивание своего лунохода, полёт снарядов
    /// (у клиента без взрыва), оседание домов, лужи, время забега. Только в забеге.
    SimulationShared,
    /// Взрывы и попадания превращаются в урон: кратеры, `TerrainChanged`, провалы, сообщения
    /// `Damage` от взрывов. Только в забеге.
    Damage,
    /// Одна система `combat::apply_damage`: вычитает здоровье и шлёт `Died`. Сюда ничего не добавлять.
    ApplyDamage,
    /// Последствия гибели: читатели `Died`. Погибшая сущность ещё существует. Только в забеге.
    Death,
    /// Уборка: удаление погибших, улетевших и отставших. Только в забеге.
    Cleanup,
    /// Подгрузка мира вокруг фокуса камеры: участки рельефа и их меши, дома, объекты, пути,
    /// обломки. Работает всегда.
    Streaming,
    /// Камера, интерфейс, эффекты, звук: всё, что только показывает мир. Работает всегда.
    Presentation,
}

/// Регистрация сообщений игрового мира.
pub trait RunMessages {
    /// Как `add_message`, но непрочитанные сообщения стираются при перестройке мира.
    ///
    /// Читатель под `GameState::Playing` не работает на паузе, а сообщения на паузе не стареют:
    /// без стирания взрыв или выстрел последнего кадра прошлого забега сработал бы в новом мире.
    /// Так регистрируется всё, что относится к миру забега: взрывы, урон, выстрелы, появление
    /// врагов. Сообщения звука и экранов регистрируются обычным `add_message`.
    fn add_run_message<M: Message>(&mut self) -> &mut Self;
}

impl RunMessages for App {
    fn add_run_message<M: Message>(&mut self) -> &mut Self {
        self.add_message::<M>()
            .add_systems(Update, forget_messages::<M>.in_set(GameSet::Reset))
    }
}

/// Мир перестроен: сообщения прошлого мира никому не нужны.
fn forget_messages<M: Message>(mut rebuilt: MessageReader<WorldRebuilt>, mut messages: ResMut<Messages<M>>) {
    if rebuilt.read().last().is_some() {
        messages.clear();
    }
}

/// Задаёт порядок наборов и условие «только в забеге» для симуляции.
pub struct FramePlugin;

impl Plugin for FramePlugin {
    fn build(&self, app: &mut App) {
        use GameSet::*;
        app.init_resource::<crate::netplay::NetRole>();
        app.configure_sets(
            Update,
            (
                Screens,
                Reset,
                Input,
                Simulation,
                SimulationShared,
                Damage,
                ApplyDamage,
                Death,
                Cleanup,
                Streaming,
                Presentation,
            )
                .chain(),
        );
        for set in [Input, Simulation, SimulationShared, Damage, ApplyDamage, Death, Cleanup] {
            app.configure_sets(Update, set.run_if(running));
        }
        for set in [Simulation, ApplyDamage, Death, Cleanup] {
            app.configure_sets(Update, set.run_if(crate::netplay::authority));
        }
    }
}

/// Мир идёт: в забеге, а в сетевой игре — и на паузе (пауза открывает меню только у этого игрока).
pub fn running(state: Res<State<GameState>>, role: Option<Res<crate::netplay::NetRole>>) -> bool {
    match state.get() {
        GameState::Playing => true,
        GameState::Paused => role.is_some_and(|role| role.online()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use bevy::state::app::StatesPlugin;

    use super::*;

    /// Кадр игры собирается: в порядке систем и наборов нет циклов, у систем нет конфликтов
    /// параметров. Игра это проверяет только при запуске, а запуск требует окна.
    #[test]
    fn update_schedule_builds_without_cycles() {
        let mut app = App::new();
        app.add_plugins(StatesPlugin).add_plugins(crate::game_plugins);
        let built = app
            .world_mut()
            .try_schedule_scope(Update, |world, schedule| schedule.initialize(world))
            .expect("расписание Update есть");
        if let Err(error) = built {
            panic!("кадр не собирается: {error:?}");
        }
    }

    #[derive(Message)]
    struct Shot;

    #[test]
    fn world_rebuild_forgets_unread_run_messages() {
        let mut app = App::new();
        app.add_message::<WorldRebuilt>().add_run_message::<Shot>();
        app.world_mut().write_message(Shot);
        app.update();
        assert_eq!(app.world().resource::<Messages<Shot>>().len(), 1);

        app.world_mut().write_message(Shot);
        app.world_mut().write_message(WorldRebuilt { seed: 1 });
        app.update();
        assert!(app.world().resource::<Messages<Shot>>().is_empty());
    }
}
