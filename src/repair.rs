//! Ремонт и аптечки: два способа вернуть здоровье.
//!
//! Подбитого напарника поднимает любой живой луноход рядом сам, без кнопки и без замедления:
//! достаточно подъехать. Ремонт себя и раненого напарника идёт, пока зажат ремонт
//! (`PlayerInput::repair`, пробел), и замедляет луноход. Аптечки появляются вокруг группы
//! луноходов и подбираются проездом любым раненым луноходом.

use std::f32::consts::TAU;

use bevy::prelude::*;

use crate::combat::{Heal, Health, ROVER_MAX_HEALTH};
use crate::coop::Downed;
use crate::player::{InputWrite, LocalPlayer, PlayerInput};
use crate::frame::{GameSet, RunMessages};
use crate::models::Models;
use crate::rng::GameRng;
use crate::rover::{self, Rover, SpeedFactor};
use crate::run::{RunScoped, WorldRebuilt};
use crate::terrain::Terrain;

/// Сколько здоровья в секунду возвращает ремонт: доля полного здоровья. Ремонт 10 в секунду
/// и аптечка 35 играли при здоровье 300, как и урон врагов в `waves::enemy_damage` и удар поезда:
/// доли сохраняют пропорцию того баланса.
const REPAIR_RATE: f32 = ROVER_MAX_HEALTH * (10.0 / 300.0);

/// Во сколько раз луноход медленнее во время ремонта.
const REPAIR_SLOWDOWN: f32 = 0.4;

/// Дальше этого ремонтник напарника не чинит и не поднимает, м.
pub const REVIVE_DISTANCE: f32 = 6.0;

/// Доля шкалы подъёма в секунду от одного ремонтника: полная — за 4 с.
pub const REVIVE_RATE: f32 = 0.25;

/// Доля шкалы подъёма в секунду, на которую она убывает без ремонта.
pub const REVIVE_DECAY: f32 = 0.125;

/// Здоровье поднятого лунохода: треть полного.
pub const REVIVE_HEALTH: f32 = ROVER_MAX_HEALTH / 3.0;

/// Искр ремонта в секунду.
const SPARK_RATE: f32 = 24.0;

/// Сколько секунд живёт искра.
const SPARK_LIFE: f32 = 0.45;

/// Как часто появляется аптечка, с; на тяжёлой реже (`Difficulty::healing`).
const MEDKIT_INTERVAL: f32 = 20.0;

/// Аптечки ближе этого к луноходу или к месту появления (центру группы) входят в предел
/// (`Healing::max_medkits`), м.
const MEDKIT_COUNT_RADIUS: f32 = 70.0;

/// Аптечка дальше этого от лунохода убирается, м.
const MEDKIT_FORGET_RADIUS: f32 = 150.0;

/// Кольцо появления аптечек вокруг лунохода, м.
const MEDKIT_RING: (f32, f32) = (15.0, 30.0);

/// Сколько здоровья даёт аптечка: до полного (лечение выше максимума не поднимает); на тяжёлой —
/// доля (`Healing::medkit_share`).
pub const MEDKIT_HEAL: f32 = ROVER_MAX_HEALTH;

/// С какого расстояния аптечка подбирается, м.
const PICKUP_DISTANCE: f32 = 2.8;

/// Размер аптечки, м: заметна рядом с луноходом (3,6 × 3,0 м).
const MEDKIT_SIZE: f32 = 1.6;

/// Высота центра аптечки над поверхностью, м: чуть парит.
const MEDKIT_HEIGHT: f32 = MEDKIT_SIZE * 0.5 + 0.25;

/// Подключает ремонт и аптечки.
pub struct RepairPlugin;

impl Plugin for RepairPlugin {
    fn build(&self, app: &mut App) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use crate::netplay::ReplicateMessage;
            app.replica_spawner(&[crate::netplay::ReplicaKind::Medkit], spawn_replica);
        }
        app.init_resource::<MedkitTimer>()
            .add_run_message::<RepairChanged>()
            .add_run_message::<MedkitPicked>()
            .add_systems(Startup, create_assets)
            .add_systems(
                Update,
                (
                    reset_repair.in_set(GameSet::Reset),
                    repair.after(InputWrite).before(rover::drive_rover).in_set(GameSet::Input),
                    // В конце записи ввода: оружие этого кадра уже не видит нажатия.
                    block_fire_while_repairing
                        .after(crate::player::write_local_input)
                        .after(crate::coop::drive_bots)
                        .in_set(InputWrite),
                    (spawn_sparks, spawn_medkits, pick_medkits).chain().in_set(GameSet::Simulation),
                    move_sparks.in_set(GameSet::Presentation),
                ),
            );
    }
}

/// Ремонт начался или закончился.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairChanged {
    /// Игрок зажал пробел, здоровье начало расти.
    Started,
    /// Здоровье дошло до полного.
    Done,
}

/// Луноход подобрал аптечку.
#[derive(Message, Debug, Clone, Copy)]
pub struct MedkitPicked {
    /// Где лежала аптечка.
    pub position: Vec3,
}

/// Луноход сейчас чинит: себя или напарника `target`.
#[derive(Component)]
pub struct Repairing {
    /// Кого чинит.
    pub target: Entity,
    /// Накопленная доля следующей искры.
    debt: f32,
}

/// Аптечка на поверхности.
#[derive(Component)]
pub struct Medkit;

/// Искра ремонта: летит по баллистике и гаснет.
#[derive(Component)]
struct Spark {
    velocity: Vec3,
    life: f32,
}

/// Время до появления следующей аптечки, с.
#[derive(Resource)]
struct MedkitTimer(f32);

impl Default for MedkitTimer {
    fn default() -> Self {
        Self(MEDKIT_INTERVAL)
    }
}

/// Общие меши и материалы аптечек и искр.
#[derive(Resource)]
struct RepairAssets {
    box_mesh: Handle<Mesh>,
    cross_mesh: Handle<Mesh>,
    spark_mesh: Handle<Mesh>,
    white: Handle<StandardMaterial>,
    red: Handle<StandardMaterial>,
    spark: Handle<StandardMaterial>,
}

fn create_assets(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    commands.insert_resource(RepairAssets {
        box_mesh: meshes.add(Cuboid::new(MEDKIT_SIZE, MEDKIT_SIZE, MEDKIT_SIZE)),
        cross_mesh: meshes.add(Cuboid::new(MEDKIT_SIZE * 0.78, MEDKIT_SIZE * 0.24, MEDKIT_SIZE * 1.07)),
        spark_mesh: meshes.add(Cuboid::new(0.08, 0.08, 0.08)),
        white: materials.add(StandardMaterial {
            base_color: Color::WHITE,
            emissive: LinearRgba::rgb(0.6, 0.6, 0.6),
            ..default()
        }),
        red: materials.add(StandardMaterial {
            base_color: Color::srgb(0.9, 0.1, 0.1),
            emissive: LinearRgba::rgb(1.5, 0.1, 0.1),
            ..default()
        }),
        spark: materials.add(StandardMaterial {
            base_color: Color::srgb(1.0, 0.85, 0.3),
            emissive: LinearRgba::rgb(8.0, 5.0, 1.0),
            unlit: true,
            ..default()
        }),
    });
}

/// Можно ли чинить: луноход жив и здоровье неполное.
fn can_repair(health: &Health) -> bool {
    !health.is_dead() && health.current < health.max
}

/// Кого чинит ремонтник: подбитого напарника рядом, иначе — только с зажатым ремонтом (`keyed`) —
/// раненого напарника рядом, иначе себя. `mates` — напарники: сущность, расстояние, здоровье и
/// подбит ли. Второе в ответе — подъём подбитого.
fn repair_target(
    me: Entity,
    own: &Health,
    keyed: bool,
    mates: impl Iterator<Item = (Entity, f32, Health, bool)>,
) -> Option<(Entity, bool)> {
    let mut downed: Option<(Entity, f32)> = None;
    let mut wounded: Option<(Entity, f32)> = None;
    for (mate, distance, health, is_downed) in mates {
        if mate == me || distance > REVIVE_DISTANCE {
            continue;
        }
        let slot = if is_downed {
            &mut downed
        } else if can_repair(&health) {
            &mut wounded
        } else {
            continue;
        };
        if slot.is_none_or(|(_, d)| distance < d) {
            *slot = Some((mate, distance));
        }
    }
    if let Some((e, _)) = downed {
        return Some((e, true));
    }
    if !keyed {
        return None;
    }
    wounded.map(|(e, _)| (e, false)).or(can_repair(own).then_some((me, false)))
}

/// Ремонт: пока зажат ремонт, здоровье растёт, а луноход едет медленнее.
///
/// Здоровье прибавляет сообщение [`Heal`] позже в этом кадре, поэтому конец ремонта
/// считается по здоровью после лечения.
/// На тяжёлой во время ремонта стрелять нельзя: спуск гасится до систем оружия. Кого чинить, решается
/// здесь по положениям этого кадра, как решит [`repair`]: `Repairing` прошлого кадра пропустил бы
/// выстрел в первый кадр ремонта напарника.
pub(crate) fn block_fire_while_repairing(
    difficulty: Res<crate::difficulty::RunDifficulty>,
    mut rovers: Query<(Entity, &Transform, &mut PlayerInput, &Health, Has<Downed>), With<Rover>>,
) {
    if difficulty.0.healing().fire_while_repairing {
        return;
    }
    let all: Vec<(Entity, Vec3, Health, bool)> =
        rovers.iter().map(|(entity, transform, _, health, downed)| (entity, transform.translation, *health, downed)).collect();
    for (entity, transform, mut input, health, downed) in &mut rovers {
        if downed || !input.repair || health.is_dead() {
            continue;
        }
        // Свой ремонт гасит спуск, как прежде; ремонт напарника тоже занимает руки.
        let at = transform.translation;
        let mates = all.iter().map(|(e, p, h, d)| (*e, p.xz().distance(at.xz()), *h, *d));
        if repair_target(entity, health, true, mates).is_some() {
            input.hold_fire();
        }
    }
}

/// Ремонт каждого лунохода. Рядом (до [`REVIVE_DISTANCE`]) подбитый напарник — копится его шкала
/// подъёма, сама, без кнопки и без замедления; с зажатым ремонтом — лечится раненый напарник рядом,
/// иначе ремонтник чинит себя и едет медленнее.
/// Шкала подъёма без ремонта медленно убывает; полная — [`Heal`] на треть здоровья, луноход
/// встаёт (`coop::stand_up`). Подбитый сам не чинится.
#[allow(clippy::too_many_arguments)]
fn repair(
    mut commands: Commands,
    time: Res<Time>,
    difficulty: Res<crate::difficulty::RunDifficulty>,
    mut rovers: Query<
        (
            Entity,
            &Transform,
            &Health,
            &PlayerInput,
            Option<&mut Repairing>,
            Has<LocalPlayer>,
            Option<&mut Downed>,
            Has<SpeedFactor>,
        ),
        With<Rover>,
    >,
    mut changed: MessageWriter<RepairChanged>,
    mut heals: MessageWriter<Heal>,
) {
    let dt = time.delta_secs();
    let all: Vec<(Entity, Vec3, Health, bool)> = rovers
        .iter()
        .map(|(entity, transform, health, _, _, _, downed, _)| (entity, transform.translation, *health, downed.is_some()))
        .collect();
    let mut revive: Vec<Entity> = Vec::new();
    for (entity, transform, health, input, repairing, local, downed, slowed) in &mut rovers {
        let target = (downed.is_none() && !health.is_dead())
            .then(|| {
                let at = transform.translation;
                let mates = all
                    .iter()
                    .map(|(e, p, h, d)| (*e, p.xz().distance(at.xz()), *h, *d));
                repair_target(entity, health, input.repair, mates)
            })
            .flatten();
        let Some((target, revives)) = target else {
            if repairing.is_some() {
                commands.entity(entity).try_remove::<(Repairing, SpeedFactor)>();
            }
            continue;
        };
        if revives {
            revive.push(target);
        } else {
            let amount = REPAIR_RATE * difficulty.0.healing().repair_share * dt;
            heals.write(Heal { target, amount });
            let healed = all.iter().find(|(e, ..)| *e == target).map(|(_, _, h, _)| *h).unwrap_or(*health);
            if local && target == entity && healed.current + amount >= healed.max {
                changed.write(RepairChanged::Done);
            }
        }
        match repairing {
            Some(mut repairing) => {
                if repairing.target != target {
                    repairing.target = target;
                }
            }
            None => {
                commands.entity(entity).try_insert(Repairing { target, debt: 0.0 });
                if local {
                    changed.write(RepairChanged::Started);
                }
            }
        }
        // Замедляет только ремонт с кнопкой: подъём напарника сам по себе не держит луноход.
        if input.repair && !slowed {
            commands.entity(entity).try_insert(SpeedFactor(REPAIR_SLOWDOWN));
        } else if !input.repair && slowed {
            commands.entity(entity).try_remove::<SpeedFactor>();
        }
    }
    // Шкала подъёма: каждый ремонтник рядом добавляет свою долю, без ремонта она убывает.
    for (entity, _, _, _, _, _, downed, _) in &mut rovers {
        let Some(mut downed) = downed else {
            continue;
        };
        let helpers = revive.iter().filter(|e| **e == entity).count() as f32;
        let before = downed.revive;
        downed.revive = if helpers > 0.0 {
            (before + REVIVE_RATE * helpers * dt).min(1.0)
        } else {
            (before - REVIVE_DECAY * dt).max(0.0)
        };
        if downed.revive >= 1.0 && before < 1.0 {
            heals.write(Heal {
                target: entity,
                amount: REVIVE_HEALTH,
            });
        }
    }
}

/// Пока идёт ремонт, на том, кого чинят, летят искры.
fn spawn_sparks(
    mut commands: Commands,
    time: Res<Time>,
    assets: Res<RepairAssets>,
    mut dice: ResMut<GameRng>,
    mut repairers: Query<&mut Repairing, With<Rover>>,
    rovers: Query<&Transform, With<Rover>>,
) {
    for mut repairing in &mut repairers {
        let Ok(target) = rovers.get(repairing.target) else {
            continue;
        };
        repairing.debt += SPARK_RATE * time.delta_secs();
        while repairing.debt >= 1.0 {
            repairing.debt -= 1.0;
            let angle = dice.range(0.0, TAU);
            let side = Vec3::new(angle.cos(), 0.0, angle.sin());
            commands.spawn((
                RunScoped,
                Spark {
                    velocity: side * dice.range(1.5, 4.0) + Vec3::Y * dice.range(3.0, 6.0),
                    life: SPARK_LIFE,
                },
                Mesh3d(assets.spark_mesh.clone()),
                MeshMaterial3d(assets.spark.clone()),
                Transform::from_translation(target.translation + side * 0.7 + Vec3::Y * 0.2),
            ));
        }
    }
}

fn move_sparks(
    mut commands: Commands,
    time: Res<Time>,
    mut sparks: Query<(Entity, &mut Transform, &mut Spark)>,
) {
    let dt = time.delta_secs();
    for (entity, mut transform, mut spark) in &mut sparks {
        spark.life -= dt;
        if spark.life <= 0.0 {
            commands.entity(entity).despawn();
            continue;
        }
        spark.velocity.y -= 18.0 * dt;
        transform.translation += spark.velocity * dt;
    }
}

/// Мир перестроен: отсчёт до первой аптечки начинается заново, луноход не чинится. Ремонт,
/// зажатый в конце прошлого забега, в новый не переходит.
fn reset_repair(
    mut commands: Commands,
    mut rebuilt: MessageReader<WorldRebuilt>,
    mut timer: ResMut<MedkitTimer>,
    repairing: Query<Entity, With<Repairing>>,
) {
    if rebuilt.read().count() > 0 {
        *timer = MedkitTimer::default();
        for entity in &repairing {
            commands.entity(entity).try_remove::<(Repairing, SpeedFactor)>();
        }
    }
}

/// Раз в несколько секунд кладёт аптечку в случайной точке кольца вокруг группы луноходов: вокруг
/// среднего положения живых. Далёкие от всех луноходов аптечки убираются.
fn spawn_medkits(
    mut commands: Commands,
    time: Res<Time>,
    mut timer: ResMut<MedkitTimer>,
    difficulty: Res<crate::difficulty::RunDifficulty>,
    mut dice: ResMut<GameRng>,
    assets: Res<RepairAssets>,
    mut models: Models,
    terrain: Res<Terrain>,
    rovers: Query<(&Transform, &Health), (With<Rover>, Without<Downed>)>,
    medkits: Query<(Entity, &Transform), (With<Medkit>, Without<Rover>)>,
) {
    let alive: Vec<Vec3> = rovers.iter().filter(|(_, h)| !h.is_dead()).map(|(t, _)| t.translation).collect();
    if alive.is_empty() {
        return;
    }
    let center = alive.iter().sum::<Vec3>() / alive.len() as f32;
    // Далёкие аптечки убираются, в предел входят только ближние. Ближние и к центру группы: когда
    // луноходы разъехались, кольцо появления лежит дальше предела от каждого, но ближе уборки, и
    // без этого аптечки копились бы там без счёта.
    let mut near = 0;
    for (entity, medkit) in &medkits {
        let flat = medkit.translation.with_y(0.0);
        let distance = alive.iter().map(|p| flat.distance(p.with_y(0.0))).fold(f32::INFINITY, f32::min);
        if distance > MEDKIT_FORGET_RADIUS {
            commands.entity(entity).despawn();
        } else if distance <= MEDKIT_COUNT_RADIUS || flat.distance(center.with_y(0.0)) <= MEDKIT_COUNT_RADIUS {
            near += 1;
        }
    }
    timer.0 -= time.delta_secs();
    if timer.0 > 0.0 {
        return;
    }
    let healing = difficulty.0.healing();
    timer.0 = healing.medkit_interval;
    if near >= healing.max_medkits {
        return;
    }

    let angle = dice.range(0.0, TAU);
    let distance = dice.range(MEDKIT_RING.0, MEDKIT_RING.1);
    let mut position = center + Vec3::new(angle.cos(), 0.0, angle.sin()) * distance;
    position.y = terrain.height_at(position.x, position.z) + MEDKIT_HEIGHT;
    spawn_medkit(&mut commands, &mut models, &assets, position);
}


/// Аптечка: модель или белый куб с красным крестом.
fn spawn_medkit(commands: &mut Commands, models: &mut Models, assets: &RepairAssets, position: Vec3) -> Entity {
    commands
        .spawn((
            Medkit,
            RunScoped,
            Transform::from_translation(position),
            Visibility::default(),
            crate::netplay::Replicated::new(crate::netplay::ReplicaKind::Medkit),
        ))
        .with_children(|parent| {
            // Модель стоит на дне куба аптечки; без неё — белый куб с крестом из двух брусков,
            // видимым сверху и с боков.
            let ground = Transform::from_xyz(0.0, -MEDKIT_SIZE * 0.5, 0.0);
            models.spawn_visual(parent, "pickup_medkit", ground, |spare| {
                spare.spawn((Mesh3d(assets.box_mesh.clone()), MeshMaterial3d(assets.white.clone())));
                for turn in [0.0, std::f32::consts::FRAC_PI_2] {
                    spare.spawn((
                        Mesh3d(assets.cross_mesh.clone()),
                        MeshMaterial3d(assets.red.clone()),
                        Transform::from_rotation(Quat::from_rotation_z(turn)),
                    ));
                    spare.spawn((
                        Mesh3d(assets.cross_mesh.clone()),
                        MeshMaterial3d(assets.red.clone()),
                        Transform::from_rotation(
                            Quat::from_rotation_x(std::f32::consts::FRAC_PI_2) * Quat::from_rotation_z(turn),
                        ),
                    ));
                }
            });
        })
        .id()
}

/// Клиент сетевой игры: аптечка по событию появления от хоста.
#[cfg(not(target_arch = "wasm32"))]
fn spawn_replica(world: &mut World, spawn: &crate::netplay::SpawnReplica) -> Option<Entity> {
    let at = spawn.position();
    Some(crate::net::snapshot::with_params::<(Commands, Models, Res<RepairAssets>), _>(world, |(mut commands, mut models, assets)| {
        spawn_medkit(&mut commands, &mut models, &assets, at)
    }))
}

/// Подбирается ли аптечка: луноход рядом, жив и ранен.
fn can_pick(distance: f32, health: &Health) -> bool {
    distance < PICKUP_DISTANCE && can_repair(health)
}

/// Подбор проездом любым раненым луноходом. При полном здоровье аптечка остаётся лежать. За кадр
/// подбирается одна: лечение применится позже в кадре, и вторая аптечка рядом не должна уйти на
/// полное здоровье.
fn pick_medkits(
    mut commands: Commands,
    rovers: Query<(Entity, &Transform, &Health), (With<Rover>, Without<Downed>)>,
    medkits: Query<(Entity, &Transform), With<Medkit>>,
    difficulty: Res<crate::difficulty::RunDifficulty>,
    mut picked: MessageWriter<MedkitPicked>,
    mut heals: MessageWriter<Heal>,
) {
    for (entity, medkit) in &medkits {
        let Some((rover_entity, _, _)) = rovers.iter().find(|(_, rover, health)| {
            let offset = (medkit.translation - rover.translation).with_y(0.0);
            can_pick(offset.length(), health)
        }) else {
            continue;
        };
        heals.write(Heal {
            target: rover_entity,
            amount: MEDKIT_HEAL * difficulty.0.healing().medkit_share,
        });
        commands.entity(entity).despawn();
        picked.write(MedkitPicked {
            position: medkit.translation,
        });
        break;
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_needs_a_living_damaged_rover() {
        let mut health = Health::new(100.0);
        assert!(!can_repair(&health));
        health.damage(40.0);
        assert!(can_repair(&health));
        health.damage(100.0);
        assert!(!can_repair(&health));
    }

    #[test]
    fn medkit_is_picked_only_when_close_and_damaged() {
        let mut health = Health::new(100.0);
        // Полное здоровье: аптечка остаётся.
        assert!(!can_pick(0.5, &health));
        health.damage(50.0);
        assert!(can_pick(0.5, &health));
        assert!(!can_pick(PICKUP_DISTANCE + 0.1, &health));
    }

    /// Ремонт — та же доля здоровья, что 10 в секунду при здоровье 300; аптечка лечит до полного.
    #[test]
    fn healing_is_a_share_of_full_health() {
        assert!((REPAIR_RATE / ROVER_MAX_HEALTH - 10.0 / 300.0).abs() < 1e-6);
        assert_eq!(MEDKIT_HEAL, ROVER_MAX_HEALTH);
    }

    /// Приложение с ремонтом и лечением: шаг — полсекунды.
    fn repair_app() -> App {
        let mut app = App::new();
        app.init_resource::<Time>()
            .init_resource::<crate::difficulty::RunDifficulty>()
            .init_resource::<Events>()
            .add_message::<RepairChanged>()
            .add_message::<Heal>()
            .add_systems(Update, (repair, crate::combat::apply_heal, crate::coop::stand_up, collect).chain());
        app
    }

    fn step(app: &mut App) {
        app.world_mut()
            .resource_mut::<Time>()
            .advance_by(std::time::Duration::from_millis(500));
        app.update();
    }

    fn rover_at(app: &mut App, x: f32, health: Health, repair: bool) -> Entity {
        let mut input = PlayerInput::default();
        input.repair = repair;
        app.world_mut().spawn((Rover, health, input, Transform::from_xyz(x, 0.0, 0.0))).id()
    }

    #[test]
    fn holding_repair_heals_and_slows_then_stops_at_full_health() {
        let mut app = repair_app();
        // Ремонт за полсекунды возвращает 1/60 здоровья: ранен на 4,5 % — три шага до полного.
        let mut health = Health::new(ROVER_MAX_HEALTH);
        health.damage(0.045 * ROVER_MAX_HEALTH);
        let rover = rover_at(&mut app, 0.0, health, true);
        app.world_mut().entity_mut(rover).insert(LocalPlayer);

        let current = |app: &App| app.world().get::<Health>(rover).unwrap().current;
        step(&mut app);
        assert!((current(&app) - (0.955 + 1.0 / 60.0) * ROVER_MAX_HEALTH).abs() < 1e-2, "{}", current(&app));
        assert_eq!(app.world().get::<SpeedFactor>(rover).unwrap().0, REPAIR_SLOWDOWN);

        step(&mut app);
        step(&mut app);
        assert_eq!(current(&app), ROVER_MAX_HEALTH);
        // Здоровье полное: на следующем кадре ремонт и замедление сняты.
        step(&mut app);
        assert!(app.world().get::<SpeedFactor>(rover).is_none());
        assert_eq!(
            app.world().resource::<Events>().0,
            vec![RepairChanged::Started, RepairChanged::Done]
        );
    }

    #[test]
    fn ремонт_рядом_лечит_раненого_напарника_а_не_себя() {
        let mut app = repair_app();
        let mut wounded = Health::new(ROVER_MAX_HEALTH);
        wounded.damage(0.5 * ROVER_MAX_HEALTH);
        let repairer = rover_at(&mut app, 0.0, wounded, true);
        let mate = rover_at(&mut app, 4.0, wounded, false);
        step(&mut app);
        let health = |e: Entity, app: &App| app.world().get::<Health>(e).unwrap().current;
        assert_eq!(health(repairer, &app), 0.5 * ROVER_MAX_HEALTH);
        assert!(health(mate, &app) > 0.5 * ROVER_MAX_HEALTH);
        assert_eq!(app.world().get::<SpeedFactor>(repairer).unwrap().0, REPAIR_SLOWDOWN);
    }

    #[test]
    fn подбитого_поднимают_четыре_секунды_рядом_без_кнопки_и_без_замедления() {
        let mut app = repair_app();
        let repairer = rover_at(&mut app, 0.0, Health::new(ROVER_MAX_HEALTH), false);
        let mut dead = Health::new(ROVER_MAX_HEALTH);
        dead.damage(ROVER_MAX_HEALTH);
        let downed = rover_at(&mut app, 5.0, dead, false);
        app.world_mut().entity_mut(downed).insert(Downed::default());
        // 3,5 с рядом — ещё подбит; ремонтник не замедлен.
        for _ in 0..7 {
            step(&mut app);
        }
        assert!(app.world().get::<Downed>(downed).is_some());
        assert!(app.world().get::<SpeedFactor>(repairer).is_none());
        // Отъехал на секунду — шкала убывает, но не до нуля.
        app.world_mut().get_mut::<Transform>(repairer).unwrap().translation.x = -10.0;
        step(&mut app);
        step(&mut app);
        let revive = app.world().get::<Downed>(downed).unwrap().revive;
        assert!((revive - (0.875 - REVIVE_DECAY)).abs() < 1e-3, "{revive}");
        app.world_mut().get_mut::<Transform>(repairer).unwrap().translation.x = 0.0;
        step(&mut app);
        assert!(app.world().get::<Downed>(downed).is_some());
        step(&mut app);
        // Полная шкала: здоровье — треть, подбитие снято.
        assert!(app.world().get::<Downed>(downed).is_none());
        assert!((app.world().get::<Health>(downed).unwrap().current - ROVER_MAX_HEALTH / 3.0).abs() < 1e-3);
    }

    #[test]
    fn без_кнопки_раненый_рядом_и_сам_не_чинятся() {
        let mut app = repair_app();
        let mut wounded = Health::new(ROVER_MAX_HEALTH);
        wounded.damage(0.5 * ROVER_MAX_HEALTH);
        let me = rover_at(&mut app, 0.0, wounded, false);
        let mate = rover_at(&mut app, 4.0, wounded, false);
        step(&mut app);
        let health = |e: Entity, app: &App| app.world().get::<Health>(e).unwrap().current;
        assert_eq!(health(me, &app), 0.5 * ROVER_MAX_HEALTH);
        assert_eq!(health(mate, &app), 0.5 * ROVER_MAX_HEALTH);
        assert!(app.world().get::<Repairing>(me).is_none());
    }

    #[derive(Resource, Default)]
    struct Events(Vec<RepairChanged>);

    fn collect(mut changed: MessageReader<RepairChanged>, mut events: ResMut<Events>) {
        events.0.extend(changed.read().copied());
    }
}
