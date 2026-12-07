//! Пули: летят по прямой, упираются в рельеф и ранят чужую команду.
//!
//! Чтобы выстрелить, отправь сообщение [`FireBullet`]:
//!
//! ```ignore
//! bullets.write(FireBullet { origin, direction, team: Team::Player, damage: 6.0, heavy: false });
//! ```

use bevy::prelude::*;

use crate::combat::{Collider, Damage, Health, ShotFrom, Team, spared_ally};
use crate::frame::{GameSet, RunMessages};
use crate::obstacles;
use crate::run::RunScoped;
use std::collections::HashSet;

use crate::debris::SpawnDebris;
use crate::run::WorldRebuilt;
use crate::terrain::{self, ChunkDirty, Terrain, VisibleChunks};

/// Скорость пули, м/с.
pub const BULLET_SPEED: f32 = 60.0;

/// Дальность полёта пули, м.
pub const BULLET_RANGE: f32 = 45.0;

/// Шаг проверки пути пули и прямой видимости, м.
const STEP: f32 = 0.5;

/// Больше стольких проб рельефа на отрезок не делается: дальний отрезок (прицел из сети, сбой
/// координат) проверяется реже, а не останавливает кадр. Честные отрезки короче 500 м.
const MAX_STEPS: usize = 1024;

/// Насколько коллайдер выше своего радиуса по вертикали: пуля над холмом не задевает машину под ним.
const HIT_HEIGHT: f32 = 1.5;

/// Подключает пули.
pub struct BulletPlugin;

impl Plugin for BulletPlugin {
    fn build(&self, app: &mut App) {
        app.add_run_message::<FireBullet>()
            .init_resource::<PendingChips>()
            .add_systems(Startup, create_bullet_assets)
            .add_systems(
                Update,
                (
                    reset_chips.in_set(GameSet::Reset),
                    (spawn_bullets, move_bullets).chain().in_set(GameSet::SimulationShared),
                    apply_chips.before(terrain::rebuild_dirty_chunks).in_set(GameSet::Damage),
                    fade_ground_flashes.in_set(GameSet::Presentation),
                ),
            );
    }
}

/// Просьба выпустить пулю.
#[derive(Message, Debug, Clone, Copy)]
pub struct FireBullet {
    /// Откуда: дуло.
    pub origin: Vec3,
    /// Куда. Длина не важна.
    pub direction: Vec3,
    /// Чья пуля: свою команду она не ранит.
    pub team: Team,
    /// Урон при попадании.
    pub damage: f32,
    /// Тяжёлая пуля пулемёта третьего уровня: попадание в землю выбивает щербину.
    pub heavy: bool,
    /// Игрок, чей луноход выпустил: по нему счёт игрока (`player_stats`). `None` — не игрок.
    pub by: Option<crate::player::Player>,
}

/// Летящая пуля.
#[derive(Component)]
struct Bullet {
    velocity: Vec3,
    /// Сколько ещё пролетит, м.
    remaining: f32,
    team: Team,
    damage: f32,
    heavy: bool,
    by: Option<crate::player::Player>,
}

/// Насколько тяжёлая пуля опускает вершины вокруг попадания, м.
const CHIP_DEPTH: f32 = 0.05;
/// Во сколько темнеет земля в щербине.
const CHIP_DARKEN: f32 = 0.85;
/// Щербины применяются пачкой не чаще этого, с: участок не пересобирается на каждую пулю.
const CHIP_INTERVAL: f32 = 1.0 / 6.0;

/// Места попаданий тяжёлых пуль в землю, ещё не выбитые в рельефе.
#[derive(Resource, Default)]
struct PendingChips {
    points: Vec<Vec3>,
    timer: f32,
}

/// Сколько секунд видна вспышка там, где пуля ушла в землю.
const GROUND_FLASH_SECONDS: f32 = 0.12;

/// Вспышка на земле в месте попадания пули: сжимается и исчезает.
#[derive(Component)]
struct GroundFlash {
    remaining: f32,
}

/// Общий меш и материалы пуль: все пули рисуются одним пакетом на команду.
#[derive(Resource)]
struct BulletAssets {
    mesh: Handle<Mesh>,
    flash: Handle<Mesh>,
    player: Handle<StandardMaterial>,
    enemy: Handle<StandardMaterial>,
}

fn create_bullet_assets(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    let glowing = |color: Color, glow: LinearRgba| StandardMaterial {
        base_color: color,
        emissive: glow,
        unlit: true,
        ..default()
    };
    commands.insert_resource(BulletAssets {
        // Вытянута вдоль -Z: так пуля читается как трассер.
        mesh: meshes.add(Cuboid::new(0.12, 0.12, 0.9)),
        flash: meshes.add(Sphere::new(0.35)),
        player: materials.add(glowing(Color::srgb(1.0, 0.9, 0.4), LinearRgba::rgb(6.0, 5.0, 1.5))),
        enemy: materials.add(glowing(Color::srgb(1.0, 0.35, 0.2), LinearRgba::rgb(6.0, 1.2, 0.6))),
    });
}

fn spawn_bullets(
    mut commands: Commands,
    mut shots: MessageReader<FireBullet>,
    assets: Res<BulletAssets>,
) {
    for shot in shots.read() {
        let Some(direction) = shot.direction.try_normalize() else {
            continue;
        };
        let material = match shot.team {
            Team::Player => assets.player.clone(),
            Team::Enemy | Team::Service | Team::Neutral => assets.enemy.clone(),
        };
        commands.spawn((
            RunScoped,
            Bullet {
                velocity: direction * BULLET_SPEED,
                remaining: BULLET_RANGE,
                team: shot.team,
                damage: shot.damage,
                heavy: shot.heavy,
                by: shot.by,
            },
            ShotFrom(shot.origin),
            Mesh3d(assets.mesh.clone()),
            MeshMaterial3d(material),
            Transform::from_translation(shot.origin).looking_to(direction, Vec3::Y),
        ));
    }
}

/// Где отрезок от `from` до `to` уходит под рельеф. `None` — путь свободен.
pub fn terrain_hit(terrain: &Terrain, from: Vec3, to: Vec3) -> Option<Vec3> {
    let length = from.distance(to);
    let steps = ((length / STEP).ceil().max(1.0) as usize).min(MAX_STEPS);
    (1..=steps)
        .map(|step| from.lerp(to, step as f32 / steps as f32))
        .find(|point| point.y < terrain.height_at(point.x, point.z))
}

/// Видно ли точку `to` из точки `from`: нет ли между ними рельефа.
pub fn has_line_of_sight(terrain: &Terrain, from: Vec3, to: Vec3) -> bool {
    terrain_hit(terrain, from, to).is_none()
}

/// Задевает ли отрезок от `from` до `to` коллайдер с центром `center` и радиусом `radius`.
fn segment_hits(from: Vec3, to: Vec3, center: Vec3, radius: f32) -> bool {
    let along = to - from;
    let length_squared = along.length_squared();
    let nearest = if length_squared < 1e-8 {
        from
    } else {
        from + along * ((center - from).dot(along) / length_squared).clamp(0.0, 1.0)
    };
    let offset = nearest - center;
    Vec2::new(offset.x, offset.z).length() <= radius && offset.y.abs() <= radius + HIT_HEIGHT
}

/// Доля отрезка от `from` до `to`, на которой он входит в круг коллайдера в плане: 0 — начинается
/// внутри. По ней из нескольких задетых за шаг целей выбирается первая на пути пули.
fn entry_share(from: Vec3, to: Vec3, center: Vec3, radius: f32) -> f32 {
    let along = (to - from).xz();
    let start = (from - center).xz();
    let c = start.length_squared() - radius * radius;
    let a = along.length_squared();
    if c <= 0.0 || a < 1e-8 {
        return 0.0;
    }
    let b = start.dot(along);
    let discriminant = b * b - a * c;
    if discriminant < 0.0 {
        return 1.0;
    }
    ((-b - discriminant.sqrt()) / a).clamp(0.0, 1.0)
}

/// Двигает пули. Пуля исчезает, когда попала в чужую машину, ушла в рельеф или пролетела дальность.
///
/// Цели собираются один раз за кадр в список: каждая пуля перебирает его, а не запрос.
#[allow(clippy::too_many_arguments)]
fn move_bullets(
    mut commands: Commands,
    time: Res<Time>,
    terrain: Res<Terrain>,
    mut bullets: Query<(Entity, &mut Transform, &mut Bullet, Option<&ShotFrom>)>,
    targets: Query<(Entity, &GlobalTransform, &Collider, &Team, &Health)>,
    mut damage: MessageWriter<Damage>,
    assets: Option<Res<BulletAssets>>,
    obstacles: obstacles::NearObstacles,
    mut chips: ResMut<PendingChips>,
    mut debris: MessageWriter<SpawnDebris>,
    mut alive: Local<Vec<(Entity, Vec3, f32, Team)>>,
) {
    let dt = time.delta_secs();
    if dt <= 0.0 || bullets.is_empty() {
        return;
    }
    alive.clear();
    alive.extend(
        targets
            .iter()
            .filter(|(.., health)| !health.is_dead())
            .map(|(entity, transform, collider, team, _)| (entity, transform.translation(), collider.radius, *team)),
    );
    for (entity, mut transform, mut bullet, shot_from) in &mut bullets {
        let from = transform.translation;
        // Последний шаг — остаток дальности. Решение по полной длине шага: остаток, вычтенный из
        // пересчитанной длины, из-за округления оставался крошечным, и пуля зависала на краю дальности.
        let full = bullet.velocity * dt;
        let travel = full.length();
        let last = travel >= bullet.remaining;
        let step = if last { full * (bullet.remaining / travel) } else { full };
        let mut to = from + step;
        let mut stop = false;
        let mut into_ground = false;

        // Рельеф на пути укорачивает отрезок: за холмом пуля уже никого не заденет.
        if let Some(ground) = terrain_hit(&terrain, from, to) {
            to = ground;
            stop = true;
            into_ground = true;
        }
        // Дома, валуны и деревья тоже останавливают пулю.
        let mut wall_hit = None;
        if let Some((wall, point)) = obstacles::segment_hit(from, to, obstacles.along(from, to)) {
            to = point;
            stop = true;
            into_ground = false;
            wall_hit = Some(wall);
        }

        let hit = alive
            .iter()
            .filter(|(_, _, _, team)| bullet.team.hostile_to(*team))
            // Враги ранят друг друга, но пуля, вылетевшая из корпуса стрелка, его не задевает.
            .filter(|(_, center, radius, team)| {
                !shot_from.is_some_and(|o| spared_ally(bullet.team, *team, o.0, *center, *radius))
            })
            .filter(|(_, center, radius, _)| segment_hits(from, to, *center, *radius))
            // Первая на пути — та, в чей коллайдер пуля вошла раньше, а не та, чей центр ближе.
            .min_by(|left, right| {
                entry_share(from, to, left.1, left.2).total_cmp(&entry_share(from, to, right.1, right.2))
            });
        if let Some(&(target, ..)) = hit {
            damage.write(Damage {
                target,
                amount: bullet.damage,
                source_team: bullet.team,
                by: bullet.by,
            });
            stop = true;
            into_ground = false;
        } else if let Some(wall) = wall_hit {
            // Препятствие со здоровьем (дом) получает урон, валун пулю просто глотает.
            damage.write(Damage {
                target: wall,
                amount: bullet.damage,
                source_team: bullet.team,
                by: bullet.by,
            });
        }

        // Тяжёлая пуля выбивает щербину и комок пыли.
        if into_ground && bullet.heavy {
            chips.points.push(to);
            let dir = -bullet.velocity.normalize_or(Vec3::NEG_Z);
            debris.write(SpawnDebris {
                position: to + Vec3::Y * 0.1,
                velocity: (dir.with_y(0.0) * 1.5 + Vec3::Y * 3.0),
                size: Vec3::splat(0.12),
                color: Color::srgb(0.42, 0.33, 0.24),
                burning: false,
                shape: crate::debris::DebrisShape::Form(crate::debris_forms::FormKind::Clod),
                rotation: None,
            });
        }

        // Пуля ушла в землю: короткая вспышка цвета пули показывает, куда она попала.
        if let (true, Some(assets)) = (into_ground, assets.as_ref()) {
            let material = match bullet.team {
                Team::Player => assets.player.clone(),
                Team::Enemy | Team::Service | Team::Neutral => assets.enemy.clone(),
            };
            commands.spawn((
                RunScoped,
                GroundFlash {
                    remaining: GROUND_FLASH_SECONDS,
                },
                Mesh3d(assets.flash.clone()),
                MeshMaterial3d(material),
                Transform::from_translation(to),
            ));
        }

        bullet.remaining -= travel;
        if stop || last {
            commands.entity(entity).despawn();
        } else {
            transform.translation = to;
        }
    }
}

/// Выбивает накопленные щербины тяжёлых пуль: опускает четыре ближайшие вершины и темнит их.
/// Пачкой раз в [`CHIP_INTERVAL`], `TerrainChanged` не шлёт: от 5 см ничего не оседает.
fn apply_chips(
    mut commands: Commands,
    time: Res<Time>,
    mut chips: ResMut<PendingChips>,
    mut terrain: ResMut<Terrain>,
    visible: Res<VisibleChunks>,
) {
    chips.timer -= time.delta_secs();
    if chips.points.is_empty() || chips.timer > 0.0 {
        return;
    }
    chips.timer = CHIP_INTERVAL;
    let mut dirty: HashSet<IVec2> = HashSet::new();
    for p in std::mem::take(&mut chips.points) {
        let (x0, z0) = (p.x.floor() as i32, p.z.floor() as i32);
        for (vx, vz) in [(x0, z0), (x0 + 1, z0), (x0, z0 + 1), (x0 + 1, z0 + 1)] {
            dirty.extend(terrain.edit_vertex(vx, vz, |h, color| {
                *h -= CHIP_DEPTH;
                for c in &mut color[..3] {
                    *c *= CHIP_DARKEN;
                }
            }));
        }
    }
    for coord in dirty {
        for o in [IVec2::ZERO, IVec2::X, IVec2::NEG_X, IVec2::Y, IVec2::NEG_Y] {
            if let Some(e) = visible.entity(coord + o) {
                commands.entity(e).try_insert(ChunkDirty);
            }
        }
    }
}

fn reset_chips(mut rebuilt: MessageReader<WorldRebuilt>, mut chips: ResMut<PendingChips>) {
    if rebuilt.read().last().is_some() {
        *chips = PendingChips::default();
    }
}

/// Вспышка на земле сжимается и удаляется.
fn fade_ground_flashes(
    mut commands: Commands,
    time: Res<Time>,
    mut flashes: Query<(Entity, &mut GroundFlash, &mut Transform)>,
) {
    for (entity, mut flash, mut transform) in &mut flashes {
        flash.remaining -= time.delta_secs();
        if flash.remaining <= 0.0 {
            commands.entity(entity).try_despawn();
        } else {
            transform.scale = Vec3::splat(flash.remaining / GROUND_FLASH_SECONDS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_above_terrain_is_free_and_path_into_ground_is_blocked() {
        let terrain = Terrain::new(3);
        let ground = |x: f32, z: f32| terrain.height_at(x, z);
        // Высоко над рельефом: холмы ниже 100 м.
        let from = Vec3::new(0.0, ground(0.0, 0.0) + 200.0, 0.0);
        let to = Vec3::new(30.0, ground(30.0, 0.0) + 200.0, 0.0);
        assert!(has_line_of_sight(&terrain, from, to));

        let buried = Vec3::new(30.0, ground(30.0, 0.0) - 5.0, 0.0);
        let hit = terrain_hit(&terrain, from, buried).unwrap();
        assert!(!has_line_of_sight(&terrain, from, buried));
        // Точка попадания — у поверхности, не дальше шага под ней.
        assert!(hit.y < ground(hit.x, hit.z));
        assert!(hit.distance(buried) < from.distance(buried));
    }

    #[test]
    fn segment_hits_collider_only_when_it_passes_through() {
        let center = Vec3::new(10.0, 0.0, 0.0);
        assert!(segment_hits(Vec3::ZERO, Vec3::new(20.0, 0.0, 0.0), center, 1.2));
        assert!(segment_hits(Vec3::ZERO, Vec3::new(20.0, 0.0, 1.0), center, 1.2));
        // Мимо по горизонтали.
        assert!(!segment_hits(Vec3::ZERO, Vec3::new(20.0, 0.0, 6.0), center, 1.2));
        // Отрезок кончается раньше цели.
        assert!(!segment_hits(Vec3::ZERO, Vec3::new(5.0, 0.0, 0.0), center, 1.2));
        // Высоко над целью.
        assert!(!segment_hits(Vec3::new(0.0, 8.0, 0.0), Vec3::new(20.0, 8.0, 0.0), center, 1.2));
    }

    #[test]
    fn first_entered_collider_wins_over_nearer_centre() {
        let (from, to) = (Vec3::ZERO, Vec3::new(10.0, 0.0, 0.0));
        // Большой коллайдер начинается раньше, хотя его центр дальше малого.
        let big = entry_share(from, to, Vec3::new(7.0, 0.0, 0.0), 4.0);
        let small = entry_share(from, to, Vec3::new(5.0, 0.0, 0.5), 0.6);
        assert!(big < small, "{big} {small}");
        assert_eq!(entry_share(from, to, Vec3::new(0.5, 0.0, 0.0), 1.0), 0.0);
    }

    #[test]
    fn long_segment_is_checked_with_limited_probes() {
        let terrain = Terrain::new(3);
        let from = Vec3::new(0.0, 500.0, 0.0);
        // Отрезок в тысячи километров не перебирается шагами по полметра: проверка заканчивается.
        let _ = terrain_hit(&terrain, from, Vec3::new(1.0e7, 500.0, 0.0));
        let _ = terrain_hit(&terrain, from, Vec3::new(f32::INFINITY, 500.0, 0.0));
    }

    fn app_with_bullets() -> (App, Entity) {
        let mut app = App::new();
        let terrain = Terrain::new(5);
        // Цель стоит на поверхности в 10 м от начала координат, стрелок целится ей в центр.
        let position = Vec3::new(10.0, terrain.height_at(10.0, 0.0) + 1.0, 0.0);
        app.insert_resource(terrain)
            .init_resource::<Time>()
            .add_message::<Damage>()
            .add_message::<SpawnDebris>()
            .init_resource::<PendingChips>()
            .init_resource::<Taken>()
            .add_systems(Update, (move_bullets, collect_damage).chain());
        let target = app
            .world_mut()
            .spawn((
                GlobalTransform::from_translation(position),
                Collider { radius: 1.2 },
                Team::Enemy,
                Health::new(30.0),
            ))
            .id();
        (app, target)
    }

    #[derive(Resource, Default)]
    struct Taken(Vec<(Entity, f32)>);

    fn collect_damage(mut damage: MessageReader<Damage>, mut taken: ResMut<Taken>) {
        taken.0.extend(damage.read().map(|hit| (hit.target, hit.amount)));
    }

    fn fly(app: &mut App, bullet: Bullet, origin: Vec3) -> Entity {
        let entity = app.world_mut().spawn((Transform::from_translation(origin), bullet)).id();
        for _ in 0..60 {
            app.world_mut()
                .resource_mut::<Time>()
                .advance_by(std::time::Duration::from_millis(16));
            app.update();
        }
        entity
    }

    #[test]
    fn bullet_damages_other_team_once_and_disappears() {
        let (mut app, target) = app_with_bullets();
        let aim = app.world().get::<GlobalTransform>(target).unwrap().translation();
        let origin = Vec3::new(aim.x - 6.0, aim.y + 0.5, aim.z);
        let bullet = Bullet {
            velocity: (aim - origin).normalize() * BULLET_SPEED,
            remaining: BULLET_RANGE,
            team: Team::Player,
            damage: 6.0,
            heavy: false,
            by: None,
        };
        let entity = fly(&mut app, bullet, origin);
        assert_eq!(app.world().resource::<Taken>().0, vec![(target, 6.0)]);
        assert!(app.world().get_entity(entity).is_err());
    }

    #[test]
    fn bullet_with_tiny_range_left_disappears() {
        let (mut app, _) = app_with_bullets();
        let origin = Vec3::new(-30.0, 500.0, 0.0);
        let bullet = Bullet {
            velocity: Vec3::X * BULLET_SPEED,
            remaining: 1.0e-30,
            team: Team::Player,
            damage: 6.0,
            heavy: false,
            by: None,
        };
        let entity = fly(&mut app, bullet, origin);
        assert!(app.world().get_entity(entity).is_err());
    }

    #[test]
    fn enemy_bullet_hits_another_enemy() {
        let (mut app, target) = app_with_bullets();
        let aim = app.world().get::<GlobalTransform>(target).unwrap().translation();
        let origin = Vec3::new(aim.x - 6.0, aim.y + 0.5, aim.z);
        let bullet = Bullet {
            velocity: (aim - origin).normalize() * BULLET_SPEED,
            remaining: BULLET_RANGE,
            team: Team::Enemy,
            damage: 6.0,
            heavy: false,
            by: None,
        };
        let entity = fly(&mut app, bullet, origin);
        assert_eq!(app.world().resource::<Taken>().0, vec![(target, 6.0)]);
        assert!(app.world().get_entity(entity).is_err());
    }

    #[test]
    fn bullet_spares_the_enemy_it_was_fired_from() {
        let (mut app, target) = app_with_bullets();
        let aim = app.world().get::<GlobalTransform>(target).unwrap().translation();
        // Пуля вылетает из корпуса врага и летит прочь: стрелок цел.
        let origin = aim + Vec3::Y * 0.5;
        let bullet = Bullet {
            velocity: Vec3::X * BULLET_SPEED,
            remaining: BULLET_RANGE,
            team: Team::Enemy,
            damage: 6.0,
            heavy: false,
            by: None,
        };
        app.world_mut().spawn((Transform::from_translation(origin), bullet, ShotFrom(origin)));
        for _ in 0..10 {
            app.world_mut().resource_mut::<Time>().advance_by(std::time::Duration::from_millis(16));
            app.update();
        }
        assert!(app.world().resource::<Taken>().0.is_empty());
    }
}
