//! Счёт каждого игрока забега: урон врагам, убийства по типам, полученный урон, лечение и время в
//! строю. Экран конца забега сравнивает по нему игроков (`run::draw_game_over`).
//!
//! Урон, лечение и гибель считает тот, кто их применяет: [`crate::combat::apply_damage`] и
//! [`crate::combat::apply_heal`] знают здоровье до и после, поэтому в счёт идёт то, что цель
//! действительно потеряла или вернула. Автор попадания — поле `by` у `Damage`, `Explosion`, `Died` и
//! снарядов игрока. Убийство — тому, чьё попадание добило (`Died::by`).
//!
//! В сетевой игре счёт ведёт только хост (урон и гибель идут у него): клиенту счёт приходит в
//! контрольной точке и в `RunOver`, новый хост после смены продолжает с последней точки.

use bevy::prelude::*;
use serde::{Deserialize, Serialize};

use crate::combat::{Died, Health};
use crate::frame::GameSet;
use crate::player::{MAX_PLAYERS, Player};
use crate::rover::Rover;

/// Типы врагов в счёте, по порядку строк таблицы.
pub const KILL_KINDS: usize = 7;

/// Подпись типа врага в таблице.
pub const KILL_NAMES: [&str; KILL_KINDS] = [
    "RAMMER",
    "MORTAR",
    "HEAVY",
    "LASER",
    "INTERCEPTOR",
    "DRONE",
    "BOSS",
];

/// Счёт одного игрока.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct PlayerLine {
    /// Игрок был в этом забеге: его столбец есть в таблице, даже если он ушёл.
    pub present: bool,
    /// Урон врагам, сколько они действительно потеряли.
    pub dealt: f32,
    /// Урон, который потерял луноход игрока (после множителя сложности).
    pub taken: f32,
    /// Здоровье, которое луноход вернул: аптечки, ремонт, восстановление.
    pub healed: f32,
    /// Убитые враги по типам, порядок — [`KILL_NAMES`].
    pub kills: [u16; KILL_KINDS],
    /// Сколько секунд забега луноход был в строю (не подбит), с.
    pub alive: f32,
}

impl PlayerLine {
    /// Всего убитых.
    pub fn total_kills(&self) -> u32 {
        self.kills.iter().map(|&k| u32::from(k)).sum()
    }
}

/// Счёт всех игроков забега: индекс — номер игрока (`Player.0`).
#[derive(Resource, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
pub struct PlayerStats(pub [PlayerLine; MAX_PLAYERS as usize]);

impl PlayerStats {
    fn line(&mut self, player: Player) -> Option<&mut PlayerLine> {
        self.0.get_mut(player.0 as usize)
    }

    /// Игроки забега по номерам.
    pub fn present(&self) -> impl Iterator<Item = (u8, &PlayerLine)> {
        self.0
            .iter()
            .enumerate()
            .filter(|(_, line)| line.present)
            .map(|(i, line)| (i as u8, line))
    }

    /// Урон `amount`, который враг действительно потерял от попадания игрока `by`.
    pub fn dealt(&mut self, by: Player, amount: f32) {
        if let Some(line) = self.line(by) {
            line.dealt += amount;
        }
    }

    /// Урон, который потерял луноход игрока.
    pub fn taken(&mut self, player: Player, amount: f32) {
        if let Some(line) = self.line(player) {
            line.taken += amount;
        }
    }

    /// Здоровье, которое вернул луноход игрока.
    pub fn healed(&mut self, player: Player, amount: f32) {
        if let Some(line) = self.line(player) {
            line.healed += amount;
        }
    }
}

/// Счёт в пакетах сети (`net::protocol::play::Stats`) и обратно. Поля те же: протокол подключает и
/// служба комнат, поэтому типов игры в нём нет.
#[cfg(not(target_arch = "wasm32"))]
impl PlayerStats {
    pub fn to_wire(self) -> crate::net::protocol::play::Stats {
        self.0.map(|l| crate::net::protocol::play::StatsLine {
            present: l.present,
            dealt: l.dealt,
            taken: l.taken,
            healed: l.healed,
            kills: l.kills,
            alive: l.alive,
        })
    }

    /// Число из сети — неотрицательное и конечное: таблица выделяет лучшее, а новый хост после смены
    /// продолжает счёт с него.
    pub fn from_wire(wire: &crate::net::protocol::play::Stats) -> Self {
        let clean = |v: f32| if v.is_finite() { v.max(0.0) } else { 0.0 };
        Self(wire.map(|l| PlayerLine {
            present: l.present,
            dealt: clean(l.dealt),
            taken: clean(l.taken),
            healed: clean(l.healed),
            kills: l.kills,
            alive: clean(l.alive),
        }))
    }
}

/// Имена игроков сетевого забега по номерам: ставит начало забега из лобби. Пусто — «P1»…«P4».
#[derive(Resource, Debug, Clone, Default)]
pub struct PlayerNames(pub [Option<String>; MAX_PLAYERS as usize]);

impl PlayerNames {
    /// Имя игрока для таблицы.
    pub fn of(&self, player: u8) -> String {
        self.0
            .get(player as usize)
            .and_then(|name| name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| format!("P{}", player + 1))
    }
}

/// Строка счёта по типу погибшего: [`KILL_NAMES`]. Не враг из счёта — `None`.
pub fn kill_kind(kind: crate::netplay::ReplicaKind, gadfly: bool) -> Option<usize> {
    use crate::netplay::ReplicaKind as R;
    Some(match kind {
        R::RamShooter => 0,
        R::Mortar => 1,
        R::HeavyTank => 2,
        R::LaserTank => 3,
        R::Interceptor if gadfly => 5,
        R::Interceptor => 4,
        R::Gadfly => 5,
        R::Boss => 6,
        _ => return None,
    })
}

/// Плагин счёта игроков.
pub struct PlayerStatsPlugin;

impl Plugin for PlayerStatsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<PlayerStats>()
            .init_resource::<PlayerNames>()
            .add_systems(Update, reset.in_set(GameSet::Reset))
            .add_systems(Update, count_alive.in_set(GameSet::Simulation))
            .add_systems(Update, count_kills.in_set(GameSet::Death));
    }
}

/// Новый мир — счёт с нуля.
fn reset(mut rebuilt: MessageReader<crate::run::WorldRebuilt>, mut stats: ResMut<PlayerStats>) {
    if rebuilt.read().last().is_some() {
        *stats = PlayerStats::default();
    }
}

/// Отмечает игроков забега и копит их время в строю.
fn count_alive(
    time: Res<Time>,
    mut stats: ResMut<PlayerStats>,
    rovers: Query<(&Player, &Health), With<Rover>>,
) {
    let dt = time.delta_secs();
    for (player, health) in &rovers {
        let Some(line) = stats.line(*player) else {
            continue;
        };
        line.present = true;
        if !health.is_dead() {
            line.alive += dt;
        }
    }
}

/// Убийство врага — игроку, чьё попадание добило.
fn count_kills(
    mut died: MessageReader<Died>,
    mut stats: ResMut<PlayerStats>,
    enemies: Query<
        (&crate::netplay::Replicated, Has<crate::interceptor::Gadfly>),
        With<crate::enemy::Enemy>,
    >,
) {
    for death in died.read() {
        let Some(by) = death.by else { continue };
        let Ok((replicated, gadfly)) = enemies.get(death.entity) else {
            continue;
        };
        let Some(kind) = kill_kind(replicated.kind, gadfly) else {
            continue;
        };
        if let Some(line) = stats.line(by) {
            line.kills[kind] = line.kills[kind].saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combat::{Damage, Heal, Team, apply_damage, apply_heal, explosion_damage};
    use crate::enemy::Enemy;
    use crate::explosion::Explosion;
    use crate::netplay::{ReplicaKind, Replicated};

    fn app() -> App {
        let mut app = App::new();
        app.add_message::<Damage>()
            .add_message::<Died>()
            .add_message::<Heal>()
            .add_message::<Explosion>()
            .init_resource::<PlayerStats>()
            .add_systems(
                Update,
                (explosion_damage, apply_heal, apply_damage, count_kills).chain(),
            );
        app
    }

    fn enemy(app: &mut App, kind: ReplicaKind, health: f32) -> Entity {
        app.world_mut()
            .spawn((
                Enemy,
                Team::Enemy,
                Replicated::new(kind),
                Health::new(health),
                GlobalTransform::default(),
            ))
            .id()
    }

    fn hit(app: &mut App, target: Entity, amount: f32, team: Team, by: Option<Player>) {
        app.world_mut().write_message(Damage {
            target,
            amount,
            source_team: team,
            by,
        });
        app.update();
    }

    fn line(app: &App, player: u8) -> PlayerLine {
        app.world().resource::<PlayerStats>().0[player as usize]
    }

    #[test]
    fn удар_сверх_остатка_считается_по_остатку() {
        let mut app = app();
        let tank = enemy(&mut app, ReplicaKind::HeavyTank, 50.0);
        hit(&mut app, tank, 40.0, Team::Player, Some(Player(0)));
        hit(&mut app, tank, 40.0, Team::Player, Some(Player(0)));
        let me = line(&app, 0);
        assert_eq!(me.dealt, 50.0);
        assert_eq!(me.kills[2], 1);
        assert_eq!(me.total_kills(), 1);
    }

    #[test]
    fn добил_напарник_убийство_у_него_урон_у_обоих() {
        let mut app = app();
        let rammer = enemy(&mut app, ReplicaKind::RamShooter, 100.0);
        hit(&mut app, rammer, 90.0, Team::Player, Some(Player(0)));
        hit(&mut app, rammer, 30.0, Team::Player, Some(Player(1)));
        assert_eq!(line(&app, 0).dealt, 90.0);
        assert_eq!(line(&app, 0).total_kills(), 0);
        assert_eq!(line(&app, 1).dealt, 10.0);
        assert_eq!(line(&app, 1).kills[0], 1);
    }

    #[test]
    fn врага_добила_лава_убийство_ничьё() {
        let mut app = app();
        let mortar = enemy(&mut app, ReplicaKind::Mortar, 100.0);
        hit(&mut app, mortar, 70.0, Team::Player, Some(Player(0)));
        hit(&mut app, mortar, 70.0, Team::Neutral, None);
        let stats = *app.world().resource::<PlayerStats>();
        assert_eq!(stats.0[0].dealt, 70.0);
        assert!(stats.0.iter().all(|line| line.total_kills() == 0));
    }

    #[test]
    fn урон_по_дому_не_в_счёте() {
        let mut app = app();
        let house = app
            .world_mut()
            .spawn((
                Team::Neutral,
                Health::new(100.0),
                GlobalTransform::default(),
            ))
            .id();
        hit(&mut app, house, 60.0, Team::Player, Some(Player(0)));
        assert_eq!(line(&app, 0).dealt, 0.0);
    }

    #[test]
    fn аптечки_полученный_урон_больше_запаса() {
        let mut app = app();
        let rover = app
            .world_mut()
            .spawn((
                Rover,
                Player(1),
                Team::Player,
                Health::new(100.0),
                GlobalTransform::default(),
            ))
            .id();
        hit(&mut app, rover, 80.0, Team::Enemy, None);
        app.world_mut().write_message(Heal {
            target: rover,
            amount: 50.0,
        });
        app.update();
        hit(&mut app, rover, 60.0, Team::Enemy, None);
        let line = line(&app, 1);
        assert_eq!(line.taken, 140.0);
        assert_eq!(line.healed, 50.0);
        // Аптечка сверх запаса не считается.
        app.world_mut().write_message(Heal {
            target: rover,
            amount: 500.0,
        });
        app.update();
        assert_eq!(self::line(&app, 1).healed, 140.0);
    }

    #[test]
    fn взрыв_с_автором_даёт_урон_и_убийство_автору() {
        let mut app = app();
        let drone = enemy(&mut app, ReplicaKind::Interceptor, 10.0);
        app.world_mut()
            .entity_mut(drone)
            .insert(crate::interceptor::Gadfly::Circle(0.0));
        let boss = enemy(&mut app, ReplicaKind::Boss, 1.0);
        app.world_mut().write_message(Explosion {
            position: Vec3::ZERO,
            radius: 5.0,
            power: 1.0,
            source_team: Team::Player,
            by: Some(Player(2)),
        });
        app.update();
        let line = line(&app, 2);
        assert_eq!(line.kills[5], 1, "дрон");
        assert_eq!(line.kills[6], 1, "босс");
        assert!(line.dealt > 10.0);
        let _ = boss;
    }

    #[test]
    fn новый_мир_обнуляет_счёт() {
        let mut app = App::new();
        app.add_message::<crate::run::WorldRebuilt>()
            .init_resource::<PlayerStats>()
            .add_systems(Update, reset);
        app.world_mut().resource_mut::<PlayerStats>().0[0].dealt = 10.0;
        app.world_mut()
            .write_message(crate::run::WorldRebuilt { seed: 1 });
        app.update();
        assert_eq!(
            *app.world().resource::<PlayerStats>(),
            PlayerStats::default()
        );
    }
}
