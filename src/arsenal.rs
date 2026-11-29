//! Арсенал: что есть у лунохода, сколько осталось и какое оружие выбрано. Карточка оружия и
//! колесо выбора — `weapon_wheel`.
//!
//! Вид оружия — [`CurrentWeapon`]: он же выбран сейчас. Боезапас — [`Inventory`]. Оба —
//! компоненты лунохода: у каждого игрока свои. Карточка показывает их у `LocalPlayer`.
//! Оружие перед выстрелом проверяет `inventory.usable(вид)`, после выстрела зовёт
//! `inventory.spend(вид)`. Ящики и трофеи пополняют запас через `inventory.add`.

use bevy::prelude::*;

use crate::frame::{GameSet, RunMessages};
use crate::player::{InputWrite, PlayerInput};
use crate::rover::Rover;
use crate::run::WorldRebuilt;
use crate::weapons::CurrentWeapon;

/// Пауза после переключения колесом, с: одна прокрутка растянута на несколько кадров.
const SCROLL_COOLDOWN: f32 = 0.25;

/// Параметры вида оружия.
pub struct WeaponSpec {
    pub key: KeyCode,
    pub color: Color,
    /// Предел боезапаса. У пулемёта запас бесконечный.
    pub limit: u16,
    /// Сколько даёт ящик.
    pub per_crate: u16,
    /// Сколько есть в начале забега. `None` — вида нет.
    pub start: Option<u16>,
}

/// Таблица оружия по порядку клавиш: всё для подбора баланса в одном месте.
pub fn spec(weapon: CurrentWeapon) -> WeaponSpec {
    match weapon {
        CurrentWeapon::MachineGun => WeaponSpec {
            key: KeyCode::Digit1,
            color: Color::srgb(0.85, 0.85, 0.85),
            limit: u16::MAX,
            per_crate: 0,
            start: Some(u16::MAX),
        },
        CurrentWeapon::Mortar => WeaponSpec {
            key: KeyCode::Digit2,
            color: Color::srgb(0.95, 0.65, 0.2),
            limit: 150,
            per_crate: 6,
            start: Some(24),
        },
        CurrentWeapon::Rockets => WeaponSpec {
            key: KeyCode::Digit3,
            color: Color::srgb(0.95, 0.85, 0.25),
            limit: 150,
            per_crate: 10,
            start: None,
        },
        CurrentWeapon::HomingRockets => WeaponSpec {
            key: KeyCode::Digit4,
            color: Color::srgb(0.55, 0.9, 0.35),
            limit: 30,
            per_crate: 2,
            start: None,
        },
        CurrentWeapon::Laser => WeaponSpec {
            key: KeyCode::Digit5,
            color: Color::srgb(0.35, 0.85, 1.0),
            limit: 60,
            per_crate: 4,
            start: None,
        },
        CurrentWeapon::Airstrike => WeaponSpec {
            key: KeyCode::Digit6,
            color: Color::srgb(0.75, 0.5, 1.0),
            // Больше десяти вызовов авиаудара не скопить.
            limit: 10,
            per_crate: 1,
            start: None,
        },
    }
}

/// Подключает инвентарь, выбор оружия и панель.
pub struct ArsenalPlugin;

impl Plugin for ArsenalPlugin {
    fn build(&self, app: &mut App) {
        app.add_run_message::<WeaponDenied>()
            .add_run_message::<AmmoRanOut>()
            .add_systems(
                Update,
                (
                    reset_inventory.in_set(GameSet::Reset),
                    (select_weapon, fall_back_to_machine_gun).chain().after(InputWrite).in_set(GameSet::Input),
                    // После всех выстрелов кадра: оружие тратит заряды в `GameSet::Input`.
                    report_empty.in_set(GameSet::SimulationShared),
                ),
            );
    }
}

/// Боезапас лунохода по видам оружия в порядке [`CurrentWeapon::ALL`]: компонент лунохода.
#[derive(Component, Debug, Clone, PartialEq)]
pub struct Inventory {
    ammo: [Option<u16>; CurrentWeapon::ALL.len()],
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            ammo: CurrentWeapon::ALL.map(|w| spec(w).start),
        }
    }
}

fn slot(weapon: CurrentWeapon) -> usize {
    CurrentWeapon::ALL.iter().position(|w| *w == weapon).unwrap_or(0)
}

impl Inventory {
    /// Боезапас вида. `None` — вида нет.
    pub fn ammo(&self, weapon: CurrentWeapon) -> Option<u16> {
        self.ammo[slot(weapon)]
    }

    /// Вид есть у лунохода, хотя бы пустой.
    pub fn owns(&self, weapon: CurrentWeapon) -> bool {
        self.ammo(weapon).is_some()
    }

    /// Из вида можно выстрелить.
    pub fn usable(&self, weapon: CurrentWeapon) -> bool {
        weapon == CurrentWeapon::MachineGun || self.ammo(weapon).is_some_and(|a| a > 0)
    }

    /// Тратит заряд. `false` — стрелять нечем.
    pub fn spend(&mut self, weapon: CurrentWeapon) -> bool {
        if weapon == CurrentWeapon::MachineGun {
            return true;
        }
        match &mut self.ammo[slot(weapon)] {
            Some(a) if *a > 0 => {
                *a -= 1;
                true
            }
            _ => false,
        }
    }

    /// Добавляет заряды не выше предела и возвращает, сколько добавилось.
    pub fn add(&mut self, weapon: CurrentWeapon, amount: u16) -> u16 {
        let limit = spec(weapon).limit;
        let entry = &mut self.ammo[slot(weapon)];
        let before = entry.unwrap_or(0);
        let after = before.saturating_add(amount).min(limit);
        *entry = Some(after);
        after - before
    }

    /// Следующий вид по кругу, из которого можно стрелять: `step` больше нуля — вперёд.
    pub fn cycled(&self, current: CurrentWeapon, step: i32) -> CurrentWeapon {
        let count = CurrentWeapon::ALL.len() as i32;
        let start = slot(current) as i32;
        (1..=count)
            .map(|i| CurrentWeapon::ALL[(start + i * step.signum()).rem_euclid(count) as usize])
            .find(|w| self.usable(*w))
            .unwrap_or(CurrentWeapon::MachineGun)
    }
}

/// Игрок попробовал выбрать оружие, из которого нечем стрелять: ячейка мигает.
#[derive(Message, Debug, Clone, Copy)]
pub struct WeaponDenied {
    pub weapon: CurrentWeapon,
    /// Чей луноход.
    pub rover: Entity,
}

/// Боезапас вида кончился: потрачен последний заряд. По нему штаб замечает, что стрелять нечем.
#[derive(Message, Debug, Clone, Copy)]
pub struct AmmoRanOut {
    /// Чей луноход.
    pub rover: Entity,
}

/// Виды, у которых боезапас был и кончился между `before` и `after`.
fn ran_out(before: &Inventory, after: &Inventory) -> Vec<CurrentWeapon> {
    CurrentWeapon::ALL
        .into_iter()
        .filter(|w| before.ammo(*w).is_some_and(|a| a > 0) && after.ammo(*w) == Some(0))
        .collect()
}

/// Сравнивает боезапас каждого лунохода с прошлым кадром и сообщает о кончившемся.
fn report_empty(
    mut rovers: Query<(Entity, &Inventory, &mut LastInventory)>,
    mut out: MessageWriter<AmmoRanOut>,
) {
    for (rover, inventory, mut last) in &mut rovers {
        if let Some(before) = last.0.as_ref() {
            if !ran_out(before, inventory).is_empty() {
                out.write(AmmoRanOut { rover });
            }
        }
        if last.0.as_ref() != Some(inventory) {
            last.0 = Some(inventory.clone());
        }
    }
}

/// Боезапас лунохода в прошлом кадре: по нему видно, что заряды кончились.
#[derive(Component, Default)]
pub struct LastInventory(Option<Inventory>);

/// Новый мир: у всех луноходов боезапас начала забега и пулемёт в руках.
fn reset_inventory(
    mut rebuilt: MessageReader<WorldRebuilt>,
    mut rovers: Query<(&mut Inventory, &mut CurrentWeapon, &mut ScrollCooldown), With<Rover>>,
) {
    if rebuilt.read().last().is_some() {
        for (mut inventory, mut weapon, mut cooldown) in &mut rovers {
            *inventory = Inventory::default();
            *weapon = CurrentWeapon::MachineGun;
            cooldown.0 = 0.0;
        }
    }
}

/// Пауза до следующего переключения колесом у лунохода, с.
#[derive(Component, Default)]
pub struct ScrollCooldown(f32);

/// Клавиши 1–6 выбирают оружие, колесо, бамперы и крестовина геймпада листают по кругу только
/// то, из чего можно стрелять. У каждого лунохода — по его вводу.
fn select_weapon(
    time: Res<Time>,
    mut rovers: Query<(
        Entity,
        &PlayerInput,
        &Inventory,
        &mut CurrentWeapon,
        &mut ScrollCooldown,
        &crate::airstrike::Targeting,
    )>,
    mut denied: MessageWriter<WeaponDenied>,
) {
    for (rover, input, inventory, mut weapon, mut cooldown, targeting) in &mut rovers {
        // В наведении авиаудара колесо и бамперы поворачивают серию.
        if targeting.open {
            continue;
        }
        let cooldown = &mut cooldown.0;
        *cooldown = (*cooldown - time.delta_secs()).max(0.0);
        let mut chosen = *weapon;
        if let Some(pressed) = input.select {
            if inventory.usable(pressed) {
                chosen = pressed;
            } else if inventory.owns(pressed) {
                denied.write(WeaponDenied { weapon: pressed, rover });
            }
        } else if input.weapon_step != 0 {
            chosen = inventory.cycled(*weapon, input.weapon_step);
        } else if input.scroll != 0.0 {
            // Пока колесо крутится, пауза продлевается: переключение только в начале прокрутки.
            if *cooldown == 0.0 {
                chosen = inventory.cycled(*weapon, if input.scroll > 0.0 { -1 } else { 1 });
            }
            *cooldown = SCROLL_COOLDOWN;
        }
        if chosen != *weapon {
            *weapon = chosen;
        }
    }
}

/// Опустевшее оружие сменяется пулемётом.
fn fall_back_to_machine_gun(mut rovers: Query<(&Inventory, &mut CurrentWeapon)>) {
    for (inventory, mut weapon) in &mut rovers {
        if !inventory.usable(*weapon) {
            *weapon = CurrentWeapon::MachineGun;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pickup_does_not_exceed_limit() {
        let mut inventory = Inventory::default();
        assert_eq!(inventory.ammo(CurrentWeapon::Mortar), Some(24));
        assert_eq!(inventory.add(CurrentWeapon::Mortar, 200), 126);
        assert_eq!(inventory.ammo(CurrentWeapon::Mortar), Some(150));
        assert_eq!(inventory.add(CurrentWeapon::Laser, 4), 4);
        assert_eq!(inventory.add(CurrentWeapon::Laser, 100), 56);
    }

    #[test]
    fn empty_weapon_is_skipped_by_wheel() {
        let mut inventory = Inventory::default();
        assert_eq!(inventory.cycled(CurrentWeapon::MachineGun, 1), CurrentWeapon::Mortar);
        for _ in 0..24 {
            assert!(inventory.spend(CurrentWeapon::Mortar));
        }
        assert!(!inventory.spend(CurrentWeapon::Mortar));
        assert_eq!(inventory.cycled(CurrentWeapon::MachineGun, 1), CurrentWeapon::MachineGun);
        inventory.add(CurrentWeapon::Laser, 1);
        assert_eq!(inventory.cycled(CurrentWeapon::MachineGun, 1), CurrentWeapon::Laser);
        assert_eq!(inventory.cycled(CurrentWeapon::MachineGun, -1), CurrentWeapon::Laser);
    }

    #[test]
    fn ammo_runs_out_on_the_last_shot_only() {
        let mut inventory = Inventory::default();
        inventory.add(CurrentWeapon::Laser, 1);
        let before = inventory.clone();
        inventory.spend(CurrentWeapon::Mortar);
        assert!(ran_out(&before, &inventory).is_empty());
        let before = inventory.clone();
        inventory.spend(CurrentWeapon::Laser);
        assert_eq!(ran_out(&before, &inventory), vec![CurrentWeapon::Laser]);
        // Пустое оружие осталось пустым: повторно не сообщается.
        assert!(ran_out(&inventory.clone(), &inventory).is_empty());
    }
}
