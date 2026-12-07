//! Замер скорости игры: оверлей по F3 и прогон `--bench`. Текст оверлея и лога — латиницей:
//! встроенный шрифт Bevy без кириллицы.
//!
//! Время кадра раскладывается по участкам. Основной поток — игровая логика по наборам
//! `GameSet` и движок до и после них. Рендер-поток — наборы `RenderSystems`: он готовит
//! прошлый кадр, пока основной считает новый. Рендер-поток ждёт видеокарту в `PrepareViews`
//! (там берётся следующий кадр окна), поэтому большое время на этом участке значит, что
//! узкое место — видеокарта. Кадр длиннее обоих потоков — основной ждёт рендер на передаче
//! кадра (`Extract`).
//!
//! `--bench` или `--bench=<секунд>`: забег начинается сам, луноход бессмертен, пауза при
//! потере фокуса выключена, вертикальная синхронизация тоже, сводка пишется в лог раз
//! в 5 с, по истечении срока игра закрывается. На Android сводку в logcat включает свойство
//! `debug.spaceguard.perf` (см. [`phone_log`]), части картинки для сравнения выключает [`off`].
//!
//! Отметки времени — системы между наборами `GameSet`: они сами вне наборов, иначе не встать
//! на границу.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use bevy::platform::time::Instant;

use bevy::app::SubApp;
use bevy::prelude::*;
use bevy::render::{Render, RenderApp, RenderSystems};

use crate::enemy::Enemy;
use crate::frame::GameSet;
use crate::quality::Quality;

/// Окно усреднения оверлея, с.
const OVERLAY_WINDOW: f32 = 0.5;
/// Окно усреднения сводки в логе прогона, с.
const LOG_WINDOW: f32 = 5.0;
/// Сколько самых тяжёлых участков потока показывать в оверлее.
const TOP: usize = 4;

/// Наборы основного потока по порядку кадра.
const GAME_SETS: [(GameSet, &str); 11] = [
    (GameSet::Screens, "Screens"),
    (GameSet::Reset, "Reset"),
    (GameSet::Input, "Input"),
    (GameSet::Simulation, "Simulation"),
    (GameSet::SimulationShared, "SimulationShared"),
    (GameSet::Damage, "Damage"),
    (GameSet::ApplyDamage, "ApplyDamage"),
    (GameSet::Death, "Death"),
    (GameSet::Cleanup, "Cleanup"),
    (GameSet::Streaming, "Streaming"),
    (GameSet::Presentation, "Presentation"),
];
/// Участки основного потока: движок до `Update`, наборы игры, движок после.
const MAIN_PARTS: usize = GAME_SETS.len() + 2;

/// Наборы рендер-потока по порядку.
const RENDER_SETS: [(RenderSystems, &str); 10] = [
    (RenderSystems::ExtractCommands, "ExtractCommands"),
    (RenderSystems::PrepareMeshes, "PrepareMeshes"),
    (RenderSystems::CreateViews, "CreateViews"),
    (RenderSystems::Specialize, "Specialize"),
    (RenderSystems::PrepareViews, "PrepareViews (GPU wait)"),
    (RenderSystems::Queue, "Queue"),
    (RenderSystems::PhaseSort, "PhaseSort"),
    (RenderSystems::Prepare, "Prepare"),
    (RenderSystems::Render, "Render (graph, submit)"),
    (RenderSystems::Cleanup, "Cleanup"),
];
const RENDER_PARTS: usize = RENDER_SETS.len();

/// Выключенные для замера части картинки: `adb shell setprop debug.spaceguard.off shadows,bloom`
/// на Android, `SPACE_GUARD_OFF=shadows,bloom` на компьютере и iOS, `?off=shadows` в браузере;
/// читается при запуске.
/// Части: `shadows`, `bloom`, `hdr`, `grass`, `particles`, `lights`, `proxies`, `msaa`, `fxaa`, `model:<id>`.
/// Звёздочка в конце — начало имени: `model:tree*` — все деревья, `model:*` — все модели.
pub fn off(part: &str) -> bool {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        // `SPACE_GUARD_OFF`, `debug.spaceguard.off` на Android, `?off=` в браузере (`profile::debug_value`).
        let text = crate::profile::debug_value("off");
        let list: Vec<String> = text.unwrap_or_default().split(',').map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect();
        if !list.is_empty() {
            info!("Замер: выключено {list:?}");
        }
        list
    })
    .iter()
    .any(|p| p.strip_suffix('*').map_or(p == part, |prefix| part.starts_with(prefix)))
}

/// Сводка замера в лог на телефоне, где нет аргументов запуска: `adb shell setprop
/// debug.spaceguard.perf 1` на Android, `SPACE_GUARD_PERF=1` в окружении запуска на iOS
/// (`scripts/build-ios.sh --run --env SPACE_GUARD_PERF=1`); читается при запуске. Игра не закрывается.
fn phone_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::profile::debug_value("perf").is_some_and(|v| v == "1"))
}

/// Меши, отбрасывающие тень, для сводки: сколько треугольников у каких моделей.
#[derive(bevy::ecs::system::SystemParam)]
struct ShadowCasters<'w, 's> {
    meshes: Query<'w, 's, (&'static Mesh3d, Option<&'static ChildOf>), Without<bevy::light::NotShadowCaster>>,
    names: Query<'w, 's, &'static Name>,
    parents: Query<'w, 's, &'static ChildOf>,
    models: Query<'w, 's, &'static crate::models::ModelVisual>,
    assets: Res<'w, Assets<Mesh>>,
}

impl ShadowCasters<'_, '_> {
    /// Всего треугольников и самые тяжёлые модели: «имя тысяч/экземпляров». Имя — идентификатор
    /// модели над мешем, иначе имя ближайшего предка.
    fn summary(&self) -> String {
        let mut heavy: std::collections::HashMap<String, (usize, usize)> = std::collections::HashMap::new();
        for (mesh, parent) in &self.meshes {
            let triangles = self
                .assets
                .get(&mesh.0)
                .and_then(|m| m.try_indices_option().ok().flatten())
                .map_or(0, |i| i.len() / 3);
            let mut name = None;
            let mut fallback = None;
            let mut owner = parent.map(|p| p.parent());
            for _ in 0..10 {
                let Some(entity) = owner else { break };
                if let Ok(model) = self.models.get(entity) {
                    name = Some(model.0.clone());
                    break;
                }
                if fallback.is_none() {
                    fallback = self.names.get(entity).ok().map(|n| n.as_str().to_owned());
                }
                owner = self.parents.get(entity).ok().map(|p| p.parent());
            }
            let entry = heavy.entry(name.or(fallback).unwrap_or_else(|| "?".to_owned())).or_default();
            entry.0 += triangles;
            entry.1 += 1;
        }
        let total: usize = heavy.values().map(|v| v.0).sum();
        let mut heavy: Vec<_> = heavy.into_iter().collect();
        heavy.sort_by(|a, b| b.1.0.cmp(&a.1.0));
        let top: Vec<String> = heavy.iter().take(12).map(|(n, (t, c))| format!("{n} {}k/{c}", t / 1000)).collect();
        format!("{}k: {}", total / 1000, top.join(", "))
    }
}

/// Рендер-мир, раз в [`LOG_WINDOW`]: сколько пакетов отрисовки в основном проходе и в тенях.
/// Корзина — один вызов отрисовки на все свои сущности (меш и материал общие), несливаемые
/// сущности рисуются по одной. Без предобработки на видеокарте (Android) пакеты собирает процессор.
fn log_batches(
    bench: Res<Bench>,
    opaque: Res<bevy::render::render_phase::ViewBinnedRenderPhases<bevy::core_pipeline::core_3d::Opaque3d>>,
    shadow: Res<bevy::render::render_phase::ViewBinnedRenderPhases<bevy::pbr::Shadow>>,
    mut last: Local<Option<Instant>>,
) {
    if !bench.on && !phone_log() {
        return;
    }
    let now = Instant::now();
    if last.is_some_and(|at| now.duration_since(at).as_secs_f32() < LOG_WINDOW) {
        return;
    }
    *last = Some(now);
    fn count<B: bevy::render::render_phase::BinnedPhaseItem>(
        phases: &bevy::render::render_phase::ViewBinnedRenderPhases<B>,
    ) -> String {
        let (mut views, mut bins, mut batched, mut single_bins, mut single, mut multi) = (0, 0, 0, 0, 0, 0);
        for phase in phases.0.values() {
            views += 1;
            bins += phase.batchable_meshes.len();
            batched += phase.batchable_meshes.values().map(|bin| bin.entities().len()).sum::<usize>();
            single_bins += phase.unbatchable_meshes.len();
            single += phase.unbatchable_meshes.values().map(|bin| bin.entities.len()).sum::<usize>();
            multi += phase.multidrawable_meshes.len();
        }
        format!("views {views}, bins {bins} ({batched} entities), unbatchable {single_bins} ({single}), multidraw sets {multi}")
    }
    info!("  batches: opaque {}; shadow {}", count(&opaque), count(&shadow));
}

/// Прячет эффекты частиц и точечные источники света, если они выключены для замера.
fn hide_particles(
    mut effects: Query<&mut Visibility, Added<bevy_hanabi::prelude::ParticleEffect>>,
    mut lights: Query<&mut Visibility, (Added<PointLight>, Without<bevy_hanabi::prelude::ParticleEffect>)>,
) {
    if off("particles") {
        for mut visibility in &mut effects {
            *visibility = Visibility::Hidden;
        }
    }
    if off("lights") {
        for mut visibility in &mut lights {
            *visibility = Visibility::Hidden;
        }
    }
}

/// Прогон для замера: параметр запуска `--bench` или `--bench=<секунд>`.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq)]
pub struct Bench {
    pub on: bool,
    /// Через сколько секунд закрыть игру; без числа — не закрывать.
    pub seconds: Option<f32>,
}

impl Bench {
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Self {
        let mut bench = Bench::default();
        for arg in args {
            if arg == "--bench" {
                bench.on = true;
            } else if let Some(value) = arg.strip_prefix("--bench=") {
                bench.on = true;
                bench.seconds = value.parse().ok().filter(|s: &f32| *s > 0.0);
            }
        }
        bench
    }
}

/// Накопленные за окно суммы.
#[derive(Default, Clone)]
struct Window {
    frames: u32,
    frame_sum: f32,
    frame_worst: f32,
    main: [f32; MAIN_PARTS],
    main_total: f32,
    render_frames: u32,
    render: [f32; RENDER_PARTS],
    render_total: f32,
}

impl Window {
    /// Средние на кадр, мс.
    fn summary(&self) -> Summary {
        let n = self.frames.max(1) as f32;
        let r = self.render_frames.max(1) as f32;
        Summary {
            fps: if self.frame_sum > 0.0 {
                self.frames as f32 / self.frame_sum
            } else {
                0.0
            },
            frame: self.frame_sum / n * 1000.0,
            worst: self.frame_worst * 1000.0,
            main: self.main.map(|s| s / n * 1000.0),
            main_total: self.main_total / n * 1000.0,
            render: self.render.map(|s| s / r * 1000.0),
            render_total: self.render_total / r * 1000.0,
        }
    }
}

struct Summary {
    fps: f32,
    frame: f32,
    worst: f32,
    main: [f32; MAIN_PARTS],
    main_total: f32,
    render: [f32; RENDER_PARTS],
    render_total: f32,
}

/// Отметки времени текущего кадра и два окна: короткое для оверлея, длинное для лога.
#[derive(Default)]
struct Timings {
    main_marks: [Option<Instant>; MAIN_PARTS + 1],
    render_marks: [Option<Instant>; RENDER_PARTS + 1],
    overlay: Window,
    log: Window,
}

impl Timings {
    fn add(&mut self, f: impl Fn(&mut Window)) {
        f(&mut self.overlay);
        f(&mut self.log);
    }
}

/// Отметки общие для основного и рендер-потока.
#[derive(Resource, Clone, Default)]
struct Shared(Arc<Mutex<Timings>>);

/// Идёт ли замер: оверлей F3, `--bench` или сводка на телефоне. Без них отметки участков кадра
/// не берут время и не захватывают общий мьютекс основного и рендер-потока.
static MEASURING: AtomicBool = AtomicBool::new(false);

fn measuring() -> bool {
    MEASURING.load(Ordering::Relaxed)
}

/// Оверлей включён.
#[derive(Resource, Default)]
struct Overlay {
    shown: bool,
    since: f32,
}

/// Время с последней строки в логе прогона, с.
#[derive(Resource, Default)]
struct BenchClock {
    log: f32,
    total: f32,
}

#[derive(Component)]
struct OverlayText;

/// Плагин замера.
pub struct PerfPlugin;

impl Plugin for PerfPlugin {
    fn build(&self, app: &mut App) {
        let shared = Shared::default();
        app.init_resource::<Bench>()
            .init_resource::<Overlay>()
            .init_resource::<BenchClock>()
            .insert_resource(shared.clone())
            .add_systems(First, main_mark::<0>)
            .add_systems(Update, main_mark::<1>.before(GameSet::Screens))
            .add_systems(Last, main_mark::<{ MAIN_PARTS }>)
            .add_systems(
                Update,
                (toggle_overlay, update_overlay, log_bench)
                    .chain()
                    .in_set(GameSet::Presentation),
            )
            .add_systems(PostUpdate, hide_particles);
        add_main_marks(app);
        let bench = *app.world().resource::<Bench>();
        MEASURING.store(bench.on || phone_log(), Ordering::Relaxed);
        // Время проходов на видеокарте (метки времени GPU) — только в замере: они не бесплатны.
        if bench.on || phone_log() {
            app.add_plugins(bevy::render::diagnostic::RenderDiagnosticsPlugin);
        }
        if let Some(render) = app.get_sub_app_mut(RenderApp) {
            render
                .insert_resource(bench)
                .add_systems(Render, log_batches.after(RenderSystems::PrepareResources).before(RenderSystems::Render));
            render.insert_resource(shared);
            render.add_systems(
                Render,
                render_mark::<0>.before(RenderSystems::ExtractCommands),
            );
            add_render_marks(render);
        }
    }
}

/// Отметка после каждого набора игры: `I` — номер отметки, после набора `I - 2`.
fn add_main_marks(app: &mut App) {
    macro_rules! mark {
        ($($i:literal),*) => {$(
            let mut config = main_mark::<$i>.after(GAME_SETS[$i - 2].0.clone()).into_configs();
            if let Some((next, _)) = GAME_SETS.get($i - 1) {
                config = config.before(next.clone());
            }
            app.add_systems(Update, config);
        )*};
    }
    mark!(2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12);
}

/// Отметка после каждого набора рендера: `I` — номер отметки, после набора `I - 1`.
fn add_render_marks(render: &mut SubApp) {
    macro_rules! mark {
        ($($i:literal),*) => {$(
            let mut config = render_mark::<$i>.after(RENDER_SETS[$i - 1].0.clone()).into_configs();
            if let Some((next, _)) = RENDER_SETS.get($i) {
                config = config.before(next.clone());
            }
            render.add_systems(Render, config);
        )*};
    }
    mark!(1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
}

fn main_mark<const I: usize>(shared: Res<Shared>) {
    if !measuring() {
        return;
    }
    let now = Instant::now();
    let Ok(mut t) = shared.0.lock() else {
        return;
    };
    if I == 0 {
        // Новый кадр: прошлый, если отмечен целиком, идёт в окна.
        if let (Some(start), Some(end)) = (t.main_marks[0], t.main_marks[MAIN_PARTS]) {
            let frame = (now - start).as_secs_f32();
            let marks = t.main_marks;
            let parts: Vec<f32> = marks
                .windows(2)
                .map(|w| match (w[0], w[1]) {
                    (Some(a), Some(b)) if b >= a => (b - a).as_secs_f32(),
                    _ => 0.0,
                })
                .collect();
            let total = (end - start).as_secs_f32();
            t.add(|w| {
                w.frames += 1;
                w.frame_sum += frame;
                w.frame_worst = w.frame_worst.max(frame);
                for (sum, part) in w.main.iter_mut().zip(&parts) {
                    *sum += part;
                }
                w.main_total += total;
            });
        }
        t.main_marks = Default::default();
    }
    t.main_marks[I] = Some(now);
}

fn render_mark<const I: usize>(shared: Res<Shared>) {
    if !measuring() {
        return;
    }
    let now = Instant::now();
    let Ok(mut t) = shared.0.lock() else {
        return;
    };
    if I == 0 {
        t.render_marks = Default::default();
    }
    t.render_marks[I] = Some(now);
    if I == RENDER_PARTS {
        let marks = t.render_marks;
        let Some(start) = marks[0] else {
            return;
        };
        let parts: Vec<f32> = marks
            .windows(2)
            .map(|w| match (w[0], w[1]) {
                (Some(a), Some(b)) if b >= a => (b - a).as_secs_f32(),
                _ => 0.0,
            })
            .collect();
        let total = (now - start).as_secs_f32();
        t.add(|w| {
            w.render_frames += 1;
            for (sum, part) in w.render.iter_mut().zip(&parts) {
                *sum += part;
            }
            w.render_total += total;
        });
    }
}

fn main_label(i: usize) -> &'static str {
    match i {
        0 => "engine before Update",
        i if i <= GAME_SETS.len() => GAME_SETS[i - 1].1,
        _ => "engine after Update",
    }
}

/// Самые тяжёлые участки: «Simulation 2.1, Presentation 1.4, …».
fn top(parts: &[f32], label: impl Fn(usize) -> &'static str, count: usize) -> String {
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by(|a, b| parts[*b].total_cmp(&parts[*a]));
    order
        .into_iter()
        .take(count)
        .map(|i| format!("{} {:.1}", label(i), parts[i]))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Что сейчас в мире: сущности, враги, свет.
fn counts(entities: &bevy::ecs::entity::Entities, enemies: usize, lights: usize) -> String {
    format!(
        "entities {}, enemies {enemies}, point lights {lights}",
        entities.count_spawned()
    )
}

fn toggle_overlay(
    mut commands: Commands,
    keys: Res<ButtonInput<KeyCode>>,
    mut overlay: ResMut<Overlay>,
    bench: Res<Bench>,
    shared: Res<Shared>,
    texts: Query<Entity, With<OverlayText>>,
) {
    if !keys.just_pressed(KeyCode::F3) {
        return;
    }
    overlay.shown = !overlay.shown;
    // Отметки с прошлого включения устарели: первый кадр иначе посчитался бы от них. Сначала
    // чистка, потом флаг: отметки рендер-потока не попадают в окно между ними.
    let measuring = overlay.shown || bench.on || phone_log();
    if !measuring {
        MEASURING.store(false, Ordering::Relaxed);
    }
    if let Ok(mut t) = shared.0.lock() {
        t.main_marks = Default::default();
        t.render_marks = Default::default();
        t.overlay = Default::default();
    }
    MEASURING.store(measuring, Ordering::Relaxed);
    for entity in &texts {
        commands.entity(entity).despawn();
    }
    if overlay.shown {
        overlay.since = OVERLAY_WINDOW;
        commands.spawn((
            OverlayText,
            Text::new("measuring..."),
            TextFont {
                font_size: FontSize::Px(14.0),
                ..default()
            },
            TextColor(Color::srgb(0.85, 1.0, 0.85)),
            BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.6)),
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(10.0),
                bottom: Val::Px(10.0),
                padding: UiRect::all(Val::Px(6.0)),
                ..default()
            },
            GlobalZIndex(1000),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn update_overlay(
    time: Res<Time<Real>>,
    shared: Res<Shared>,
    quality: Res<Quality>,
    entities: &bevy::ecs::entity::Entities,
    enemies: Query<(), With<Enemy>>,
    lights: Query<&ViewVisibility, With<PointLight>>,
    mut overlay: ResMut<Overlay>,
    mut texts: Query<&mut Text, With<OverlayText>>,
) {
    if !overlay.shown {
        return;
    }
    overlay.since += time.delta_secs();
    if overlay.since < OVERLAY_WINDOW {
        return;
    }
    overlay.since = 0.0;
    let Ok(mut t) = shared.0.lock() else {
        return;
    };
    let s = t.overlay.summary();
    t.overlay = Window::default();
    drop(t);
    let lit = lights.iter().filter(|v| v.get()).count();
    let line = format!(
        "FPS {:.0}  frame {:.1} ms (worst {:.1}), quality {:?}, profile {}\n\
         main thread {:.1} ms: {}\n\
         render thread {:.1} ms: {}\n\
         {}",
        s.fps,
        s.frame,
        s.worst,
        *quality,
        crate::profile::get().describe(),
        s.main_total,
        top(&s.main, main_label, TOP),
        s.render_total,
        top(&s.render, |i| RENDER_SETS[i].1, TOP),
        counts(entities, enemies.iter().count(), lit),
    );
    for mut text in &mut texts {
        text.0 = line.clone();
    }
}

#[allow(clippy::too_many_arguments)]
fn log_bench(
    bench: Res<Bench>,
    time: Res<Time<Real>>,
    shared: Res<Shared>,
    quality: Res<Quality>,
    entities: &bevy::ecs::entity::Entities,
    enemies: Query<(), With<Enemy>>,
    lights: Query<&ViewVisibility, With<PointLight>>,
    mut clock: ResMut<BenchClock>,
    mut exit: MessageWriter<AppExit>,
    pipelines: Res<crate::prewarm::PipelineWatch>,
    scale: Res<crate::render_scale::RenderScale>,
    meshes: Query<(&ViewVisibility, Has<bevy::light::NotShadowCaster>), With<Mesh3d>>,
    shadows: ShadowCasters,
    diagnostics: Res<bevy::diagnostic::DiagnosticsStore>,
) {
    if !bench.on && !phone_log() {
        return;
    }
    clock.log += time.delta_secs();
    clock.total += time.delta_secs();
    if clock.log >= LOG_WINDOW {
        clock.log = 0.0;
        let Ok(mut t) = shared.0.lock() else {
            return;
        };
        let s = t.log.summary();
        t.log = Window::default();
        drop(t);
        let lit = lights.iter().filter(|v| v.get()).count();
        let (late, late_ms) = pipelines.late();
        let visible = meshes.iter().filter(|(v, _)| v.get()).count();
        let casters = meshes.iter().filter(|(_, no_shadow)| !no_shadow).count();
        info!("  meshes {} (visible {visible}, shadow casters {casters})", meshes.iter().count());
        // Оценка сверху: меши без `NotShadowCaster`, включены ли тени и виден ли меш солнцу — не проверяется.
        info!("  shadow casters triangles (potential) {}", shadows.summary());
        info!(
            "Bench {:.0} s: FPS {:.1}, frame {:.2} ms, worst {:.1} ms, quality {:?}, profile {}, scale {:.2}; {}; late pipelines {late} ({late_ms:.0} ms)",
            clock.total,
            s.fps,
            s.frame,
            s.worst,
            *quality,
            crate::profile::get().describe(),
            scale.0,
            counts(entities, enemies.iter().count(), lit)
        );
        let main: Vec<String> = (0..MAIN_PARTS)
            .map(|i| format!("{} {:.2}", main_label(i), s.main[i]))
            .collect();
        info!("  main thread {:.2} ms: {}", s.main_total, main.join(", "));
        let mut gpu: Vec<(String, f64)> = diagnostics
            .iter()
            .filter_map(|d| {
                let path = d.path().as_str();
                let pass = path.strip_suffix("/elapsed_gpu")?.trim_start_matches("render/");
                Some((pass.to_owned(), d.average()?))
            })
            .collect();
        gpu.sort_by(|a, b| b.1.total_cmp(&a.1));
        if !gpu.is_empty() {
            let parts: Vec<String> = gpu.iter().take(14).map(|(pass, ms)| format!("{pass} {ms:.2}")).collect();
            info!("  gpu ms: {}", parts.join(", "));
        }
        let render: Vec<String> = (0..RENDER_PARTS)
            .map(|i| format!("{} {:.2}", RENDER_SETS[i].1, s.render[i]))
            .collect();
        info!(
            "  render thread {:.2} ms: {}",
            s.render_total,
            render.join(", ")
        );
    }
    if bench.seconds.is_some_and(|limit| clock.total >= limit) {
        info!("Bench finished");
        exit.write(AppExit::Success);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn прогон_включается_параметром_и_берёт_срок() {
        assert_eq!(Bench::from_args(args(&["game"])), Bench::default());
        assert_eq!(
            Bench::from_args(args(&["game", "--bench"])),
            Bench {
                on: true,
                seconds: None
            }
        );
        assert_eq!(
            Bench::from_args(args(&["game", "--bench=90"])),
            Bench {
                on: true,
                seconds: Some(90.0)
            }
        );
        assert_eq!(
            Bench::from_args(args(&["game", "--bench=x"])),
            Bench {
                on: true,
                seconds: None
            }
        );
    }

    #[test]
    fn самые_тяжёлые_участки_идут_первыми() {
        let parts = [0.5, 3.0, 1.0];
        let line = top(&parts, |i| ["a", "b", "c"][i], 2);
        assert_eq!(line, "b 3.0, c 1.0");
    }
}
