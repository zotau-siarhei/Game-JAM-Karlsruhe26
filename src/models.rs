//! Модели из Meshy: список `assets/models/models.json` и облик объектов по идентификатору.
//!
//! Список — файл JSON вида `{"models": [{"id", "file", "scale", "rotation_y", "offset_y",
//! "budget", "colors", "top_colors"}]}`, файлы моделей (GLB) лежат рядом со списком. Модель подключается записью в списке,
//! без изменения кода: код просит облик по идентификатору объекта через
//! [`Models::spawn_visual`] и передаёт запасной облик из примитивов.
//!
//! Запасной облик виден, пока модель грузится, и остаётся, если записи или файла нет либо файл
//! не загрузился. Файл читается при первом запросе, а не при старте: модель, которую никто
//! не запросил, не занимает память.
//!
//! [`ModelShade`] затемняет все меши под сущностью, сохраняя текстуры: закопчённый дом, обугленный
//! остов вагона. Части модели появляются не сразу, поэтому затемнение доходит до них, когда
//! сцена разложилась.

use std::collections::HashMap;

use crate::combat::FlashedMesh;

use bevy::asset::{LoadState, RecursiveDependencyLoadState, RenderAssetUsages};
use bevy::ecs::system::SystemParam;
use bevy::gltf::{Gltf, GltfLoaderSettings, GltfMesh};
use bevy::prelude::*;
use serde::Deserialize;

/// Каталог моделей внутри `assets` и имя списка в нём.
const MODELS_DIR: &str = "models";
const MODELS_LIST: &str = "models.json";

/// Подключает список моделей и замену запасного облика загруженной моделью.
pub struct ModelsPlugin;

impl Plugin for ModelsPlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(ModelBank::load(MODELS_DIR, MODELS_LIST))
            .init_resource::<ShadeCache>()
            .add_systems(
                Update,
                (track_loading, swap_fallbacks, attach_shadow_proxies, apply_shade, strip_shadows)
                    .chain()
                    .in_set(crate::frame::GameSet::Presentation),
            );
    }
}

/// Одна запись списка моделей.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ModelEntry {
    /// Идентификатор, по которому код игры просит облик объекта.
    pub id: String,
    /// Имя файла GLB рядом со списком.
    #[serde(default)]
    pub file: String,
    /// Масштаб модели. Игровые размеры и столкновения от него не зависят.
    #[serde(default = "unit_scale")]
    pub scale: f32,
    /// Поворот вокруг вертикали, рад. Объекты игры смотрят на -Z: модели, которая смотрит
    /// на +Z, нужен поворот на π.
    #[serde(default)]
    pub rotation_y: f32,
    /// Высота начала координат модели над низом объекта, м.
    #[serde(default)]
    pub offset_y: f32,
    /// Бюджет треугольников. Ноль — без проверки.
    #[serde(default)]
    pub budget: usize,
    /// Доля треугольников модели на телефоне (`src/lod.rs`): 0,25 — четверть. Без поля — вся сетка.
    #[serde(default = "full_detail")]
    pub mobile_detail: f32,
    /// Доля треугольников грубого силуэта, которым модель отбрасывает тень на телефоне
    /// (`src/lod.rs`). Без поля тень отбрасывает сама модель.
    #[serde(default)]
    pub mobile_shadow: f32,
    /// Доля, с которой нормали кроны поворачиваются к эллипсоиду вокруг неё (`soften_crown`):
    /// крона освещается как объём, а не россыпью пластин. Без поля — нормали модели как есть.
    #[serde(default)]
    pub soft_crown: f32,
    /// Главные цвета нижних 70 % высоты модели, sRGB `#rrggbb`, по убыванию площади: для обломков.
    /// Считает `scripts/model_colors.py`.
    #[serde(default)]
    pub colors: Vec<String>,
    /// Главные цвета верхних 30 % высоты модели (крыша дома).
    #[serde(default)]
    pub top_colors: Vec<String>,
}

fn full_detail() -> f32 {
    1.0
}

fn unit_scale() -> f32 {
    1.0
}

impl ModelEntry {
    /// Положение модели относительно низа объекта.
    pub fn transform(&self) -> Transform {
        Transform::from_xyz(0.0, self.offset_y, 0.0)
            .with_rotation(Quat::from_rotation_y(self.rotation_y))
            .with_scale(Vec3::splat(self.scale))
    }
}

/// Цвета модели для обломков: текстуры живут только в видеопамяти, поэтому палитра посчитана
/// заранее и лежит в списке.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelColors {
    /// Нижние 70 % высоты: стены, кузов. Не пустой.
    pub body: Vec<Color>,
    /// Верхние 30 % высоты: крыша. Не пустой: без своих цветов — цвета тела.
    pub top: Vec<Color>,
}

impl ModelColors {
    /// Палитра записи; `None`, если в записи нет ни одного разборчивого цвета.
    fn of(entry: &ModelEntry) -> Option<Self> {
        let parse = |list: &[String]| -> Vec<Color> {
            list.iter().filter_map(|hex| Srgba::hex(hex).ok().map(Color::from)).collect()
        };
        let mut body = parse(&entry.colors);
        let mut top = parse(&entry.top_colors);
        if body.is_empty() {
            body = top.clone();
        }
        if top.is_empty() {
            top = body.clone();
        }
        (!body.is_empty()).then_some(Self { body, top })
    }

    /// Цвет тела по номеру куска: куски перебирают палитру по кругу.
    pub fn body(&self, index: usize) -> Color {
        self.body[index % self.body.len()]
    }

    /// Цвет верха по номеру куска.
    pub fn top(&self, index: usize) -> Color {
        self.top[index % self.top.len()]
    }

    /// Цвет любой части модели: тело и верх вперемешку, тела больше.
    pub fn any(&self, index: usize) -> Color {
        if index % 3 == 2 { self.top(index / 3) } else { self.body(index) }
    }
}

/// Содержимое файла списка.
#[derive(Deserialize)]
struct ListFile {
    models: Vec<ModelEntry>,
}

/// Разбирает текст списка.
pub fn parse_list(json: &str) -> Result<Vec<ModelEntry>, serde_json::Error> {
    serde_json::from_str::<ListFile>(json).map(|file| file.models)
}

/// Загруженная модель: весь файл и его сцена.
struct Handles {
    gltf: Handle<Gltf>,
    scene: Handle<WorldAsset>,
    /// Силуэты для тени на телефоне (`mobile_shadow`): меш модели → его силуэт.
    shadow_proxies: HashMap<AssetId<Mesh>, Handle<Mesh>>,
}

/// Что сейчас с моделью.
enum ModelState {
    /// Файла рядом со списком нет: остаётся запасной облик.
    Missing,
    /// Файл есть, модель ещё никто не просил.
    Idle,
    /// Грузится файл. Сцену запрашивать нельзя, пока файл не загрузился: запрос `x.glb`
    /// и `x.glb#Scene0` в одном кадре грузит файл дважды (bevy#10549), и второй раз затирает
    /// то, что сделали с первым (упрощение для телефона).
    Loading(Handle<Gltf>),
    Ready(Handles),
    /// Файл не загрузился: остаётся запасной облик.
    Failed,
}

/// Запись списка и состояние её файла.
struct Model {
    entry: ModelEntry,
    /// Путь к файлу для загрузчика: от каталога `assets`.
    path: String,
    state: ModelState,
}

/// Текстуры и материалы моделей живут только в видеопамяти: копия картинок в памяти игры
/// после передачи в видеокарту освобождается. В браузере на телефоне это сотни мегабайт.
fn texture_in_gpu_only(settings: &mut GltfLoaderSettings) {
    settings.load_materials = RenderAssetUsages::RENDER_WORLD;
}

/// Модели по идентификатору.
#[derive(Resource, Default)]
pub struct ModelBank {
    models: HashMap<String, Model>,
}

impl ModelBank {
    /// Читает `assets/<dir>/<file>` и отмечает, у каких записей есть файл модели.
    ///
    /// Ошибки не останавливают игру: о них пишется в лог, объекты получают запасной облик.
    pub fn load(dir: &str, file: &str) -> Self {
        let mut bank = Self::default();
        let json = match crate::platform::read_list(dir, file) {
            Ok(json) => json,
            Err(error) => {
                warn!("Модели: не прочитан список {error}");
                return bank;
            }
        };
        let entries = match parse_list(&json) {
            Ok(entries) => entries,
            Err(error) => {
                warn!("Модели: ошибка в {dir}/{file}: {error}");
                return bank;
            }
        };

        let mut missing = Vec::new();
        for entry in entries {
            let exists = crate::platform::asset_exists(dir, &entry.file);
            if !exists {
                missing.push(entry.id.clone());
            }
            let id = entry.id.clone();
            let model = Model {
                path: format!("{dir}/{}", entry.file),
                state: if exists { ModelState::Idle } else { ModelState::Missing },
                entry,
            };
            if bank.models.insert(id.clone(), model).is_some() {
                warn!("Модели: идентификатор «{id}» повторяется, взята последняя запись");
            }
        }

        info!(
            "Модели: записей {}, с файлом {}",
            bank.models.len(),
            bank.models.len() - missing.len().min(bank.models.len())
        );
        if !missing.is_empty() {
            warn!("Модели: нет файлов, будет запасной облик: {}", missing.join(", "));
        }
        bank
    }

    /// Цвета модели `id` для обломков. `None` — модели нет (объект показан примитивами) или
    /// у записи нет цветов: тогда обломки берут цвета запасного облика.
    pub fn colors(&self, id: &str) -> Option<ModelColors> {
        let model = self.models.get(id)?;
        if matches!(model.state, ModelState::Missing | ModelState::Failed) {
            return None;
        }
        ModelColors::of(&model.entry)
    }

    /// Растяжка модели `id` из списка, если запись есть.
    pub fn entry_transform(&self, id: &str) -> Option<Transform> {
        self.models.get(id).map(|model| model.entry.transform())
    }

    /// Файл glTF модели `id`, если он загружен со всеми зависимостями.
    pub fn ready_gltf(&self, id: &str) -> Option<Handle<Gltf>> {
        match &self.models.get(id)?.state {
            ModelState::Ready(handles) => Some(handles.gltf.clone()),
            _ => None,
        }
    }

    /// Ставит на загрузку все модели списка: прогрев (`src/prewarm.rs`) берёт их заранее,
    /// чтобы первый объект с моделью не ждал файла и шейдеров.
    pub fn request_all(&mut self, asset_server: &AssetServer) {
        let ids: Vec<String> = self.models.keys().cloned().collect();
        for id in ids {
            self.request(asset_server, &id);
        }
    }

    /// Сцены загруженных моделей.
    pub fn ready_scenes(&self) -> Vec<Handle<WorldAsset>> {
        self.models
            .values()
            .filter_map(|model| match &model.state {
                ModelState::Ready(handles) => Some(handles.scene.clone()),
                _ => None,
            })
            .collect()
    }

    /// Сколько моделей поставлено на загрузку: грузятся, загружены или не загрузились.
    pub fn requested(&self) -> usize {
        self.models
            .values()
            .filter(|model| matches!(model.state, ModelState::Loading(_) | ModelState::Ready(_) | ModelState::Failed))
            .count()
    }

    /// Сколько моделей ещё грузится.
    pub fn loading(&self) -> usize {
        self.models
            .values()
            .filter(|model| matches!(model.state, ModelState::Loading(_)))
            .count()
    }

    /// Сцена модели, её положение относительно низа объекта и признак «уже загружена».
    /// Первый запрос ставит файл на загрузку. `None` — модели нет, нужен запасной облик.
    /// Сцена есть, только когда модель загружена.
    fn request(
        &mut self,
        asset_server: &AssetServer,
        id: &str,
    ) -> Option<(Option<Handle<WorldAsset>>, Transform, bool)> {
        let model = self.models.get_mut(id)?;
        if matches!(model.state, ModelState::Idle) {
            model.state = ModelState::Loading(
                asset_server
                    .load_builder()
                    .with_settings(texture_in_gpu_only)
                    .load(model.path.clone()),
            );
        }
        match &model.state {
            ModelState::Loading(_) => Some((None, model.entry.transform(), false)),
            ModelState::Ready(handles) => Some((Some(handles.scene.clone()), model.entry.transform(), true)),
            ModelState::Missing | ModelState::Idle | ModelState::Failed => None,
        }
    }
}

/// Доступ к моделям из системы, которая создаёт облик объектов.
#[derive(SystemParam)]
pub struct Models<'w> {
    bank: ResMut<'w, ModelBank>,
    asset_server: Res<'w, AssetServer>,
}

impl Models<'_> {
    /// Есть ли у `id` файл модели: тогда объект показывается моделью, а не примитивами.
    pub fn has(&self, id: &str) -> bool {
        self.bank
            .models
            .get(id)
            .is_some_and(|model| !matches!(model.state, ModelState::Missing | ModelState::Failed))
    }

    /// Файл glTF модели `id`, если она уже запрошена: из него берутся анимации.
    pub fn gltf(&self, id: &str) -> Option<Handle<Gltf>> {
        match &self.bank.models.get(id)?.state {
            ModelState::Loading(gltf) => Some(gltf.clone()),
            ModelState::Ready(handles) => Some(handles.gltf.clone()),
            _ => None,
        }
    }

    /// Вешает на объект облик `id`: модель из списка или запасной облик из примитивов.
    ///
    /// `ground` — низ объекта в системе родителя: от него отсчитываются смещение, поворот
    /// и масштаб из списка. `fallback` создаёт запасной облик прямо в родителе. Пока модель
    /// грузится, видны примитивы; когда она загрузится, они убираются. Если модели нет или она
    /// не загрузилась, примитивы остаются.
    pub fn spawn_visual(
        &mut self,
        parent: &mut ChildSpawnerCommands,
        id: &str,
        ground: Transform,
        fallback: impl FnOnce(&mut FallbackSpawner),
    ) {
        let model = self.bank.request(&self.asset_server, id);
        let mut parts = Vec::new();
        if model.as_ref().is_none_or(|(.., ready)| !ready) {
            fallback(&mut FallbackSpawner {
                parent: &mut *parent,
                spawned: &mut parts,
            });
        }
        let Some((scene, transform, ready)) = model else {
            return;
        };
        // Пока файл грузится, корень облика стоит без сцены: её вешает `swap_fallbacks`.
        let mut visual = parent.spawn((ground * transform, Visibility::default(), ModelVisual(id.to_owned())));
        if let Some(scene) = scene {
            visual.insert(WorldAssetRoot(scene));
        }
        // Замер: `debug.spaceguard.off model:tree_pine` прячет модель (`perf::off`).
        if crate::perf::off(&format!("model:{id}")) {
            visual.insert(Visibility::Hidden);
        }
        if !ready {
            visual.insert(PendingModel {
                id: id.to_owned(),
                fallback: parts,
            });
        }
    }
}

/// Корень облика модели: её идентификатор из списка. По нему сводка замера делит треугольники.
#[derive(Component, Debug, Clone)]
pub struct ModelVisual(pub String);

/// Создаёт части запасного облика и запоминает их, чтобы убрать, когда модель загрузится.
pub struct FallbackSpawner<'a, 'w> {
    parent: &'a mut ChildSpawnerCommands<'w>,
    spawned: &'a mut Vec<Entity>,
}

impl FallbackSpawner<'_, '_> {
    /// Создаёт часть запасного облика как дочернюю сущность объекта.
    pub fn spawn(&mut self, bundle: impl Bundle) -> EntityCommands<'_> {
        let part = self.parent.spawn(bundle);
        self.spawned.push(part.id());
        part
    }
}

/// Модель ещё грузится: рядом с ней стоит запасной облик.
#[derive(Component)]
struct PendingModel {
    id: String,
    /// Части запасного облика: убираются, когда модель загрузилась.
    fallback: Vec<Entity>,
}

/// Следит за загрузкой моделей: отмечает готовые и не загрузившиеся, сверяет бюджет треугольников.
fn track_loading(
    asset_server: Res<AssetServer>,
    mut bank: ResMut<ModelBank>,
    gltfs: Res<Assets<Gltf>>,
    gltf_meshes: Res<Assets<GltfMesh>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
) {
    if !bank.models.values().any(|model| matches!(model.state, ModelState::Loading(_))) {
        return;
    }
    // Подготовка модели (силуэт, упрощение, нормали кроны) идёт в главном потоке. Прогрев просит весь
    // каталог сразу, и готовые в одном кадре модели иначе остановили бы его целиком: за кадр — сколько
    // успеется за `PREPARE_BUDGET`, хотя бы одна, остальные ждут следующего.
    let started = bevy::platform::time::Instant::now();
    let mut prepared = false;
    for model in bank.models.values_mut() {
        let ModelState::Loading(gltf_handle) = &model.state else {
            continue;
        };
        if prepared && started.elapsed() > PREPARE_BUDGET {
            break;
        }
        let id = &model.entry.id;
        let failure = match (
            asset_server.load_state(gltf_handle),
            asset_server.recursive_dependency_load_state(gltf_handle),
        ) {
            (LoadState::Failed(error), _) | (_, RecursiveDependencyLoadState::Failed(error)) => Some(error),
            _ => None,
        };
        if let Some(error) = failure {
            warn!("Модели: «{id}» не загружена, остаётся запасной облик: {error}");
            model.state = ModelState::Failed;
            continue;
        }
        if !asset_server.is_loaded_with_dependencies(gltf_handle) {
            continue;
        }
        let Some(scene) = gltfs.get(gltf_handle).and_then(|gltf| gltf.scenes.first().cloned()) else {
            warn!("Модели: в «{id}» нет сцены, остаётся запасной облик");
            model.state = ModelState::Failed;
            continue;
        };
        let mut handles = Handles {
            gltf: gltf_handle.clone(),
            scene,
            shadow_proxies: HashMap::new(),
        };
        let triangles = gltfs
            .get(&handles.gltf)
            .map_or(0, |gltf| triangle_count(gltf, &gltf_meshes, &meshes));
        let budget = model.entry.budget;
        if budget > 0 && triangles > budget {
            warn!("Модели: «{id}» тяжелее бюджета: треугольников {triangles}, бюджет {budget}");
        }
        // На телефоне сетка упрощается до сцены: все экземпляры модели берут уже упрощённую.
        // Доля — `mobile_detail` модели, умноженная на `models.detail` профиля платформы
        // (для замера — `detail 0.4`, см. `profile.rs`).
        crate::trail::mark(format!("model {id}: loaded, {triangles} triangles"));
        let lod = &crate::profile::get().models;
        let detail = model.entry.mobile_detail * lod.detail;
        // Силуэт для тени строится из полной сетки, до её упрощения.
        let shadow = model.entry.mobile_shadow;
        if lod.shadow_proxies
            && shadow > 0.0
            && !crate::perf::off("proxies")
            && let Some(gltf) = gltfs.get(&handles.gltf)
        {
            crate::trail::mark(format!("model {id}: shadow proxy"));
            let (mut before, mut after) = (0, 0);
            for primitive in gltf.meshes.iter().filter_map(|m| gltf_meshes.get(m)).flat_map(|m| &m.primitives) {
                let Some(proxy) = meshes.get(&primitive.mesh).and_then(|mesh| {
                    before += mesh_triangles(mesh);
                    crate::lod::shadow_proxy(mesh, shadow)
                }) else {
                    continue;
                };
                after += mesh_triangles(&proxy);
                handles.shadow_proxies.insert(primitive.mesh.id(), meshes.add(proxy));
            }
            info!("Модели: «{id}» отбрасывает тень силуэтом: треугольников {before} → {after}");
        }
        if lod.simplify && detail < 1.0 && let Some(gltf) = gltfs.get(&handles.gltf) {
            crate::trail::mark(format!("model {id}: simplify"));
            let (mut before, mut after) = (0, 0);
            for primitive in gltf.meshes.iter().filter_map(|m| gltf_meshes.get(m)).flat_map(|m| &m.primitives) {
                if let Some(mesh) = meshes.get_mut(&primitive.mesh)
                    && let Some((was, now)) = crate::lod::simplify(&mut mesh.into_inner(), detail)
                {
                    before += was;
                    after += now;
                }
            }
            info!("Модели: «{id}» упрощена для телефона: треугольников {before} → {after}");
        }
        let soft = model.entry.soft_crown;
        if soft > 0.0 && let Some(gltf) = gltfs.get(&handles.gltf) {
            for primitive in gltf.meshes.iter().filter_map(|m| gltf_meshes.get(m)).flat_map(|m| &m.primitives) {
                if let Some(mesh) = meshes.get_mut(&primitive.mesh) {
                    soften_crown(&mut mesh.into_inner(), soft);
                }
            }
            // Материал glTF — подписанный ресурс `Material{i}/std` файла. Обе стороны пластины
            // рисуются, но обратная не разворачивает нормаль: иначе пластина от солнца темнеет пятном.
            let path = asset_server.get_path(&handles.gltf).map(|path| path.into_owned());
            for i in 0..gltf.materials.len() {
                let Some(handle) = path.clone().and_then(|path| {
                    asset_server.get_handle::<StandardMaterial>(path.with_label(format!("Material{i}/std")))
                }) else {
                    continue;
                };
                if let Some(mut material) = materials.get_mut(&handle) {
                    material.double_sided = false;
                    material.cull_mode = None;
                }
            }
        }
        crate::trail::mark(format!("model {id}: ready"));
        model.state = ModelState::Ready(handles);
        prepared = true;
    }
}

/// Сколько времени кадра отдаётся подготовке загруженных моделей.
const PREPARE_BUDGET: std::time::Duration = std::time::Duration::from_millis(8);

/// Поворачивает нормали кроны к нормалям эллипсоида вокруг неё на долю `share`; ствол — у оси
/// и ниже центра кроны — остаётся как был. Центр — середина рамки меша по горизонтали и 0,62 высоты.
fn soften_crown(mesh: &mut Mesh, share: f32) {
    use bevy::mesh::VertexAttributeValues;
    let Some(VertexAttributeValues::Float32x3(positions)) = mesh.attribute(Mesh::ATTRIBUTE_POSITION) else {
        return;
    };
    let positions: Vec<Vec3> = positions.iter().map(|p| Vec3::from_array(*p)).collect();
    let (mut lo, mut hi) = (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN));
    for p in &positions {
        lo = lo.min(*p);
        hi = hi.max(*p);
    }
    let height = hi.y - lo.y;
    let center = Vec3::new((lo.x + hi.x) * 0.5, lo.y + height * 0.62, (lo.z + hi.z) * 0.5);
    let radii = Vec3::new((hi.x - lo.x) * 0.5, height * 0.45, (hi.z - lo.z) * 0.5).max(Vec3::splat(1e-3));
    let Some(VertexAttributeValues::Float32x3(normals)) = mesh.attribute_mut(Mesh::ATTRIBUTE_NORMAL) else {
        return;
    };
    for (normal, p) in normals.iter_mut().zip(&positions) {
        let d = *p - center;
        let ellipsoid = (d / (radii * radii)).normalize_or(Vec3::Y);
        let axis = Vec2::new(d.x / radii.x, d.z / radii.z).length();
        let below = ((center.y - p.y) / radii.y).clamp(0.0, 1.0);
        let trunk = (1.0 - (axis / 0.18).clamp(0.0, 1.0)) * (below * 2.0).clamp(0.0, 1.0);
        let old = Vec3::from_array(*normal);
        *normal = old.lerp(ellipsoid, share * (1.0 - trunk)).normalize_or(old).to_array();
    }
}

/// Треугольников во всех мешах файла модели.
fn triangle_count(gltf: &Gltf, gltf_meshes: &Assets<GltfMesh>, meshes: &Assets<Mesh>) -> usize {
    gltf.meshes
        .iter()
        .filter_map(|mesh| gltf_meshes.get(mesh))
        .flat_map(|mesh| mesh.primitives.iter())
        .filter_map(|primitive| meshes.get(&primitive.mesh))
        .map(mesh_triangles)
        .sum()
}

/// Треугольников в меше из списка треугольников. Данные меша, уже отданные видеокарте, не считаются.
fn mesh_triangles(mesh: &Mesh) -> usize {
    match mesh.try_indices_option() {
        Ok(Some(indices)) => indices.len() / 3,
        Ok(None) => mesh
            .try_attribute(Mesh::ATTRIBUTE_POSITION)
            .map_or(0, |positions| positions.len() / 3),
        Err(_) => 0,
    }
}

/// Убирает запасной облик у загруженных моделей и сцену у не загрузившихся.
fn swap_fallbacks(
    mut commands: Commands,
    bank: Res<ModelBank>,
    pending: Query<(Entity, &PendingModel, Has<Children>, Has<WorldAssetRoot>)>,
) {
    for (entity, model, spawned, has_scene) in &pending {
        match bank.models.get(&model.id).map(|model| &model.state) {
            // Файл загрузился: корню облика — сцена модели.
            Some(ModelState::Ready(handles)) if !has_scene => {
                commands.entity(entity).try_insert(WorldAssetRoot(handles.scene.clone()));
            }
            // Примитивы уходят, когда сцена модели уже стоит на месте: без кадра с пустотой.
            Some(ModelState::Ready(_)) if spawned => {
                for &part in &model.fallback {
                    commands.entity(part).try_despawn();
                }
                commands.entity(entity).try_remove::<PendingModel>();
            }
            Some(ModelState::Failed) | None => commands.entity(entity).try_despawn(),
            _ => {}
        }
    }
}

/// Силуэт модели для тени: дочерний к мешу сцены, на слое [`crate::lod::SHADOW_LAYER`].
/// Его не видит камера и не трогают обломки (`fragments::Breaker`).
#[derive(Component)]
pub struct ShadowProxy;

/// Меш модели с силуэтом (`mobile_shadow`) перестаёт отбрасывать тень сам: под ним встаёт силуэт
/// с тем же материалом. Меши сцены появляются, когда модель разложилась, поэтому их ловит `Added`.
/// На «Низкой» теней солнца нет (`quality::apply_quality`), и силуэтов нет: сущности под каждым
/// деревом леса лишь занимали бы память и обход видимости. Смена ступени их убирает или ставит
/// заново всем мешам моделей; сами сетки силуэтов остаются в [`Handles`].
#[allow(clippy::too_many_arguments)]
fn attach_shadow_proxies(
    mut commands: Commands,
    bank: Res<ModelBank>,
    quality: Res<crate::quality::Quality>,
    mut shadows_were: Local<Option<bool>>,
    added: Query<Entity, (Added<Mesh3d>, Without<ShadowProxy>)>,
    meshes: Query<(Entity, &Mesh3d, &MeshMaterial3d<StandardMaterial>, Option<&Children>), Without<ShadowProxy>>,
    proxies: Query<Entity, With<ShadowProxy>>,
    parents: Query<&ChildOf>,
    visuals: Query<&ModelVisual>,
    no_shadow: Query<(), With<NoShadow>>,
) {
    let shadows = *quality != crate::quality::Quality::Low && !crate::perf::off("shadows");
    let was = shadows_were.replace(shadows);
    if !shadows {
        if was == Some(true) {
            for proxy in &proxies {
                commands.entity(proxy).try_despawn();
            }
        }
        return;
    }
    // Тени только что включились: силуэт получают все меши, у которых он есть в модели.
    let all = was == Some(false);
    let with_proxy: std::collections::HashSet<AssetId<Mesh>> = if all {
        bank.models
            .values()
            .filter_map(|model| match &model.state {
                ModelState::Ready(handles) => Some(handles.shadow_proxies.keys().copied()),
                _ => None,
            })
            .flatten()
            .collect()
    } else {
        Default::default()
    };
    let candidates: Vec<Entity> = if all {
        meshes
            .iter()
            .filter(|(_, mesh, _, children)| {
                with_proxy.contains(&mesh.0.id())
                    && !children.is_some_and(|children| children.iter().any(|child| proxies.contains(child)))
            })
            .map(|(entity, ..)| entity)
            .collect()
    } else {
        added.iter().collect()
    };
    for entity in candidates {
        let Ok((_, mesh, material, _)) = meshes.get(entity) else {
            continue;
        };
        let Some(visual) = parents.iter_ancestors(entity).find_map(|a| visuals.get(a).ok()) else {
            continue;
        };
        let Some(ModelState::Ready(handles)) = bank.models.get(&visual.0).map(|model| &model.state) else {
            continue;
        };
        let Some(proxy) = handles.shadow_proxies.get(&mesh.0.id()) else {
            continue;
        };
        // Мелочь без тени остаётся без тени и без силуэта.
        if parents.iter_ancestors(entity).any(|a| no_shadow.contains(a)) {
            continue;
        }
        commands.entity(entity).try_insert(bevy::light::NotShadowCaster).with_child((
            ShadowProxy,
            Mesh3d(proxy.clone()),
            MeshMaterial3d(material.0.clone()),
            Transform::IDENTITY,
            Visibility::Inherited,
            bevy::camera::visibility::RenderLayers::layer(crate::lod::SHADOW_LAYER),
        ));
    }
}

/// Затемнение всех мешей под сущностью: 1 — как есть, 0 — чёрный. Текстуры остаются.
#[derive(Component, Clone, Copy)]
pub struct ModelShade(pub f32);

/// Затемнённые копии материалов и их исходники.
#[derive(Resource, Default)]
struct ShadeCache {
    /// (исходный материал, ступень затемнения) → копия.
    shaded: HashMap<(AssetId<StandardMaterial>, u32), Handle<StandardMaterial>>,
    /// Копия → исходный материал: повторное затемнение считается от исходника.
    original: HashMap<AssetId<StandardMaterial>, Handle<StandardMaterial>>,
}

/// Ступень затемнения для ключа кэша: сотые доли.
fn shade_step(shade: f32) -> u32 {
    (shade.clamp(0.0, 1.0) * 100.0).round() as u32
}

/// Подменяет материалы мешей под [`ModelShade`] затемнёнными копиями. Меш во вспышке попадания
/// не трогается: вспышка вернёт ему материал, и затемнение ляжет в следующем кадре.
fn apply_shade(
    mut cache: ResMut<ShadeCache>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    roots: Query<(Entity, &ModelShade)>,
    children: Query<&Children>,
    mut parts: Query<&mut MeshMaterial3d<StandardMaterial>, Without<FlashedMesh>>,
) {
    for (root, shade) in &roots {
        let step = shade_step(shade.0);
        for part in children.iter_descendants(root) {
            let Ok(mut material) = parts.get_mut(part) else {
                continue;
            };
            let original = cache
                .original
                .get(&material.0.id())
                .cloned()
                .unwrap_or_else(|| material.0.clone());
            let key = (original.id(), step);
            if let Some(shaded) = cache.shaded.get(&key) {
                if material.0 != *shaded {
                    material.0 = shaded.clone();
                }
                continue;
            }
            let Some(mut copy) = materials.get(&original).cloned() else {
                continue;
            };
            let k = step as f32 / 100.0;
            let c = copy.base_color.to_linear();
            copy.base_color = Color::LinearRgba(LinearRgba::new(c.red * k, c.green * k, c.blue * k, c.alpha));
            copy.emissive = copy.emissive * k;
            let shaded = materials.add(copy);
            cache.original.insert(shaded.id(), original);
            cache.shaded.insert(key, shaded.clone());
            material.0 = shaded;
        }
    }
}

/// Мелочь без теней: у мешей под сущностью с этой меткой, и модели, и запасного облика, тени нет.
/// Тень мелочи почти не видна, а проход теней рисует каждый её меш заново.
#[derive(Component)]
pub struct NoShadow;

/// Новые меши под [`NoShadow`] получают `NotShadowCaster`: меши модели появляются, когда
/// она загрузится, поэтому метка ставится на корень, а не на меши.
fn strip_shadows(
    mut commands: Commands,
    meshes: Query<Entity, (Added<Mesh3d>, Without<bevy::light::NotShadowCaster>, Without<ShadowProxy>)>,
    parents: Query<&ChildOf>,
    marked: Query<(), With<NoShadow>>,
) {
    for mesh in &meshes {
        if marked.contains(mesh) || parents.iter_ancestors(mesh).any(|e| marked.contains(e)) {
            commands.entity(mesh).try_insert(bevy::light::NotShadowCaster);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shade_is_counted_from_the_original() {
        let mut app = App::new();
        app.init_resource::<Assets<StandardMaterial>>()
            .init_resource::<ShadeCache>()
            .add_systems(Update, apply_shade);
        let original = app
            .world_mut()
            .resource_mut::<Assets<StandardMaterial>>()
            .add(StandardMaterial {
                base_color: Color::LinearRgba(LinearRgba::rgb(1.0, 0.5, 0.2)),
                ..default()
            });
        let root = app.world_mut().spawn(ModelShade(0.5)).id();
        let part = app.world_mut().spawn((MeshMaterial3d(original.clone()), ChildOf(root))).id();
        let color = |app: &App| {
            let handle = &app.world().get::<MeshMaterial3d<StandardMaterial>>(part).unwrap().0;
            app.world().resource::<Assets<StandardMaterial>>().get(handle).unwrap().base_color.to_linear()
        };
        app.update();
        assert!((color(&app).red - 0.5).abs() < 1e-4);
        // Сильнее затемнение — снова от исходного цвета, а не поверх прошлого.
        app.world_mut().entity_mut(root).insert(ModelShade(0.2));
        app.update();
        assert!((color(&app).red - 0.2).abs() < 1e-4);
        app.update();
        assert!((color(&app).red - 0.2).abs() < 1e-4);
    }

    #[test]
    fn list_is_parsed() {
        let json = r#"{ "models": [
            { "id": "rover_body", "file": "rover_body.glb", "scale": 0.8, "rotation_y": 3.14159,
              "offset_y": 0.688, "budget": 15000 }
        ] }"#;
        let entries = parse_list(json).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "rover_body");
        assert_eq!(entries[0].file, "rover_body.glb");
        assert_eq!(entries[0].scale, 0.8);
        assert_eq!(entries[0].budget, 15000);
    }

    #[test]
    fn missing_fields_get_defaults() {
        let entries = parse_list(r#"{ "models": [ { "id": "tree_1" } ] }"#).unwrap();
        assert!(entries[0].file.is_empty());
        assert_eq!(entries[0].scale, 1.0);
        assert_eq!(entries[0].rotation_y, 0.0);
        assert_eq!(entries[0].offset_y, 0.0);
        assert_eq!(entries[0].budget, 0);
    }

    #[test]
    fn colors_are_parsed_and_fill_each_other() {
        let entries = parse_list(
            r##"{ "models": [
                { "id": "a", "colors": ["#ff0000", "не цвет", "#00ff00"], "top_colors": ["#0000ff"] },
                { "id": "b", "top_colors": ["#0000ff"] },
                { "id": "c" }
            ] }"##,
        )
        .unwrap();
        let a = ModelColors::of(&entries[0]).unwrap();
        assert_eq!(a.body, vec![Color::from(Srgba::RED), Color::from(Srgba::GREEN)]);
        assert_eq!(a.top(5), Color::from(Srgba::BLUE));
        assert_eq!(a.body(3), Color::from(Srgba::GREEN));
        let b = ModelColors::of(&entries[1]).unwrap();
        assert_eq!(b.body, b.top);
        assert!(ModelColors::of(&entries[2]).is_none());
    }

    /// У каждой модели репозитория посчитаны цвета для обломков.
    #[test]
    fn repository_models_have_colors() {
        let entries = parse_list(include_str!("../assets/models/models.json")).unwrap();
        let bare: Vec<_> = entries
            .iter()
            .filter(|entry| ModelColors::of(entry).is_none())
            .map(|entry| entry.id.as_str())
            .collect();
        assert!(bare.is_empty(), "нет цветов у {bare:?}: запусти scripts/model_colors.py");
    }

    #[test]
    fn broken_list_is_an_error() {
        assert!(parse_list(r#"{ "models": [ { "file": "без id.glb" } ] }"#).is_err());
        assert!(parse_list("не json").is_err());
    }

    #[test]
    fn entry_transform_lifts_turns_and_scales() {
        let entries = parse_list(
            r#"{ "models": [ { "id": "a", "scale": 2.0, "rotation_y": 3.14159265, "offset_y": 0.5 } ] }"#,
        )
        .unwrap();
        let transform = entries[0].transform();
        assert_eq!(transform.translation, Vec3::new(0.0, 0.5, 0.0));
        assert_eq!(transform.scale, Vec3::splat(2.0));
        // Поворот на π разворачивает модель носом с +Z на -Z.
        assert!((transform.rotation * Vec3::Z - Vec3::NEG_Z).length() < 1e-4);
    }

    /// Список из репозитория читается игрой, идентификаторы не повторяются, файлы лежат рядом.
    #[test]
    fn repository_list_is_valid() {
        let entries = parse_list(include_str!("../assets/models/models.json")).unwrap();
        let mut ids: Vec<_> = entries.iter().map(|entry| entry.id.as_str()).collect();
        ids.sort_unstable();
        let total = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), total, "идентификаторы повторяются");

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets").join(MODELS_DIR);
        let missing: Vec<_> = entries
            .iter()
            .filter(|entry| entry.file.is_empty() || !dir.join(&entry.file).is_file())
            .map(|entry| entry.id.as_str())
            .collect();
        assert!(missing.is_empty(), "нет файлов моделей у записей {missing:?}");
    }

    #[test]
    fn мягкая_крона_смотрит_наружу_а_ствол_как_был() {
        let positions = vec![[0.0, 0.0, 0.0], [0.0, 10.0, 0.0], [2.0, 6.2, 0.0], [-2.0, 6.2, 0.0], [0.0, 6.2, 2.0], [0.0, 6.2, -2.0]];
        let normals = vec![[1.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 1.0, 0.0], [0.0, 1.0, 0.0], [0.0, 1.0, 0.0]];
        let mut mesh = Mesh::new(bevy::mesh::PrimitiveTopology::TriangleList, RenderAssetUsages::default())
            .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, positions)
            .with_inserted_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
        soften_crown(&mut mesh, 1.0);
        let Some(bevy::mesh::VertexAttributeValues::Float32x3(n)) = mesh.attribute(Mesh::ATTRIBUTE_NORMAL) else {
            panic!("нет нормалей");
        };
        assert_eq!(n[0], [1.0, 0.0, 0.0], "низ ствола не меняется");
        assert!(n[1][1] > 0.99, "верхушка смотрит вверх: {:?}", n[1]);
        assert!(n[2][0] > 0.99, "бок кроны смотрит вбок: {:?}", n[2]);
        for v in n {
            assert!((Vec3::from_array(*v).length() - 1.0).abs() < 1e-4);
        }
    }
}
