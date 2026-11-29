//! Уровни оружия: каждое оружие лунохода растёт за забег с первого до третьего уровня от золотых
//! ящиков улучшения.
//!
//! Уровни лежат в компоненте лунохода [`WeaponLevels`]: у каждого игрока свои. Они и держатся до перестройки мира, даже если боезапас кончился.
//! Оружие перед выстрелом берёт числа своего уровня из таблиц ниже ([`machine_gun`], [`mortar`],
//! [`rockets`], [`homing`], [`laser`], [`airstrike`]) вместо своих констант.
//!
//! Подбор золотого ящика шлёт [`UpgradePicked`]. Плагин выбирает, что улучшить ([`pick_upgrade`]):
//! выбранное оружие, иначе самое слабое из имеющихся, иначе полный боезапас всем. Об улучшении он
//! сообщает [`WeaponUpgraded`]: по нему надпись, звук, реплика штаба и вспышка на панели.
//!
//! В отладочной сборке клавиша U в забеге даёт улучшение, как золотой ящик.

use bevy::prelude::*;

use crate::arsenal::{Inventory, spec};
use crate::frame::{GameSet, RunMessages};
use crate::laser::{BEAM_LENGTH, TRENCH_HALF_WIDTH};
use crate::rockets::{SALVO, Warhead};
use crate::run::WorldRebuilt;
use crate::weapons::{CurrentWeapon, MG_DAMAGE, MG_RATE};

/// Наибольший уровень оружия.
pub const MAX_LEVEL: u8 = 3;

/// Подключает уровни оружия.
pub struct UpgradesPlugin;

impl Plugin for UpgradesPlugin {
    fn build(&self, app: &mut App) {
        app.add_run_message::<UpgradePicked>()
            .add_run_message::<WeaponUpgraded>()
            .add_systems(
                Update,
                (
                    reset_levels.in_set(GameSet::Reset),
                    apply_picked.in_set(GameSet::SimulationShared),
                ),
            );
        // Отладка: клавиша U в забеге — как подбор золотого ящика. Только в отладочной сборке.
        #[cfg(debug_assertions)]
        app.add_systems(Update, debug_upgrade.in_set(GameSet::Input));
    }
}

/// Отладочное улучшение по клавише U: проверить уровни оружия, не ища золотой ящик.
#[cfg(debug_assertions)]
fn debug_upgrade(
    keys: Res<ButtonInput<KeyCode>>,
    rover: Query<(Entity, &Transform), With<crate::player::LocalPlayer>>,
    mut picked: MessageWriter<UpgradePicked>,
) {
    if keys.just_pressed(KeyCode::KeyU) {
        if let Ok((entity, rover)) = rover.single() {
            picked.write(UpgradePicked {
                position: rover.translation,
                rover: entity,
            });
        }
    }
}

/// Уровни оружия по видам в порядке [`CurrentWeapon::ALL`], от 1 до [`MAX_LEVEL`].
#[derive(Component, Debug, Clone, PartialEq)]
pub struct WeaponLevels([u8; CurrentWeapon::ALL.len()]);

impl Default for WeaponLevels {
    fn default() -> Self {
        Self([1; CurrentWeapon::ALL.len()])
    }
}

fn slot(weapon: CurrentWeapon) -> usize {
    CurrentWeapon::ALL.iter().position(|w| *w == weapon).unwrap_or(0)
}

impl WeaponLevels {
    /// Уровень вида.
    pub fn level(&self, weapon: CurrentWeapon) -> u8 {
        self.0[slot(weapon)]
    }

    /// Ставит уровень вида (отладочные сцены), в пределах 1..=[`MAX_LEVEL`].
    pub fn set(&mut self, weapon: CurrentWeapon, level: u8) {
        self.0[slot(weapon)] = level.clamp(1, MAX_LEVEL);
    }

    /// Поднимает уровень вида на один, не выше [`MAX_LEVEL`]. Возвращает новый уровень.
    fn raise(&mut self, weapon: CurrentWeapon) -> u8 {
        let level = &mut self.0[slot(weapon)];
        *level = (*level + 1).min(MAX_LEVEL);
        *level
    }
}

/// Луноход подобрал золотой ящик.
#[derive(Message, Debug, Clone, Copy)]
pub struct UpgradePicked {
    pub position: Vec3,
    /// Кто подобрал.
    pub rover: Entity,
}

/// Чем кончился подбор золотого ящика.
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub enum WeaponUpgraded {
    /// Вид поднялся до уровня `level`.
    Level { weapon: CurrentWeapon, level: u8, position: Vec3, rover: Entity },
    /// Всё имеющееся оружие на максимуме: боезапас пополнен до предела.
    Refill { position: Vec3, rover: Entity },
}

/// Что улучшить золотым ящиком.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upgrade {
    Level(CurrentWeapon),
    Refill,
}

/// Выбранное оружие, если оно не на максимуме. Иначе — имеющееся оружие самого низкого уровня,
/// при равенстве первое по порядку клавиш. Если всё имеющееся на максимуме — пополнение.
pub fn pick_upgrade(levels: &WeaponLevels, inventory: &Inventory, current: CurrentWeapon) -> Upgrade {
    if inventory.owns(current) && levels.level(current) < MAX_LEVEL {
        return Upgrade::Level(current);
    }
    CurrentWeapon::ALL
        .into_iter()
        .filter(|w| inventory.owns(*w) && levels.level(*w) < MAX_LEVEL)
        .min_by_key(|w| levels.level(*w))
        .map_or(Upgrade::Refill, Upgrade::Level)
}

/// Применяет улучшение: поднимает уровень или пополняет боезапас всего имеющегося оружия.
pub fn apply_upgrade(levels: &mut WeaponLevels, inventory: &mut Inventory, upgrade: Upgrade) -> Option<u8> {
    match upgrade {
        Upgrade::Level(weapon) => Some(levels.raise(weapon)),
        Upgrade::Refill => {
            for weapon in CurrentWeapon::ALL {
                if inventory.owns(weapon) {
                    inventory.add(weapon, spec(weapon).limit);
                }
            }
            None
        }
    }
}

fn reset_levels(mut rebuilt: MessageReader<WorldRebuilt>, mut levels: Query<&mut WeaponLevels>) {
    if rebuilt.read().last().is_some() {
        for mut levels in &mut levels {
            *levels = WeaponLevels::default();
        }
    }
}

/// Золотой ящик улучшает оружие того, кто его подобрал.
fn apply_picked(
    mut picked: MessageReader<UpgradePicked>,
    mut rovers: Query<(&mut WeaponLevels, &mut Inventory, &CurrentWeapon)>,
    mut upgraded: MessageWriter<WeaponUpgraded>,
) {
    for p in picked.read() {
        let Ok((mut levels, mut inventory, current)) = rovers.get_mut(p.rover) else {
            continue;
        };
        let upgrade = pick_upgrade(&levels, &inventory, *current);
        let result = match (upgrade, apply_upgrade(&mut levels, &mut inventory, upgrade)) {
            (Upgrade::Level(weapon), Some(level)) => WeaponUpgraded::Level {
                weapon,
                level,
                position: p.position,
                rover: p.rover,
            },
            _ => WeaponUpgraded::Refill { position: p.position, rover: p.rover },
        };
        info!("Золотой ящик: {result:?}");
        upgraded.write(result);
    }
}

/// Надпись улучшения: название нового уровня.
pub fn title(weapon: CurrentWeapon, level: u8) -> &'static str {
    use CurrentWeapon::*;
    match (weapon, level) {
        (MachineGun, 2) => "TWIN GUNS!",
        (MachineGun, _) => "HEAVY ROUNDS!",
        (Mortar, 2) => "HEAVY SHELLS!",
        (Mortar, _) => "RAPID MORTAR!",
        (Rockets, 2) => "TWIN ROCKETS!",
        (Rockets, _) => "THERMOBARIC ROCKETS!",
        (HomingRockets, 2) => "BIG SALVO!",
        (HomingRockets, _) => "HEAVY WARHEADS!",
        (Laser, 2) => "LONG BEAM!",
        (Laser, _) => "WIDE BEAM!",
        (Airstrike, 2) => "CARPET BOMBING!",
        (Airstrike, _) => "TWIN BOMBERS!",
    }
}

/// Пулемёт уровня.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MachineGunLevel {
    /// Стволов на башне: выстрелы чередуют стволы.
    pub barrels: u8,
    /// Выстрелов в секунду из всех стволов.
    pub rate: f32,
    pub damage: f32,
    /// Тяжёлые пули выбивают щербины в рельефе.
    pub heavy: bool,
}

pub fn machine_gun(level: u8) -> MachineGunLevel {
    match level {
        1 => MachineGunLevel { barrels: 1, rate: MG_RATE, damage: MG_DAMAGE, heavy: false },
        2 => MachineGunLevel { barrels: 2, rate: MG_RATE * 2.0, damage: MG_DAMAGE, heavy: false },
        _ => MachineGunLevel { barrels: 2, rate: MG_RATE * 2.0, damage: MG_DAMAGE * 1.5, heavy: true },
    }
}

/// Мортира уровня.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MortarLevel {
    pub radius: f32,
    pub power: f32,
    /// Суббоеприпасов кассеты вокруг основного взрыва.
    pub cluster: u8,
    /// Перезарядка, с: на третьем уровне мортира стреляет втрое чаще.
    pub reload: f32,
}

/// Суббоеприпас кассеты: радиус, мощность и разброс от точки взрыва, м.
pub const CLUSTER_RADIUS: f32 = 4.0;
pub const CLUSTER_POWER: f32 = 0.7;
pub const CLUSTER_SPREAD: (f32, f32) = (3.0, 6.0);

pub fn mortar(level: u8) -> MortarLevel {
    match level {
        1 => MortarLevel {
            radius: crate::mortar::EXPLOSION_RADIUS,
            power: crate::mortar::EXPLOSION_POWER,
            cluster: 0,
            reload: crate::mortar::RELOAD_TIME,
        },
        // Второй — тяжёлый снаряд: больше урон и разрушение. Третий — тот же снаряд втрое чаще.
        2 => MortarLevel { radius: 8.5, power: 1.8, cluster: 0, reload: crate::mortar::RELOAD_TIME },
        _ => MortarLevel { radius: 8.5, power: 1.8, cluster: 0, reload: 0.35 },
    }
}

/// Обычные ракеты уровня.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RocketsLevel {
    /// Ракет за выстрел, рядом друг с другом.
    pub per_shot: u8,
    pub warhead: Warhead,
}

/// Огонь термобарической ракеты: сколько горит, урон в секунду и доля радиуса взрыва.
pub const FIRE_SECONDS: f32 = 5.0;
pub const FIRE_DAMAGE: f32 = 20.0;
pub const FIRE_REACH: f32 = 0.7;

pub fn rockets(level: u8) -> RocketsLevel {
    match level {
        1 => RocketsLevel { per_shot: 1, warhead: Warhead::ROCKET },
        2 => RocketsLevel { per_shot: 2, warhead: Warhead::ROCKET },
        // Третий — те же две ракеты, но термобарические: шире взрыв и огонь на месте.
        _ => RocketsLevel { per_shot: 2, warhead: Warhead::THERMOBARIC },
    }
}

/// Самонаводящиеся ракеты уровня.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HomingLevel {
    pub salvo: usize,
    pub warhead: Warhead,
}

/// Залп самонаводящихся ракет со второго уровня.
pub const BIG_SALVO: usize = 9;

pub fn homing(level: u8) -> HomingLevel {
    match level {
        1 => HomingLevel { salvo: SALVO, warhead: Warhead::HOMING },
        2 => HomingLevel { salvo: BIG_SALVO, warhead: Warhead::HOMING },
        // Третий — тот же большой залп с тяжёлыми боеголовками.
        _ => HomingLevel { salvo: BIG_SALVO, warhead: Warhead::HEAVY_HOMING },
    }
}

/// Лазер уровня.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LaserLevel {
    /// Длина луча, м.
    pub length: f32,
    /// Половина ширины траншеи, м.
    pub trench_half_width: f32,
    /// Взрыв на конце луча: радиус и мощность.
    pub end_blast: Option<(f32, f32)>,
}

pub fn laser(level: u8) -> LaserLevel {
    match level {
        1 => LaserLevel { length: BEAM_LENGTH, trench_half_width: TRENCH_HALF_WIDTH, end_blast: None },
        2 => LaserLevel { length: 60.0, trench_half_width: 2.0, end_blast: None },
        // Третий — тот же длинный луч втрое шире первого: широкая полоса урона и траншея.
        _ => LaserLevel { length: 60.0, trench_half_width: 3.6, end_blast: None },
    }
}

/// Как ложатся полосы бомб авиаудара.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrikePattern {
    /// Один самолёт, одна полоса.
    Line,
    /// Два самолёта крест-накрест.
    Cross,
    /// Четыре самолёта решёткой «#»: две пары параллельных полос поперёк друг друга.
    Grid,
}

/// Авиаудар уровня.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AirstrikeLevel {
    /// Бомб у каждого самолёта.
    pub bombs: usize,
    pub pattern: StrikePattern,
}

pub fn airstrike(level: u8) -> AirstrikeLevel {
    match level {
        1 => AirstrikeLevel { bombs: crate::airstrike::BOMBS, pattern: StrikePattern::Line },
        2 => AirstrikeLevel { bombs: 8, pattern: StrikePattern::Cross },
        _ => AirstrikeLevel { bombs: 8, pattern: StrikePattern::Grid },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(weapons: &[CurrentWeapon]) -> Inventory {
        let mut inventory = Inventory::default();
        for w in weapons {
            inventory.add(*w, 1);
        }
        inventory
    }

    fn levels(pairs: &[(CurrentWeapon, u8)]) -> WeaponLevels {
        let mut levels = WeaponLevels::default();
        for (w, l) in pairs {
            levels.0[slot(*w)] = *l;
        }
        levels
    }

    #[test]
    fn selected_weapon_is_upgraded() {
        let mut levels = WeaponLevels::default();
        let mut inventory = Inventory::default();
        let upgrade = pick_upgrade(&levels, &inventory, CurrentWeapon::MachineGun);
        assert_eq!(upgrade, Upgrade::Level(CurrentWeapon::MachineGun));
        assert_eq!(apply_upgrade(&mut levels, &mut inventory, upgrade), Some(2));
        assert_eq!(levels.level(CurrentWeapon::MachineGun), 2);
    }

    #[test]
    fn maxed_selection_upgrades_the_weakest_owned_weapon() {
        use CurrentWeapon::*;
        let inventory = owned(&[Rockets]);
        let levels = levels(&[(Mortar, 3), (Rockets, 2), (MachineGun, 1)]);
        assert_eq!(pick_upgrade(&levels, &inventory, Mortar), Upgrade::Level(MachineGun));
        // Не имеющееся оружие не улучшается, даже если его уровень ниже.
        let levels = self::levels(&[(Mortar, 3), (MachineGun, 3), (Rockets, 2)]);
        assert_eq!(pick_upgrade(&levels, &inventory, Mortar), Upgrade::Level(Rockets));
    }

    #[test]
    fn everything_maxed_refills_all_ammo() {
        use CurrentWeapon::*;
        let mut inventory = owned(&[Rockets]);
        let mut levels = levels(&[(MachineGun, 3), (Mortar, 3), (Rockets, 3)]);
        let upgrade = pick_upgrade(&levels, &inventory, Rockets);
        assert_eq!(upgrade, Upgrade::Refill);
        assert_eq!(apply_upgrade(&mut levels, &mut inventory, upgrade), None);
        assert_eq!(inventory.ammo(Rockets), Some(spec(Rockets).limit));
        assert_eq!(inventory.ammo(Mortar), Some(spec(Mortar).limit));
        assert_eq!(inventory.ammo(Laser), None);
    }

    #[test]
    fn new_run_starts_at_first_level() {
        let mut app = App::new();
        app.add_message::<WorldRebuilt>().add_systems(Update, reset_levels);
        let rover = app.world_mut().spawn(levels(&[(CurrentWeapon::Mortar, 3)])).id();
        app.world_mut().write_message(WorldRebuilt { seed: 1 });
        app.update();
        assert_eq!(*app.world().get::<WeaponLevels>(rover).unwrap(), WeaponLevels::default());
    }

    #[test]
    fn every_level_is_stronger_than_the_previous_one() {
        for l in 1..MAX_LEVEL {
            let (a, b) = (mortar(l), mortar(l + 1));
            assert!(
                b.radius * b.power / b.reload >= a.radius * a.power / a.reload
                    && (b.radius > a.radius || b.cluster > a.cluster || b.reload < a.reload)
            );
            let (a, b) = (rockets(l), rockets(l + 1));
            assert!(
                b.per_shot as f32 * b.warhead.radius * b.warhead.power
                    > a.per_shot as f32 * a.warhead.radius * a.warhead.power
                    || b.warhead.radius > a.warhead.radius
            );
            let (a, b) = (homing(l), homing(l + 1));
            assert!(
                b.salvo as f32 * b.warhead.power > a.salvo as f32 * a.warhead.power,
                "самонаводящиеся {l} → {}",
                l + 1
            );
            let (a, b) = (machine_gun(l), machine_gun(l + 1));
            assert!(b.rate * b.damage > a.rate * a.damage);
        }
    }
}
