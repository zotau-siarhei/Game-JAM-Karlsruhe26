//! Самовосстановление лунохода: если его никто не ранит дольше паузы, здоровье понемногу
//! растёт само, пока не станет полным.
//!
//! Скорость и пауза — ресурс [`RegenSettings`]: его выставляет сложность забега при перестройке
//! мира (`difficulty::Difficulty::regen`).
//! Восстановление идёт сообщением `Heal`, как ремонт и аптечки, и складывается с ними. Урон
//! приходит сообщением `Damage`, поэтому и в режиме `--immortal` попадание сбивает отсчёт.

use bevy::prelude::*;

use crate::combat::{Damage, Heal, Health};
use crate::difficulty::RunDifficulty;
use crate::frame::GameSet;
use crate::rover::Rover;
use crate::run::WorldRebuilt;

/// Скорость и пауза восстановления. Значения по умолчанию — нормальная сложность.
#[derive(Resource, Debug, Clone, Copy)]
pub struct RegenSettings {
    /// Сколько секунд без урона до начала восстановления.
    pub delay: f32,
    /// Доля полного здоровья в секунду.
    pub rate: f32,
}

impl Default for RegenSettings {
    fn default() -> Self {
        Self {
            delay: 5.0,
            rate: 0.01,
        }
    }
}

/// Состояние восстановления своего лунохода: полоса здоровья пульсирует.
#[derive(Resource, Debug, Default)]
pub struct Regen {
    /// Восстановление своего лунохода идёт сейчас.
    pub active: bool,
}

/// Секунд с последнего урона лунохода: у каждого лунохода свой отсчёт.
#[derive(Component, Debug, Default)]
pub struct RegenClock(f32);

/// Плагин самовосстановления.
pub struct RegenPlugin;

impl Plugin for RegenPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<RegenSettings>()
            .init_resource::<Regen>()
            .add_systems(
                Update,
                (
                    reset_regen.in_set(GameSet::Reset),
                    // Здесь видны все `Damage` этого кадра: попадание сразу сбивает отсчёт.
                    regenerate.in_set(GameSet::Death),
                ),
            );
    }
}

/// Мир перестроен: отсчёт начинается заново, скорость и пауза — от сложности забега.
fn reset_regen(
    mut rebuilt: MessageReader<WorldRebuilt>,
    difficulty: Option<Res<RunDifficulty>>,
    mut regen: ResMut<Regen>,
    mut settings: ResMut<RegenSettings>,
    mut commands: Commands,
    added: Query<Entity, Added<Rover>>,
    mut clocks: Query<&mut RegenClock>,
) {
    for rover in &added {
        commands.entity(rover).insert(RegenClock::default());
    }
    if rebuilt.read().last().is_some() {
        *regen = Regen::default();
        for mut clock in &mut clocks {
            clock.0 = 0.0;
        }
        *settings = difficulty.map_or_else(RegenSettings::default, |d| d.0.regen());
    }
}

/// Сколько здоровья добавить за шаг `dt`: ноль, если урон был недавно, луноход погиб или здоров.
fn regen_amount(settings: &RegenSettings, since_hit: f32, health: &Health, dt: f32) -> f32 {
    if since_hit < settings.delay || health.is_dead() || health.current >= health.max {
        return 0.0;
    }
    (settings.rate * health.max * dt).min(health.max - health.current)
}

/// Урон лунохода обнуляет отсчёт; после паузы здоровье растёт сообщением `Heal`.
fn regenerate(
    time: Res<Time>,
    settings: Res<RegenSettings>,
    mut regen: ResMut<Regen>,
    mut damages: MessageReader<Damage>,
    mut rovers: Query<(Entity, &Health, &mut RegenClock, Has<crate::player::LocalPlayer>), With<Rover>>,
    mut heals: MessageWriter<Heal>,
) {
    let hits: Vec<Entity> = damages.read().filter(|damage| damage.amount > 0.0).map(|damage| damage.target).collect();
    let dt = time.delta_secs();
    let mut local_active = false;
    for (rover, health, mut clock, local) in &mut rovers {
        clock.0 = if hits.contains(&rover) { 0.0 } else { clock.0 + dt };
        let amount = regen_amount(&settings, clock.0, health, dt);
        if amount > 0.0 {
            local_active |= local;
            heals.write(Heal {
                target: rover,
                amount,
            });
        }
    }
    if regen.active != local_active {
        regen.active = local_active;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wounded() -> Health {
        Health {
            current: 500.0,
            max: 1500.0,
        }
    }

    #[test]
    fn здоровье_растёт_после_паузы() {
        let settings = RegenSettings::default();
        let amount = regen_amount(&settings, settings.delay + 0.1, &wounded(), 1.0);
        assert!((amount - 15.0).abs() < 1e-3);
    }

    #[test]
    fn сразу_после_урона_не_растёт() {
        let settings = RegenSettings::default();
        assert_eq!(regen_amount(&settings, 2.0, &wounded(), 1.0), 0.0);
    }

    #[test]
    fn не_выше_максимума() {
        let settings = RegenSettings::default();
        let almost = Health {
            current: 1495.0,
            max: 1500.0,
        };
        assert!((regen_amount(&settings, 10.0, &almost, 1.0) - 5.0).abs() < 1e-3);
        let full = Health {
            current: 1500.0,
            max: 1500.0,
        };
        assert_eq!(regen_amount(&settings, 10.0, &full, 1.0), 0.0);
    }

    #[test]
    fn погибший_не_восстанавливается() {
        let settings = RegenSettings::default();
        let dead = Health {
            current: 0.0,
            max: 1500.0,
        };
        assert_eq!(regen_amount(&settings, 10.0, &dead, 1.0), 0.0);
    }

    #[test]
    fn на_тяжёлой_самовосстановления_нет() {
        let hard = crate::difficulty::Difficulty::Hard.regen();
        assert_eq!(regen_amount(&hard, 6.0, &wounded(), 1.0), 0.0);
        // На тяжёлой самовосстановления нет вовсе.
        assert_eq!(regen_amount(&hard, 30.0, &wounded(), 1.0), 0.0);
    }

    #[test]
    fn скорость_задаётся_настройкой() {
        let double = RegenSettings {
            rate: 0.02,
            ..RegenSettings::default()
        };
        let base = regen_amount(&RegenSettings::default(), 10.0, &wounded(), 1.0);
        assert!((regen_amount(&double, 10.0, &wounded(), 1.0) - 2.0 * base).abs() < 1e-3);
    }
}
