//! Ландшафт: рельеф из шума по сиду, хранилище участков на весь забег, меши и подгрузка
//! участков вокруг фокуса камеры.
//!
//! Как менять рельеф (кратеры): записать новые высоты и цвета в `Terrain::chunk_mut`,
//! затем пометить на пересборку изменённые участки и их соседей по краю:
//! `VisibleChunks::mark_dirty`, или, если известен прямоугольник изменённых вершин, только
//! участки, чей меш на них опирается: `VisibleChunks::mark_area`. Участки вне сцены помечать
//! не нужно: их меш соберётся из изменённых данных, когда они снова появятся.
//!
//! Подгрузка ставит ближнее кольцо участков сразу, а дальние — не больше [`NEW_PER_FRAME`] за кадр,
//! ближние первыми: генерация участка из шума на телефоне — несколько миллисекунд, а при переходе
//! границы участка появляется целый ряд.

mod generator;
mod mesh;
mod storage;

use bevy::platform::collections::HashMap;
use bevy::prelude::*;

use crate::camera::Focus;
use crate::frame::GameSet;

pub use mesh::build_chunk_mesh;
// Часть API — для следующих изменений (кратеры пишут в ChunkData).
#[allow(unused_imports)]
pub use storage::{CHUNK_SIZE, CHUNK_VERTS, CRATER_EXTENT, ChunkData, Terrain, chunk_coord_at, chunk_origin};

/// Радиус подгрузки в участках: в сцене квадрат (2R+1)×(2R+1) вокруг фокуса.
pub const LOAD_RADIUS: i32 = 3;

/// Участки дальше этого радиуса убираются из сцены. Запас в одно кольцо против мигания на границе.
const UNLOAD_RADIUS: i32 = LOAD_RADIUS + 1;

/// Участки не дальше этого кольца от центра подгрузки ставятся сразу, в том же кадре.
const NEAR_RING: i32 = 1;

/// Сколько участков дальше [`NEAR_RING`] ставится за кадр. Пустая сцена (новый мир) и скачок
/// центра больше чем на участок (недостаёт больше двух рядов) загружаются целиком сразу, как
/// прежде: камера не должна увидеть край подгрузки.
const NEW_PER_FRAME: usize = 1;

/// Сид для отладки: `Some(n)` даёт один и тот же рельеф при каждом запуске.
const DEBUG_SEED: Option<u32> = None;

/// Насколько грунт матовый.
const GROUND_ROUGHNESS: f32 = 0.95;

/// Сид забега.
#[derive(Resource, Clone, Copy, Debug)]
pub struct RunSeed(pub u32);

impl RunSeed {
    /// Сид из переменной окружения `SPACE_GUARD_SEED` или `DEBUG_SEED`, а без них — из времени
    /// запуска.
    pub fn from_clock() -> Self {
        let from_env = std::env::var("SPACE_GUARD_SEED").ok().and_then(|s| s.parse().ok());
        let seed = from_env
            .or(DEBUG_SEED)
            .unwrap_or_else(|| crate::platform::clock_nanos() as u32);
        Self(seed)
    }
}

/// Сущность меша участка с координатами участка.
#[derive(Component, Clone, Copy, Debug)]
pub struct ChunkMesh(pub IVec2);

/// Маркер: данные участка изменились, меш надо пересобрать в этом кадре.
#[derive(Component, Default)]
pub struct ChunkDirty;

/// Центры подгрузки помимо [`Focus`]: в командном забеге — все луноходы (пишет
/// `coop::gather_stream_foci`). Загружается объединение квадратов вокруг всех центров.
#[derive(Resource, Default, Debug)]
pub struct StreamFoci(pub Vec<Vec3>);

/// Участки, которые сейчас в сцене.
#[derive(Resource, Default)]
pub struct VisibleChunks {
    /// Участки под центрами подгрузки (фокус и [`StreamFoci`]) на момент последней подгрузки.
    centers: Vec<IVec2>,
    /// Сущности мешей по координатам участков.
    entities: HashMap<IVec2, Entity>,
    /// Не все участки вокруг центров поставлены: подгрузка продолжится в следующем кадре.
    pending: bool,
}

impl VisibleChunks {
    /// Участки под центрами подгрузки: под фокусом первым.
    pub fn centers(&self) -> &[IVec2] {
        &self.centers
    }

    /// Подгрузка ещё ставит участки вокруг центров: часть их появится в следующих кадрах.
    pub fn loading(&self) -> bool {
        self.pending
    }

    /// Сущность меша участка, если участок сейчас в сцене.
    pub fn entity(&self, coord: IVec2) -> Option<Entity> {
        self.entities.get(&coord).copied()
    }

    /// Координаты участков в сцене.
    pub fn coords(&self) -> impl Iterator<Item = IVec2> + '_ {
        self.entities.keys().copied()
    }

    /// Помечает на пересборку меша изменённые участки и их соседей по краю: краевые нормали
    /// соседа считаются по высотам изменённого участка. Участки вне сцены пропускаются.
    pub fn mark_dirty(&self, commands: &mut Commands, changed: impl IntoIterator<Item = IVec2>) {
        let mut marked: Vec<IVec2> = Vec::new();
        for coord in changed {
            for offset in [IVec2::ZERO, IVec2::X, IVec2::NEG_X, IVec2::Y, IVec2::NEG_Y] {
                let c = coord + offset;
                if marked.contains(&c) {
                    continue;
                }
                marked.push(c);
                if let Some(entity) = self.entity(c) {
                    commands.entity(entity).try_insert(ChunkDirty);
                }
            }
        }
    }

    /// Помечает на пересборку только эти участки, без соседей. Участки вне сцены пропускаются.
    pub fn mark_chunks(&self, commands: &mut Commands, coords: impl IntoIterator<Item = IVec2>) {
        for coord in coords {
            if let Some(entity) = self.entity(coord) {
                commands.entity(entity).try_insert(ChunkDirty);
            }
        }
    }

    /// Помечает на пересборку участки, меш которых опирается на вершины мировой сетки в
    /// прямоугольнике `lo..=hi`: см. [`chunks_using`].
    pub fn mark_area(&self, commands: &mut Commands, lo: IVec2, hi: IVec2) {
        self.mark_chunks(commands, chunks_using(lo, hi));
    }
}

/// Участки, меш которых опирается на вершины мировой сетки в прямоугольнике `lo..=hi`
/// (включительно): участок берёт высоты и цвета своих вершин `origin..=origin + CHUNK_SIZE`, а для
/// нормалей на краю — ещё по вершине за краем.
pub fn chunks_using(lo: IVec2, hi: IVec2) -> impl Iterator<Item = IVec2> {
    let a = (lo - IVec2::splat(2)).div_euclid(IVec2::splat(CHUNK_SIZE));
    let b = (hi + IVec2::ONE).div_euclid(IVec2::splat(CHUNK_SIZE));
    (a.y..=b.y).flat_map(move |z| (a.x..=b.x).map(move |x| IVec2::new(x, z)))
}

/// Общий материал всех участков: белый, окраску дают цвета вершин.
#[derive(Resource)]
pub struct TerrainMaterial(pub Handle<StandardMaterial>);

/// Плагин ландшафта.
pub struct TerrainPlugin;

impl Plugin for TerrainPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<VisibleChunks>()
            .init_resource::<StreamFoci>()
            .add_systems(PreStartup, (init_terrain, init_material))
            .add_systems(
                Update,
                (stream_chunks, rebuild_dirty_chunks)
                    .chain()
                    .in_set(GameSet::Streaming),
            );
    }
}

/// Создаёт хранилище рельефа для сида забега.
fn init_terrain(mut commands: Commands, seed: Option<Res<RunSeed>>) {
    let seed = seed.map(|s| *s).unwrap_or_else(RunSeed::from_clock);
    let terrain = Terrain::new(seed.0);
    info!("Сид забега: {}", terrain.seed());
    commands.insert_resource(terrain);
}

/// Создаёт общий материал участков.
fn init_material(mut commands: Commands, mut materials: ResMut<Assets<StandardMaterial>>) {
    let material = materials.add(StandardMaterial {
        base_color: Color::WHITE,
        perceptual_roughness: GROUND_ROUGHNESS,
        ..default()
    });
    commands.insert_resource(TerrainMaterial(material));
}

/// Участки под центрами подгрузки: фокус первым, затем остальные без повторов.
fn stream_centers(focus: Vec3, foci: &[Vec3]) -> Vec<IVec2> {
    let mut centers = vec![chunk_coord_at(focus.x, focus.z)];
    for p in foci {
        let coord = chunk_coord_at(p.x, p.z);
        if !centers.contains(&coord) {
            centers.push(coord);
        }
    }
    centers[1..].sort_by_key(|c| (c.x, c.y));
    centers
}

/// Добавляет участки вокруг фокуса и [`StreamFoci`] и убирает дальние ото всех. Данные участков
/// остаются в хранилище.
pub fn stream_chunks(
    mut commands: Commands,
    mut terrain: ResMut<Terrain>,
    mut visible: ResMut<VisibleChunks>,
    mut meshes: ResMut<Assets<Mesh>>,
    material: Res<TerrainMaterial>,
    focus: Res<Focus>,
    foci: Option<Res<StreamFoci>>,
) {
    let centers = stream_centers(focus.0, foci.as_ref().map_or(&[][..], |f| &f.0));
    if visible.centers == centers && !visible.pending {
        return;
    }
    if visible.centers != centers {
        visible.centers = centers.clone();
        visible.entities.retain(|&coord, &mut entity| {
            let far = centers.iter().all(|center| (coord - *center).abs().max_element() > UNLOAD_RADIUS);
            if far {
                commands.entity(entity).despawn();
            }
            !far
        });
    }

    // Недостающие участки по удалению от центра, фокус первым: квадрат удаления, номер центра,
    // кольцо, координаты.
    let mut missing: Vec<(i32, usize, i32, IVec2)> = Vec::new();
    let mut jump = false;
    for (index, center) in centers.iter().enumerate() {
        let before = missing.len();
        for dz in -LOAD_RADIUS..=LOAD_RADIUS {
            for dx in -LOAD_RADIUS..=LOAD_RADIUS {
                let coord = *center + IVec2::new(dx, dz);
                if !visible.entities.contains_key(&coord) {
                    missing.push((dx * dx + dz * dz, index, dx.abs().max(dz.abs()), coord));
                }
            }
        }
        // Шаг через границу участка открывает ряд или угол из двух рядов; больше — скачок.
        jump |= missing.len() - before > 2 * (2 * LOAD_RADIUS + 1) as usize - 1;
    }
    missing.sort_by_key(|&(distance, index, _, coord)| (distance, index, coord.x, coord.y));
    let everything = visible.entities.is_empty() || jump;
    let mut budget = NEW_PER_FRAME;
    let mut pending = false;
    for (_, _, ring, coord) in missing {
        if visible.entities.contains_key(&coord) {
            continue;
        }
        if !everything && ring > NEAR_RING {
            if budget == 0 {
                pending = true;
                break;
            }
            budget -= 1;
        }
        terrain.chunk(coord);
        let origin = chunk_origin(coord);
        let entity = commands
            .spawn((
                ChunkMesh(coord),
                Mesh3d(meshes.add(build_chunk_mesh(&terrain, coord))),
                MeshMaterial3d(material.0.clone()),
                Transform::from_xyz(origin.x, 0.0, origin.y),
            ))
            .id();
        visible.entities.insert(coord, entity);
    }
    visible.pending = pending;
}

/// Пересобирает меши участков, помеченных `ChunkDirty`.
pub fn rebuild_dirty_chunks(
    mut commands: Commands,
    mut terrain: ResMut<Terrain>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut dirty: Query<(Entity, &ChunkMesh, &mut Mesh3d), With<ChunkDirty>>,
) {
    for (entity, chunk, mut mesh) in &mut dirty {
        terrain.chunk(chunk.0);
        mesh.0 = meshes.add(build_chunk_mesh(&terrain, chunk.0));
        commands.entity(entity).remove::<ChunkDirty>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Приложение без окна и рендера: только подгрузка участков вокруг фокуса.
    fn headless_app() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, AssetPlugin::default()))
            .init_asset::<Mesh>()
            .init_asset::<StandardMaterial>()
            .insert_resource(RunSeed(17))
            .init_resource::<VisibleChunks>()
            .insert_resource(Focus(Vec3::new(5.0, 0.0, 5.0)))
            .add_systems(PreStartup, (init_terrain, init_material))
            .add_systems(Update, (stream_chunks, rebuild_dirty_chunks).chain());
        app
    }

    /// Ставит фокус в точку мира.
    fn move_focus(app: &mut App, x: f32, z: f32) {
        app.world_mut().resource_mut::<Focus>().0 = Vec3::new(x, 0.0, z);
    }

    /// Число участков сцены в квадрате подгрузки вокруг `center`.
    fn chunk_entities_near(app: &mut App, center: IVec2) -> usize {
        let visible = app.world().resource::<VisibleChunks>();
        visible.coords().filter(|c| (*c - center).abs().max_element() <= LOAD_RADIUS).count()
    }

    /// Число сущностей мешей участков в мире.
    fn chunk_entities(app: &mut App) -> usize {
        let world = app.world_mut();
        world.query::<&ChunkMesh>().iter(world).count()
    }

    #[test]
    fn streaming_keeps_scene_bounded_and_storage_alive() {
        let mut app = headless_app();
        app.update();
        let side = (2 * LOAD_RADIUS + 1) as usize;
        assert_eq!(chunk_entities(&mut app), side * side);
        let start = app.world().resource::<Terrain>().get_chunk(IVec2::ZERO).cloned();
        assert!(start.is_some());

        // Долгая езда в одну сторону: сцена не растёт.
        let max_side = (2 * UNLOAD_RADIUS + 1) as usize;
        for step in 1..=60 {
            move_focus(&mut app, 5.0 + step as f32 * 10.0, 5.0);
            app.update();
            let n = chunk_entities(&mut app);
            assert!(n <= max_side * max_side, "в сцене {n} участков");
        }
        assert_eq!(app.world().resource::<VisibleChunks>().entity(IVec2::ZERO), None);

        // Возврат к старту: данные участка прежние, он снова в сцене.
        move_focus(&mut app, 5.0, 5.0);
        app.update();
        let terrain = app.world().resource::<Terrain>();
        assert_eq!(terrain.get_chunk(IVec2::ZERO).cloned(), start);
        assert!(app.world().resource::<VisibleChunks>().entity(IVec2::ZERO).is_some());
    }

    #[test]
    fn второй_центр_подгружает_участки_вокруг_себя_и_выгружает_их_без_него() {
        let mut app = headless_app();
        app.init_resource::<StreamFoci>();
        app.update();
        let far = IVec2::new(8, 0);
        assert_eq!(app.world().resource::<VisibleChunks>().entity(far), None);
        // Напарник в 260 м восточнее: участки вокруг обоих, новый центр — целиком сразу.
        app.world_mut().resource_mut::<StreamFoci>().0 = vec![Vec3::new(far.x as f32 * CHUNK_SIZE as f32 + 5.0, 0.0, 5.0)];
        app.update();
        let side = (2 * LOAD_RADIUS + 1) as usize;
        assert!(app.world().resource::<VisibleChunks>().entity(far).is_some());
        assert!(app.world().resource::<VisibleChunks>().entity(IVec2::ZERO).is_some());
        assert_eq!(chunk_entities(&mut app), 2 * side * side);
        assert!(!app.world().resource::<VisibleChunks>().loading());
        // Напарника нет — его участки выгружены, свои на месте.
        app.world_mut().resource_mut::<StreamFoci>().0.clear();
        app.update();
        assert_eq!(app.world().resource::<VisibleChunks>().entity(far), None);
        assert_eq!(chunk_entities(&mut app), side * side);
    }

    #[test]
    fn за_кадр_ставится_ближнее_кольцо_и_один_дальний_участок() {
        let mut app = headless_app();
        app.update();
        // Шаг через границу участка на восток: новый ряд из семи участков на краю.
        move_focus(&mut app, 5.0 + CHUNK_SIZE as f32, 5.0);
        app.update();
        let side = (2 * LOAD_RADIUS + 1) as usize;
        let edge = |app: &App| {
            (-LOAD_RADIUS..=LOAD_RADIUS)
                .filter(|&z| app.world().resource::<VisibleChunks>().entity(IVec2::new(1 + LOAD_RADIUS, z)).is_some())
                .count()
        };
        assert_eq!(edge(&app), 1, "ближний к фокусу участок ряда первым");
        assert!(app.world().resource::<VisibleChunks>().entity(IVec2::new(1 + LOAD_RADIUS, 0)).is_some());
        for _ in 1..side {
            app.update();
        }
        assert_eq!(edge(&app), side);
        assert!(!app.world().resource::<VisibleChunks>().loading());
        // Скачок на два участка — всё сразу.
        move_focus(&mut app, 5.0 + 3.0 * CHUNK_SIZE as f32, 5.0);
        app.update();
        assert_eq!(chunk_entities_near(&mut app, IVec2::new(3, 0)), side * side);
    }

    #[test]
    fn участки_под_вершинами_с_запасом_на_нормали() {
        let set = |lo: IVec2, hi: IVec2| {
            let mut v: Vec<IVec2> = chunks_using(lo, hi).collect();
            v.sort_by_key(|c| (c.x, c.y));
            v
        };
        // Внутри участка — только он.
        assert_eq!(set(IVec2::new(5, 5), IVec2::new(10, 10)), vec![IVec2::ZERO]);
        // Вершина 1 нужна нормали крайней вершины западного соседа, 31 — восточного.
        assert_eq!(set(IVec2::new(1, 5), IVec2::new(1, 5)), vec![IVec2::new(-1, 0), IVec2::ZERO]);
        assert_eq!(set(IVec2::new(31, 5), IVec2::new(31, 5)), vec![IVec2::ZERO, IVec2::new(1, 0)]);
        // Общая вершина на границе — в обоих участках.
        assert_eq!(set(IVec2::new(32, 5), IVec2::new(32, 5)), vec![IVec2::ZERO, IVec2::new(1, 0)]);
        assert_eq!(set(IVec2::new(-1, 5), IVec2::new(-1, 5)), vec![IVec2::new(-1, 0), IVec2::ZERO]);
    }

    #[test]
    fn dirty_chunk_is_rebuilt() {
        let mut app = headless_app();
        app.update();
        let entity = app.world().resource::<VisibleChunks>().entity(IVec2::ZERO).unwrap();
        let before = app.world().get::<Mesh3d>(entity).unwrap().0.clone();
        app.world_mut().resource_mut::<Terrain>().chunk_mut(IVec2::ZERO).heights[0] -= 5.0;
        app.world_mut().entity_mut(entity).insert(ChunkDirty);
        app.update();
        assert_ne!(app.world().get::<Mesh3d>(entity).unwrap().0, before);
        assert!(app.world().get::<ChunkDirty>(entity).is_none());
    }
}
