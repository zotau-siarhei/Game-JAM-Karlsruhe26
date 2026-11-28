//! Луноход игрока: танковое управление, посадка на рельеф и наклон по склону.

use bevy::prelude::*;

use crate::frame::GameSet;
use crate::player::{InputWrite, LocalPlayer, Player, PlayerCount, PlayerInput};
use crate::run::WorldRebuilt;
use crate::waves::balance;
use crate::terrain::Terrain;

/// Высота центра лунохода над поверхностью, м: от неё отсчитываются башня, дуло и облик.
pub const RIDE_HEIGHT: f32 = 0.48;

/// Во сколько раз луноход больше своей модели: масштаб корня, облик и башня растут вместе с ним.
pub const ROVER_SCALE: f32 = 2.0;

/// Максимальная скорость вперёд, м/с.
pub const MAX_FORWARD_SPEED: f32 = 14.0;

/// Максимальная скорость назад, м/с.
const MAX_REVERSE_SPEED: f32 = 7.0;

/// Скорость поворота корпуса, рад/с.
const TURN_SPEED: f32 = 2.8;

/// Время разгона до максимальной скорости и торможения до нуля, с.
const ACCEL_TIME: f32 = 0.3;

/// Предельный наклон корпуса от вертикали, рад: луноход не переворачивается.
const MAX_TILT: f32 = 35.0 * std::f32::consts::PI / 180.0;

/// Скорость, с которой наклон догоняет склон, 1/с.
const TILT_SMOOTHING: f32 = 10.0;

/// Точки касания гусениц в системе корпуса (x вбок, z назад), м: по ним считается наклон.
const WHEEL_POINTS: [Vec2; 4] = [
    Vec2::new(-0.6, -0.9),
    Vec2::new(0.6, -0.9),
    Vec2::new(-0.6, 0.9),
    Vec2::new(0.6, 0.9),
];

/// Луноход игрока. Чей он — [`Player`]; свой луноход устройства — [`LocalPlayer`].
#[derive(Component, Default)]
pub struct Rover;

/// Место лунохода игрока на старте относительно начала координат (x, z), м: первый — в начале,
/// остальные — по бокам и позади.
pub fn start_offset(player: Player) -> Vec2 {
    match player.0 {
        0 => Vec2::ZERO,
        1 => Vec2::new(-7.0, 6.0),
        2 => Vec2::new(7.0, 6.0),
        _ => Vec2::new(0.0, 12.0),
    }
}

/// Состояние движения лунохода.
#[derive(Component, Default, Debug)]
pub struct RoverMotion {
    /// Скорость вдоль корпуса, м/с: больше нуля — вперёд, меньше — назад.
    pub speed: f32,
    /// Курс: поворот вокруг вертикали, рад. Ноль — нос смотрит на -Z (север).
    pub heading: f32,
    /// Сглаженная ось «вверх» корпуса.
    pub up: Vec3,
}

/// Множитель скорости лунохода: меньше единицы — луноход едет медленнее, например при ремонте.
#[derive(Component, Debug, Clone, Copy)]
pub struct SpeedFactor(pub f32);

/// Замедление от удара перехватчика: пока `left > 0`, потолок скорости режется до
/// [`balance::IMPACT_FACTOR`]. Отдельно от [`SpeedFactor`]: его снимает конец ремонта.
#[derive(Component, Default, Debug, Clone, Copy)]
pub struct Impact {
    /// Сколько ещё действует ограничение, с.
    pub left: f32,
}

impl Impact {
    /// Удар: ограничение продлевается, но копится не дольше [`balance::IMPACT_MAX`].
    pub fn hit(&mut self) {
        self.left = (self.left + balance::IMPACT_TIME).min(balance::IMPACT_MAX);
    }

    /// Множитель потолка скорости от удара.
    pub fn factor(&self) -> f32 {
        if self.left > 0.0 { balance::IMPACT_FACTOR } else { 1.0 }
    }
}

/// Множитель потолка скорости: ремонт и удар складываются.
fn speed_cap(repair: Option<&SpeedFactor>, impact: Option<&Impact>) -> f32 {
    repair.map_or(1.0, |factor| factor.0) * impact.map_or(1.0, Impact::factor)
}

/// Плагин лунохода.
pub struct RoverPlugin;

impl Plugin for RoverPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Startup, spawn_rover)
            // Вне забега луноходом не управляют: в меню он спрятан и стоит на старте.
            .add_systems(
                Update,
                (reset_impact.in_set(GameSet::Reset), drive_rover.after(InputWrite).in_set(GameSet::Input)),
            );
    }
}

/// Ставит луноходы всех игроков на поверхность у начала координат. Облик добавляет `rover_look`.
/// У первого — [`LocalPlayer`], остальными в этом изменении управляет бот (`--players=N`).
fn spawn_rover(mut commands: Commands, terrain: Res<Terrain>, count: Res<PlayerCount>) {
    for index in 0..count.0 {
        let player = Player(index);
        let rover = spawn_player_rover(&mut commands, &terrain, player);
        if index == 0 {
            commands.entity(rover).insert(LocalPlayer);
        } else {
            commands.entity(rover).insert(crate::coop::Bot::default());
        }
    }
}

/// Луноход игрока `player` на его месте у старта, без `LocalPlayer` и бота: их ставит вызывающий.
/// Сетевое лобби (`net::lobby`) ставит так луноходы пришедших игроков.
pub fn spawn_player_rover(commands: &mut Commands, terrain: &Terrain, player: Player) -> Entity {
    {
        let at = start_offset(player);
        let up = terrain.normal_at(at.x, at.y);
        let y = terrain.height_at(at.x, at.y) + RIDE_HEIGHT * ROVER_SCALE;
        let rover = commands.spawn((
            Rover,
            player,
            crate::netplay::Replicated::with(crate::netplay::ReplicaKind::Rover, u64::from(player.0)),
            PlayerInput::default(),
            (
                crate::weapons::CurrentWeapon::default(),
                crate::arsenal::Inventory::default(),
                crate::arsenal::LastInventory::default(),
                crate::arsenal::ScrollCooldown::default(),
                crate::upgrades::WeaponLevels::default(),
                crate::aim::AimPoint::default(),
                crate::airstrike::Targeting::default(),
            ),
            RoverMotion {
                up,
                ..default()
            },
            Impact::default(),
            Transform::from_xyz(at.x, y, at.y)
                .with_rotation(Quat::from_rotation_arc(Vec3::Y, up))
                .with_scale(Vec3::splat(ROVER_SCALE)),
            Visibility::default(),
        ));
        rover.id()
    }
}

/// Новый мир: замедление от удара прошлого забега снято.
fn reset_impact(mut rebuilt: MessageReader<WorldRebuilt>, mut rover: Query<&mut Impact, With<Rover>>) {
    if rebuilt.read().count() == 0 {
        return;
    }
    for mut impact in &mut rover {
        impact.left = 0.0;
    }
}

/// Угол между курсом и целью, при котором стик крутит корпус в полную силу, рад.
const STEER_FULL_ANGLE: f32 = 0.5;

/// Газ и поворот к направлению стика на плоскости (x, z): корпус поворачивает к цели, газ —
/// наклон, умноженный на косинус угла до цели; цель сбоку или сзади — разворот на месте.
pub fn steer_towards(heading: f32, target: Vec2) -> (f32, f32) {
    let tilt = target.length().min(1.0);
    if tilt == 0.0 {
        return (0.0, 0.0);
    }
    // Курс 0 — нос на −Z, рост курса — поворот против часовой стрелки (вид сверху).
    let wanted = (-target.x).atan2(-target.y);
    let diff = (wanted - heading + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
    let turn = (diff / STEER_FULL_ANGLE).clamp(-1.0, 1.0);
    let throttle = tilt * diff.cos().max(0.0);
    (throttle, turn)
}

/// Езда каждого лунохода по его вводу: танковое управление с клавиатуры, езда по направлению
/// стика, посадка на рельеф и наклон по склону. Подбитый луноход не едет, но садится на рельеф.
pub fn drive_rover(
    time: Res<Time>,
    terrain: Res<Terrain>,
    mut rovers: Query<
        (
            &mut Transform,
            &mut RoverMotion,
            &PlayerInput,
            Option<&SpeedFactor>,
            Option<&mut Impact>,
            Has<crate::coop::Downed>,
        ),
        (With<Rover>, Without<crate::netplay::NetDriven>),
    >,
) {
    let dt = time.delta_secs();
    for (mut transform, mut motion, input, speed_factor, mut impact, downed) in &mut rovers {
        let cap = speed_cap(speed_factor, impact.as_deref());
        if let Some(impact) = impact.as_mut() {
            impact.left = (impact.left - dt).max(0.0);
        }
        let (throttle, turn) = if downed {
            (0.0, 0.0)
        } else {
            let (pad_throttle, pad_turn) = steer_towards(motion.heading, input.drive);
            ((input.throttle + pad_throttle).clamp(-1.0, 1.0), (input.turn + pad_turn).clamp(-1.0, 1.0))
        };
        drive_one(&terrain, dt, cap, throttle, turn, &mut transform, &mut motion);
    }
}

/// Шаг езды одного лунохода с газом `throttle` и поворотом `turn` при потолке скорости `cap`.
fn drive_one(
    terrain: &Terrain,
    dt: f32,
    cap: f32,
    throttle: f32,
    turn: f32,
    transform: &mut Transform,
    motion: &mut RoverMotion,
) {
    // Танковый поворот: A всегда крутит корпус против часовой стрелки, даже на заднем ходу.
    motion.heading += turn * TURN_SPEED * dt;

    // Клавиши дают газ ±1, стик — долю: скорость по наклону.
    let target_speed = if throttle > 0.0 {
        MAX_FORWARD_SPEED * throttle
    } else if throttle < 0.0 {
        MAX_REVERSE_SPEED * throttle
    } else {
        0.0
    } * cap;
    let accel = MAX_FORWARD_SPEED / ACCEL_TIME * dt;
    motion.speed += (target_speed - motion.speed).clamp(-accel, accel);

    let yaw = Quat::from_rotation_y(motion.heading);
    let forward = yaw * Vec3::NEG_Z;
    let mut pos = transform.translation + forward * motion.speed * dt;

    // Наклон: средняя нормаль под колёсами, ограниченная по углу и сглаженная по времени.
    let mut normal = WHEEL_POINTS
        .iter()
        .map(|p| {
            let w = pos + yaw * Vec3::new(p.x, 0.0, p.y) * ROVER_SCALE;
            terrain.normal_at(w.x, w.z)
        })
        .sum::<Vec3>()
        .normalize();
    let tilt = normal.angle_between(Vec3::Y);
    if tilt > MAX_TILT {
        normal = Vec3::Y.slerp(normal, MAX_TILT / tilt);
    }
    let blend = 1.0 - (-TILT_SMOOTHING * dt).exp();
    motion.up = motion.up.lerp(normal, blend).normalize_or(Vec3::Y);

    pos.y = terrain.height_at(pos.x, pos.z) + RIDE_HEIGHT * ROVER_SCALE;
    transform.translation = pos;
    transform.rotation = Quat::from_rotation_arc(Vec3::Y, motion.up) * yaw;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn стик_ведёт_к_направлению_на_экране() {
        // Нос на −Z, стик туда же — полный газ без поворота.
        let (throttle, turn) = steer_towards(0.0, Vec2::new(0.0, -1.0));
        assert!((throttle - 1.0).abs() < 1e-5 && turn.abs() < 1e-5);
        // Стик на +X: поворот по часовой (курс убывает), газа почти нет — цель сбоку.
        let (throttle, turn) = steer_towards(0.0, Vec2::new(1.0, 0.0));
        assert!(turn < -0.99 && throttle < 1e-4, "{throttle} {turn}");
        // Цель сзади — разворот на месте.
        let (throttle, turn) = steer_towards(0.0, Vec2::new(0.1, 1.0));
        assert_eq!(throttle, 0.0);
        assert!(turn.abs() > 0.99);
        // Курс к +X после поворота: (−sin, −cos) при курсе −π/2 даёт +X.
        let (throttle, _) = steer_towards(-std::f32::consts::FRAC_PI_2, Vec2::new(0.5, 0.0));
        assert!((throttle - 0.5).abs() < 1e-4);
    }

    #[test]
    fn удар_режет_потолок_до_0_55() {
        let mut impact = Impact::default();
        assert_eq!(speed_cap(None, Some(&impact)), 1.0);
        impact.hit();
        assert!((speed_cap(None, Some(&impact)) - 0.55).abs() < 1e-6);
    }

    #[test]
    fn повторные_удары_продлевают_но_не_опускают_ниже_и_не_дольше_3_с() {
        let mut impact = Impact::default();
        for _ in 0..5 {
            impact.hit();
        }
        assert!((impact.left - balance::IMPACT_MAX).abs() < 1e-6);
        assert!((impact.factor() - balance::IMPACT_FACTOR).abs() < 1e-6);
    }

    #[test]
    fn ремонт_и_удар_складываются_конец_ремонта_не_снимает_удар() {
        let mut impact = Impact::default();
        impact.hit();
        let repair = SpeedFactor(0.5);
        assert!((speed_cap(Some(&repair), Some(&impact)) - 0.5 * 0.55).abs() < 1e-6);
        // Ремонт кончился — компонент снят, удар ещё действует.
        assert!((speed_cap(None, Some(&impact)) - 0.55).abs() < 1e-6);
    }
}
