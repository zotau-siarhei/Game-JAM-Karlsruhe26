//! След запуска: что игра делала последним. Пока идут тесты, игра пишет в файл рядом с настройками
//! этап загрузки, модель, собираемые конвейеры и реплику, а с ними свободную память системы. Если
//! процесс оборвался (падение драйвера, нехватка памяти, паника), при следующем запуске на экране
//! загрузки и в меню слева сверху видна строка «LAST LAUNCH STOPPED AT: …»: тестировщику без adb
//! достаточно прислать снимок экрана.
//!
//! Через [`MENU_SECONDS`] с в меню, в начале забега, при уходе в фон и при обычном выходе след
//! помечается чистым, и дальше отметки не пишутся, но помнятся: меню, забег, пауза, конец забега. Причину
//! выхода (паника, ошибка рендера) пишет [`fail`] с этапом — и после чистой отметки; вторая причина дописывается к
//! первой: паника при закрытии после потери видеокарты не должна прятать саму потерю. Включается флагом профиля
//! `menu.version`.
//!
//! ```ignore
//! crate::trail::mark(format!("model {id}: simplify"));
//! ```

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, OnceLock};

use bevy::platform::time::Instant;
use bevy::prelude::*;
use bevy::window::AppLifecycle;

use crate::frame::GameSet;
use crate::hud::{MARGIN, SafeAnchor};
use crate::run::{GameState, RunStarted};

/// Имя файла следа рядом с настройками.
const FILE_NAME: &str = "launch_trail.txt";
/// Начало строки чистого следа.
const CLEAN: &str = "ok";
/// Столько секунд в меню — и запуск считается удавшимся.
const MENU_SECONDS: f32 = 10.0;
/// Предел длины записи о выходе, знаков.
const FAILURE_CHARS: usize = 600;
/// Сдвиг строки вниз от верхнего поля: над ней в меню стоит подпись версии.
const BELOW_VERSION: f32 = 26.0;

/// Состояние следа.
struct Trail {
    /// Файл следа; `None` — писать некуда (браузер).
    path: Option<PathBuf>,
    /// Последняя отметка главного потока.
    stage: String,
    /// Конвейеры, которые сейчас собираются (рендер-поток): сборка идёт одновременно с загрузкой.
    pipelines: Option<String>,
    /// Шаг прогрева шейдеров (`prewarm.rs`).
    prewarm: Option<String>,
    /// След уже помечен чистым или записана причина выхода: отметки больше не пишутся, только помнятся.
    finished: bool,
    /// Записанная причина выхода: следующая дописывается к ней.
    failure: Option<String>,
    /// Игра в фоне: след чистый, отметки копятся без записи.
    background: bool,
}

static TRAIL: Mutex<Option<Trail>> = Mutex::new(None);
/// Время запуска процесса: в строке следа — секунды от него.
static START: LazyLock<Instant> = LazyLock::new(Instant::now);
/// Прошлый след, если тот запуск оборвался.
static PREVIOUS: OnceLock<Option<String>> = OnceLock::new();

/// Начинает след: читает прошлый и пишет новый. Вызывается в `main` после выбора профиля.
pub fn begin() {
    LazyLock::force(&START);
    if !crate::profile::get().menu.version {
        let _ = PREVIOUS.set(None);
        return;
    }
    let path = crate::records::records_path().and_then(|records| Some(records.parent()?.join(FILE_NAME)));
    let previous = path
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty() && !text.starts_with(CLEAN));
    let _ = PREVIOUS.set(previous);
    *lock() = Some(Trail {
        path,
        stage: String::new(),
        pipelines: None,
        prewarm: None,
        finished: false,
        failure: None,
        background: false,
    });
    mark("start");
}

/// Прошлый запуск оборвался — его последняя запись.
pub fn previous() -> Option<&'static str> {
    PREVIOUS.get()?.as_deref()
}

/// Отмечает, что игра делает сейчас. Можно звать из любого потока; одинаковая отметка не пишется.
pub fn mark(stage: impl AsRef<str>) {
    let stage = stage.as_ref();
    let mut guard = lock();
    let Some(trail) = guard.as_mut() else {
        return;
    };
    if trail.stage == stage {
        return;
    }
    trail.stage = stage.to_owned();
    if !trail.finished && !trail.background {
        write(trail.path.as_ref(), &trail.line());
    }
}

/// Отмечает конвейеры, которые собираются сейчас; `None` — сборка закончилась.
pub fn mark_pipelines(pipelines: Option<String>) {
    let mut guard = lock();
    let Some(trail) = guard.as_mut() else {
        return;
    };
    if trail.pipelines == pipelines {
        return;
    }
    trail.pipelines = pipelines;
    if !trail.finished && !trail.background {
        write(trail.path.as_ref(), &trail.line());
    }
}

/// Отмечает шаг прогрева шейдеров; `None` — прогрев не идёт.
pub fn mark_prewarm(step: Option<String>) {
    let mut guard = lock();
    let Some(trail) = guard.as_mut() else {
        return;
    };
    if trail.prewarm == step {
        return;
    }
    trail.prewarm = step;
    if !trail.finished && !trail.background {
        write(trail.path.as_ref(), &trail.line());
    }
}

/// Записывает причину выхода: паника, ошибка рендера, молчаливый выход. Пишется и в чистый след, с этапом;
/// вторая причина дописывается к первой. Может звать обработчик паник, поэтому занятый замок ждёт недолго:
/// его может держать сам паникующий поток, а другой поток отпускает его за доли миллисекунды.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn fail(reason: &str) {
    let deadline = Instant::now() + std::time::Duration::from_millis(50);
    let mut guard = None;
    while guard.is_none() && Instant::now() < deadline {
        match TRAIL.try_lock() {
            Ok(locked) => guard = Some(locked),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => guard = Some(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(1)),
        }
    }
    let Some(mut guard) = guard else {
        return;
    };
    let Some(trail) = guard.as_mut() else {
        return;
    };
    let text = failure_text(trail.failure.as_deref(), reason, &trail.stage_line());
    trail.finished = true;
    write(trail.path.as_ref(), &with_device(&text));
    trail.failure = Some(text);
}

/// Помечает след чистым: запуск удался или игра закрывается сама.
pub fn clean(reason: &str) {
    let mut guard = lock();
    let Some(trail) = guard.as_mut() else {
        return;
    };
    if trail.finished {
        return;
    }
    trail.finished = true;
    write(trail.path.as_ref(), &format!("{CLEAN}: {reason}"));
}

/// Игра ушла в фон или вернулась. В фоне система может закрыть процесс, и это не сбой.
fn set_background(background: bool) {
    let mut guard = lock();
    let Some(trail) = guard.as_mut() else {
        return;
    };
    if trail.finished || trail.background == background {
        return;
    }
    trail.background = background;
    let text = if background {
        format!("{CLEAN}: background (at: {})", trail.stage)
    } else {
        trail.line()
    };
    write(trail.path.as_ref(), &text);
}

/// Запись о выходе: причина с этапом, а если причина уже была — она и « → then » новая.
fn failure_text(first: Option<&str>, reason: &str, stage_line: &str) -> String {
    let text = match first {
        Some(first) => format!("{first} → then {reason}"),
        None => format!("{reason} (after: {stage_line})"),
    };
    match text.char_indices().nth(FAILURE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

impl Trail {
    /// Отметка, шаг прогрева, конвейеры в сборке, свободная память, секунды от запуска.
    fn stage_line(&self) -> String {
        line(&stage_text(&self.stage, self.prewarm.as_deref(), self.pipelines.as_deref()))
    }

    /// Строка следа: то же и видеокарта с драйвером.
    fn line(&self) -> String {
        with_device(&self.stage_line())
    }
}

/// Отметка с шагом прогрева и собираемыми конвейерами.
fn stage_text(stage: &str, prewarm: Option<&str>, pipelines: Option<&str>) -> String {
    [Some(stage), prewarm, pipelines].into_iter().flatten().collect::<Vec<_>>().join(" | ")
}

/// Видеокарта, драйвер и версия Vulkan — в конце строки, после обрезки длинной причины.
fn with_device(text: &str) -> String {
    #[cfg(target_os = "android")]
    {
        let device = crate::android::device();
        if !device.driver.is_empty() {
            return format!("{text} · {} · {}", device.gpu, device.driver);
        }
    }
    text.to_owned()
}

fn lock() -> std::sync::MutexGuard<'static, Option<Trail>> {
    TRAIL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Строка следа: отметка, свободная память и секунды от запуска.
fn line(stage: &str) -> String {
    let seconds = START.elapsed().as_secs_f32();
    match free_memory_mb() {
        Some(free) => format!("{stage} · free {free} MB · {seconds:.1} s"),
        None => format!("{stage} · {seconds:.1} s"),
    }
}

fn write(path: Option<&PathBuf>, text: &str) {
    if let Some(path) = path {
        // Через временный файл и переименование: оборвись запись посередине, прежний след остаётся целым.
        // Без fsync: запись уходит в кэш системы и переживает гибель процесса.
        let temporary = path.with_extension("tmp");
        if std::fs::write(&temporary, text).is_err() || std::fs::rename(&temporary, path).is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
    }
}

/// Свободная память системы, МБ (`MemAvailable` из `/proc/meminfo`).
#[cfg(any(target_os = "android", target_os = "linux"))]
fn free_memory_mb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = text.lines().find(|line| line.starts_with("MemAvailable:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn free_memory_mb() -> Option<u64> {
    None
}

/// Показывает прошлый оборвавшийся запуск и помечает нынешний чистым.
pub struct TrailPlugin;

impl Plugin for TrailPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Startup, spawn_note).add_systems(
            Update,
            (show_note, follow_run, follow_lifecycle).in_set(GameSet::Presentation),
        );
    }
}

/// Строка о прошлом запуске.
#[derive(Component)]
struct TrailNote;

fn spawn_note(mut commands: Commands) {
    let Some(previous) = previous() else {
        return;
    };
    warn!("Прошлый запуск оборвался: {previous}");
    commands.spawn((
        TrailNote,
        Text::new(format!("LAST LAUNCH STOPPED AT: {previous}")),
        TextFont {
            font_size: FontSize::Px(13.0),
            ..default()
        },
        TextColor(Color::srgb(1.0, 0.75, 0.35)),
        Node {
            position_type: PositionType::Absolute,
            max_width: Val::Percent(70.0),
            padding: UiRect::axes(Val::Px(6.0), Val::Px(2.0)),
            ..default()
        },
        SafeAnchor {
            left: Some(MARGIN),
            top: Some(MARGIN + BELOW_VERSION),
            ..default()
        },
        BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.55)),
        // Экран загрузки стоит над занавесом, строка — с ним.
        GlobalZIndex(crate::fade::ABOVE_CURTAIN_Z + 1),
        Visibility::Hidden,
        Pickable::IGNORE,
    ));
}

/// Строка видна в загрузке и в меню.
fn show_note(state: Res<State<GameState>>, mut notes: Query<&mut Visibility, With<TrailNote>>) {
    let wanted = if matches!(state.get(), GameState::Loading | GameState::Menu | GameState::Lobby) {
        Visibility::Inherited
    } else {
        Visibility::Hidden
    };
    for mut visibility in &mut notes {
        visibility.set_if_neq(wanted);
    }
}

/// Этапы забега в следе: меню, забег, пауза, конец забега; через [`MENU_SECONDS`] с в меню или в начале
/// забега след чистый, а этапы дальше только помнятся — для причины выхода.
fn follow_run(
    state: Res<State<GameState>>,
    time: Res<Time<Real>>,
    mut in_menu: Local<f32>,
    mut started: MessageReader<RunStarted>,
) {
    if state.is_changed() {
        match state.get() {
            GameState::Loading => {}
            GameState::Menu => mark("menu"),
            GameState::Lobby => mark("lobby"),
            GameState::Playing => mark("run"),
            GameState::Paused => mark("paused"),
            GameState::GameOver => mark("game over"),
        }
    }
    if started.read().count() > 0 {
        clean("run started");
        return;
    }
    if *state.get() != GameState::Menu {
        return;
    }
    *in_menu += time.delta_secs();
    if *in_menu >= MENU_SECONDS {
        clean("menu");
    }
}

fn follow_lifecycle(mut lifecycle: MessageReader<AppLifecycle>) {
    for event in lifecycle.read() {
        match event {
            AppLifecycle::Suspended | AppLifecycle::WillSuspend => set_background(true),
            AppLifecycle::Running | AppLifecycle::WillResume => set_background(false),
            AppLifecycle::Idle => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn шаг_прогрева_и_конвейеры_в_строке() {
        assert_eq!(stage_text("menu", None, None), "menu");
        assert_eq!(
            stage_text("COMPILING SHADERS", Some("prewarm: compile 134"), Some("pipelines compiling: 3")),
            "COMPILING SHADERS | prewarm: compile 134 | pipelines compiling: 3"
        );
        assert_eq!(stage_text("run", None, Some("pipelines compiling: 1")), "run | pipelines compiling: 1");
    }

    #[test]
    fn первая_причина_с_этапом() {
        let text = failure_text(None, "render error DeviceLost", "run · free 900 MB · 40.0 s");
        assert_eq!(text, "render error DeviceLost (after: run · free 900 MB · 40.0 s)");
    }

    #[test]
    fn вторая_причина_дописывается_к_первой() {
        let first = failure_text(None, "render error DeviceLost", "run · 40.0 s");
        let text = failure_text(Some(&first), "panic: semaphore", "run · 40.1 s");
        assert!(text.starts_with("render error DeviceLost (after: run"), "{text}");
        assert!(text.ends_with(" → then panic: semaphore"), "{text}");
    }

    #[test]
    fn длинная_запись_обрезается() {
        let reason = "ж".repeat(FAILURE_CHARS * 2);
        let text = failure_text(None, &reason, "run");
        assert_eq!(text.chars().count(), FAILURE_CHARS + 1);
        assert!(text.ends_with('…'));
    }
}
