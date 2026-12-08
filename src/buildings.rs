//! Дома в сцене: сущности создаются, когда весь рельеф под домом загружен, и удаляются
//! вместе с ним. Состояние дома живёт в [`Settlements`], сущность ссылается на него через [`House`].

use std::collections::HashMap;

use bevy::prelude::*;

use crate::combat::{Damage, Died, Health, Team, blast_damage};
use crate::collapse::{CollapseHouse, RUIN_LEVEL};
use crate::fragments::ModelPieces;
use crate::subsidence::Collapsing;
use crate::explosion::Explosion;
use crate::models::{ModelShade, Models};
use crate::camera::Focus;
use crate::frame::{GameSet, RunMessages};
use crate::obstacles::{Obstacle, Shape};
use crate::run::{RunScoped, WorldRebuilt};
use crate::settlements::{
    HouseId, HouseKind, HouseState, HouseStatus, ROOF_COLORS, Settlements,
    WALL_COLORS, region_of,
};
use crate::terrain::{self, CHUNK_SIZE, LOAD_RADIUS, Terrain, VisibleChunks, chunk_coord_at};

/// На сколько стены уходят ниже самой низкой точки рельефа под домом, м.
const FOUNDATION_DEPTH: f32 = 1.5;

/// Свес крыши за стены, м.
const ROOF_OVERHANG: f32 = 0.4;

/// Высота двускатной крыши, м: у домика и у двухэтажного дома.
const HUT_ROOF_HEIGHT: f32 = 2.0;
const TWO_STORY_ROOF_HEIGHT: f32 = 2.6;

/// Толщина плоской крыши барака, м.
const FLAT_ROOF_THICKNESS: f32 = 0.4;

/// Светлые и неброские стены: побелка, кремовая и песочная штукатурка, серый камень, охра,
/// некрашеное дерево.
const WALL_PALETTE: [Color; WALL_COLORS] = [
    Color::srgb(0.93, 0.91, 0.85),
    Color::srgb(0.90, 0.84, 0.70),
    Color::srgb(0.82, 0.74, 0.60),
    Color::srgb(0.76, 0.76, 0.73),
    Color::srgb(0.86, 0.77, 0.56),
    Color::srgb(0.66, 0.53, 0.40),
];

/// Земные крыши: терракотовая и бурая черепица, серый и тёмный шифер, оцинкованная жесть.
/// Черепица приглушённая: чистый красный оставлен для опасностей.
const ROOF_PALETTE: [Color; ROOF_COLORS] = [
    Color::srgb(0.66, 0.38, 0.26),
    Color::srgb(0.47, 0.30, 0.22),
    Color::srgb(0.42, 0.44, 0.47),
    Color::srgb(0.27, 0.31, 0.37),
    Color::srgb(0.62, 0.66, 0.69),
];

/// Цвет двери и трубы.
const TRIM_COLOR: Color = Color::srgb(0.25, 0.18, 0.14);

/// Подключает появление домов в сцене.
pub struct BuildingsPlugin;

impl Plugin for BuildingsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<SpawnedHouses>()
            .add_run_message::<BreakDoor>()
            .add_systems(Startup, create_house_assets)
            .add_run_message::<BuildingDestroyed>()
            .add_run_message::<HouseRuined>()
            .add_run_message::<RegionHouses>()
            .add_run_message::<RegionReplaced>()
            .add_systems(
                Update,
                (
                    forget_spawned_houses.in_set(GameSet::Reset),
                    wobble_houses.in_set(GameSet::SimulationShared),
                    (break_doors, blast_houses, react_to_hits).chain().run_if(crate::netplay::authority).in_set(GameSet::Damage),
                    (remember_house_health, destroy_houses).chain().in_set(GameSet::Death),
                    (houses_from_host, ruin_from_host)
                        .chain()
                        .run_if(crate::netplay::client)
                        .in_set(GameSet::SimulationShared)
                        .in_set(HostHouses),
                    report_regions.after(stream_houses).in_set(GameSet::Streaming),
                    remove_destroyed_houses.in_set(GameSet::Cleanup),
                    stream_houses.after(terrain::stream_chunks).in_set(GameSet::Streaming),
                    darken_damaged_houses.in_set(GameSet::Presentation),
                ),
            );
    }
}

/// Клиент: расстановка и разрушение домов по ключам хоста. После неё — ключи объектов (`props`):
/// регион, заменённый расстановкой хоста, уже известен.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostHouses;

/// Сущность дома и адрес его состояния в [`Settlements`].
#[derive(Component, Debug, Clone, Copy)]
pub struct House(pub HouseId);

/// Руины разрушенного дома: у них бродят выжившие жители, они оседают в новые кратеры.
#[derive(Component, Debug, Clone, Copy)]
pub struct Ruin(pub HouseId);

/// Просьба выбить дверь дома на стене `side`: из него выезжает враг.
#[derive(Message, Debug, Clone, Copy)]
pub struct BreakDoor {
    pub house: Entity,
    pub side: u8,
}

/// Проём выбитой двери на стене `side` в осях дома.
fn door_hole(half: Vec2, side: u8) -> Transform {
    let (x, z, scale) = match side {
        0 => (0.0, half.y + 0.05, Vec3::new(1.7, 2.1, 0.1)),
        1 => (0.0, -half.y - 0.05, Vec3::new(1.7, 2.1, 0.1)),
        2 => (half.x + 0.05, 0.0, Vec3::new(0.1, 2.1, 1.7)),
        _ => (-half.x - 0.05, 0.0, Vec3::new(0.1, 2.1, 1.7)),
    };
    Transform::from_xyz(x, 1.05, z).with_scale(scale)
}

/// Выбивает дверь: тёмный проём, щепки, вздрагивание дома. Проём запоминается в хранилище.
fn break_doors(
    mut commands: Commands,
    mut requests: MessageReader<BreakDoor>,
    assets: Res<HouseAssets>,
    mut settlements: ResMut<Settlements>,
    houses: Query<(&House, &GlobalTransform)>,
    mut damage: MessageWriter<Damage>,
    mut debris: MessageWriter<crate::debris::SpawnDebris>,
) {
    for request in requests.read() {
        let Ok((house, transform)) = houses.get(request.house) else {
            continue;
        };
        let Some(state) = settlements.house_mut(house.0) else {
            continue;
        };
        let first = state.broken_door.is_none();
        state.broken_door.get_or_insert(request.side);
        let half = state.kind.half_extents();
        let door = state.wall_center(request.side);
        let (_, out) = state.side_facing(door * 2.0 - state.position);
        if first {
            commands
                .entity(request.house)
                .with_child((Mesh3d(assets.cube.clone()), MeshMaterial3d(assets.hole.clone()), door_hole(half, request.side)));
        }
        let base = transform.translation().y;
        let seed = request.house.to_bits() as u32;
        for i in 0..8u32 {
            let k = ((seed.wrapping_mul(2654435761).wrapping_add(i * 977)) % 1000) as f32 / 1000.0;
            let side = Vec2::new(-out.y, out.x) * (k - 0.5) * 3.0;
            let v = out * (5.0 + 4.0 * k) + side;
            debris.write(crate::debris::SpawnDebris {
                position: Vec3::new(door.x, base + 0.8 + k, door.y),
                velocity: Vec3::new(v.x, 4.0 + 3.0 * k, v.y),
                size: Vec3::new(0.12, 0.08, 0.5 + 0.3 * k),
                color: Color::srgb(0.45, 0.3, 0.16),
                burning: false,
                shape: crate::debris::DebrisShape::Form(crate::debris_forms::FormKind::Plank),
                rotation: None,
            });
        }
        // Удар изнутри: дом вздрагивает.
        damage.write(Damage {
            target: request.house,
            amount: 0.5,
            source_team: Team::Enemy,
            by: None,
        });
    }
}

/// Множитель урона взрыва по дому: дома хрупкие, мортира у стены сносит дом с одного попадания.
const HOUSE_BLAST_MULTIPLIER: f32 = 4.0;

/// Сколько длится вздрагивание при попадании, с.
const WOBBLE_SECONDS: f32 = 0.25;

/// Наибольший наклон при вздрагивании, рад.
const WOBBLE_ANGLE: f32 = 0.04;

/// Кто разрушил дом.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyCause {
    Player,
    Enemy,
    Collapse,
}

/// Дом разрушен. Отправляется ровно один раз на дом: на него подпишутся тревога, жители и ящики.
#[derive(Message, Debug, Clone, Copy)]
pub struct BuildingDestroyed {
    /// Читают ящики (`src/pickups.rs`).
    pub position: Vec3,
    /// Читают угроза (`src/waves.rs`) и тревога (`src/alarm.rs`).
    pub cause: DestroyCause,
}

/// Дом разрушен — по ключу: в сетевой игре хост шлёт его клиентам, и те ставят руины сразу, а при
/// поздней подгрузке участка — из `Settlements` (`net-coop` 6.2). `blast` — центр взрыва для обрушения.
#[derive(Message, Debug, Clone, Copy)]
pub struct HouseRuined {
    pub id: HouseId,
    pub blast: Option<Vec3>,
}

/// Расстановка домов региона, построенного у хоста: клиенты ставят дома по ней, а не своей
/// отбраковкой (`net-coop` 6.1) — пороги уклона на `f32` могли бы разойтись между платформами, и
/// ключи `HouseId` тогда указывали бы на разные дома.
#[derive(Message, Debug, Clone)]
pub struct RegionHouses {
    pub region: IVec2,
    pub houses: Vec<crate::settlements::HouseLayout>,
}

/// Клиент: регион, построенный своей отбраковкой иначе, чем у хоста, заменён его расстановкой.
/// Тропинки (`paths`) и заборы с объектами вокруг домов (`props`) строятся заново.
#[derive(Message, Debug, Clone, Copy)]
pub struct RegionReplaced(pub IVec2);

/// Центр последнего взрыва, задевшего дом: стены падают от него.
#[derive(Component, Debug, Clone, Copy)]
pub(crate) struct BlastFrom(pub(crate) Vec3);

/// Дом вздрагивает после попадания.
#[derive(Component, Debug, Clone, Copy)]
struct Wobble {
    /// Положение дома в покое.
    rest: Transform,
    remaining: f32,
    /// Ось наклона в плане.
    axis: Vec3,
}

/// Стена дома: её материал темнеет после половины прочности.
#[derive(Component, Debug, Clone, Copy)]
struct HouseWalls {
    entity: Entity,
    color: usize,
    darkened: bool,
}

/// Дома, у которых сейчас есть сущность.
#[derive(Resource, Default)]
struct SpawnedHouses(HashMap<HouseId, Entity>);

/// Общие меши и материалы домов: одинаковые части рисуются одним вызовом.
#[derive(Resource)]
struct HouseAssets {
    /// Куб со стороной 1, растягивается масштабом.
    cube: Handle<Mesh>,
    /// Треугольная призма: основание 1 по X на высоте 0, конёк на высоте 1, длина 1 по Z.
    prism: Handle<Mesh>,
    walls: Vec<Handle<StandardMaterial>>,
    /// Закопчённые стены повреждённого дома.
    damaged_walls: Vec<Handle<StandardMaterial>>,
    /// Руины: фундамент и груды обломков.
    ruin: Handle<StandardMaterial>,
    roofs: Vec<Handle<StandardMaterial>>,
    trim: Handle<StandardMaterial>,
    /// Тёмный проём выбитой двери.
    hole: Handle<StandardMaterial>,
    /// Цвета домов с моделью по [`HouseKind`]: обломки и руины в цветах модели, а не палитры.
    model_tones: [Option<Tones>; 3],
}

/// Цвета стен и крыши для обломков и руин, у каждого цвета свой материал.
#[derive(Clone)]
struct Tones {
    walls: Vec<(Color, Handle<StandardMaterial>)>,
    roofs: Vec<(Color, Handle<StandardMaterial>)>,
}

impl HouseAssets {
    /// Цвета дома: модели, если дом показан ею, иначе его цвета из палитры.
    fn tones(&self, house: &HouseState) -> Tones {
        if let Some(tones) = &self.model_tones[house.kind as usize] {
            return tones.clone();
        }
        Tones {
            walls: vec![(WALL_PALETTE[house.wall_color], self.walls[house.wall_color].clone())],
            roofs: vec![(ROOF_PALETTE[house.roof_color], self.roofs[house.roof_color].clone())],
        }
    }
}

fn create_house_assets(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    bank: Res<crate::models::ModelBank>,
) {
    let triangle = Triangle2d::new(
        Vec2::new(-0.5, 0.0),
        Vec2::new(0.5, 0.0),
        Vec2::new(0.0, 1.0),
    );
    let matte = |materials: &mut Assets<StandardMaterial>, color: Color| {
        materials.add(StandardMaterial {
            base_color: color,
            perceptual_roughness: 0.85,
            ..default()
        })
    };
    let model_tones = [HouseKind::Hut, HouseKind::TwoStory, HouseKind::Barrack].map(|kind| {
        let colors = bank.colors(house_model(kind))?;
        let mut tones = |list: &[Color]| list.iter().map(|&c| (c, matte(&mut materials, c))).collect();
        Some(Tones {
            walls: tones(&colors.body),
            roofs: tones(&colors.top),
        })
    });
    commands.insert_resource(HouseAssets {
        model_tones,
        cube: meshes.add(Cuboid::new(1.0, 1.0, 1.0)),
        prism: meshes.add(Extrusion::new(triangle, 1.0)),
        walls: WALL_PALETTE.iter().map(|&c| matte(&mut materials, c)).collect(),
        damaged_walls: WALL_PALETTE
            .iter()
            .map(|&c| matte(&mut materials, c.mix(&Color::srgb(0.15, 0.12, 0.1), 0.55)))
            .collect(),
        ruin: matte(&mut materials, Color::srgb(0.32, 0.29, 0.27)),
        roofs: ROOF_PALETTE.iter().map(|&c| matte(&mut materials, c)).collect(),
        trim: matte(&mut materials, TRIM_COLOR),
        hole: matte(&mut materials, Color::srgb(0.03, 0.025, 0.02)),
    });
}

/// Мир перестроен: старые сущности удалены через [`RunScoped`], список забывается.
fn forget_spawned_houses(mut rebuilt: MessageReader<WorldRebuilt>, mut spawned: ResMut<SpawnedHouses>) {
    if rebuilt.read().last().is_some() {
        spawned.0.clear();
    }
}

/// Создаёт дома, под которыми загружен весь рельеф, и убирает те, под которыми он выгружен.
fn stream_houses(
    mut commands: Commands,
    mut settlements: ResMut<Settlements>,
    mut spawned: ResMut<SpawnedHouses>,
    terrain: Res<Terrain>,
    visible: Res<VisibleChunks>,
    assets: Res<HouseAssets>,
    pieces: Res<ModelPieces>,
    mut models: Models,
    focus: Res<Focus>,
) {
    if settlements.seed().is_none() || !visible.is_changed() {
        return;
    }
    let loaded = |house: &HouseState| {
        house
            .footprint()
            .corners()
            .iter()
            .all(|c| visible.entity(chunk_coord_at(c.x, c.y)).is_some())
    };

    // Убрать дома, рельеф под которыми выгружен.
    spawned.0.retain(|id, entity| {
        let keep = settlements
            .house(*id)
            .is_some_and(|house| loaded(house));
        if !keep {
            commands.entity(*entity).try_despawn();
        }
        keep
    });

    // Создать дома в регионах, задевающих загруженную область: вокруг каждого центра подгрузки.
    let reach = ((LOAD_RADIUS + 2) * CHUNK_SIZE) as f32;
    let mut regions: Vec<IVec2> = Vec::new();
    let centers = std::iter::once(Vec2::new(focus.0.x, focus.0.z))
        .chain(visible.centers().iter().map(|c| (c.as_vec2() + 0.5) * CHUNK_SIZE as f32));
    for center in centers {
        let low = region_of(center - Vec2::splat(reach));
        let high = region_of(center + Vec2::splat(reach));
        for rz in low.y..=high.y {
            for rx in low.x..=high.x {
                if !regions.contains(&IVec2::new(rx, rz)) {
                    regions.push(IVec2::new(rx, rz));
                }
            }
        }
    }
    for region in regions {
        let houses = settlements.region(region, &terrain).houses.clone();
        for (index, house) in houses.iter().enumerate() {
            let id = HouseId { region, index };
            if spawned.0.contains_key(&id) || !loaded(house) {
                continue;
            }
            let entity = if house.status == HouseStatus::Destroyed {
                spawn_ruin(&mut commands, &assets, &pieces, &terrain, id, house)
            } else {
                spawn_house(&mut commands, &assets, &mut models, &terrain, id, house)
            };
            spawned.0.insert(id, entity);
        }
    }
}

/// Модель дома в `models.json`.
pub fn house_model(kind: HouseKind) -> &'static str {
    match kind {
        HouseKind::Hut => "house_small",
        HouseKind::TwoStory => "house_two_story",
        HouseKind::Barrack => "house_barrack",
    }
}

/// Растяжка модели по осям дома: модель с масштабом из `models.json` подгоняется под план дома,
/// чтобы её стены совпали со стенами из `half_extents` (двери, проёмы, препятствие, руины).
pub fn house_fit(kind: HouseKind) -> Vec3 {
    match kind {
        HouseKind::Hut => Vec3::new(0.985, 1.0, 1.092),
        HouseKind::TwoStory => Vec3::new(0.822, 1.0, 0.883),
        HouseKind::Barrack => Vec3::new(0.925, 1.25, 0.95),
    }
}

/// Дом показан моделью: после половины прочности темнеет вся модель.
#[derive(Component)]
struct HouseModel;

/// Яркость модели дома после половины прочности: закопчённые стены.
const DAMAGED_SHADE: f32 = 0.55;

/// Создаёт сущность дома: модель из `models.json` или стены, уходящие в землю, крыша и дверь.
///
/// Модель стоит в отдельной сущности с растяжкой под план дома. Запасной облик из кубов лежит
/// там же с обратной растяжкой, поэтому его размеры прежние. Цоколь до самой низкой точки
/// рельефа и проём выбитой двери ставятся всегда: модель не уходит в землю на склоне.
fn spawn_house(
    commands: &mut Commands,
    assets: &HouseAssets,
    models: &mut Models,
    terrain: &Terrain,
    id: HouseId,
    house: &HouseState,
) -> Entity {
    let footprint = house.footprint();
    let mut samples: Vec<Vec2> = footprint.corners().to_vec();
    samples.push(footprint.center);
    let heights: Vec<f32> = samples.iter().map(|p| terrain.height_at(p.x, p.y)).collect();
    let base = heights.iter().sum::<f32>() / heights.len() as f32;
    let lowest = heights.iter().copied().fold(f32::MAX, f32::min);
    let depth = base - lowest + FOUNDATION_DEPTH;

    let transform = match house.status {
        HouseStatus::Sunk(t) => t,
        _ => Transform::from_xyz(house.position.x, base, house.position.y)
            .with_rotation(Quat::from_rotation_y(house.yaw)),
    };

    let half = house.kind.half_extents();
    let size = half * 2.0;
    let wall_h = house.kind.wall_height();
    let wall = assets.walls[house.wall_color].clone();
    let roof = assets.roofs[house.roof_color].clone();
    let cube = assets.cube.clone();

    let mut parts: Vec<(Handle<Mesh>, Handle<StandardMaterial>, Transform)> = vec![(
        cube.clone(),
        wall,
        Transform::from_xyz(0.0, (wall_h - depth) * 0.5, 0.0)
            .with_scale(Vec3::new(size.x, wall_h + depth, size.y)),
    )];
    let roof_size = size + Vec2::splat(ROOF_OVERHANG * 2.0);
    match house.kind {
        HouseKind::Hut | HouseKind::TwoStory => {
            let roof_h = if house.kind == HouseKind::Hut {
                HUT_ROOF_HEIGHT
            } else {
                TWO_STORY_ROOF_HEIGHT
            };
            parts.push((
                assets.prism.clone(),
                roof,
                Transform::from_xyz(0.0, wall_h, 0.0)
                    .with_scale(Vec3::new(roof_size.x, roof_h, roof_size.y)),
            ));
            // Труба на скате.
            parts.push((
                cube.clone(),
                assets.trim.clone(),
                Transform::from_xyz(half.x * 0.45, wall_h + roof_h * 0.6, -half.y * 0.4)
                    .with_scale(Vec3::new(0.6, roof_h * 0.9, 0.6)),
            ));
        }
        HouseKind::Barrack => {
            parts.push((
                cube.clone(),
                roof.clone(),
                Transform::from_xyz(0.0, wall_h + FLAT_ROOF_THICKNESS * 0.5, 0.0).with_scale(
                    Vec3::new(roof_size.x, FLAT_ROOF_THICKNESS, roof_size.y),
                ),
            ));
            // Короба вентиляции на плоской крыше.
            for z in [-0.5, 0.5] {
                parts.push((
                    cube.clone(),
                    roof.clone(),
                    Transform::from_xyz(0.0, wall_h + FLAT_ROOF_THICKNESS + 0.3, z * half.y)
                        .with_scale(Vec3::new(1.2, 0.6, 1.2)),
                ));
            }
        }
    }
    // Дверь на торце.
    parts.push((
        cube.clone(),
        assets.trim.clone(),
        Transform::from_xyz(0.0, 0.9, half.y + 0.03).with_scale(Vec3::new(1.0, 1.8, 0.1)),
    ));

    let max = house.kind.max_health();
    let mut entity = commands.spawn((
        House(id),
        RunScoped,
        transform,
        Visibility::default(),
        Obstacle {
            shape: Shape::Rect(footprint),
            top: transform.translation.y + wall_h + TWO_STORY_ROOF_HEIGHT,
        },
        Health {
            current: house.health.min(max),
            max,
        },
    ));
    if models.has(house_model(house.kind)) {
        entity.insert(HouseModel);
    }
    let mut walls = None;
    let fit = house_fit(house.kind);
    let unfit = Transform::from_scale(fit.recip());
    let plinth = assets.walls[house.wall_color].clone();
    entity.with_children(|parent| {
        parent.spawn((
            Mesh3d(cube.clone()),
            MeshMaterial3d(plinth),
            Transform::from_xyz(0.0, -depth * 0.5, 0.0)
                .with_scale(Vec3::new(size.x * 0.85, depth, size.y * 0.85)),
        ));
        if let Some(side) = house.broken_door {
            parent.spawn((Mesh3d(cube.clone()), MeshMaterial3d(assets.hole.clone()), door_hole(half, side)));
        }
        // Растяжка — отдельной сущностью: неравномерный масштаб над повёрнутой моделью.
        parent
            .spawn((Transform::from_scale(fit), Visibility::default()))
            .with_children(|fitted| {
                models.spawn_visual(fitted, house_model(house.kind), Transform::IDENTITY, |spare| {
                    for (i, (mesh, material, t)) in parts.into_iter().enumerate() {
                        let child = spare.spawn((Mesh3d(mesh), MeshMaterial3d(material), unfit * t)).id();
                        if i == 0 {
                            walls = Some(child);
                        }
                    }
                });
            });
    });
    // Если модель уже загружена, запасных стен нет: копоть тогда ложится на модель.
    let walls = walls.unwrap_or(entity.id());
    entity.insert(HouseWalls {
        entity: walls,
        color: house.wall_color,
        darkened: false,
    });
    entity.id()
}

/// Руины на месте разрушенного дома: плоский фундамент и нижние куски модели дома в копоти
/// (`src/fragments.rs`) — остатки стен на своих местах. Пока модель не нарезана — груды кубов
/// цветов дома.
fn spawn_ruin(
    commands: &mut Commands,
    assets: &HouseAssets,
    pieces: &ModelPieces,
    terrain: &Terrain,
    id: HouseId,
    house: &HouseState,
) -> Entity {
    let set = pieces.get(house_model(house.kind));
    let footprint = house.footprint();
    let size = footprint.half * 2.0;
    let base = terrain.height_at(house.position.x, house.position.y);
    let tones = assets.tones(house);
    let wall = |i: usize| tones.walls[i % tones.walls.len()].1.clone();
    let roof = |i: usize| tones.roofs[i % tones.roofs.len()].1.clone();
    // Груды обломков по углам и в центре: позиция, размер, материал.
    let heaps = [
        (Vec3::new(-0.3, 0.4, -0.25), Vec3::new(0.45, 0.8, 0.4), wall(0)),
        (Vec3::new(0.3, 0.3, 0.3), Vec3::new(0.4, 0.6, 0.35), roof(0)),
        (Vec3::new(0.25, 0.25, -0.3), Vec3::new(0.3, 0.5, 0.3), wall(1)),
        (Vec3::new(-0.2, 0.2, 0.3), Vec3::new(0.35, 0.4, 0.3), roof(1)),
    ];
    commands
        .spawn((
            Ruin(id),
            RunScoped,
            Transform::from_xyz(house.position.x, base, house.position.y)
                .with_rotation(Quat::from_rotation_y(house.yaw)),
            Visibility::default(),
        ))
        .with_children(|parent| {
            parent.spawn((
                Mesh3d(assets.cube.clone()),
                MeshMaterial3d(assets.ruin.clone()),
                Transform::from_xyz(0.0, -0.3, 0.0).with_scale(Vec3::new(size.x + 0.6, 0.9, size.y + 0.6)),
            ));
            if let Some(set) = set {
                let fit = house_fit(house.kind);
                for piece in set.pieces.iter().filter(|p| set.level(p) < RUIN_LEVEL) {
                    parent.spawn((
                        Mesh3d(piece.mesh.clone()),
                        MeshMaterial3d(set.charred.clone()),
                        set.local(piece, fit),
                    ));
                }
                return;
            }
            for (i, (offset, scale, material)) in heaps.into_iter().enumerate() {
                parent.spawn((
                    Mesh3d(assets.cube.clone()),
                    MeshMaterial3d(material),
                    Transform::from_translation(offset * Vec3::new(size.x, 1.0, size.y))
                        .with_rotation(Quat::from_euler(EulerRot::XYZ, 0.3 * i as f32, 0.7 * i as f32, 0.2))
                        .with_scale(scale * Vec3::new(size.x, 1.5, size.y)),
                ));
            }
        })
        .id()
}

/// Взрыв ранит дом по расстоянию до ближайшей точки его стены, а не до центра.
fn blast_houses(
    mut commands: Commands,
    mut explosions: MessageReader<Explosion>,
    settlements: Res<Settlements>,
    houses: Query<(Entity, &House, &Health)>,
    mut damage: MessageWriter<Damage>,
) {
    for explosion in explosions.read() {
        let center = Vec2::new(explosion.position.x, explosion.position.z);
        for (entity, house, health) in &houses {
            let Some(state) = settlements.house(house.0) else {
                continue;
            };
            if health.is_dead() {
                continue;
            }
            let distance = state.footprint().distance(center);
            let amount = blast_damage(explosion.power, explosion.radius, distance, false)
                * HOUSE_BLAST_MULTIPLIER;
            if amount > 0.0 {
                commands.entity(entity).try_insert(BlastFrom(explosion.position));
                damage.write(Damage {
                    target: entity,
                    amount,
                    source_team: explosion.source_team,
                    by: None,
                });
            }
        }
    }
}

/// Попадание: дом вздрагивает.
fn react_to_hits(
    mut commands: Commands,
    mut damages: MessageReader<Damage>,
    houses: Query<(&Transform, &Health, Option<&Wobble>), With<House>>,
) {
    for hit in damages.read() {
        let Ok((transform, health, wobble)) = houses.get(hit.target) else {
            continue;
        };
        let rest = wobble.map_or(*transform, |w| w.rest);
        let angle = ((hit.target.to_bits() % 1024) as f32 * 1.7 + health.current).sin() * std::f32::consts::PI;
        commands.entity(hit.target).try_insert(Wobble {
            rest,
            remaining: WOBBLE_SECONDS,
            axis: Vec3::new(angle.cos(), 0.0, angle.sin()),
        });
    }
}

/// Прочность раненого дома пишется в хранилище: дом, выгруженный и загруженный снова, помнит её.
///
/// Стоит после применения урона и пишет уже применённое значение, а не «прочность минус урон»:
/// от порядка систем результат не зависит и урон не вычитается дважды.
fn remember_house_health(mut settlements: ResMut<Settlements>, houses: Query<(&House, &Health), Changed<Health>>) {
    for (house, health) in &houses {
        if let Some(state) = settlements.house_mut(house.0) {
            state.health = health.current;
        }
    }
}

/// Дом с кончившейся прочностью сменяется руинами. Событие разрушения — один раз на дом.
/// Сущность дома удаляется в уборке: её застают все читатели `Died`.
fn destroy_houses(
    mut commands: Commands,
    mut died: MessageReader<Died>,
    mut settlements: ResMut<Settlements>,
    mut spawned: ResMut<SpawnedHouses>,
    mut destroyed: MessageWriter<BuildingDestroyed>,
    assets: Res<HouseAssets>,
    pieces: Res<ModelPieces>,
    terrain: Res<Terrain>,
    houses: Query<(
        &House,
        &Transform,
        Option<&Wobble>,
        Option<&BlastFrom>,
        Has<Collapsing>,
    )>,
    mut collapse: MessageWriter<CollapseHouse>,
    mut ruined: MessageWriter<HouseRuined>,
) {
    for death in died.read() {
        let Ok((house, transform, wobble, blast, collapsing)) = houses.get(death.entity) else {
            continue;
        };
        let Some(state) = settlements.house_mut(house.0) else {
            continue;
        };
        if !matches!(state.status, HouseStatus::Intact | HouseStatus::Sunk(_)) {
            continue;
        }
        state.status = HouseStatus::Destroyed;
        state.health = 0.0;
        let state = state.clone();
        let ruin = spawn_ruin(&mut commands, &assets, &pieces, &terrain, house.0, &state);
        spawned.0.insert(house.0, ruin);
        let cause = match death.killer {
            _ if collapsing => DestroyCause::Collapse,
            Team::Enemy | Team::Service => DestroyCause::Enemy,
            _ => DestroyCause::Player,
        };
        let position = wobble.map_or(transform.translation, |w| w.rest.translation);
        let tones = assets.tones(&state);
        destroyed.write(BuildingDestroyed { position, cause });
        ruined.write(HouseRuined { id: house.0, blast: blast.map(|b| b.0) });
        collapse.write(CollapseHouse {
            house: state.clone(),
            base: position,
            walls: tones.walls,
            roofs: tones.roofs,
            blast: blast.map(|b| b.0),
        });
    }
}

/// Регионы, построенные за кадр, — сообщением: хост сетевой игры перешлёт их расстановку.
fn report_regions(
    mut settlements: ResMut<Settlements>,
    role: Option<Res<crate::netplay::NetRole>>,
    state: Res<State<crate::run::GameState>>,
    next: Res<NextState<crate::run::GameState>>,
    mut out: MessageWriter<RegionHouses>,
) {
    let fresh = settlements.take_fresh();
    let host = role.is_some_and(|role| *role == crate::netplay::NetRole::Host);
    // По состоянию, которым кадр кончится: регионы мира лобби (возврат после забега) не шлются, а
    // регионы у старта, построенные в кадре начала забега, — шлются.
    if !host || !crate::run::coming_state(&state, &next).in_run() {
        return;
    }
    for region in fresh {
        if let Some(houses) = settlements.layout(region) {
            out.write(RegionHouses { region, houses });
        }
    }
}

/// Клиент: расстановка хоста. Регион, построенный своей отбраковкой иначе, ставится заново.
fn houses_from_host(
    mut commands: Commands,
    mut regions: MessageReader<RegionHouses>,
    mut settlements: ResMut<Settlements>,
    mut spawned: ResMut<SpawnedHouses>,
    mut visible: ResMut<VisibleChunks>,
    mut replaced: MessageWriter<RegionReplaced>,
) {
    for event in regions.read() {
        if settlements.preset(event.region, event.houses.clone()) {
            replaced.write(RegionReplaced(event.region));
            warn!("Сеть: дома региона {} у клиента разошлись с хостом — ставятся по хосту", event.region);
            spawned.0.retain(|id, entity| {
                let keep = id.region != event.region;
                if !keep {
                    commands.entity(*entity).try_despawn();
                }
                keep
            });
            visible.set_changed();
        }
    }
}

/// Клиент сетевой игры: дом, разрушенный у хоста, — руины по ключу. Стоит ли дом в сцене — он
/// рушится, как у хоста; если участок не загружен — руины встанут при подгрузке.
#[allow(clippy::too_many_arguments)]
fn ruin_from_host(
    mut commands: Commands,
    mut ruined: MessageReader<HouseRuined>,
    mut settlements: ResMut<Settlements>,
    mut spawned: ResMut<SpawnedHouses>,
    assets: Res<HouseAssets>,
    pieces: Res<ModelPieces>,
    terrain: Res<Terrain>,
    houses: Query<(&Transform, Option<&Wobble>), With<House>>,
    mut collapse: MessageWriter<CollapseHouse>,
) {
    for event in ruined.read() {
        // Регион хоста уже построен; у клиента — строится сейчас из того же сида. Номер больше домов
        // посёлка — ошибочный ключ: регион ради него не строится.
        if settlements.house(event.id).is_none() && event.id.index >= crate::settlements::MAX_HOUSES {
            warn!("Сеть: разрушенного дома {:?} у клиента нет", event.id);
            continue;
        }
        let _ = settlements.region(event.id.region, &terrain);
        let Some(state) = settlements.house_mut(event.id) else {
            warn!("Сеть: разрушенного дома {:?} у клиента нет", event.id);
            continue;
        };
        if state.status == HouseStatus::Destroyed {
            continue;
        }
        state.status = HouseStatus::Destroyed;
        state.health = 0.0;
        let state = state.clone();
        let shown = spawned.0.get(&event.id).copied();
        info!("Сеть: дом {:?} разрушен у хоста — руины ({})", event.id, if shown.is_some() { "в сцене" } else { "при подгрузке" });
        let Some(entity) = shown else { continue };
        let base = houses.get(entity).ok().map(|(t, wobble)| wobble.map_or(t.translation, |w| w.rest.translation));
        commands.entity(entity).try_despawn();
        let ruin = spawn_ruin(&mut commands, &assets, &pieces, &terrain, event.id, &state);
        spawned.0.insert(event.id, ruin);
        if let Some(base) = base {
            let tones = assets.tones(&state);
            collapse.write(CollapseHouse { house: state, base, walls: tones.walls, roofs: tones.roofs, blast: event.blast });
        }
    }
}

/// Разрушенные дома уходят из сцены: на их месте уже руины.
fn remove_destroyed_houses(mut commands: Commands, houses: Query<(Entity, &Health), With<House>>) {
    for (entity, health) in &houses {
        if health.is_dead() {
            commands.entity(entity).try_despawn();
        }
    }
}

/// Короткое затухающее покачивание дома после попадания.
fn wobble_houses(
    mut commands: Commands,
    time: Res<Time>,
    mut houses: Query<(Entity, &mut Transform, &mut Wobble)>,
) {
    for (entity, mut transform, mut wobble) in &mut houses {
        wobble.remaining -= time.delta_secs();
        if wobble.remaining <= 0.0 {
            *transform = wobble.rest;
            commands.entity(entity).try_remove::<Wobble>();
            continue;
        }
        let t = wobble.remaining / WOBBLE_SECONDS;
        let angle = WOBBLE_ANGLE * t * (t * 40.0).sin();
        transform.rotation = Quat::from_axis_angle(wobble.axis, angle) * wobble.rest.rotation;
    }
}

/// После половины прочности стены дома темнеют, как закопчённые.
fn darken_damaged_houses(
    mut commands: Commands,
    assets: Res<HouseAssets>,
    mut houses: Query<(Entity, &Health, &mut HouseWalls, Has<HouseModel>), Changed<Health>>,
    mut materials: Query<&mut MeshMaterial3d<StandardMaterial>>,
) {
    for (house, health, mut walls, model) in &mut houses {
        if walls.darkened || health.fraction() > 0.5 {
            continue;
        }
        // Модель темнеет целиком вместе с цоколем.
        if model {
            commands.entity(house).try_insert(ModelShade(DAMAGED_SHADE));
            walls.darkened = true;
            continue;
        }
        if let Ok(mut material) = materials.get_mut(walls.entity) {
            material.0 = assets.damaged_walls[walls.color].clone();
            walls.darkened = true;
        }
    }
}
