//! Авиаудар: отметка на земле по направлению от лунохода к прицелу, через две секунды над ней
//! пролетает самолёт и кладёт серию бомб с мощными взрывами и большими кратерами.
//!
//! Выстрел авиаударом открывает режим наведения ([`Targeting`]): время замедляется до 20 %,
//! камера поднимается почти вертикально и отъезжает, прицел ходит до 80 м от лунохода, на нём
//! видна будущая отметка. Колесо и бамперы поворачивают серию шагом 15°, левая кнопка или R2
//! вызывают удар, правая кнопка, Esc или B отменяют без траты заряда. Через 6 с реального
//! времени удар вызывается сам в текущей точке.
//!
//! Длина серии и число самолётов — по уровню (`upgrades::airstrike`): на третьем уровне второй
//! самолёт бомбит поперёк первого, линии кратеров пересекаются в точке прицела.

use bevy::light::NotShadowCaster;
use bevy::prelude::*;

use crate::arsenal::Inventory;
use crate::combat::{Health, Team};
use crate::explosion::Explosion;
use crate::frame::{GameSet, RunMessages};
use crate::gamepad::DeviceHint;
use crate::player::{InputWrite, LocalPlayer, PlayerCount, PlayerInput};
use crate::rover::{self, Rover};
use crate::run::{GameState, RunScoped, WorldRebuilt};
use crate::settlements::Footprint;
use crate::terrain::Terrain;
use crate::upgrades::{self, WeaponLevels};
use crate::weapons::CurrentWeapon;

/// Скорость времени в режиме наведения.
const TARGET_TIME: f32 = 0.2;
/// За сколько реальных секунд время и камера переходят в режим наведения и обратно.
const BLEND_SECONDS: f32 = 0.3;
/// Сколько реальных секунд длится наведение, потом удар вызывается сам.
const TARGET_SECONDS: f32 = 6.0;
/// Дальность наведения от лунохода, м.
pub const TARGET_RANGE: f32 = 80.0;
/// Шаг поворота серии колесом и бамперами, рад.
const TURN_STEP: f32 = 15.0 * std::f32::consts::PI / 180.0;
/// Пока колесо крутится, следующий шаг поворота не раньше этого, с реального времени.
const SCROLL_COOLDOWN: f32 = 0.12;

/// Ширина отметки, м. Длина — по числу бомб: [`mark_length`].
const MARK_WIDTH: f32 = 6.0;

/// Второй самолёт заходит позже первого, с.
const SECOND_PLANE_DELAY: f32 = 0.4;

/// Через сколько после вызова появляется самолёт, с.
pub const DELAY: f32 = 2.0;

/// Высота и скорость самолёта.
/// Высота пролёта над отметкой, м: выше камеры (обычная — 25–35 м над луноходом, на узком экране
/// до 55 м), иначе самолёт пролетал сквозь неё и закрывал экран.
const PLANE_HEIGHT: f32 = 55.0;
/// Масштаб самолёта: с такой высоты он виден, как прежде с 25 м.
const PLANE_SCALE: f32 = 1.8;
const PLANE_SPEED: f32 = 60.0;

/// Запас захода сверх упреждения первой бомбы, м: самолёт появляется до точки её сброса.
const APPROACH_MARGIN: f32 = 15.0;

/// Бомбы: число на первом уровне, шаг, мощность и радиус взрыва.
pub const BOMBS: usize = 6;
const BOMB_STEP: f32 = 5.0;
const BOMB_POWER: f32 = 1.6;
const BOMB_RADIUS: f32 = 7.0;

/// Гравитация для бомб, м/с².
const GRAVITY: f32 = 20.0;

/// Бомба отделяется на столько ниже самолёта, м.
const BOMB_BELOW: f32 = 1.0;

/// Сегментов отметки на длинной стороне.
const MARK_SEGMENTS: usize = 8;

/// Расстояние между параллельными полосами решётки «#», м: полосы по обе стороны от отметки. Каждая
/// полоса проходит в 4,5 м от центра — в чаше полного урона бомбы (0,75 R = 5,25 м), поэтому цель
/// в центре решётки (босс) получает полный урон от всех четырёх полос, а не меньше, чем от креста.
const GRID_GAP: f32 = 9.0;

/// Пролёты самолётов удара по рисунку уровня: центр полосы, направление и задержка, с. Крест — вторая
/// полоса поперёк первой и чуть позже; решётка «#» — две пары параллельных полос поперёк друг друга,
/// пара за парой.
fn passes(pattern: crate::upgrades::StrikePattern, center: Vec3, dir: Vec3) -> Vec<(Vec3, Vec3, f32)> {
    use crate::upgrades::StrikePattern;
    let across = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2) * dir;
    match pattern {
        StrikePattern::Line => vec![(center, dir, 0.0)],
        StrikePattern::Cross => vec![(center, dir, 0.0), (center, across, SECOND_PLANE_DELAY)],
        StrikePattern::Grid => {
            let half = GRID_GAP * 0.5;
            vec![
                (center + across * half, dir, 0.0),
                (center - across * half, dir, SECOND_PLANE_DELAY * 0.5),
                (center + dir * half, across, SECOND_PLANE_DELAY * 2.0),
                (center - dir * half, across, SECOND_PLANE_DELAY * 2.5),
            ]
        }
    }
}

/// Время падения бомбы с высоты пролёта, с.
fn fall_time() -> f32 {
    (2.0 * PLANE_HEIGHT / GRAVITY).sqrt()
}

/// Смещение точки падения бомбы `index` из `bombs` от центра отметки вдоль пролёта, м.
fn bomb_offset(index: usize, bombs: usize) -> f32 {
    -(bombs as f32 - 1.0) * BOMB_STEP * 0.5 + index as f32 * BOMB_STEP
}

/// Длина отметки вдоль пролёта при `bombs` бомбах, м: шесть бомб — 30 м.
fn mark_length(bombs: usize) -> f32 {
    bombs as f32 * BOMB_STEP
}

/// С какого расстояния до центра самолёт заходит и где исчезает, м.
///
/// Бомба сбрасывается за `PLANE_SPEED · fall_time` до своей точки, поэтому заход дальше
/// упреждения первой бомбы: иначе в первом же кадре падают сразу несколько бомб в одну точку.
fn approach(bombs: usize) -> f32 {
    PLANE_SPEED * fall_time() - bomb_offset(0, bombs) + APPROACH_MARGIN
}

/// Подключает авиаудар.
pub struct AirstrikePlugin;

impl Plugin for AirstrikePlugin {
    fn build(&self, app: &mut App) {
        app.add_run_message::<AirstrikeCalled>()
            .add_systems(Startup, create_airstrike_assets)
            .add_systems(
                Update,
                (
                    reset_targeting.in_set(GameSet::Reset),
                    (call_airstrike, aim_strike).chain().after(InputWrite).after(rover::drive_rover).in_set(GameSet::Input),
                    // У клиента сетевой игры удар приходит от хоста (`AirstrikeCalled`), самолёт и бомбы —
                    // облик, взрывы — от хоста.
                    (spawn_strikes, run_strikes, pulse_marks, drop_bombs).chain().in_set(GameSet::SimulationShared),
                    (blend_targeting, preview_strike, show_targeting_ui).chain().in_set(GameSet::Presentation),
                ),
            );
    }
}

/// Режим наведения авиаудара: компонент лунохода. Камера, прицел и интерфейс читают его у
/// `LocalPlayer`. В одиночной игре открытый режим замедляет время, в команде — нет.
#[derive(Component, Default)]
pub struct Targeting {
    /// Режим открыт: игрок выбирает место удара.
    pub open: bool,
    /// Переход к виду наведения: 0 — обычный вид и время, 1 — полностью. Идёт по реальному времени.
    pub blend: f32,
    /// Сколько реальных секунд осталось до удара самого.
    left: f32,
    /// Поворот серии в шагах [`TURN_STEP`] от направления «от лунохода к прицелу».
    turns: i32,
    scroll_cooldown: f32,
    /// Режим открыт в этом кадре: тот же клик не подтверждает удар.
    just_opened: bool,
}

impl Targeting {
    /// Режим открыт или камера и время ещё возвращаются из него.
    pub fn active(&self) -> bool {
        self.open || self.blend > 0.0
    }

    fn close(&mut self) {
        self.open = false;
        self.just_opened = false;
    }
}

/// Сегмент отметки будущего удара в режиме наведения: каждый кадр встаёт на новое место.
#[derive(Component)]
struct Preview;

/// Полоса оставшегося времени наведения и подсказка.
#[derive(Component)]
struct TargetingUi;
#[derive(Component)]
struct TargetingBar;

/// Вызванный авиаудар. Живёт от вызова до ухода самолёта и падения последней бомбы.
#[derive(Component)]
pub struct Strike {
    /// Центр отметки на земле.
    pub center: Vec3,
    /// Направление пролёта в плане.
    pub dir: Vec3,
    /// Бомб в серии.
    bombs: usize,
    elapsed: f32,
    /// Самолёт уже появился.
    plane_spawned: bool,
    plane: Option<Entity>,
    shadow: Option<Entity>,
    dropped: usize,
    /// Сколько бомб уже взорвалось: отметка держится до последней.
    landed: usize,
    marks: Vec<Entity>,
    /// Кто навёл удар: взрывы бомб идут ему в счёт.
    by: Option<crate::player::Player>,
}

/// Удар вызван: отметка, самолёт и бомбы. Хост сетевой игры пересылает его клиентам.
#[derive(Message, Debug, Clone, Copy)]
pub struct AirstrikeCalled {
    pub center: Vec3,
    pub dir: Vec3,
    pub bombs: u32,
    pub delay: f32,
    /// Игрок, чей луноход выпустил: по нему счёт игрока (`player_stats`). `None` — не игрок.
    pub by: Option<crate::player::Player>,
}

/// Сегмент отметки на земле.
#[derive(Component)]
pub struct Mark {
    pub strike: Entity,
    /// Высота сегмента без пульсации: у рамки тонкая полоса, у сигнального дыма столб.
    base_height: f32,
}

/// Падающая бомба.
#[derive(Component)]
struct Bomb {
    velocity: Vec3,
    strike: Entity,
}

#[derive(Resource)]
struct AirstrikeAssets {
    cube: Handle<Mesh>,
    safe: Handle<StandardMaterial>,
    danger: Handle<StandardMaterial>,
    plane: Handle<StandardMaterial>,
    shadow: Handle<StandardMaterial>,
    bomb: Handle<StandardMaterial>,
    smoke: Handle<StandardMaterial>,
    sphere: Handle<Mesh>,
}

fn create_airstrike_assets(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    let glow = |materials: &mut Assets<StandardMaterial>, color: Color, e: LinearRgba| {
        materials.add(StandardMaterial {
            base_color: color,
            emissive: e,
            unlit: true,
            ..default()
        })
    };
    commands.insert_resource(AirstrikeAssets {
        cube: meshes.add(Cuboid::new(1.0, 1.0, 1.0)),
        sphere: meshes.add(Sphere::new(0.5).mesh().ico(1).unwrap()),
        safe: glow(&mut materials, Color::srgb(1.0, 0.85, 0.2), LinearRgba::rgb(3.0, 2.4, 0.3)),
        danger: glow(&mut materials, Color::srgb(1.0, 0.15, 0.1), LinearRgba::rgb(4.0, 0.4, 0.2)),
        plane: materials.add(Color::srgb(0.55, 0.6, 0.68)),
        shadow: materials.add(StandardMaterial {
            base_color: Color::srgba(0.0, 0.0, 0.0, 0.45),
            alpha_mode: AlphaMode::Blend,
            unlit: true,
            ..default()
        }),
        bomb: materials.add(Color::srgb(0.15, 0.16, 0.18)),
        smoke: glow(&mut materials, Color::srgb(1.0, 0.3, 0.6), LinearRgba::rgb(2.0, 0.5, 1.2)),
    });
}

/// Прямоугольник отметки в плане.
fn footprint(center: Vec3, dir: Vec3, bombs: usize) -> Footprint {
    Footprint {
        center: Vec2::new(center.x, center.z),
        // Локальная ось Z — вдоль пролёта.
        yaw: (dir.x).atan2(dir.z),
        half: Vec2::new(MARK_WIDTH * 0.5, mark_length(bombs) * 0.5),
    }
}

/// Выстрел авиаударом открывает режим наведения: заряд тратится только при ударе.
fn call_airstrike(
    mut rovers: Query<
        (&PlayerInput, &CurrentWeapon, &Inventory, &mut Targeting, &Health),
        (With<Rover>, Without<crate::coop::Downed>),
    >,
) {
    for (input, weapon, inventory, mut targeting, health) in &mut rovers {
        if targeting.open
            || !input.shot()
            || *weapon != CurrentWeapon::Airstrike
            || !inventory.usable(CurrentWeapon::Airstrike)
            || health.is_dead()
        {
            continue;
        }
        *targeting = Targeting {
            open: true,
            blend: targeting.blend,
            left: TARGET_SECONDS,
            turns: 0,
            scroll_cooldown: 0.0,
            just_opened: true,
        };
    }
}

/// Направление серии: от лунохода к прицелу, повёрнутое на `turns` шагов.
fn strike_dir(rover: Vec3, point: Vec3, turns: i32) -> Vec3 {
    let dir = (point - rover).with_y(0.0).normalize_or(Vec3::NEG_Z);
    Quat::from_rotation_y(turns as f32 * TURN_STEP) * dir
}

/// Наведение: поворот серии, подтверждение, отмена и удар по истечении времени.
fn aim_strike(
    real: Res<Time<Real>>,
    role: Option<Res<crate::netplay::NetRole>>,
    mut called: MessageWriter<AirstrikeCalled>,
    mut rovers: Query<
        (
            &Transform,
            &Health,
            &PlayerInput,
            &CurrentWeapon,
            &WeaponLevels,
            &mut Inventory,
            &mut Targeting,
            Has<crate::coop::Downed>,
            Option<&crate::player::Player>,
        ),
        With<Rover>,
    >,
) {
    for (rover, health, input, weapon, levels, mut inventory, mut targeting, downed, player) in &mut rovers {
        if !targeting.open {
            continue;
        }
        if health.is_dead()
            || downed
            || *weapon != CurrentWeapon::Airstrike
            || !inventory.usable(CurrentWeapon::Airstrike)
        {
            targeting.close();
            continue;
        }
        // Шаг ограничен: первый кадр после возврата из фона несёт всё время в фоне, и наведение
        // кончилось бы сбросом раньше, чем забег встанет на паузу.
        let dt = real.delta_secs().min(0.1);
        targeting.scroll_cooldown = (targeting.scroll_cooldown - dt).max(0.0);
        if input.weapon_step != 0 {
            targeting.turns += input.weapon_step;
        } else if input.scroll != 0.0 {
            if targeting.scroll_cooldown == 0.0 {
                targeting.turns += if input.scroll > 0.0 { 1 } else { -1 };
            }
            targeting.scroll_cooldown = SCROLL_COOLDOWN;
        }
        if input.cancel {
            targeting.close();
            continue;
        }
        let confirmed = !targeting.just_opened && input.shot();
        targeting.just_opened = false;
        targeting.left -= dt;
        if !confirmed && targeting.left > 0.0 {
            continue;
        }
        inventory.spend(CurrentWeapon::Airstrike);
        let level = upgrades::airstrike(levels.level(CurrentWeapon::Airstrike));
        let dir = strike_dir(rover.translation, input.aim, targeting.turns);
        for (center, dir, delay) in passes(level.pattern, input.aim, dir) {
            // Удар решает хост: у клиента он придёт событием.
            if role.as_ref().is_none_or(|role| role.authority()) {
                called.write(AirstrikeCalled { center, dir, bombs: level.bombs as u32, delay, by: player.copied() });
            }
        }
        targeting.close();
    }
}

/// Новый мир: режим наведения закрыт у всех, время обычное (его ставит `impact::reset_slowmo`).
fn reset_targeting(mut rebuilt: MessageReader<WorldRebuilt>, mut targeting: Query<&mut Targeting>) {
    if rebuilt.read().count() > 0 {
        for mut targeting in &mut targeting {
            *targeting = Targeting::default();
        }
    }
}

/// Переход в режим наведения и обратно по реальному времени. В одиночной игре режим своего
/// лунохода владеет скоростью времени, пока открыт или возвращается; в команде время не
/// трогается: другие игроки продолжают бой в обычном темпе. Пауза и выход из забега закрывают
/// режим без удара. Колесо оружия, открытое во время возврата, забирает скорость времени себе:
/// иначе последний кадр возврата ставил обычную скорость под открытым колесом.
fn blend_targeting(
    real: Res<Time<Real>>,
    state: Res<State<GameState>>,
    count: Res<PlayerCount>,
    wheel: Option<Res<crate::weapon_wheel::Wheel>>,
    mut time: ResMut<Time<Virtual>>,
    mut rovers: Query<(&mut Targeting, Has<LocalPlayer>)>,
) {
    let owns_time = !count.team();
    let wheel_open = wheel.is_some_and(|w| w.open);
    for (mut targeting, local) in &mut rovers {
        let owns_time = owns_time && local;
        if *state.get() != GameState::Playing {
            if targeting.active() {
                *targeting = Targeting::default();
                if owns_time {
                    time.set_relative_speed(1.0);
                }
            }
            continue;
        }
        if !targeting.active() {
            continue;
        }
        let step = real.delta_secs() / BLEND_SECONDS;
        targeting.blend = if targeting.open {
            (targeting.blend + step).min(1.0)
        } else {
            (targeting.blend - step).max(0.0)
        };
        if owns_time && (targeting.open || !wheel_open) {
            let k = targeting.blend * targeting.blend * (3.0 - 2.0 * targeting.blend);
            time.set_relative_speed(1.0 + (TARGET_TIME - 1.0) * k);
        }
    }
}

/// Отметка будущего удара под прицелом: красная, если задевает луноход. Сегменты не пересоздаются
/// каждый кадр, а переставляются: лишние удаляются, недостающие добавляются.
#[allow(clippy::too_many_arguments)]
fn preview_strike(
    mut commands: Commands,
    assets: Res<AirstrikeAssets>,
    terrain: Res<Terrain>,
    rover: Single<(&Transform, &Targeting, &crate::aim::AimPoint, &WeaponLevels), With<LocalPlayer>>,
    mut shown: Query<(Entity, &mut Transform, &mut MeshMaterial3d<StandardMaterial>), (With<Preview>, Without<LocalPlayer>)>,
) {
    let (rover, targeting, aim, levels) = *rover;
    let mut wanted = Vec::new();
    if targeting.open {
        let level = upgrades::airstrike(levels.level(CurrentWeapon::Airstrike));
        let dir = strike_dir(rover.translation, aim.position, targeting.turns);
        let me = Vec2::new(rover.translation.x, rover.translation.z);
        for (center, dir, _) in passes(level.pattern, aim.position, dir) {
            let inside = footprint(center, dir, level.bombs).distance(me) < 1.5;
            let material = if inside { &assets.danger } else { &assets.safe };
            wanted.extend(outline(&terrain, center, dir, level.bombs).into_iter().map(|t| (t, material)));
        }
    }
    let mut wanted = wanted.into_iter();
    for (entity, mut transform, mut material) in &mut shown {
        let Some((place, look)) = wanted.next() else {
            commands.entity(entity).despawn();
            continue;
        };
        transform.set_if_neq(place);
        if material.0 != *look {
            material.0 = look.clone();
        }
    }
    for (transform, material) in wanted {
        commands.spawn((
            Preview,
            RunScoped,
            NotShadowCaster,
            Mesh3d(assets.cube.clone()),
            MeshMaterial3d(material.clone()),
            transform,
        ));
    }
}

/// Полоса оставшегося времени и подсказка внизу экрана, пока открыт режим.
fn show_targeting_ui(
    mut commands: Commands,
    targeting: Single<&Targeting, With<LocalPlayer>>,
    ui: Query<Entity, With<TargetingUi>>,
    mut bar: Query<&mut Node, With<TargetingBar>>,
) {
    if !targeting.open {
        for entity in &ui {
            commands.entity(entity).despawn();
        }
        return;
    }
    if let Ok(mut node) = bar.single_mut() {
        node.width = Val::Percent(100.0 * (targeting.left / TARGET_SECONDS).clamp(0.0, 1.0));
        return;
    }
    let hint = DeviceHint::new(
        "CLICK - STRIKE     WHEEL - TURN     RIGHT CLICK / ESC - CANCEL",
        "{FIRE} - STRIKE     {BUMPERS} - TURN     {B} - CANCEL",
    )
    .with_touch("DRAG - MOVE     TWO FINGERS OR < > - TURN");
    commands
        .spawn((
            TargetingUi,
            RunScoped,
            crate::hud::SafeAnchor { top: Some(80.0), ..default() },
            Node {
                position_type: PositionType::Absolute,
                left: Val::Percent(10.0),
                right: Val::Percent(10.0),
                // Сверху, под временем забега: внизу субтитры штаба.
                top: Val::Px(80.0),
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::Center,
                row_gap: Val::Px(8.0),
                ..default()
            },
        ))
        .with_children(|ui| {
            ui.spawn((
                Text::new("AIRSTRIKE - CHOOSE TARGET"),
                TextFont {
                    font_size: FontSize::Px(24.0),
                    ..default()
                },
                TextColor(Color::srgb(1.0, 0.85, 0.2)),
            ));
            ui.spawn((
                Node {
                    width: Val::Percent(100.0),
                    height: Val::Px(8.0),
                    ..default()
                },
                BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.5)),
            ))
            .with_children(|track| {
                track.spawn((
                    TargetingBar,
                    Node {
                        width: Val::Percent(100.0),
                        height: Val::Percent(100.0),
                        ..default()
                    },
                    BackgroundColor(Color::srgb(1.0, 0.85, 0.2)),
                ));
            });
            ui.spawn((
                Text::new(hint.keys.clone()),
                TextFont {
                    font_size: FontSize::Px(18.0),
                    ..default()
                },
                TextColor(Color::srgb(0.85, 0.85, 0.85)),
                hint,
            ));
        });
}

/// Сегменты контура отметки на рельефе.
fn outline(terrain: &Terrain, center: Vec3, dir: Vec3, bombs: usize) -> Vec<Transform> {
    let rect = footprint(center, dir, bombs);
    let h = rect.half;
    let segments = MARK_SEGMENTS * bombs / BOMBS;
    let edges = [
        (Vec2::new(-h.x, -h.y), Vec2::new(-h.x, h.y), segments),
        (Vec2::new(h.x, -h.y), Vec2::new(h.x, h.y), segments),
        (Vec2::new(-h.x, -h.y), Vec2::new(h.x, -h.y), 2),
        (Vec2::new(-h.x, h.y), Vec2::new(h.x, h.y), 2),
    ];
    let mut out = Vec::new();
    for (a, b, count) in edges {
        for i in 0..count {
            let p0 = a.lerp(b, i as f32 / count as f32);
            let p1 = a.lerp(b, (i as f32 + 0.7) / count as f32);
            let (w0, w1) = (rect.to_world(p0), rect.to_world(p1));
            let mid = (w0 + w1) * 0.5;
            let along = (w1 - w0).extend(0.0);
            let y = terrain.height_at(mid.x, mid.y) + 0.15;
            out.push(
                Transform::from_xyz(mid.x, y, mid.y)
                    .with_rotation(Quat::from_rotation_y((-along.y).atan2(along.x)))
                    .with_scale(Vec3::new((w1 - w0).length(), 0.15, 0.35)),
            );
        }
    }
    out
}

/// Удар: отметка на земле по контуру, сигнальный дым и сам [`Strike`].
/// Вызванные удары — в мир: отметка и самолёт.
fn spawn_strikes(mut commands: Commands, mut called: MessageReader<AirstrikeCalled>, assets: Res<AirstrikeAssets>, terrain: Res<Terrain>) {
    for strike in called.read() {
        spawn_strike(&mut commands, &assets, &terrain, strike.center, strike.dir, strike.bombs as usize, strike.delay, strike.by);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_strike(
    commands: &mut Commands,
    assets: &AirstrikeAssets,
    terrain: &Terrain,
    center: Vec3,
    dir: Vec3,
    bombs: usize,
    delay: f32,
    by: Option<crate::player::Player>,
) {
    let strike = commands.spawn(RunScoped).id();
    // Отметка: сегменты по контуру прямоугольника, каждый на рельефе.
    let mut marks: Vec<Entity> = outline(terrain, center, dir, bombs)
        .into_iter()
        .map(|transform| {
            commands
                .spawn((
                    Mark {
                        strike,
                        base_height: 0.15,
                    },
                    RunScoped,
                    NotShadowCaster,
                    Mesh3d(assets.cube.clone()),
                    MeshMaterial3d(assets.safe.clone()),
                    transform,
                ))
                .id()
        })
        .collect();
    // Сигнальный дым — светящийся столб в центре.
    marks.push(
        commands
            .spawn((
                Mark {
                    strike,
                    base_height: 3.0,
                },
                RunScoped,
                NotShadowCaster,
                Mesh3d(assets.sphere.clone()),
                MeshMaterial3d(assets.smoke.clone()),
                Transform::from_xyz(center.x, center.y + 1.5, center.z).with_scale(Vec3::new(0.8, 3.0, 0.8)),
            ))
            .id(),
    );
    commands.entity(strike).insert(Strike {
        center,
        dir,
        bombs,
        elapsed: -delay,
        plane_spawned: false,
        plane: None,
        shadow: None,
        dropped: 0,
        landed: 0,
        marks,
        by,
    });
}

/// Отметка пульсирует и краснеет, если свой луноход внутри неё.
fn pulse_marks(
    time: Res<Time>,
    assets: Res<AirstrikeAssets>,
    strikes: Query<&Strike>,
    rover: Single<&Transform, (With<Rover>, With<LocalPlayer>, Without<Mark>)>,
    mut marks: Query<(&Mark, &mut Transform, &mut MeshMaterial3d<StandardMaterial>), Without<Rover>>,
) {
    let pulse = 1.0 + (time.elapsed_secs() * 10.0).sin() * 0.25;
    for (mark, mut transform, mut material) in &mut marks {
        let Ok(strike) = strikes.get(mark.strike) else {
            continue;
        };
        let inside = footprint(strike.center, strike.dir, strike.bombs).distance(Vec2::new(rover.translation.x, rover.translation.z)) < 1.5;
        let wanted = if inside { &assets.danger } else { &assets.safe };
        if material.0 != *wanted {
            material.0 = wanted.clone();
        }
        transform.scale.y = mark.base_height * pulse;
    }
}

/// Самолёт заходит, пролетает над отметкой и сбрасывает бомбы над её точками.
fn run_strikes(
    mut commands: Commands,
    time: Res<Time>,
    terrain: Res<Terrain>,
    assets: Res<AirstrikeAssets>,
    mut strikes: Query<(Entity, &mut Strike)>,
    mut transforms: Query<&mut Transform>,
) {
    let dt = time.delta_secs();
    for (entity, mut strike) in &mut strikes {
        let approach = approach(strike.bombs);
        strike.elapsed += dt;
        if strike.elapsed < DELAY {
            continue;
        }
        let flown = (strike.elapsed - DELAY) * PLANE_SPEED - approach;
        let ground = strike.center + strike.dir * flown;
        let plane_pos = Vec3::new(ground.x, strike.center.y + PLANE_HEIGHT, ground.z);
        let rotation = Quat::from_rotation_arc(Vec3::NEG_Z, strike.dir);
        if !strike.plane_spawned {
            strike.plane_spawned = true;
            let plane = commands
                .spawn((
                    RunScoped,
                    Transform::from_translation(plane_pos)
                        .with_rotation(rotation)
                        .with_scale(Vec3::splat(PLANE_SCALE)),
                    Visibility::default(),
                ))
                .with_children(|p| {
                    // Фюзеляж, крылья, хвост.
                    for (offset, scale) in [
                        (Vec3::ZERO, Vec3::new(1.4, 1.2, 9.0)),
                        (Vec3::new(0.0, 0.0, 0.5), Vec3::new(12.0, 0.3, 2.4)),
                        (Vec3::new(0.0, 1.0, 4.0), Vec3::new(0.3, 2.2, 1.6)),
                        (Vec3::new(0.0, 0.2, 4.0), Vec3::new(4.5, 0.25, 1.2)),
                    ] {
                        p.spawn((
                            Mesh3d(assets.cube.clone()),
                            MeshMaterial3d(assets.plane.clone()),
                            Transform::from_translation(offset).with_scale(scale),
                        ));
                    }
                })
                .id();
            let shadow = commands
                .spawn((
                    RunScoped,
                    NotShadowCaster,
                    Mesh3d(assets.cube.clone()),
                    MeshMaterial3d(assets.shadow.clone()),
                    Transform::default(),
                ))
                .id();
            strike.plane = Some(plane);
            strike.shadow = Some(shadow);
        }
        if let Some(mut t) = strike.plane.and_then(|p| transforms.get_mut(p).ok()) {
            t.translation = plane_pos;
            t.rotation = rotation;
        }
        if let Some(mut t) = strike.shadow.and_then(|p| transforms.get_mut(p).ok()) {
            let y = terrain.height_at(plane_pos.x, plane_pos.z) + 0.1;
            *t = Transform::from_xyz(plane_pos.x, y, plane_pos.z)
                .with_rotation(rotation)
                .with_scale(Vec3::new(10.0 * PLANE_SCALE, 0.05, 8.0 * PLANE_SCALE));
        }
        // Бомба сбрасывается над своей точкой отметки с упреждением на падение. Высота падения —
        // до рельефа под этой точкой: на склоне бомба падает дольше или короче, чем над центром.
        while strike.dropped < strike.bombs {
            let along = bomb_offset(strike.dropped, strike.bombs);
            let target = strike.center + strike.dir * along;
            let fall = PLANE_HEIGHT - BOMB_BELOW + strike.center.y - terrain.height_at(target.x, target.z);
            let drop_at = along - PLANE_SPEED * (2.0 * fall.max(1.0) / GRAVITY).sqrt();
            if flown < drop_at {
                break;
            }
            strike.dropped += 1;
            // Точка сброса пройдена посреди кадра: бомба уже падает столько, сколько самолёт летел
            // от неё. Иначе в долгом кадре соседние бомбы падали из одной точки в одно место.
            let since = (flown - drop_at) / PLANE_SPEED;
            commands.spawn((
                Bomb {
                    velocity: strike.dir * PLANE_SPEED - Vec3::Y * GRAVITY * since,
                    strike: entity,
                },
                RunScoped,
                Mesh3d(assets.sphere.clone()),
                MeshMaterial3d(assets.bomb.clone()),
                Transform::from_translation(plane_pos - Vec3::Y * (BOMB_BELOW + 0.5 * GRAVITY * since * since))
                    .with_scale(Vec3::new(0.7, 0.7, 1.4)),
            ));
        }
        if flown > approach {
            for e in [strike.plane.take(), strike.shadow.take()].into_iter().flatten() {
                commands.entity(e).try_despawn();
            }
        }
        // Отметка и сам удар живут, пока не упала последняя бомба.
        if strike.landed >= strike.bombs {
            for mark in strike.marks.drain(..) {
                commands.entity(mark).try_despawn();
            }
            if strike.plane.is_none() {
                commands.entity(entity).despawn();
            }
        }
    }
}

/// Бомбы падают по баллистике и взрываются о землю: точка касания — там, где путь за кадр
/// пересёк рельеф, а не конец шага, иначе в долгом кадре бомба взрывалась на метры дальше.
fn drop_bombs(
    mut commands: Commands,
    time: Res<Time>,
    terrain: Res<Terrain>,
    mut bombs: Query<(Entity, &mut Transform, &mut Bomb)>,
    mut strikes: Query<&mut Strike>,
    mut explosions: MessageWriter<Explosion>,
    role: Option<Res<crate::netplay::NetRole>>,
) {
    let dt = time.delta_secs();
    let authority = role.is_none_or(|role| role.authority());
    for (entity, mut transform, mut bomb) in &mut bombs {
        let from = transform.translation;
        // Шаг по параболе точно, без накопления ошибки в долгих кадрах.
        transform.translation += bomb.velocity * dt - Vec3::Y * (0.5 * GRAVITY * dt * dt);
        bomb.velocity.y -= GRAVITY * dt;
        transform.rotation = Quat::from_rotation_arc(Vec3::NEG_Z, bomb.velocity.normalize_or(Vec3::NEG_Y));
        let to = transform.translation;
        let below = to.y - terrain.height_at(to.x, to.z);
        if below <= 0.0 {
            let above = (from.y - terrain.height_at(from.x, from.z)).max(0.0);
            let p = from.lerp(to, above / (above - below).max(1e-6));
            let ground = terrain.height_at(p.x, p.z);
            commands.entity(entity).despawn();
            let mut by = None;
            if let Ok(mut strike) = strikes.get_mut(bomb.strike) {
                strike.landed += 1;
                by = strike.by;
            }
            if !authority {
                continue;
            }
            explosions.write(Explosion {
                position: Vec3::new(p.x, ground, p.z),
                radius: BOMB_RADIUS,
                power: BOMB_POWER,
                source_team: Team::Player,
                by,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Скорость времени после кадра с открытым наведением у своего лунохода при `players` игроках.
    fn speed_while_targeting(players: u8) -> f32 {
        let mut app = App::new();
        app.add_plugins(bevy::state::app::StatesPlugin)
            .init_state::<GameState>()
            .insert_resource(PlayerCount(players))
            .init_resource::<Time<Real>>()
            .init_resource::<Time<Virtual>>()
            .add_systems(Update, blend_targeting);
        app.world_mut().resource_mut::<NextState<GameState>>().set(GameState::Playing);
        app.update();
        app.world_mut().spawn((LocalPlayer, Targeting { open: true, blend: 1.0, ..default() }));
        app.update();
        app.world().resource::<Time<Virtual>>().relative_speed()
    }

    #[test]
    fn наведение_замедляет_время_только_в_одиночной_игре() {
        assert!((speed_while_targeting(1) - TARGET_TIME).abs() < 1e-5);
        assert_eq!(speed_while_targeting(2), 1.0);
    }

    /// Самолёт появляется раньше точки сброса первой бомбы, и в первом кадре не падает ни одна.
    #[test]
    fn второй_уровень_крест_третий_решётка() {
        use crate::upgrades::{StrikePattern, airstrike};
        let dir = Vec3::NEG_Z;
        assert_eq!(airstrike(2).pattern, StrikePattern::Cross);
        assert_eq!(airstrike(3).pattern, StrikePattern::Grid);
        let cross = passes(StrikePattern::Cross, Vec3::ZERO, dir);
        assert_eq!(cross.len(), 2);
        assert!(cross[0].1.dot(cross[1].1).abs() < 1e-5 && cross.iter().all(|p| p.0 == Vec3::ZERO));
        // Решётка: две полосы вдоль и две поперёк, параллельные разнесены на GRID_GAP.
        let grid = passes(StrikePattern::Grid, Vec3::ZERO, dir);
        assert_eq!(grid.len(), 4);
        assert!(grid[0].1 == grid[1].1 && grid[2].1 == grid[3].1 && grid[0].1.dot(grid[2].1).abs() < 1e-5);
        assert!((grid[0].0.distance(grid[1].0) - GRID_GAP).abs() < 1e-4);
        assert!((grid[2].0.distance(grid[3].0) - GRID_GAP).abs() < 1e-4);
    }

    #[derive(Resource, Default)]
    struct Blasts(Vec<Vec3>);

    fn collect_blasts(mut explosions: MessageReader<Explosion>, mut blasts: ResMut<Blasts>) {
        blasts.0.extend(explosions.read().map(|e| e.position));
    }

    /// Взрывы серии из `bombs` бомб над рельефом с сидом 7 при шаге кадра `dt` и точки, куда метили.
    fn strike_blasts(dt: f32, bombs: usize) -> (Vec<Vec3>, Vec<Vec3>) {
        let terrain = Terrain::new(7);
        let at = Vec2::new(37.0, -52.0);
        let center = Vec3::new(at.x, terrain.height_at(at.x, at.y), at.y);
        let dir = Vec3::new(0.6, 0.0, 0.8);
        let targets = (0..bombs).map(|i| center + dir * bomb_offset(i, bombs)).collect();
        let mut app = App::new();
        app.insert_resource(terrain)
            .init_resource::<Time>()
            .init_resource::<Blasts>()
            .insert_resource(AirstrikeAssets {
                cube: Handle::default(),
                safe: Handle::default(),
                danger: Handle::default(),
                plane: Handle::default(),
                shadow: Handle::default(),
                bomb: Handle::default(),
                smoke: Handle::default(),
                sphere: Handle::default(),
            })
            .add_message::<AirstrikeCalled>()
            .add_message::<Explosion>()
            .add_systems(Update, (spawn_strikes, run_strikes, drop_bombs, collect_blasts).chain());
        app.world_mut().write_message(AirstrikeCalled { center, dir, bombs: bombs as u32, delay: 0.0, by: None });
        for _ in 0..(12.0 / dt) as usize {
            app.world_mut().resource_mut::<Time>().advance_by(std::time::Duration::from_secs_f32(dt));
            app.update();
        }
        (app.world_mut().remove_resource::<Blasts>().unwrap().0, targets)
    }

    #[test]
    fn бомбы_ложатся_в_свои_точки_и_на_склоне_и_в_долгом_кадре() {
        for dt in [1.0 / 60.0, 0.1] {
            let (blasts, targets) = strike_blasts(dt, BOMBS);
            assert_eq!(blasts.len(), BOMBS, "шаг {dt}");
            for (blast, target) in blasts.iter().zip(&targets) {
                let miss = blast.xz().distance(target.xz());
                assert!(miss < 1.0, "шаг {dt}: взрыв {blast} от точки {target} в {miss} м");
            }
        }
    }

    #[test]
    fn plane_appears_before_the_first_drop_point() {
        let lead = PLANE_SPEED * fall_time();
        for bombs in [BOMBS, upgrades::airstrike(2).bombs, upgrades::airstrike(3).bombs] {
            let flown_at_start = -approach(bombs);
            assert!(flown_at_start + lead < bomb_offset(0, bombs));
            // Бомбы сбрасываются по очереди с шагом по пролёту, а не все сразу.
            assert!(bomb_offset(1, bombs) - bomb_offset(0, bombs) > 0.0);
            // Серия симметрична относительно точки прицела: линии крест-накрест пересекаются в ней.
            assert!((bomb_offset(0, bombs) + bomb_offset(bombs - 1, bombs)).abs() < 1e-4);
        }
        assert!(approach(BOMBS) >= 110.0, "{}", approach(BOMBS));
        assert_eq!(mark_length(BOMBS), 30.0);
    }
}
