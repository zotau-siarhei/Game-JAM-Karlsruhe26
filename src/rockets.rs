//! Ракеты: обычные летят низко над рельефом к точке прицела, самонаводящиеся уходят залпом
//! веером вверх и доворачивают к врагам у прицела.
//!
//! Ракета взрывается о рельеф, препятствие, чужую машину или в точке прицела и отправляет
//! малый [`Explosion`]: кратер, урон и обломки делают его подписчики.

use bevy::light::NotShadowCaster;
use bevy::prelude::*;

use crate::aim::AimPoint;
use crate::arsenal::Inventory;
use crate::bullet::terrain_hit;
use crate::combat::{Collider, Damage, Health, ShotFrom, Team, spared_ally};
use crate::enemy::Enemy;
use crate::explosion::Explosion;
use crate::frame::{GameSet, RunMessages};
use crate::obstacles;
use crate::player::PlayerInput;
use crate::rover::{self, Rover};
use crate::run::{GameState, RunScoped, WorldRebuilt};
use crate::terrain::Terrain;
use crate::upgrades::{self, WeaponLevels};
use crate::weapons::CurrentWeapon;

/// Перезарядка обычной ракеты, с.
const ROCKET_RELOAD: f32 = 0.25;

/// Скорость обычной ракеты, м/с.
const ROCKET_SPEED: f32 = 55.0;

/// Запас высоты над рельефом на пути к цели, м: у самой цели он сходит на нет.
const CRUISE_HEIGHT: f32 = 1.0;

/// За сколько метров до цели ракета перестаёт держать запас над рельефом, м.
const APPROACH: f32 = 6.0;

/// Самый крутой подъём и спуск ракеты: тангенс угла, 1,5 — около 56°.
const MAX_CLIMB: f32 = 1.5;

/// Термобарическая ракета крупнее обычной во столько раз.
const THERMO_SCALE: f32 = 1.4;

/// Взрыв обычной ракеты первого уровня: мощность от мортиры и радиус. Воронка около 8 м в поперечнике,
/// лёгкий враг в ней гибнет (зона полного урона — `combat::core_blast_damage`).
pub const ROCKET_POWER: f32 = 0.85;
pub const ROCKET_RADIUS: f32 = 4.0;

/// Взрыв боеголовки самонаводящейся ракеты первого уровня.
pub const HOMING_POWER: f32 = 0.8;
pub const HOMING_RADIUS: f32 = 4.5;

/// Самонаводящиеся: ракет в залпе, перезарядка, скорость, поворот, взлёт, поиск целей.
pub const SALVO: usize = 6;
const SALVO_RELOAD: f32 = 1.5;
const HOMING_SPEED: f32 = 32.0;
const HOMING_TURN: f32 = 4.0;
const LAUNCH_SECONDS: f32 = 0.35;
const FAN_ANGLE: f32 = 25.0 * std::f32::consts::PI / 180.0;
const TARGET_RANGE: f32 = 40.0;
const RETARGET_RANGE: f32 = 15.0;

/// Расстояние между спаренными ракетами второго уровня, м.
const PAIR_SPACING: f32 = 1.2;


/// Ракета дальше этого от старта взрывается сама, м.
const MAX_RANGE: f32 = 80.0;

/// Как часто ракета оставляет клуб дыма, с.
const PUFF_INTERVAL: f32 = 0.07;

/// Сколько живёт клуб дыма, с: на ракету в полёте приходится около дюжины клубов.
const PUFF_SECONDS: f32 = 0.9;

/// Сколько клубов дыма всех ракет может быть сразу: залп не плодит сотни сущностей.
const MAX_PUFFS: usize = 90;

/// Радиус шара пламени и клуба дыма в масштабе 1, м.
const FLAME_RADIUS: f32 = 0.18;

/// Начальный размер клуба: клубы реже, поэтому крупнее и сливаются в след.
const PUFF_SIZE: f32 = 1.6;

/// Сколько языков пламени термобарики может гореть сразу: у каждого свои искры и дым. Пятно сверх
/// предела горит одним языком в центре, урон у него тот же. Очередь термобарики ставит по 8 пятен
/// в секунду, по 15 языков на пятно — без предела это сотни огней.
const MAX_THERMO_FLAMES: usize = 60;

/// Подключает ракеты.
pub struct RocketsPlugin;

impl Plugin for RocketsPlugin {
    fn build(&self, app: &mut App) {
        app.add_run_message::<FireRocket>()
            .add_systems(Startup, create_rocket_assets)
            .add_systems(
            Update,
            (
                reset_launchers.in_set(GameSet::Reset),
                (fire_rockets, fire_homing)
                    .chain()
                    .after(rover::drive_rover)
                    .after(crate::player::InputWrite)
                    .in_set(GameSet::Input),
                (launch_requested, fly_rockets, burn_fires, clear_burnt_flames).chain().in_set(GameSet::SimulationShared),
                (show_locks, fade_puffs).in_set(GameSet::Presentation),
            ),
        );
    }
}

/// Остаток перезарядки пусковых лунохода, с: компонент лунохода.
#[derive(Component, Default)]
struct Launchers {
    rockets: f32,
    salvo: f32,
}

/// Мир перестроен: перезарядка прошлого забега не переходит в новый.
fn reset_launchers(
    mut commands: Commands,
    mut rebuilt: MessageReader<WorldRebuilt>,
    added: Query<Entity, Added<Rover>>,
    mut launchers: Query<&mut Launchers>,
) {
    for rover in &added {
        commands.entity(rover).insert(Launchers::default());
    }
    if rebuilt.read().last().is_some() {
        for mut launchers in &mut launchers {
            *launchers = Launchers::default();
        }
    }
}

/// Просьба выпустить обычную ракету: так стреляют враги с ракетами.
#[derive(Message, Debug, Clone, Copy)]
pub struct FireRocket {
    pub origin: Vec3,
    pub target: Vec3,
    pub team: Team,
    /// Игрок, чей луноход выпустил: по нему счёт игрока (`player_stats`). `None` — не игрок.
    pub by: Option<crate::player::Player>,
}

fn launch_requested(mut commands: Commands, mut requests: MessageReader<FireRocket>, assets: Res<RocketAssets>) {
    for r in requests.read() {
        let dir = (r.target - r.origin).normalize_or(Vec3::NEG_Z);
        spawn_rocket(
            &mut commands,
            &assets,
            r.origin,
            Rocket {
                velocity: dir * ROCKET_SPEED,
                team: r.team,
                target: r.target,
                travelled: 0.0,
                puff: 0.0,
                homing: None,
                warhead: Warhead::ROCKET,
                by: r.by,
            },
        );
    }
}

/// Ракета в полёте.
#[derive(Component)]
pub struct Rocket {
    velocity: Vec3,
    team: Team,
    /// Точка прицела: в ней ракета взрывается.
    target: Vec3,
    travelled: f32,
    puff: f32,
    homing: Option<Homing>,
    warhead: Warhead,
    /// Чей луноход выпустил: взрыв и огонь термобарики несут его дальше.
    by: Option<crate::player::Player>,
}

/// Боеголовка: каким взрывом ракета кончится.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Warhead {
    pub radius: f32,
    pub power: f32,
    /// Термобарическая: после взрыва на месте горит огонь.
    pub burn: bool,
}

impl Warhead {
    /// Обычная ракета первого уровня: так стреляют и враги.
    pub const ROCKET: Warhead = Warhead {
        radius: ROCKET_RADIUS,
        power: ROCKET_POWER,
        burn: false,
    };
    /// Самонаводящаяся ракета первого уровня.
    pub const HOMING: Warhead = Warhead {
        radius: HOMING_RADIUS,
        power: HOMING_POWER,
        burn: false,
    };
    /// Термобарическая ракета третьего уровня: урон чуть больше обычной, взрыв намного шире, на
    /// месте горит огонь.
    pub const THERMOBARIC: Warhead = Warhead {
        radius: 6.5,
        power: 0.95,
        burn: true,
    };
    /// Тяжёлая боеголовка самонаводящейся ракеты третьего уровня: урон в полтора с лишним раза больше.
    pub const HEAVY_HOMING: Warhead = Warhead {
        radius: 5.0,
        power: 1.3,
        burn: false,
    };
}

impl Rocket {
    /// Чья ракета.
    pub fn team(&self) -> Team {
        self.team
    }
}

/// Наведение самонаводящейся ракеты.
struct Homing {
    /// Сколько ещё длится взлёт веером.
    launch: f32,
    entity: Option<Entity>,
}

/// Клуб дыма следа: вытянут вдоль пути, чтобы редкие клубы сливались в сплошной след.
#[derive(Component)]
struct Puff {
    remaining: f32,
    /// Длина клуба вдоль пути в масштабе меша.
    stretch: f32,
}

/// Метка захвата над врагом.
#[derive(Component)]
struct LockMarker(usize);

#[derive(Resource)]
struct RocketAssets {
    body: Handle<Mesh>,
    body_material: Handle<StandardMaterial>,
    flame: Handle<Mesh>,
    flame_material: Handle<StandardMaterial>,
    puff_material: Handle<StandardMaterial>,
    ring: Handle<Mesh>,
    lock_material: Handle<StandardMaterial>,
}

fn create_rocket_assets(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    commands.insert_resource(RocketAssets {
        body: meshes.add(Capsule3d::new(0.12, 0.6)),
        body_material: materials.add(Color::srgb(0.95, 0.85, 0.25)),
        flame: meshes.add(Sphere::new(FLAME_RADIUS)),
        flame_material: materials.add(StandardMaterial {
            // Огонь ярче единицы: светится через свечение камеры (`unlit` выводит только `base_color`).
            base_color: Color::linear_rgb(4.0, 1.6, 0.2),
            unlit: true,
            ..default()
        }),
        puff_material: materials.add(StandardMaterial {
            base_color: Color::srgb(0.75, 0.73, 0.7),
            unlit: true,
            ..default()
        }),
        ring: meshes.add(Torus::new(1.0, 1.2)),
        lock_material: materials.add(StandardMaterial {
            base_color: Color::srgb(1.0, 0.25, 0.2),
            emissive: LinearRgba::rgb(3.0, 0.6, 0.4),
            unlit: true,
            ..default()
        }),
    });
}

fn spawn_rocket(commands: &mut Commands, assets: &RocketAssets, origin: Vec3, rocket: Rocket) {
    let dir = rocket.velocity.normalize_or(Vec3::NEG_Z);
    let scale = if rocket.warhead.burn { THERMO_SCALE } else { 1.0 };
    commands
        .spawn((
            rocket,
            ShotFrom(origin),
            RunScoped,
            NotShadowCaster,
            Mesh3d(assets.body.clone()),
            MeshMaterial3d(assets.body_material.clone()),
            Transform::from_translation(origin)
                .with_rotation(Quat::from_rotation_arc(Vec3::Y, dir))
                .with_scale(Vec3::splat(scale)),
        ))
        .with_children(|r| {
            r.spawn((
                Mesh3d(assets.flame.clone()),
                MeshMaterial3d(assets.flame_material.clone()),
                Transform::from_xyz(0.0, -0.5, 0.0),
            ));
        });
}

/// Дуло: над башней лунохода.
fn muzzle(rover: &Transform) -> Vec3 {
    rover.translation + Vec3::Y * 0.9
}

/// Обычные ракеты очередью, пока зажат спуск лунохода. Ракета вылетает из дула башни и летит
/// прямо в точку прицела, как пуля, лишь огибая рельеф. Число ракет за выстрел и боеголовка — по
/// уровню (`upgrades::rockets`): спаренные летят рядом, каждая в свою точку сбоку от прицела.
fn fire_rockets(
    mut commands: Commands,
    time: Res<Time>,
    assets: Res<RocketAssets>,
    mut rovers: Query<
        (&Transform, &Health, &PlayerInput, &CurrentWeapon, &WeaponLevels, &mut Inventory, &mut Launchers, Option<&crate::player::Player>),
        (With<Rover>, Without<crate::coop::Downed>),
    >,
) {
    for (rover, health, input, weapon, levels, mut inventory, mut launchers, player) in &mut rovers {
        let cooldown = &mut launchers.rockets;
        *cooldown = (*cooldown - time.delta_secs()).max(0.0);
        let trigger = input.trigger()
            && *weapon == CurrentWeapon::Rockets
            && inventory.usable(CurrentWeapon::Rockets)
            && !health.is_dead();
        if !trigger || *cooldown > 0.0 {
            continue;
        }
        *cooldown = ROCKET_RELOAD;
        inventory.spend(CurrentWeapon::Rockets);
        let level = upgrades::rockets(levels.level(CurrentWeapon::Rockets));
        let aim = input.aim + Vec3::Y * crate::weapons::AIM_HEIGHT;
        let origin = crate::weapons::turret_muzzle(rover, input.aim);
        let flat = (aim - origin).with_y(0.0).normalize_or(Vec3::NEG_Z);
        let side = Vec3::Y.cross(flat).normalize_or_zero();
        for i in 0..level.per_shot {
            let offset = side * pair_offset(level.per_shot, i);
            let start = origin + offset * 0.4;
            spawn_rocket(
                &mut commands,
                &assets,
                start,
                Rocket {
                    velocity: (aim + offset - start).normalize_or(flat) * ROCKET_SPEED,
                    team: Team::Player,
                    target: aim + offset,
                    travelled: 0.0,
                    puff: i as f32 * 0.01,
                    homing: None,
                    warhead: level.warhead,
                    by: player.copied(),
                },
            );
        }
    }
}

/// Скорость обычной ракеты на шаг `dt`: прямо к цели `target`, как пуля, но не ниже
/// [`CRUISE_HEIGHT`] над рельефом под собой и чуть впереди — холм между луноходом и целью она
/// перелетает, а за гребнем снова идёт на цель. За [`APPROACH`] до цели запас сходит на нет, чтобы
/// ракета попала в точку прицела у земли. Подъём и спуск не круче [`MAX_CLIMB`]: стену круче ракета
/// не облетает, а бьёт.
fn guide(height: impl Fn(f32, f32) -> f32, from: Vec3, target: Vec3, speed: f32, dt: f32) -> Vec3 {
    let to_target = target - from;
    let left = to_target.with_y(0.0).length();
    let step = speed * dt;
    if left <= step {
        return to_target / dt;
    }
    let dir = to_target.with_y(0.0) / left;
    let line = from.y + to_target.y * step / left;
    let ground = [0.5, 1.0, 3.0]
        .into_iter()
        .map(|k| {
            let p = from + dir * step * k;
            height(p.x, p.z)
        })
        .fold(f32::MIN, f32::max);
    let clearance = CRUISE_HEIGHT * (left / APPROACH).min(1.0);
    let rise = (line.max(ground + clearance) - from.y).clamp(-step * MAX_CLIMB, step * MAX_CLIMB);
    (dir * step + Vec3::Y * rise) / dt
}

/// Сдвиг ракеты `index` вбок от оси выстрела при `count` ракетах за выстрел, м.
fn pair_offset(count: u8, index: u8) -> f32 {
    if count < 2 {
        return 0.0;
    }
    (index as f32 / (count - 1) as f32 - 0.5) * PAIR_SPACING
}

/// До `salvo` ближайших к прицелу врагов в пределах [`TARGET_RANGE`] от лунохода; если врагов
/// меньше, цели повторяются по кругу.
fn pick_targets(rover: Vec3, aim: Vec3, salvo: usize, enemies: impl Iterator<Item = (Entity, Vec3)>) -> Vec<Entity> {
    let mut near: Vec<(f32, Entity)> = enemies
        .filter(|(_, p)| p.distance(rover) <= TARGET_RANGE)
        .map(|(e, p)| (p.distance_squared(aim), e))
        .collect();
    near.sort_by(|a, b| a.0.total_cmp(&b.0));
    near.truncate(salvo);
    if near.is_empty() {
        return Vec::new();
    }
    (0..salvo).map(|i| near[i % near.len()].1).collect()
}

/// Залп самонаводящихся ракет по спуску лунохода. Размер залпа и боеголовка — по уровню
/// (`upgrades::homing`).
fn fire_homing(
    mut commands: Commands,
    time: Res<Time>,
    assets: Res<RocketAssets>,
    mut rovers: Query<
        (&Transform, &Health, &PlayerInput, &CurrentWeapon, &WeaponLevels, &mut Inventory, &mut Launchers, Option<&crate::player::Player>),
        (With<Rover>, Without<crate::coop::Downed>),
    >,
    enemies: Query<(Entity, &GlobalTransform, &Health), With<Enemy>>,
) {
    for (rover, health, input, weapon, levels, mut inventory, mut launchers, player) in &mut rovers {
        let cooldown = &mut launchers.salvo;
        *cooldown = (*cooldown - time.delta_secs()).max(0.0);
        let trigger = input.trigger()
            && *weapon == CurrentWeapon::HomingRockets
            && inventory.usable(CurrentWeapon::HomingRockets)
            && !health.is_dead();
        if !trigger || *cooldown > 0.0 {
            continue;
        }
        *cooldown = SALVO_RELOAD;
        inventory.spend(CurrentWeapon::HomingRockets);
        let level = upgrades::homing(levels.level(CurrentWeapon::HomingRockets));
        let salvo = level.salvo;
        let aim = input.aim;
        let targets = pick_targets(
            rover.translation,
            aim,
            salvo,
            enemies
                .iter()
                .filter(|(_, _, h)| !h.is_dead())
                .map(|(e, t, _)| (e, t.translation())),
        );
        let origin = muzzle(rover);
        let forward = (aim - origin).with_y(0.0).normalize_or(Vec3::NEG_Z);
        for i in 0..salvo {
            let spread = (i as f32 / (salvo - 1) as f32 - 0.5) * 2.0 * FAN_ANGLE;
            let side = Quat::from_rotation_y(spread) * forward;
            let velocity = (Vec3::Y * 1.6 + side * 0.6).normalize() * HOMING_SPEED;
            spawn_rocket(
                &mut commands,
                &assets,
                origin,
                Rocket {
                    velocity,
                    team: Team::Player,
                    target: aim,
                    travelled: 0.0,
                    puff: i as f32 * 0.005,
                    homing: Some(Homing {
                        launch: LAUNCH_SECONDS,
                        entity: targets.get(i).copied(),
                    }),
                    warhead: level.warhead,
                    by: player.copied(),
                },
            );
        }
    }
}

/// Кольца захвата над целями, пока в забеге выбраны самонаводящиеся ракеты. В меню, на паузе
/// и на экране конца забега колец нет.
#[allow(clippy::too_many_arguments)]
fn show_locks(
    mut commands: Commands,
    state: Res<State<GameState>>,
    assets: Res<RocketAssets>,
    local: Single<(&Transform, &CurrentWeapon, &AimPoint, &WeaponLevels), (With<Rover>, With<crate::player::LocalPlayer>)>,
    enemies: Query<(Entity, &GlobalTransform, &Health), With<Enemy>>,
    mut markers: Query<(&LockMarker, &mut Transform, &mut Visibility), Without<Rover>>,
    mut spawned: Local<bool>,
) {
    let (rover, weapon, aim, levels) = *local;
    if !*spawned {
        *spawned = true;
        // Колец — на самый большой залп: число целей растёт с уровнем.
        for i in 0..upgrades::homing(upgrades::MAX_LEVEL).salvo {
            commands.spawn((
                LockMarker(i),
                NotShadowCaster,
                Mesh3d(assets.ring.clone()),
                MeshMaterial3d(assets.lock_material.clone()),
                Transform::from_scale(Vec3::new(1.0, 0.3, 1.0)),
                Visibility::Hidden,
            ));
        }
        return;
    }
    let targets = if *state.get() == GameState::Playing && *weapon == CurrentWeapon::HomingRockets {
        let mut t = pick_targets(
            rover.translation,
            aim.position,
            upgrades::homing(levels.level(CurrentWeapon::HomingRockets)).salvo,
            enemies
                .iter()
                .filter(|(_, _, h)| !h.is_dead())
                .map(|(e, t, _)| (e, t.translation())),
        );
        t.dedup();
        t.sort();
        t.dedup();
        t
    } else {
        Vec::new()
    };
    for (marker, mut transform, mut visibility) in &mut markers {
        let target = targets.get(marker.0).and_then(|e| enemies.get(*e).ok());
        match target {
            Some((_, t, _)) => {
                transform.translation = t.translation() + Vec3::Y * 2.2;
                *visibility = Visibility::Inherited;
            }
            None => *visibility = Visibility::Hidden,
        }
    }
}

/// Полёт, наведение, след и подрыв.
#[allow(clippy::too_many_arguments)]
fn fly_rockets(
    mut commands: Commands,
    time: Res<Time>,
    terrain: Res<Terrain>,
    assets: Res<RocketAssets>,
    mut rockets: Query<(Entity, &mut Transform, &mut Rocket, &ShotFrom)>,
    targets: Query<(Entity, &GlobalTransform, &Collider, &Team, &Health)>,
    enemies: Query<(Entity, &GlobalTransform, &Health), With<Enemy>>,
    obstacles: crate::obstacles::NearObstacles,
    puffs: Query<(), With<Puff>>,
    flames: Query<(), With<ThermoFlame>>,
    mut explosions: MessageWriter<Explosion>,
    role: Option<Res<crate::netplay::NetRole>>,
) {
    let dt = time.delta_secs();
    if dt <= 0.0 {
        return;
    }
    // У клиента сетевой игры ракета только летит: взрыв и огонь приходят от хоста.
    let authority = role.is_none_or(|role| role.authority());
    let mut puff_count = puffs.iter().count();
    let mut flame_count = flames.iter().count();
    for (entity, mut transform, mut rocket, launched) in &mut rockets {
        let from = transform.translation;
        let mut velocity = rocket.velocity;
        let mut explode_at_target = false;
        let last_target = rocket.target;
        let mut new_target = last_target;
        match rocket.homing.as_mut() {
            None => {
                velocity = guide(|x, z| terrain.height_at(x, z), from, last_target, ROCKET_SPEED, dt);
                let flat_to_target = (last_target - from).with_y(0.0).length();
                explode_at_target = flat_to_target <= ROCKET_SPEED * dt;
            }
            Some(homing) => {
                if homing.launch > 0.0 {
                    homing.launch -= dt;
                } else {
                    // Погибшая цель — ближайший живой враг рядом с ней, иначе последняя точка.
                    let alive = homing
                        .entity
                        .and_then(|e| enemies.get(e).ok())
                        .filter(|(_, _, h)| !h.is_dead());
                    let goal = match alive {
                        Some((_, t, _)) => t.translation(),
                        None => {
                            let around = last_target;
                            let replacement = enemies
                                .iter()
                                .filter(|(_, t, h)| !h.is_dead() && t.translation().distance(around) < RETARGET_RANGE)
                                .min_by(|a, b| {
                                    a.1.translation()
                                        .distance_squared(around)
                                        .total_cmp(&b.1.translation().distance_squared(around))
                                });
                            homing.entity = replacement.map(|r| r.0);
                            replacement.map_or(around, |r| r.1.translation())
                        }
                    };
                    new_target = goal;
                    let desired = (goal + Vec3::Y * 0.5 - from).normalize_or(velocity.normalize_or(Vec3::Y));
                    let current = velocity.normalize_or(desired);
                    let angle = current.angle_between(desired);
                    let max = HOMING_TURN * dt;
                    let dir = if angle <= max || angle < 1e-4 {
                        desired
                    } else {
                        current.slerp(desired, max / angle).normalize()
                    };
                    velocity = dir * HOMING_SPEED;
                }
            }
        }
        rocket.velocity = velocity;
        rocket.target = new_target;
        let mut to = from + velocity * dt;
        let mut hit = explode_at_target;
        if let Some(ground) = terrain_hit(&terrain, from, to) {
            to = ground;
            hit = true;
        }
        if let Some((_, wall)) = obstacles::segment_hit(from, to, obstacles.along(from, to)) {
            to = wall;
            hit = true;
        }
        let team = rocket.team;
        // Поражённая цель — ближайшая к началу шага из тех, кого задевает отрезок полёта.
        let struck = targets
            .iter()
            .filter(|(_, t, c, tm, h)| {
                team.hostile_to(**tm) && !h.is_dead() && !spared_ally(team, **tm, launched.0, t.translation(), c.radius) && {
                    let p = t.translation();
                    let along = to - from;
                    let k = ((p - from).dot(along) / along.length_squared().max(1e-6)).clamp(0.0, 1.0);
                    (from + along * k).distance(p) <= c.radius + 0.3
                }
            })
            .map(|(_, t, ..)| t.translation())
            .min_by(|a, b| a.distance_squared(from).total_cmp(&b.distance_squared(from)));
        // Прямое попадание взрывается в центре цели: урон считается до центра, и взрыв у края
        // крупного корпуса (танк, босс) давал лишь долю урона.
        let struck = struck.inspect(|&center| to = center).is_some();
        rocket.travelled += from.distance(to);
        if hit || struck || rocket.travelled > MAX_RANGE {
            commands.entity(entity).despawn();
            if !authority {
                continue;
            }
            explosions.write(Explosion {
                position: to,
                radius: rocket.warhead.radius,
                power: rocket.warhead.power,
                source_team: team,
                by: rocket.by,
            });
            if rocket.warhead.burn {
                flame_count += spawn_fire(&mut commands, &terrain, to, rocket.warhead.radius, team, rocket.by, flame_count);
            }
            continue;
        }
        transform.translation = to;
        transform.rotation = Quat::from_rotation_arc(Vec3::Y, velocity.normalize_or(Vec3::Y));

        rocket.puff -= dt;
        if rocket.puff <= 0.0 && puff_count < MAX_PUFFS {
            rocket.puff = PUFF_INTERVAL;
            puff_count += 1;
            let dir = velocity.normalize_or(Vec3::Y);
            let length = velocity.length() * PUFF_INTERVAL;
            let stretch = length / (2.0 * FLAME_RADIUS);
            commands.spawn((
                Puff {
                    remaining: PUFF_SECONDS,
                    stretch,
                },
                RunScoped,
                NotShadowCaster,
                Mesh3d(assets.flame.clone()),
                MeshMaterial3d(assets.puff_material.clone()),
                Transform::from_translation(from - dir * length * 0.5)
                    .with_rotation(Quat::from_rotation_arc(Vec3::Y, dir))
                    .with_scale(Vec3::new(PUFF_SIZE, stretch.max(PUFF_SIZE), PUFF_SIZE)),
            ));
        }
    }
}

/// Огонь термобарической ракеты: горит на месте взрыва и ранит чужих в круге.
#[derive(Component)]
struct ThermoFire {
    remaining: f32,
    radius: f32,
    team: Team,
    by: Option<crate::player::Player>,
}

/// Языки пламени пятна термобарики радиуса `radius`: смещение от центра и размер огня.
/// Центр и два кольца закрывают весь круг урона, крайние языки доходят до его края.
fn fire_patch(radius: f32) -> Vec<(Vec2, f32)> {
    let mut flames = vec![(Vec2::ZERO, (radius * 0.45).clamp(1.0, 2.6))];
    for (ring, count, size) in [(0.45, 5, 0.38), (0.82, 9, 0.3)] {
        for i in 0..count {
            let a = (i as f32 + ring) / count as f32 * std::f32::consts::TAU;
            flames.push((Vec2::from_angle(a) * radius * ring, (radius * size).clamp(0.8, 2.0)));
        }
    }
    flames
}

/// Носитель языка пламени термобарики: удаляется, когда его огонь догорел.
#[derive(Component)]
struct ThermoFlame;

/// Огонь на месте взрыва: сущность урона и пятно пламени модуля огня на весь круг урона,
/// которое горит ровно столько, сколько ранит. `flames` — сколько языков термобарики уже горит:
/// сверх [`MAX_THERMO_FLAMES`] пятно получает один язык в центре. Возвращает, сколько языков поставлено.
fn spawn_fire(
    commands: &mut Commands,
    terrain: &Terrain,
    at: Vec3,
    blast_radius: f32,
    team: Team,
    by: Option<crate::player::Player>,
    flames: usize,
) -> usize {
    let radius = blast_radius * upgrades::FIRE_REACH;
    let ground = at.with_y(terrain.height_at(at.x, at.z));
    commands.spawn((
        ThermoFire {
            remaining: upgrades::FIRE_SECONDS,
            radius,
            team,
            by,
        },
        RunScoped,
        Transform::from_translation(ground),
    ));
    let mut patch = fire_patch(radius);
    if flames + patch.len() > MAX_THERMO_FLAMES {
        patch.truncate(1);
    }
    for &(offset, size) in &patch {
        let p = ground + Vec3::new(offset.x, 0.0, offset.y);
        commands.spawn((
            ThermoFlame,
            crate::fire::Fire::new(size, 0.9).for_seconds(upgrades::FIRE_SECONDS).then_smoke(4.0).alone(),
            RunScoped,
            Transform::from_translation(p.with_y(terrain.height_at(p.x, p.z) - 0.1)),
        ));
    }
    patch.len()
}

/// Догоревший язык термобарики удаляется: огонь снимает с носителя только `Fire`, а сам носитель
/// оставался до конца забега — по 15 сущностей на каждое попадание.
fn clear_burnt_flames(mut commands: Commands, burnt: Query<Entity, (With<ThermoFlame>, Without<crate::fire::Fire>)>) {
    for entity in &burnt {
        commands.entity(entity).despawn();
    }
}

/// Огонь ранит чужих в своём круге каждую секунду горения и гаснет.
fn burn_fires(
    mut commands: Commands,
    time: Res<Time>,
    mut fires: Query<(Entity, &Transform, &mut ThermoFire)>,
    targets: Query<(Entity, &GlobalTransform, &Team, &Health)>,
    mut damage: MessageWriter<Damage>,
) {
    let dt = time.delta_secs();
    for (entity, transform, mut fire) in &mut fires {
        fire.remaining -= dt;
        if fire.remaining <= 0.0 {
            commands.entity(entity).despawn();
            continue;
        }
        let center = transform.translation;
        for (target, at, team, health) in &targets {
            if health.is_dead() || !fire.team.hostile_to(*team) {
                continue;
            }
            if at.translation().with_y(0.0).distance(center.with_y(0.0)) <= fire.radius {
                damage.write(Damage {
                    target,
                    amount: upgrades::FIRE_DAMAGE * dt,
                    source_team: fire.team,
                    by: fire.by,
                });
            }
        }
    }
}

/// Дым следа расползается и тает.
fn fade_puffs(mut commands: Commands, time: Res<Time>, mut puffs: Query<(Entity, &mut Transform, &mut Puff)>) {
    let dt = time.delta_secs();
    for (entity, mut transform, mut puff) in &mut puffs {
        puff.remaining -= dt;
        if puff.remaining <= 0.0 {
            commands.entity(entity).despawn();
            continue;
        }
        let t = puff.remaining / PUFF_SECONDS;
        let width = (PUFF_SIZE + (1.0 - t) * 2.4) * t.sqrt();
        transform.scale = Vec3::new(width, (puff.stretch * t.sqrt()).max(width), width);
        transform.translation.y += dt * 0.6;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Полёт обычной ракеты по рельефу `ground` из `from` в `target`: где кончился и как низко
    /// над рельефом шла (меньше нуля — врезалась).
    fn fly(ground: impl Fn(f32, f32) -> f32 + Copy, from: Vec3, target: Vec3) -> (Vec3, f32) {
        let dt = 1.0 / 60.0;
        let mut at = from;
        let mut lowest = f32::MAX;
        for _ in 0..240 {
            let left = (target - at).with_y(0.0).length();
            at += guide(ground, at, target, ROCKET_SPEED, dt) * dt;
            if left > APPROACH {
                lowest = lowest.min(at.y - ground(at.x, at.z));
            }
            if left <= ROCKET_SPEED * dt {
                break;
            }
        }
        (at, lowest)
    }

    #[test]
    fn ракета_попадает_в_прицел_на_склонах_вверх_и_вниз() {
        for degrees in [10.0f32, 20.0, 30.0, 40.0] {
            for uphill in [true, false] {
                let slope = degrees.to_radians().tan() * if uphill { 1.0 } else { -1.0 };
                // Луноход в начале координат, стреляет по -Z: в гору или под гору.
                let ground = move |_: f32, z: f32| -z * slope;
                let from = Vec3::new(0.0, 0.9, 0.0);
                let aim = Vec3::new(0.0, ground(0.0, -25.0) + 0.6, -25.0);
                let (end, lowest) = fly(ground, from, aim);
                let case = format!("{degrees}° {}", if uphill { "вверх" } else { "вниз" });
                assert!(end.distance(aim) < 0.05, "{case}: ракета кончилась в {end}, прицел {aim}");
                assert!(lowest > 0.3, "{case}: ракета шла в {lowest:.2} м над склоном");
            }
        }
    }

    #[test]
    fn ракета_перелетает_холм_и_идёт_низко() {
        // Холм высотой 4 м посреди пути к цели в 30 м.
        let hill = |_: f32, z: f32| 4.0 * (-((z + 14.0) / 4.0).powi(2)).exp();
        let aim = Vec3::new(0.0, 0.6, -30.0);
        let (end, lowest) = fly(hill, Vec3::new(0.0, 0.9, 0.0), aim);
        assert!(end.distance(aim) < 0.05, "{end}");
        assert!(lowest > 0.3, "{lowest}");
        // По ровному — низко, как пуля, а не горкой.
        let flat = |_: f32, _: f32| 0.0;
        let dt = 1.0 / 60.0;
        let mut at = Vec3::new(0.0, 0.9, 0.0);
        for _ in 0..20 {
            at += guide(flat, at, aim, ROCKET_SPEED, dt) * dt;
            assert!(at.y < 1.3, "{at}");
        }
    }

    #[test]
    fn улучшения_ракет_прибавляют_урон() {
        let hit = |level: u8| {
            let l = upgrades::rockets(level);
            l.per_shot as f32 * rocket_hit(l.warhead, 0.0)
        };
        // Две ракеты рядом — вдвое больше урона одной.
        assert!((hit(2) - 2.0 * hit(1)).abs() < 1e-3);
        // Термобарика: столько же ракет, урон не меньше, взрыв шире, плюс огонь.
        let (two, three) = (upgrades::rockets(2), upgrades::rockets(3));
        assert!(hit(3) >= hit(2));
        assert!(three.warhead.radius > two.warhead.radius * 1.4 && three.warhead.burn);
        // Самонаводящиеся: второй — больше ракет, третий — урон каждой в полтора раза больше.
        let (h1, h2, h3) = (upgrades::homing(1), upgrades::homing(2), upgrades::homing(3));
        assert!(h2.salvo > h1.salvo && h2.warhead == h1.warhead);
        assert!(h3.salvo == h2.salvo && rocket_hit(h3.warhead, 0.0) >= 1.5 * rocket_hit(h2.warhead, 0.0));
    }

    #[test]
    fn single_enemy_takes_the_whole_salvo() {
        let e = Entity::PLACEHOLDER;
        let targets = pick_targets(Vec3::ZERO, Vec3::new(5.0, 0.0, 0.0), SALVO, [(e, Vec3::new(6.0, 0.0, 0.0))].into_iter());
        assert_eq!(targets, vec![e; SALVO]);
        assert!(pick_targets(Vec3::ZERO, Vec3::ZERO, SALVO, std::iter::empty()).is_empty());
    }

    /// Урон ракеты лунохода по врагу на расстоянии `d` от точки взрыва.
    fn rocket_hit(warhead: Warhead, d: f32) -> f32 {
        crate::combat::explosion_damage_to(Team::Player, Team::Enemy, warhead.power, warhead.radius, d)
    }

    #[test]
    fn first_level_rocket_kills_a_light_enemy_two_metres_away() {
        use crate::enemy::{ENEMY_HEALTH, MORTAR_HEALTH};
        for health in [ENEMY_HEALTH, MORTAR_HEALTH] {
            assert!(rocket_hit(Warhead::ROCKET, 2.0) >= health);
        }
    }

    #[test]
    fn heavy_tank_survives_a_rocket_in_the_centre() {
        assert!(rocket_hit(Warhead::ROCKET, 0.0) < crate::enemy::TANK_HEALTH);
        assert!(rocket_hit(Warhead::HOMING, 0.0) < crate::enemy::TANK_HEALTH);
    }

    #[test]
    fn прямые_попадания_снимают_танки_за_два_и_три() {
        use crate::enemy::{ROCKET_TANK_HEALTH, TANK_HEALTH};
        let hit = rocket_hit(Warhead::ROCKET, 0.0);
        assert!(hit < ROCKET_TANK_HEALTH && 2.0 * hit >= ROCKET_TANK_HEALTH);
        assert!(2.0 * hit < TANK_HEALTH && 3.0 * hit >= TANK_HEALTH);
    }

    #[test]
    fn босс_выдерживает_около_тридцати_ракет() {
        let health = crate::boss::boss_health(0.0);
        for warhead in [Warhead::ROCKET, Warhead::HOMING] {
            let hit = rocket_hit(warhead, 0.0) * crate::boss::ARMOR.share(warhead.power);
            let rockets = (health / hit).ceil();
            assert!((28.0..=33.0).contains(&rockets), "{rockets}");
        }
        // Мортира бьёт босса в полную силу.
        assert_eq!(crate::boss::ARMOR.share(crate::mortar::EXPLOSION_POWER), 1.0);
    }

    #[test]
    fn rocket_crater_is_visible_but_smaller_than_the_mortar_one() {
        // Глубина кратера ∝ R·p (`craters.rs`); поперечник — 2R.
        assert!(Warhead::ROCKET.radius * 2.0 >= 3.0);
        let rocket = Warhead::ROCKET.radius * Warhead::ROCKET.power;
        let homing = Warhead::HOMING.radius * Warhead::HOMING.power;
        let mortar = crate::mortar::EXPLOSION_RADIUS * crate::mortar::EXPLOSION_POWER;
        assert!(rocket < homing && homing < mortar);
    }

    #[test]
    fn языков_термобарики_не_больше_предела_и_догоревшие_удаляются() {
        let mut app = App::new();
        app.add_systems(Update, clear_burnt_flames);
        let terrain = Terrain::new(3);
        let radius = Warhead::THERMOBARIC.radius;
        let mut commands = app.world_mut().commands();
        let full = spawn_fire(&mut commands, &terrain, Vec3::ZERO, radius, Team::Player, None, 0);
        let over = spawn_fire(&mut commands, &terrain, Vec3::ZERO, radius, Team::Player, None, MAX_THERMO_FLAMES);
        app.world_mut().flush();
        assert_eq!(full, fire_patch(radius * upgrades::FIRE_REACH).len());
        assert_eq!(over, 1, "сверх предела — один язык");
        let flames = |app: &mut App| app.world_mut().query_filtered::<(), With<ThermoFlame>>().iter(app.world()).count();
        app.update();
        assert_eq!(flames(&mut app), full + over, "горящие на месте");
        let burning: Vec<Entity> = app.world_mut().query_filtered::<Entity, With<ThermoFlame>>().iter(app.world()).collect();
        for entity in burning {
            app.world_mut().entity_mut(entity).remove::<crate::fire::Fire>();
        }
        app.update();
        assert_eq!(flames(&mut app), 0, "догоревшие удалены");
    }

    #[test]
    fn пятно_термобарики_закрывает_круг_урона() {
        let radius = ROCKET_RADIUS * upgrades::FIRE_REACH;
        let patch = fire_patch(radius);
        // Все языки внутри круга урона, крайние доходят почти до края: пламя шириной в размер огня.
        assert!(patch.iter().all(|(o, _)| o.length() <= radius));
        let reach = patch.iter().map(|(o, size)| o.length() + size * 0.65).fold(0.0, f32::max);
        assert!(reach >= radius * 0.95, "{reach} < {radius}");
    }
}
