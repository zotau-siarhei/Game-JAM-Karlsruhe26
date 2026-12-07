//! Портреты врагов в таблице сравнения игроков (`run::draw_game_over`): живые 3D-модели, которые
//! медленно поворачиваются.
//!
//! Модели всех типов врагов из счёта (`player_stats::KILL_NAMES`) стоят в ряд далеко над миром, на
//! своём слое [`LAYER`]. Их снимает одна камера издалека с узким углом (почти без перспективы; не
//! ортографическая — у неё свой конвейер моделей, не прогретый) в одну картинку [`Portraits`]:
//! клетка `i` — портрет типа `i`, интерфейс вырезает её прямоугольником ([`Portraits::rect`]).
//! Свет — свой, только на этом слое: солнце портретов не освещает и тени для их камеры не считает
//! (у света и камеры разные слои), а свет портретов не трогает мир.
//!
//! Сцена живёт, только пока открыт экран конца забега с таблицей, и в ней только типы, чьи столбцы
//! есть в таблице (`stats_table::kind_shown`): никого не убили — нет ни моделей, ни камеры.
//! Сглаживание, HDR и тональная коррекция камеры — как у камеры игры: конвейеры моделей те же,
//! прогретые (`prewarm`).

use bevy::camera::RenderTarget;
use bevy::camera::visibility::RenderLayers;
use bevy::prelude::*;
use bevy::render::render_resource::TextureFormat;

use crate::camera::GameCamera;
use crate::frame::GameSet;
use crate::models::Models;
use crate::player_stats::{KILL_KINDS, PlayerStats};
use crate::run::GameState;

/// Слой портретов: его видит только камера портретов и её свет.
pub const LAYER: usize = 3;

/// Сторона клетки портрета, пикселей.
const CELL_PX: u32 = 160;
/// Шаг между моделями в ряду, м: клетка кадра.
const CELL_M: f32 = 10.0;
/// Доля клетки, которую занимает модель.
const FILL: f32 = 0.78;
/// Где стоит ряд: высоко над миром, туда не долетает ничего из забега.
const STAGE: Vec3 = Vec3::new(0.0, 4000.0, 0.0);
/// Скорость поворота, рад/с.
const SPIN: f32 = 0.45;
/// Наклон взгляда камеры сверху, рад.
const PITCH: f32 = 0.42;
/// Расстояние камеры до ряда, м: издалека узкий угол почти не искажает клетки.
const DISTANCE: f32 = 400.0;

/// Картинка с портретами всех типов врагов в ряд.
#[derive(Resource)]
pub struct Portraits {
    pub image: Handle<Image>,
}

impl Portraits {
    /// Прямоугольник портрета типа `kind` в картинке.
    pub fn rect(kind: usize) -> Rect {
        let s = CELL_PX as f32;
        Rect::new(kind as f32 * s, 0.0, (kind + 1) as f32 * s, s)
    }
}

/// Сцена портретов: камера, свет и ряд моделей. Удаляется вся сразу.
#[derive(Component)]
struct Stage;

/// Подставка одного портрета: поворачивается.
#[derive(Component)]
struct Stand;

/// Модель на подставке: её масштаб и сдвиг подбираются под клетку ([`fit`]).
#[derive(Component)]
struct Body;

/// Плагин портретов.
pub struct PortraitsPlugin;

impl Plugin for PortraitsPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Startup, create_image).add_systems(
            Update,
            (stage, (spin, fit, put_on_layer))
                .chain()
                .in_set(GameSet::Presentation),
        );
    }
}

fn create_image(mut commands: Commands, mut images: ResMut<Assets<Image>>) {
    let image = Image::new_target_texture(
        CELL_PX * KILL_KINDS as u32,
        CELL_PX,
        TextureFormat::Rgba8UnormSrgb,
        None,
    );
    commands.insert_resource(Portraits {
        image: images.add(image),
    });
}

/// Портреты нужны, пока открыт экран конца забега с таблицей: в забеге больше одного игрока.
pub fn wanted(state: &GameState, stats: &PlayerStats) -> bool {
    *state == GameState::GameOver && stats.present().count() > 1
}

/// Ставит сцену портретов на экране конца забега с таблицей и убирает её после.
#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn stage(
    mut commands: Commands,
    state: Res<State<GameState>>,
    stats: Res<PlayerStats>,
    portraits: Res<Portraits>,
    staged: Query<Entity, With<Stage>>,
    game_camera: Query<
        (
            &bevy::render::view::Msaa,
            Has<bevy::camera::Hdr>,
            Option<&bevy::core_pipeline::tonemapping::Tonemapping>,
            Option<&bevy::light::ShadowFilteringMethod>,
        ),
        With<GameCamera>,
    >,
    mut models: Models,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut fallback: Local<Option<(Handle<Mesh>, Handle<StandardMaterial>)>>,
    mut staged_kinds: Local<u8>,
) {
    if !state.is_changed() && !stats.is_changed() {
        return;
    }
    // Типы со столбцом в таблице: бит `i` — тип `i`. Портрет без столбца рисовался бы впустую.
    let want = wanted(state.get(), &stats);
    let mut kinds = if want {
        (0..KILL_KINDS).filter(|&kind| crate::stats_table::kind_shown(&stats, kind)).fold(0u8, |m, k| m | 1 << k)
    } else {
        0
    };
    // Таблица уже нарисована: её портреты остаются, даже если счёт потом пришёл другой.
    if want && !staged.is_empty() {
        kinds |= *staged_kinds;
    }
    if !staged.is_empty() && kinds == *staged_kinds {
        return;
    }
    // Счёт после открытия экрана мог измениться (итог от хоста): сцена ставится заново.
    for entity in &staged {
        commands.entity(entity).despawn();
    }
    *staged_kinds = kinds;
    if kinds == 0 {
        return;
    }
    let layer = RenderLayers::layer(LAYER);
    let center = STAGE + Vec3::X * CELL_M * (KILL_KINDS - 1) as f32 * 0.5;
    let view = Vec3::new(0.0, PITCH.sin(), PITCH.cos());
    let mut camera = commands.spawn((
        Stage,
        Camera3d::default(),
        Camera {
            order: -1,
            clear_color: ClearColorConfig::Custom(Color::NONE),
            ..default()
        },
        RenderTarget::Image(portraits.image.clone().into()),
        Projection::Perspective(PerspectiveProjection {
            fov: 2.0 * (CELL_M * 0.5 / DISTANCE).atan(),
            aspect_ratio: KILL_KINDS as f32,
            near: DISTANCE - CELL_M * 3.0,
            far: DISTANCE + CELL_M * 3.0,
            ..default()
        }),
        Transform::from_translation(center + view * DISTANCE).looking_at(center, Vec3::Y),
        layer.clone(),
    ));
    // Сглаживание, HDR и тональная коррекция — как у камеры игры: те же конвейеры моделей.
    if let Some((msaa, hdr, tonemapping, filter)) = game_camera.iter().next() {
        camera.insert(*msaa);
        if hdr {
            camera.insert(bevy::camera::Hdr);
        }
        if let Some(tonemapping) = tonemapping {
            camera.insert(*tonemapping);
        }
        if let Some(filter) = filter {
            camera.insert(*filter);
        }
    }
    commands.spawn((
        Stage,
        DirectionalLight {
            illuminance: 9000.0,
            shadow_maps_enabled: false,
            ..default()
        },
        Transform::from_translation(center + Vec3::new(-0.6, 1.0, 0.9)).looking_at(center, Vec3::Y),
        layer.clone(),
    ));
    let fallback = fallback
        .get_or_insert_with(|| {
            (
                meshes.add(Cylinder::new(0.5, 0.3)),
                materials.add(StandardMaterial {
                    base_color: Color::srgb(0.15, 0.15, 0.16),
                    ..default()
                }),
            )
        })
        .clone();
    for kind in (0..KILL_KINDS).filter(|kind| kinds & 1 << kind != 0) {
        let at = STAGE + Vec3::X * kind as f32 * CELL_M;
        commands
            .spawn((
                Stage,
                Stand,
                // Носом к камере вполоборота: сразу видно, кто это.
                Transform::from_translation(at)
                    .with_rotation(Quat::from_rotation_y(0.6 + kind as f32 * 0.9)),
                Visibility::default(),
                layer.clone(),
            ))
            .with_children(|stand| {
                stand
                    .spawn((
                        Body,
                        Transform::default(),
                        Visibility::default(),
                        layer.clone(),
                    ))
                    .with_children(|body| match kind {
                        0 | 1 | 4 | 5 => {
                            crate::enemy::spawn_portrait(body, &mut models, kind, fallback.clone())
                        }
                        2 => crate::tank_look::spawn_portrait(body, &mut models, false),
                        3 => crate::tank_look::spawn_portrait(body, &mut models, true),
                        _ => crate::boss::spawn_portrait(body, &mut models),
                    });
            });
    }
}

/// Подставки поворачиваются по реальному времени: экран конца забега идёт и на паузе времени.
fn spin(real: Res<Time<Real>>, mut stands: Query<&mut Transform, With<Stand>>) {
    for mut transform in &mut stands {
        transform.rotate_y(SPIN * real.delta_secs());
    }
}

/// Модель вписывается в клетку: по её границам (`Aabb` частей) масштаб и сдвиг тела, чтобы
/// мелкий дрон и огромный босс были одного размера. Части модели грузятся позже — пересчёт каждый кадр.
fn fit(
    stands: Query<(&GlobalTransform, &Children), With<Stand>>,
    mut bodies: Query<&mut Transform, With<Body>>,
    descendants: Query<&Children>,
    parts: Query<(&GlobalTransform, &bevy::camera::primitives::Aabb)>,
) {
    for (stand_global, children) in &stands {
        let Some(&body) = children.first() else {
            continue;
        };
        let Ok(body_transform) = bodies.get(body) else {
            continue;
        };
        let (scale, offset) = (body_transform.scale.x.max(1e-4), body_transform.translation);
        let to_stand = stand_global.affine().inverse();
        let (mut min, mut max) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
        let mut radius: f32 = 0.0;
        for part in descendants.iter_descendants(body) {
            let Ok((global, aabb)) = parts.get(part) else {
                continue;
            };
            let (c, h) = (Vec3::from(aabb.center), Vec3::from(aabb.half_extents));
            for corner in 0..8 {
                let sign = Vec3::new(
                    if corner & 1 == 0 { -1.0 } else { 1.0 },
                    if corner & 2 == 0 { -1.0 } else { 1.0 },
                    if corner & 4 == 0 { -1.0 } else { 1.0 },
                );
                // В системе тела без его масштаба и сдвига: границы самой модели.
                let p = (to_stand.transform_point3(global.transform_point(c + h * sign)) - offset)
                    / scale;
                min = min.min(p);
                max = max.max(p);
                radius = radius.max(p.xz().length());
            }
        }
        if min.x > max.x {
            continue;
        }
        // Модель вертится: по горизонтали — поперечник круга, по вертикали — высота.
        let size = (radius * 2.0).max(max.y - min.y).max(0.1);
        let fit = CELL_M * FILL / size;
        let middle = Vec3::new(0.0, (min.y + max.y) * 0.5, 0.0);
        let wanted = Transform::from_translation(-middle * fit).with_scale(Vec3::splat(fit));
        if let Ok(mut transform) = bodies.get_mut(body)
            && (transform.scale.x - fit).abs() > 1e-3 * fit
        {
            *transform = wanted;
        }
    }
}

/// Части моделей сцены, появившиеся позже (сцена glTF), получают слой портретов. Силуэты теней
/// (`lod::SHADOW_LAYER`) остаются на своём слое: их видит только солнце.
#[allow(clippy::type_complexity)]
fn put_on_layer(
    mut commands: Commands,
    stands: Query<Entity, With<Stand>>,
    descendants: Query<&Children>,
    unlayered: Query<(), (Without<RenderLayers>, Or<(With<Mesh3d>, With<Visibility>)>)>,
) {
    for stand in &stands {
        for part in descendants.iter_descendants(stand) {
            if unlayered.contains(part) {
                commands.entity(part).insert(RenderLayers::layer(LAYER));
            }
        }
    }
}
