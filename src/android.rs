//! Особенности нативной сборки под Android: обход ошибок драйвера Adreno, уровень устройства,
//! реакция на нагрев, память и Game Mode, частота экрана.
//!
//! Сборка и упаковка APK — `scripts/build-android.sh`, крейт библиотеки — `android/Cargo.toml`.

use std::borrow::Cow;
use std::ffi::c_void;

use bevy::prelude::*;
use bevy::render::batching::gpu_preprocessing::{GpuPreprocessingMode, GpuPreprocessingSupport};
use bevy::render::error_handler::{RenderError, RenderErrorHandler, RenderErrorPolicy};
use bevy::render::renderer::RenderDevice;
use bevy::render::{Render, RenderApp, RenderStartup, init_gpu_resource};
use bevy::shader::{Shader, Source};


/// Начало выборки, на которой падает компилятор шейдеров Adreno.
const COMPARE_CALL: &str = "textureSampleCompareLevel(";
/// Первый аргумент выборки из массива кубических карт теней точечных источников.
const POINT_SHADOW_ARGUMENT: &str = "view_bindings::point_shadow_textures,";

pub struct AndroidPlugin;

impl Plugin for AndroidPlugin {
    fn build(&self, app: &mut App) {
        let device = device();
        info!(
            "Android: GPU «{}» ({}), памяти {:.1} ГБ, low_ram {}, SoC {} → уровень {:?} (опрос {:.0} мс)",
            device.gpu,
            device.driver,
            device.memory as f64 / (1u64 << 30) as f64,
            device.low_ram,
            device.soc,
            device.tier(),
            device.probe_ms,
        );
        if let Some(app) = bevy::android::ANDROID_APP.get() {
            // Флаг живёт у окна активности и действует, только пока оно на экране: с геймпадом экран
            // иначе гас бы по таймауту — касаний нет.
            use bevy::android::android_activity::WindowManagerFlags;
            app.set_window_flags(WindowManagerFlags::KEEP_SCREEN_ON, WindowManagerFlags::empty());
        }
        hide_system_bars();
        app.add_systems(Last, drop_point_shadow_sampling)
            .init_resource::<Load>()
            .add_systems(PreUpdate, (keep_immersive, watch_audio, watch_display))
            .add_systems(Last, watch_edge_gestures)
            .add_systems(
                Update,
                back_to_background
                    // Раньше меню: из подэкрана тот же Esc только вернёт в главное меню.
                    .before(crate::menu::MenuInput)
                    .run_if(not(crate::prewarm::covered))
                    .in_set(crate::frame::GameSet::Screens),
            )
            .add_systems(PreUpdate, (watch_thermal, watch_memory, watch_game_mode, apply_load).chain())
            .add_systems(Last, request_frame_rate)
            .insert_resource(RenderErrorHandler(restart_on_render_error));
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app.add_systems(
                RenderStartup,
                disable_gpu_preprocessing.after(init_gpu_resource::<GpuPreprocessingSupport>),
            );
            // Проверка перезапуска: `adb shell setprop debug.spaceguard.lose <секунд>` — через
            // столько секунд после запуска видеокарта «теряется».
            if let Some(seconds) = system_property(c"debug.spaceguard.lose").and_then(|v| v.parse::<f32>().ok()) {
                render_app.add_systems(Render, move |device: Res<RenderDevice>, mut done: Local<bool>| {
                    if !*done && START.elapsed().as_secs_f32() > seconds {
                        *done = true;
                        warn!("Проверка: видеокарта теряется нарочно");
                        device.wgpu_device().destroy();
                    }
                });
            }
        }
    }
}

/// Что известно об устройстве до запуска Bevy: по этому выбирается профиль (`profile::android_tier`).
pub struct Device {
    /// Имя GPU у адаптера Vulkan: «Adreno (TM) 810», «Mali-G715», пусто — не узнали.
    pub gpu: String,
    /// Версия Vulkan и драйвера; пусто — не узнали.
    pub driver: String,
    /// `MemTotal` из `/proc/meminfo`, байт; 0 — не прочитали.
    pub memory: u64,
    /// Система считает устройство слабым (`ro.config.low_ram`).
    pub low_ram: bool,
    /// Производитель и модель SoC (`ro.soc.*`) — только для лога.
    pub soc: String,
    /// Сколько заняло определение, мс.
    pub probe_ms: f32,
}

impl Device {
    pub fn tier(&self) -> crate::profile::DeviceTier {
        crate::profile::android_tier(&self.gpu, self.memory, self.low_ram)
    }
}

/// Устройство; определяется один раз, при сборке профиля в начале `main`.
pub fn device() -> &'static Device {
    static DEVICE: std::sync::OnceLock<Device> = std::sync::OnceLock::new();
    DEVICE.get_or_init(|| {
        let start = bevy::platform::time::Instant::now();
        let (gpu, driver) = vulkan_gpu().unwrap_or_default();
        let memory = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|text| {
                let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
                line.split_whitespace().nth(1)?.parse::<u64>().ok()
            })
            .map_or(0, |kib| kib << 10);
        let low_ram = system_property(c"ro.config.low_ram").is_some_and(|value| value == "true");
        let soc = [c"ro.soc.manufacturer", c"ro.soc.model"]
            .into_iter()
            .filter_map(system_property)
            .collect::<Vec<_>>()
            .join(" ");
        Device { gpu, driver, memory, low_ram, soc, probe_ms: start.elapsed().as_secs_f32() * 1000.0 }
    })
}

/// Флаги экземпляра wgpu: как у Bevy, но без проверки непрямых вызовов (см. `main.rs`).
pub fn instance_flags() -> wgpu::InstanceFlags {
    let mut flags = bevy::render::settings::WgpuSettings::default().instance_flags;
    flags.remove(wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL);
    flags
}

/// Имя и драйвер первого не программного GPU у временного экземпляра Vulkan: Bevy своё создаёт позже, а профиль
/// нужен раньше — по нему настраиваются пулы потоков и окно.
fn vulkan_gpu() -> Option<(String, String)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        flags: wgpu::InstanceFlags::empty(),
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapters = bevy::tasks::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
    adapters.iter().find_map(|adapter| {
        let info = adapter.get_info();
        (info.device_type != wgpu::DeviceType::Cpu).then(|| (info.name.clone(), driver_text(adapter, &info)))
    })
}

/// «Vulkan 1.1.128, driver 512.502.0 (Driver Build: …)»: версии из свойств устройства и описание драйвера.
fn driver_text(adapter: &wgpu::Adapter, info: &wgpu::AdapterInfo) -> String {
    // SAFETY: адаптер Vulkan только читается, его объекты не удаляются.
    let versions = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }.map(|hal| {
        // SAFETY: физическое устройство принадлежит этому экземпляру, оба живы.
        let properties = unsafe {
            hal.shared_instance().raw_instance().get_physical_device_properties(hal.raw_physical_device())
        };
        (properties.api_version, properties.driver_version)
    });
    let version = |v: u32| format!("{}.{}.{}", (v >> 22) & 0x7f, (v >> 12) & 0x3ff, v & 0xfff);
    let mut text = match versions {
        Some((api, driver)) => format!("Vulkan {}, driver {}", version(api), version(driver)),
        None => String::new(),
    };
    let details = info.driver_info.lines().next().unwrap_or_default().trim();
    if !details.is_empty() {
        // Описание у некоторых драйверов длиной в абзац: в строке следа хватит начала.
        let short: String = details.chars().take(60).collect();
        text.push_str(&format!(" ({short})"));
    }
    text
}

/// Функции `libandroid.so` новее minSdk 29: ищутся при первом обращении, нет на телефоне — `None`.
struct Ndk {
    /// `AThermalManager*` (API 30); 0 — нет.
    thermal_manager: usize,
    /// `AThermal_getCurrentThermalStatus` (API 30).
    thermal_status: Option<unsafe extern "C" fn(*mut c_void) -> i32>,
    /// `AThermal_getThermalHeadroom` (API 31).
    thermal_headroom: Option<unsafe extern "C" fn(*mut c_void, i32) -> f32>,
    /// `ANativeWindow_setFrameRate` (API 30).
    set_frame_rate: Option<unsafe extern "C" fn(*mut c_void, f32, i8) -> i32>,
}


fn ndk() -> &'static Ndk {
    static NDK: std::sync::OnceLock<Ndk> = std::sync::OnceLock::new();
    NDK.get_or_init(|| {
        unsafe extern "C" {
            fn dlopen(filename: *const std::ffi::c_char, flag: i32) -> *mut c_void;
            fn dlsym(handle: *mut c_void, symbol: *const std::ffi::c_char) -> *mut c_void;
        }
        /// `RTLD_NOW` в bionic.
        const RTLD_NOW: i32 = 2;
        // SAFETY: имя — строка с нулём на конце; библиотека системная и не выгружается.
        let library = unsafe { dlopen(c"libandroid.so".as_ptr(), RTLD_NOW) };
        let symbol = |name: &std::ffi::CStr| -> *mut c_void {
            if library.is_null() {
                return std::ptr::null_mut();
            }
            // SAFETY: библиотека открыта, имя — строка с нулём на конце.
            unsafe { dlsym(library, name.as_ptr()) }
        };
        let acquire = symbol(c"AThermal_acquireManager");
        // SAFETY: у каждой функции сигнатура из заголовков NDK (`android/thermal.h`,
        // `android/native_window.h`); указатель не нулевой.
        unsafe {
            let thermal_manager = if acquire.is_null() {
                0
            } else {
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> *mut c_void>(acquire)() as usize
            };
            let status = symbol(c"AThermal_getCurrentThermalStatus");
            let headroom = symbol(c"AThermal_getThermalHeadroom");
            let frame_rate = symbol(c"ANativeWindow_setFrameRate");
            Ndk {
                thermal_manager,
                thermal_status: (!status.is_null()).then(|| std::mem::transmute(status)),
                thermal_headroom: (!headroom.is_null()).then(|| std::mem::transmute(headroom)),
                set_frame_rate: (!frame_rate.is_null()).then(|| std::mem::transmute(frame_rate)),
            }
        }
    })
}

/// Нагрузка, которую игра снимает с телефона сама: нагрев и режим Game Mode «экономия батареи».
/// Источники объединяются — хватает одного (`apply_load`).
#[derive(Resource, Default, PartialEq)]
struct Load {
    /// По запасу до троттлинга (`watch_thermal`); `None` — ещё не спрашивали или запаса нет.
    headroom: Option<crate::profile::Heat>,
    /// По статусу нагрева — только где запаса нет (Android 11, где функции запаса ещё нет, или HAL без прогноза — запас всегда NaN):
    /// гистерезис у статуса свой, в HAL.
    status: Option<crate::profile::Heat>,
    /// Game Mode «экономия батареи» (`watch_game_mode`).
    battery: bool,
}

impl Load {
    fn heat(&self) -> crate::profile::Heat {
        use crate::profile::Heat;
        let battery = if self.battery { Heat::Overheated } else { Heat::Cool };
        [self.headroom, self.status].into_iter().flatten().fold(battery, Heat::max)
    }
}

/// Раз в 10 с, как советует Google, — запас до троттлинга (ADPF Thermal): от 0,95 кадр реже, от 1,0 —
/// не больше 30 кадров (`profile::heat_from_headroom`), назад — с запасом на остывание. Запас 1,0 по
/// определению — порог статуса SEVERE, поэтому статус нагрева нужен только там, где запаса нет
/// (Android 11, система не умеет его считать): MODERATE — кадр реже, SEVERE и выше — 30 кадров.
/// NaN — система не успела посчитать (слишком частый опрос, сбой HAL): остаётся прежний уровень, но не
/// дольше [`STALE_HEADROOM`] опросов подряд — дальше решает статус нагрева, пока запас не вернётся.
fn watch_thermal(time: Res<Time<Real>>, mut next: Local<f32>, mut misses: Local<u32>, mut load: ResMut<Load>) {
    use crate::profile::Heat;
    /// `ATHERMAL_STATUS_MODERATE`, `ATHERMAL_STATUS_SEVERE`.
    const MODERATE: i32 = 2;
    const SEVERE: i32 = 3;
    /// Столько опросов подряд без запаса (30 с) прежний уровень по запасу ещё держится.
    const STALE_HEADROOM: u32 = 3;
    let now = time.elapsed_secs();
    if now < *next {
        return;
    }
    *next = now + 10.0;
    let ndk = ndk();
    if ndk.thermal_manager == 0 {
        return;
    }
    let manager = ndk.thermal_manager as *mut c_void;
    // SAFETY: менеджер получен у системы и не освобождается; сигнатура — из `android/thermal.h`.
    let raw = ndk.thermal_headroom.map(|get_headroom| unsafe { get_headroom(manager, 0) });
    let raw = raw.filter(|raw| raw.is_finite());
    *misses = if raw.is_some() { 0 } else { misses.saturating_add(1) };
    let (headroom, status) = if let Some(raw) = raw {
        let was = load.headroom.unwrap_or(Heat::Cool);
        (Some(crate::profile::heat_from_headroom(raw, was)), None)
    } else if load.headroom.is_some() && *misses < STALE_HEADROOM {
        // Запас уже приходил числом: случайный NaN держит прежний уровень, а не сбрасывает его.
        return;
    } else if let Some(get_status) = ndk.thermal_status {
        // Запаса нет совсем: функция есть с Android 12 (API 31), но без прогноза в HAL устройства
        // всегда отдаёт NaN. Тогда — статус нагрева; он же — когда запас пропал надолго.
        // SAFETY: то же.
        let raw = unsafe { get_status(manager) };
        // `ATHERMAL_STATUS_ERROR` (-1): статус тоже не прочитан — остаётся прежняя оценка.
        if raw < 0 {
            return;
        }
        let heat = match raw {
            s if s >= SEVERE => Heat::Overheated,
            s if s >= MODERATE => Heat::Throttled,
            _ => Heat::Cool,
        };
        (None, Some(heat))
    } else {
        return;
    };
    if (load.headroom, load.status) != (headroom, status) {
        info!("Android: нагрев по запасу {headroom:?}, по статусу {status:?}");
        load.headroom = headroom;
        load.status = status;
    }
}

/// Раз в 10 с — `ActivityManager.getMemoryInfo`: с Android 14 `onLowMemory` не приходит, а
/// `onTrimMemory` — только при уходе в фон. Система говорит «мало памяти» — обломков вдвое меньше;
/// назад — когда свободно в полтора раза больше порога системы.
fn watch_memory(time: Res<Time<Real>>, mut next: Local<f32>, mut logged: Local<bool>) {
    use jni::objects::JValue;
    let now = time.elapsed_secs();
    if now < *next {
        return;
    }
    *next = now + 10.0;
    let Some((low, available, threshold)) = with_activity(|env, activity| {
        let name = env.new_string("activity")?;
        let manager = env
            .call_method(activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?
            .l()?;
        let info = env.new_object("android/app/ActivityManager$MemoryInfo", "()V", &[])?;
        env.call_method(&manager, "getMemoryInfo", "(Landroid/app/ActivityManager$MemoryInfo;)V", &[JValue::Object(&info)])?;
        Ok((
            env.get_field(&info, "lowMemory", "Z")?.z()?,
            env.get_field(&info, "availMem", "J")?.j()?,
            env.get_field(&info, "threshold", "J")?.j()?,
        ))
    }) else {
        return;
    };
    if !*logged {
        *logged = true;
        info!("Android: свободно {} МБ, порог системы {} МБ", available >> 20, threshold >> 20);
    }
    let was = crate::profile::low_memory();
    let now_low = low || (was && available < threshold * 3 / 2);
    if now_low != was {
        warn!(
            "Android: свободно {} МБ, порог системы {} МБ → обломков {}",
            available >> 20,
            threshold >> 20,
            if now_low { "вдвое меньше" } else { "как в профиле" }
        );
        crate::profile::set_low_memory(now_low);
    }
}

/// Режим Game Mode (Android 12+) — при запуске и при каждом возврате в игру: игрок меняет его в
/// панели игр, пока игра в фоне. «Экономия батареи» — не больше 30 кадров и кадр на шаг реже.
fn watch_game_mode(
    mut lifecycle: MessageReader<bevy::window::AppLifecycle>,
    mut checked: Local<bool>,
    mut load: ResMut<Load>,
) {
    use jni::objects::JValue;
    /// `GameManager.GAME_MODE_BATTERY`.
    const BATTERY: i32 = 3;
    // Bevy 0.20 шлёт при возврате `Running`, а не `WillResume` (см. `sound::pause_audio_in_background`).
    let resumed = lifecycle.read().any(|event| {
        matches!(event, bevy::window::AppLifecycle::WillResume | bevy::window::AppLifecycle::Running)
    });
    let first = !*checked;
    if !first && !resumed {
        return;
    }
    *checked = true;
    let Some(mode) = with_activity(|env, activity| {
        let name = env.new_string("game")?;
        let manager = env
            .call_method(activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?
            .l()?;
        // До Android 12 службы игр нет.
        if manager.is_null() {
            return Ok(None);
        }
        env.call_method(&manager, "getGameMode", "()I", &[])?.i().map(Some)
    })
    .flatten() else {
        return;
    };
    let battery = mode == BATTERY;
    if battery != load.battery || first {
        info!("Android: Game Mode {mode}{}", if battery { " — экономия батареи" } else { "" });
    }
    load.battery = battery;
}

/// Сводит источники нагрузки в флаги профиля: кадр реже (`throttled`) и не больше 30 кадров
/// (`overheated`).
fn apply_load(load: Res<Load>) {
    use crate::profile::Heat;
    if !load.is_changed() {
        return;
    }
    let heat = load.heat();
    if (heat >= Heat::Throttled) != crate::profile::throttled() || (heat == Heat::Overheated) != crate::profile::overheated() {
        info!(
            "Android: кадр {}, кадров {}",
            if heat >= Heat::Throttled { "реже" } else { "как в профиле" },
            if heat == Heat::Overheated { format!("не больше {}", crate::profile::OVERHEAT_FPS) } else { "как в профиле".into() }
        );
    }
    crate::profile::set_throttled(heat >= Heat::Throttled);
    crate::profile::set_overheated(heat == Heat::Overheated);
}

/// Частота экрана по пределу кадров: на экране 90/120 Гц игра с пределом 60 иначе рисует неровно,
/// а экран зря тратит батарею. Окно пересоздаётся при каждом возврате в игру, а предел меняется при
/// нагреве, поэтому раз в секунду проверяется, что системе сказано то, что нужно. При уходе в фон
/// запомненное сбрасывается: новое окно может получить адрес старого. Неудачный вызов повторяется.
fn request_frame_rate(
    time: Res<Time<Real>>,
    mut lifecycle: MessageReader<bevy::window::AppLifecycle>,
    bench: Option<Res<crate::perf::Bench>>,
    mut next: Local<f32>,
    mut applied: Local<Option<(usize, Option<f32>)>>,
) {
    /// `ANATIVEWINDOW_FRAME_RATE_COMPATIBILITY_DEFAULT`.
    const COMPATIBILITY_DEFAULT: i8 = 0;
    if lifecycle.read().any(|event| matches!(event, bevy::window::AppLifecycle::WillSuspend | bevy::window::AppLifecycle::Suspended)) {
        // Окно в этом кадре ещё старое (android-activity отпускает его после `TermWindow`):
        // частоту ему не просить, иначе новое окно по тому же адресу сочлось бы уже настроенным.
        *applied = None;
        *next = 0.0;
        return;
    }
    let now = time.elapsed_secs();
    if now < *next {
        return;
    }
    *next = now + 1.0;
    let Some(set_frame_rate) = ndk().set_frame_rate else {
        return;
    };
    let Some(window) = bevy::android::ANDROID_APP.get().and_then(|app| app.native_window()) else {
        // Игра в фоне: окна нет, после возврата частота просится заново.
        *applied = None;
        return;
    };
    let pointer = window.ptr().as_ptr();
    // `--bench` меряет без предела кадров — и без просьбы к экрану.
    let wanted = if bench.is_some_and(|bench| bench.on) { None } else { crate::profile::current_frame_limit() };
    if *applied == Some((pointer as usize, wanted)) {
        return;
    }
    // 0 — частота на усмотрение системы.
    // SAFETY: окно захвачено `native_window` и живо, пока жив `window`.
    let result = unsafe { set_frame_rate(pointer.cast(), wanted.unwrap_or(0.0), COMPATIBILITY_DEFAULT) };
    info!("Android: частота экрана {} (ответ {result})", wanted.map_or("системная".into(), |fps| format!("{fps} Гц")));
    *applied = (result == 0).then_some((pointer as usize, wanted));
}

/// Время запуска процесса для `debug.spaceguard.lose`.
static START: std::sync::LazyLock<bevy::platform::time::Instant> =
    std::sync::LazyLock::new(bevy::platform::time::Instant::now);

/// Потеря видеокарты (DeviceLost): драйвер Adreno изредка сбрасывает устройство, чаще всего при
/// сборке шейдеров в загрузке. Тогда wgpu паникует в пуле задач, а если успеет Bevy — закрывает игру
/// ошибкой рендера; игра выглядит упавшей. Вместо этого она открывается заново: новая активность
/// в живом процессе завершает его (`main`), и система поднимает её в новом процессе с новым устройством.
///
/// Другие ошибки (проверка, нехватка памяти, внутренняя) перезапуском не лечатся: процесс падает (`abort`),
/// и падение с причиной попадает в Play Vitals. Тихий выход прятал бы их.
fn restart_on_render_error(error: &RenderError, main_world: &mut World, _: &mut World) -> RenderErrorPolicy {
    use bevy::render::error_handler::ErrorType;
    let reason = format!("render error {:?}: {}", error.ty, error.description);
    crate::trail::fail(&reason);
    if error.ty != ErrorType::DeviceLost {
        error!("Ошибка рендера {:?}: {} — игра падает с отчётом", error.ty, error.description);
        std::process::abort();
    }
    if restart_once() {
        // Система может молча отклонить запуск из фона: перезапуск только запрошен.
        error!("Ошибка рендера {:?}: запрошен перезапуск игры", error.ty);
    } else {
        error!("Ошибка рендера {:?}: игра закрывается", error.ty);
    }
    main_world.write_message(AppExit::error());
    RenderErrorPolicy::StopRendering
}

/// Паника о потере видеокарты тоже перезапускает игру: wgpu паникует раньше обработчика ошибок рендера.
/// Любая другая паника роняет процесс (`abort`): без этого перезапуск прятал бы ошибку от Play Vitals —
/// паника рабочего потока при `panic = "unwind"` не оставляет отчёта о падении.
///
/// Ставится первым делом в `main`, до сборки Bevy: рендер создаётся уже в `add_plugins`, и паника там
/// («Unable to find a GPU» на телефоне без годного Vulkan) раньше доходила до `android-activity` —
/// та ловит её и тихо закрывает активность, а игрок видит, что игра просто пропала, и отчёта нет.
/// Обработчики Bevy (лог, ошибки ECS) встают позже и вызывают этот после себя.
pub fn install_panic_hook() {
    std::sync::LazyLock::force(&START);
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default(info);
        // Стандартный обработчик пишет в stderr, а его на Android никто не читает: сообщение — в logcat.
        let message = info.to_string();
        // `ndk` 0.9 закрывает поток AAudio через `unwrap()`: ошибку закрытия ловит копия `bevy_audio`
        // (`catch_unwind`), игра идёт дальше.
        if audio_close_panic(info) {
            warn!("Ошибка при закрытии потока звука, игра продолжается: {message}");
            return;
        }
        crate::trail::fail(&format!("panic: {message}"));
        if device_lost_panic(&message) && restart_once() {
            error!("Паника: видеокарта потеряна, запрошен перезапуск игры: {message}");
            return;
        }
        // Не перезапуск (или второй за минуту) — падение с отчётом, а не игра без рендера.
        error!("Паника: {message}");
        std::process::abort();
    }));
}

/// Паника в закрытии потока AAudio (`Drop` у `ndk::audio::AudioStream`).
fn audio_close_panic(info: &std::panic::PanicHookInfo) -> bool {
    info.location().is_some_and(|location| {
        let file = location.file().replace('\\', "/");
        file.contains("/ndk-") && file.ends_with("src/audio.rs")
    })
}

/// Паника о потерянном устройстве GPU (wgpu: «Parent device is lost», «Device is lost», `DeviceLost`).
///
/// Сюда же — паника wgpu-hal «Trying to destroy a SwapchainAcquireSemaphore (SwapchainPresentSemaphores) that
/// is still in use by a SurfaceTexture» при удалении поверхности (wgpu #8243): взятый кадр остаётся неотпущенным,
/// когда `Surface::discard` в wgpu-core видит потерянное устройство и выходит раньше. Так было на POCO X4 Pro 5G
/// (Adreno 619): ошибка рендера DeviceLost, перезапуск, а при закрытии старого процесса — эта паника и `abort`.
///
/// И ошибка проверки о негодном ресурсе («Validation Error … Buffer with '' label is invalid»): после потери
/// видеокарты поток пула, создающий буфер, паникует раньше, чем обработчик ошибок рендера узнаёт о потере
/// (`setprop debug.spaceguard.lose`). Ресурс негоден и при нехватке видеопамяти — перезапуск уместен и тогда.
fn device_lost_panic(message: &str) -> bool {
    let message = message.to_lowercase();
    message.contains("device is lost")
        || message.contains("device lost")
        || message.contains("devicelost")
        || message.contains("still in use by a surfacetexture")
        || (message.contains("validation error") && message.contains("is invalid"))
}

/// Завершает процесс сразу, без деструкторов C и C++ (`_exit`, а не `exit`). `std::process::exit` зовёт
/// `atexit`-обработчики, и они разрушают статические мьютексы, пока системные потоки процесса ещё работают:
/// после перезапуска из-за потери видеокарты старый процесс падал в `hwuiTask0` («FORTIFY: pthread_mutex_lock
/// called on a destroyed mutex», SIGABRT), и в Play Vitals такой выход попал бы как падение. Файлы игры
/// (настройки, рекорды, след) к этому моменту записаны и закрыты.
pub fn exit_process() -> ! {
    unsafe extern "C" {
        fn _exit(status: std::ffi::c_int) -> !;
    }
    // SAFETY: `_exit` из libc Android (bionic) только завершает процесс.
    unsafe { _exit(0) }
}

/// Дополнение запуска, по которому новый процесс знает, что он — перезапуск.
const RESTARTED_EXTRA: &str = "space_guard.restarted";
/// Дополнение запуска: видеокарта потерялась при загрузке, открыться осторожнее (`profile::make_safe`).
/// Проверка без потери: `adb shell am start --ez space_guard.safe true -n <пакет>/<активность>`.
const SAFE_EXTRA: &str = "space_guard.safe";
/// Перезапуск, упавший раньше этого срока, игру уже не перезапускает: так не будет круга запусков.
const RESTART_GRACE_SECONDS: f32 = 60.0;

/// Перезапускает игру один раз за процесс. `false` — не стал или не вышло. Повторный вызов отвечает
/// так же, как первый: перезапуск уже идёт или его не будет.
fn restart_once() -> bool {
    static DONE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DONE.get_or_init(try_restart)
}

fn try_restart() -> bool {
    let early = START.elapsed().as_secs_f32() < RESTART_GRACE_SECONDS;
    if early && launch_extra(RESTARTED_EXTRA) != Some(false) {
        return false;
    }
    relaunch(early || crate::prewarm::warming())
}

/// Дополнение запуска `name` (да/нет); `None` — JNI недоступен.
fn launch_extra(name: &str) -> Option<bool> {
    with_activity(|env, activity| {
        let intent = env.call_method(activity, "getIntent", "()Landroid/content/Intent;", &[])?.l()?;
        let name = env.new_string(name)?;
        env.call_method(&intent, "getBooleanExtra", "(Ljava/lang/String;Z)Z", &[jni::objects::JValue::Object(&name), false.into()])?
            .z()
    })
}

/// Безопасный запуск: прошлый процесс потерял видеокарту при загрузке, в первую минуту или при сборке
/// шейдеров после смены качества.
pub fn safe_start() -> bool {
    static SAFE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SAFE.get_or_init(|| launch_extra(SAFE_EXTRA) == Some(true))
}

/// Вызов Java в подключённом к JVM потоке; `None` — JNI недоступен или вызов бросил исключение.
/// Потоки игры подключаются навсегда, а у такого потока нет Java-кадра, который снял бы локальные
/// ссылки: без своего кадра они копились бы при каждом вызове до переполнения таблицы.
pub(crate) fn with_env<T>(call: impl FnOnce(&mut jni::JNIEnv) -> jni::errors::Result<T>) -> Option<T> {
    let app = bevy::android::ANDROID_APP.get()?;
    // SAFETY: указатель на JavaVM выдаёт система, он действует, пока жив процесс.
    let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr().cast()) }.ok()?;
    let mut env = vm.attach_current_thread_permanently().ok()?;
    let result = env.with_local_frame(16, |env| call(env));
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
        return None;
    }
    result.ok()
}

/// Вызов Java с активностью игры (см. [`with_env`]).
fn with_activity<T>(
    call: impl FnOnce(&mut jni::JNIEnv, &jni::objects::JObject) -> jni::errors::Result<T>,
) -> Option<T> {
    let app = bevy::android::ANDROID_APP.get()?;
    // SAFETY: указатель на активность выдаёт система, она живёт, пока жив процесс.
    let activity = unsafe { jni::objects::JObject::from_raw(app.activity_as_ptr().cast()) };
    with_env(|env| call(env, &activity))
}

/// Запускает свою активность заново в новой задаче, прежнюю закрывает; `safe` — безопасный запуск.
/// `false` — не вышло. `true` значит лишь, что запуск передан системе: из фона Android может отклонить его
/// без исключения, тогда игра откроется заново только по иконке.
fn relaunch(safe: bool) -> bool {
    use jni::objects::JValue;
    with_activity(|env, activity| {
        let manager = env
            .call_method(activity, "getPackageManager", "()Landroid/content/pm/PackageManager;", &[])?
            .l()?;
        let package = env.call_method(activity, "getPackageName", "()Ljava/lang/String;", &[])?.l()?;
        let intent = env
            .call_method(
                &manager,
                "getLaunchIntentForPackage",
                "(Ljava/lang/String;)Landroid/content/Intent;",
                &[JValue::Object(&package)],
            )?
            .l()?;
        if intent.is_null() {
            return Ok(false);
        }
        // FLAG_ACTIVITY_NEW_TASK | FLAG_ACTIVITY_CLEAR_TASK.
        env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(0x1000_0000 | 0x0000_8000)])?;
        for (extra, value) in [(RESTARTED_EXTRA, true), (SAFE_EXTRA, safe)] {
            let name = env.new_string(extra)?;
            env.call_method(
                &intent,
                "putExtra",
                "(Ljava/lang/String;Z)Landroid/content/Intent;",
                &[JValue::Object(&name), value.into()],
            )?;
        }
        env.call_method(activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])?;
        Ok(true)
    })
    .unwrap_or(false)
}

/// Выключает предобработку и отсечение мешей на видеокарте, как Bevy делает сам на Adreno до 730:
/// с этой настройкой игра проверена на Adreno 810. Вторая половина настройки —
/// `use_gpu_instance_buffer_builder` в `main.rs`.
fn disable_gpu_preprocessing(mut support: ResMut<GpuPreprocessingSupport>) {
    support.max_supported_mode = GpuPreprocessingMode::None;
    info!("Android: предобработка мешей на GPU выключена");
}

/// Заменяет выборку тени точечного источника на 1.0, как страница браузерной версии: компилятор
/// шейдеров Adreno падает на ней при сборке первого же PBR-конвейера. Тени у точечных источников
/// в игре выключены, выборка и так дала бы 1.0. Система стоит в `Last`: шейдер меняется в том же
/// кадре, в котором загрузился, до передачи в рендер.
fn drop_point_shadow_sampling(mut done: Local<bool>, mut shaders: ResMut<Assets<Shader>>) {
    if *done {
        return;
    }
    let found = shaders.iter().find_map(|(id, shader)| {
        let (Source::Wgsl(text) | Source::Wesl(text)) = &shader.source else {
            return None;
        };
        without_point_shadow_sampling(text).map(|patched| (id, patched))
    });
    let Some((id, patched)) = found else {
        return;
    };
    if let Some(mut shader) = shaders.get_mut(id)
        && let Source::Wgsl(text) | Source::Wesl(text) = &mut shader.source
    {
        *text = Cow::Owned(patched);
        info!("Android: выборка тени точечного источника заменена на 1.0");
    }
    *done = true;
}

/// Текст шейдера без выборки теней точечных источников. `None` — такой выборки в нём нет.
fn without_point_shadow_sampling(text: &str) -> Option<String> {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(start) = rest.find(COMPARE_CALL) {
        let arguments = &rest[start + COMPARE_CALL.len()..];
        let mut depth = 1;
        let length = arguments.find(|symbol| {
            match symbol {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            depth == 0
        })?;
        let call_end = start + COMPARE_CALL.len() + length + 1;
        if arguments.trim_start().starts_with(POINT_SHADOW_ARGUMENT) {
            result.push_str(&rest[..start]);
            result.push_str("1.0");
            changed = true;
        } else {
            result.push_str(&rest[..call_end]);
        }
        rest = &rest[call_end..];
    }
    result.push_str(rest);
    changed.then_some(result)
}

/// Аргументы запуска и переменные окружения для проверок на телефоне, где их не передать:
/// `adb shell setprop debug.spaceguard.args "--bench=60"` и
/// `adb shell setprop debug.spaceguard.env "SPACE_GUARD_AUTOSTART=1;SPACE_GUARD_SCENE=fire"`.
/// Возвращает аргументы, переменные ставит сразу.
pub fn debug_launch() -> Vec<String> {
    if let Some(env) = system_property(c"debug.spaceguard.env") {
        for pair in env.split(';') {
            if let Some((key, value)) = pair.split_once('=') {
                // SAFETY: вызывается в начале `main`, до потоков игры. Потоки ART и Binder в процессе уже
                // есть, но окружение процесса после запуска не читают; задаётся только с `adb shell`
                // для замеров, у игрока свойства нет и `set_var` не зовётся.
                unsafe { std::env::set_var(key.trim(), value.trim()) };
                info!("Проверка: {}={}", key.trim(), value.trim());
            }
        }
    }
    let mut args: Vec<String> = std::env::args().collect();
    if let Some(extra) = system_property(c"debug.spaceguard.args") {
        args.extend(extra.split_whitespace().map(str::to_owned));
    }
    args
}

/// Системное свойство Android (`adb shell setprop <имя> <значение>`); `None` — не задано.
/// Свойства `debug.*` ставятся без root: ими замеры переключаются без пересборки.
/// Версия установленного пакета: `versionName (versionCode)` из `PackageManager` — та, что пришла из Play
/// или `adb install`, а не та, с которой собран код.
pub fn app_version() -> Option<String> {
    use jni::objects::{JObject, JString, JValue};
    with_activity(|env, activity| {
        let manager = env.call_method(activity, "getPackageManager", "()Landroid/content/pm/PackageManager;", &[])?.l()?;
        let name = env.call_method(activity, "getPackageName", "()Ljava/lang/String;", &[])?.l()?;
        let info = env
            .call_method(
                &manager,
                "getPackageInfo",
                "(Ljava/lang/String;I)Landroid/content/pm/PackageInfo;",
                &[JValue::Object(&name), JValue::Int(0)],
            )?
            .l()?;
        let version: JObject = env.get_field(&info, "versionName", "Ljava/lang/String;")?.l()?;
        let version: String = if version.is_null() { "?".into() } else { env.get_string(&JString::from(version))?.into() };
        let code = env.call_method(&info, "getLongVersionCode", "()J", &[])?.j()?;
        Ok(format!("v{version} ({code})"))
    })
}

pub fn system_property(name: &std::ffi::CStr) -> Option<String> {
    unsafe extern "C" {
        fn __system_property_get(name: *const std::ffi::c_char, value: *mut std::ffi::c_char) -> i32;
    }
    let mut buffer = [0 as std::ffi::c_char; 92];
    // SAFETY: имя — строка с нулём на конце, буфер не короче PROP_VALUE_MAX (92).
    let length = unsafe { __system_property_get(name.as_ptr(), buffer.as_mut_ptr()) };
    if length <= 0 {
        return None;
    }
    // SAFETY: функция записала строку с нулём на конце в буфер.
    let text = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) }.to_str().ok()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// Безопасные отступы в dp: слева, сверху, справа, снизу — вырез камеры и видимые системные панели
/// там, где они заходят на окно. С target SDK 35+ окно рисуется и под вырезом, и под панелями
/// (edge-to-edge принудительно), поэтому сенсорные кнопки их обходят сами. Панели обычно спрятаны
/// (`hide_system_bars`) и дают 0; видны они, например, в разделённом экране.
/// Спрашивает систему не чаще раза в секунду: телефон переворачивают, и вырез переходит на другой бок.
/// Отступы окна (`read_window_insets`) приходят из потока интерфейса; пока их нет — вырез экрана целиком.
/// Не вышло спросить — остаётся прежнее значение.
pub fn safe_insets() -> Vec4 {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(bevy::platform::time::Instant, Vec4)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = bevy::platform::time::Instant::now();
    if let Some((at, insets)) = *cache
        && now.duration_since(at).as_secs_f32() < 1.0
    {
        return insets;
    }
    // Отступы окна читает главный поток Java: ответ придёт к следующему разу, сейчас — прошлый.
    // Окно ещё не прикреплено (`None`) — прежнее значение остаётся.
    on_java_main_thread(|env, activity| {
        if let Some(insets) = read_window_insets(env, activity)? {
            *WINDOW_INSETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(insets);
        }
        Ok(())
    });
    let window = *WINDOW_INSETS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let insets = match window {
        Some(insets) => insets,
        None => read_cutout().or(cache.map(|(_, insets)| insets)).unwrap_or(Vec4::ZERO),
    };
    *cache = Some((now, insets));
    insets
}

/// Отступы окна в dp (вырез и видимые панели); `None` — ещё не прочитаны.
static WINDOW_INSETS: std::sync::Mutex<Option<Vec4>> = std::sync::Mutex::new(None);

/// `Build.VERSION.SDK_INT`.
fn sdk_int(env: &mut jni::JNIEnv) -> jni::errors::Result<i32> {
    env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I")?.i()
}

/// Вызов Java с активностью в главном потоке Java (потоке интерфейса): окно и его вид можно трогать
/// только оттуда. Не ждёт: вызов ставится в очередь потока. Ошибка JNI пишется в лог.
fn on_java_main_thread(
    call: impl FnOnce(&mut jni::JNIEnv, &jni::objects::JObject) -> jni::errors::Result<()> + Send + 'static,
) {
    let Some(app) = bevy::android::ANDROID_APP.get() else {
        return;
    };
    app.run_on_java_main_thread(Box::new(move || {
        if with_activity(call).is_none() {
            warn!("Android: вызов в потоке интерфейса не удался");
        }
    }));
}

/// Кладёт текст в буфер обмена (`ClipboardManager.setPrimaryClip`) в потоке интерфейса. Не ждёт;
/// с Android 13 система сама показывает, что текст скопирован.
pub fn copy_text(text: &str) {
    use jni::objects::JValue;
    let text = text.to_string();
    on_java_main_thread(move |env, activity| {
        let service = env.new_string("clipboard")?;
        let manager = env
            .call_method(activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&service)])?
            .l()?;
        if manager.is_null() {
            return Ok(());
        }
        let label = env.new_string("Space Guard")?;
        let value = env.new_string(&text)?;
        let clip = env
            .call_static_method(
                "android/content/ClipData",
                "newPlainText",
                "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;",
                &[JValue::Object(&label), JValue::Object(&value)],
            )?
            .l()?;
        env.call_method(&manager, "setPrimaryClip", "(Landroid/content/ClipData;)V", &[JValue::Object(&clip)])?;
        Ok(())
    });
}

/// Открывает адрес в браузере (`Intent.ACTION_VIEW`) в потоке интерфейса. Не ждёт.
pub fn open_url(url: &str) {
    use jni::objects::JValue;
    let url = url.to_string();
    on_java_main_thread(move |env, activity| {
        let text = env.new_string(&url)?;
        let uri = env
            .call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&text)])?
            .l()?;
        let action = env.new_string("android.intent.action.VIEW")?;
        let intent = env.new_object(
            "android/content/Intent",
            "(Ljava/lang/String;Landroid/net/Uri;)V",
            &[JValue::Object(&action), JValue::Object(&uri)],
        )?;
        // FLAG_ACTIVITY_NEW_TASK: браузер в своей задаче, игра остаётся в своей.
        env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(0x1000_0000)])?;
        env.call_method(activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])?;
        Ok(())
    });
}

/// Прячет строку состояния и панель навигации (immersive): панель появляется по свайпу от края и уходит
/// сама. API 30+ — `WindowInsetsController`, API 29 — флаги `setSystemUiVisibility`.
fn hide_system_bars() {
    use jni::objects::JValue;
    on_java_main_thread(|env, activity| {
        let window = env.call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
        if window.is_null() {
            return Ok(());
        }
        if sdk_int(env)? >= 30 {
            let bars = env.call_static_method("android/view/WindowInsets$Type", "systemBars", "()I", &[])?.i()?;
            let controller = env
                .call_method(&window, "getInsetsController", "()Landroid/view/WindowInsetsController;", &[])?
                .l()?;
            if controller.is_null() {
                warn!("Android: у окна нет WindowInsetsController, панели не спрятаны");
                return Ok(());
            }
            /// `WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE`.
            const BY_SWIPE: i32 = 2;
            env.call_method(&controller, "setSystemBarsBehavior", "(I)V", &[JValue::Int(BY_SWIPE)])?;
            env.call_method(&controller, "hide", "(I)V", &[JValue::Int(bars)])?;
        } else {
            /// `SYSTEM_UI_FLAG_IMMERSIVE_STICKY | HIDE_NAVIGATION | FULLSCREEN | LAYOUT_STABLE |
            /// LAYOUT_HIDE_NAVIGATION | LAYOUT_FULLSCREEN`.
            const IMMERSIVE: i32 = 0x1000 | 0x2 | 0x4 | 0x100 | 0x200 | 0x400;
            let decor = env.call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?.l()?;
            env.call_method(&decor, "setSystemUiVisibility", "(I)V", &[JValue::Int(IMMERSIVE)])?;
        }
        info!("Android: системные панели спрятаны");
        Ok(())
    });
}

/// Система показывает панели снова, когда окно теряет фокус (шторка, диалог, другое приложение) или
/// возвращается из фона: при каждом возврате фокуса или окна они прячутся заново.
fn keep_immersive(
    mut focus: MessageReader<bevy::window::WindowFocused>,
    mut lifecycle: MessageReader<bevy::window::AppLifecycle>,
) {
    let focused = focus.read().any(|change| change.focused);
    let resumed = lifecycle.read().any(|event| *event == bevy::window::AppLifecycle::Running);
    if focused || resumed {
        hide_system_bars();
    }
}

/// В забеге жест «назад» у краёв экрана выключен: там большие пальцы держат стики, и второй свайп подряд
/// от края (первый показывает системные панели) ставил бы паузу посреди боя. В меню и на паузе жест работает.
/// Полосы ставятся заново, когда меняется размер окна (поворот, разделённый экран).
fn watch_edge_gestures(
    state: Res<State<crate::run::GameState>>,
    mut resized: MessageReader<bevy::window::WindowResized>,
    mut applied: Local<bool>,
) {
    let wanted = *state.get() == crate::run::GameState::Playing;
    let resized = resized.read().count() > 0;
    if wanted != *applied || (wanted && resized) {
        *applied = wanted;
        exclude_edge_gestures(wanted);
    }
}

/// `View.setSystemGestureExclusionRects` у вида окна: полосы [`crate::touch::edge_zones`] или ничего.
fn exclude_edge_gestures(exclude: bool) {
    use jni::objects::JValue;
    on_java_main_thread(move |env, activity| {
        let window = env.call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
        if window.is_null() {
            return Ok(());
        }
        let decor = env.call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?.l()?;
        let list = env.new_object("java/util/ArrayList", "()V", &[])?;
        if exclude {
            let width = env.call_method(&decor, "getWidth", "()I", &[])?.i()?;
            let height = env.call_method(&decor, "getHeight", "()I", &[])?.i()?;
            let resources = env.call_method(&decor, "getResources", "()Landroid/content/res/Resources;", &[])?.l()?;
            let metrics =
                env.call_method(&resources, "getDisplayMetrics", "()Landroid/util/DisplayMetrics;", &[])?.l()?;
            let density = env.get_field(&metrics, "density", "F")?.f()?;
            for zone in crate::touch::edge_zones(width, height, density) {
                let rect = env.new_object("android/graphics/Rect", "(IIII)V", &zone.map(JValue::Int))?;
                env.call_method(&list, "add", "(Ljava/lang/Object;)Z", &[JValue::Object(&rect)])?;
            }
        }
        env.call_method(&decor, "setSystemGestureExclusionRects", "(Ljava/util/List;)V", &[JValue::Object(&list)])?;
        info!("Android: жест «назад» у краёв {}", if exclude { "выключен" } else { "включён" });
        Ok(())
    });
}

/// Отступы окна в dp из `View.getRootWindowInsets()`: вырез камеры и видимые системные панели там, где
/// они заходят на окно (в разделённом экране вырез может быть у соседнего окна). Спрятанные панели
/// дают 0. Только поток интерфейса. `Ok(None)` — окно ещё не прикреплено.
/// API 29 — только вырез: `LAYOUT_STABLE` из `hide_system_bars` держит `getSystemWindowInset*` равными
/// размеру панелей и тогда, когда они спрятаны, а показанные свайпом панели ложатся поверх ненадолго.
fn read_window_insets(env: &mut jni::JNIEnv, activity: &jni::objects::JObject) -> jni::errors::Result<Option<Vec4>> {
    use jni::objects::JValue;
    let window = env.call_method(activity, "getWindow", "()Landroid/view/Window;", &[])?.l()?;
    if window.is_null() {
        return Ok(None);
    }
    let decor = env.call_method(&window, "getDecorView", "()Landroid/view/View;", &[])?.l()?;
    let insets = env.call_method(&decor, "getRootWindowInsets", "()Landroid/view/WindowInsets;", &[])?.l()?;
    if insets.is_null() {
        return Ok(None);
    }
    let px = if sdk_int(env)? >= 30 {
        let ty = "android/view/WindowInsets$Type";
        let bars = env.call_static_method(ty, "systemBars", "()I", &[])?.i()?;
        let cutout = env.call_static_method(ty, "displayCutout", "()I", &[])?.i()?;
        let sides = env
            .call_method(&insets, "getInsets", "(I)Landroid/graphics/Insets;", &[JValue::Int(bars | cutout)])?
            .l()?;
        let mut side = |name: &str| env.get_field(&sides, name, "I").and_then(|v| v.i());
        Vec4::new(side("left")? as f32, side("top")? as f32, side("right")? as f32, side("bottom")? as f32)
    } else {
        let cutout = env.call_method(&insets, "getDisplayCutout", "()Landroid/view/DisplayCutout;", &[])?.l()?;
        if cutout.is_null() {
            Vec4::ZERO
        } else {
            let mut side = |name: &str| env.call_method(&cutout, name, "()I", &[]).and_then(|v| v.i());
            Vec4::new(
                side("getSafeInsetLeft")? as f32,
                side("getSafeInsetTop")? as f32,
                side("getSafeInsetRight")? as f32,
                side("getSafeInsetBottom")? as f32,
            )
        }
    };
    Ok(Some(px / density(env, activity)?))
}

/// Пикселей на dp у экрана активности.
fn density(env: &mut jni::JNIEnv, activity: &jni::objects::JObject) -> jni::errors::Result<f32> {
    let resources = env.call_method(activity, "getResources", "()Landroid/content/res/Resources;", &[])?.l()?;
    let metrics = env
        .call_method(&resources, "getDisplayMetrics", "()Landroid/util/DisplayMetrics;", &[])?
        .l()?;
    Ok(env.get_field(&metrics, "density", "F")?.f()?.max(0.5))
}

/// «Назад» (Esc из фильтра ввода) в главном меню сворачивает игру. Не в тот кадр, когда Esc пропустил
/// интро (тогда интро ещё шло в прошлом кадре), и не посреди перехода через затемнение. Работает во всех
/// состояниях, чтобы знать, шло ли интро в прошлом кадре, и при первом кадре меню.
/// Кнопка B геймпада — тот же Esc: в главном меню она тоже сворачивает, как «назад» на Android TV.
fn back_to_background(
    keys: Res<ButtonInput<KeyCode>>,
    state: Res<State<crate::run::GameState>>,
    menu: Res<crate::menu::Menu>,
    intro: Res<crate::intro::Intro>,
    transition: Res<crate::run::Transition>,
    mut intro_was_active: Local<bool>,
) {
    let skipped_intro = std::mem::replace(&mut *intro_was_active, intro.active());
    if keys.just_pressed(KeyCode::Escape)
        && *state.get() == crate::run::GameState::Menu
        && menu.page == crate::menu::MenuPage::Main
        && !intro.active()
        && !skipped_intro
        && !transition.busy()
    {
        move_task_to_back();
    }
}

/// Игра уходит в фон, как от кнопки «Домой», процесс живёт. Выходить самой (`exit`) приложению Android
/// не принято.
fn move_task_to_back() {
    on_java_main_thread(|env, activity| {
        env.call_method(activity, "moveTaskToBack", "(Z)Z", &[true.into()])?;
        info!("Android: «назад» в главном меню — игра уходит в фон");
        Ok(())
    });
}

/// Аудиофокус и звонки. Раз в секунду — режим `AudioManager`: звонит телефон или идёт разговор — звук
/// игры молчит (`sound::SystemSilence`). Пока окно на экране и звонка нет, игра просит фокус раз в
/// секунду, пока система его не даст (чужая музыка встаёт на паузу); из фона система просьбу отклоняет,
/// поэтому после возврата и после звонка — снова. Уходя в фон, игра фокус отдаёт. Музыка игры выключена в
/// настройках — фокус отдан и не просится: игрок слушает свою. Слушатель потери фокуса — Java-интерфейс, без
/// своего класса его нет.
fn watch_audio(
    time: Res<Time<Real>>,
    mut lifecycle: MessageReader<bevy::window::AppLifecycle>,
    mut focus: MessageReader<bevy::window::WindowFocused>,
    mut granted: Local<bool>,
    // Просьба фокуса сейчас у системы: её надо отдать.
    mut held: Local<bool>,
    mut away: Local<bool>,
    mut next: Local<f32>,
    mut silence: ResMut<crate::sound::SystemSilence>,
    mut pause: MessageWriter<crate::run::SystemPause>,
    settings: Res<crate::settings::Settings>,
) {
    use bevy::window::AppLifecycle;
    let music = settings.gain(crate::settings::SoundGroup::Music) > 0.0;
    for event in lifecycle.read() {
        match event {
            AppLifecycle::WillSuspend | AppLifecycle::Suspended => {
                if !*away && std::mem::take(&mut *held) && audio_focus("abandonAudioFocusRequest").is_some() {
                    info!("Android: аудиофокус отдан");
                }
                (*away, *granted) = (true, false);
            }
            AppLifecycle::WillResume | AppLifecycle::Running => (*away, *granted) = (false, false),
            _ => {}
        }
    }
    if focus.read().any(|change| change.focused) {
        *granted = false;
    }
    let now = time.elapsed_secs();
    if now < *next {
        return;
    }
    *next = now + 1.0;
    /// `AudioManager.MODE_RINGTONE`, `MODE_IN_CALL`, `MODE_IN_COMMUNICATION`, `MODE_CALL_SCREENING`,
    /// `MODE_CALL_REDIRECT`, `MODE_COMMUNICATION_REDIRECT` (последние три — Android 10–13).
    const CALL_MODES: [i32; 6] = [1, 2, 3, 4, 5, 6];
    let Some(mode) = with_activity(|env, activity| {
        let manager = audio_manager(env, activity)?;
        env.call_method(&manager, "getMode", "()I", &[])?.i()
    }) else {
        return;
    };
    let call = CALL_MODES.contains(&mode);
    if silence.0 != call {
        info!("Android: {}", if call { "звонок — звук молчит" } else { "звонок кончился" });
        silence.0 = call;
        // Звонок забрал фокус, а слушателя нет: после звонка — просить заново.
        *granted = false;
        if call {
            pause.write(crate::run::SystemPause);
        }
    }
    /// `AudioManager.AUDIOFOCUS_REQUEST_GRANTED`.
    const GRANTED: i32 = 1;
    if !music {
        // Возврат фокуса окна сбрасывает `granted`, но просьба игры у системы остаётся, поэтому отдать её надо
        // и тогда: `held` помнит, что просьба была.
        if std::mem::take(&mut *held) && audio_focus("abandonAudioFocusRequest").is_some() {
            info!("Android: музыка игры выключена — аудиофокус отдан");
        }
        *granted = false;
    } else if !*away && !call && !*granted && audio_focus("requestAudioFocus") == Some(GRANTED) {
        (*granted, *held) = (true, true);
        info!("Android: аудиофокус получен");
    }
}

/// Экран погас, а игра осталась на экране: датчик приближения во время звонка. WhatsApp и другие звонилки
/// держат `PROXIMITY_SCREEN_OFF_WAKE_LOCK`, а он гасит экран поверх любого приложения, когда рука закрывает
/// датчик у камеры. Фокус и жизненный цикл при этом не меняются, и забег шёл бы вслепую. Раз в 0,25 с —
/// `Display.getState()` (кэш `DisplayInfo` в процессе, без обращения к системе): экран погас — пауза.
fn watch_display(
    time: Res<Time<Real>>,
    mut next: Local<f32>,
    mut dark: Local<bool>,
    mut pause: MessageWriter<crate::run::SystemPause>,
) {
    /// `Display.STATE_OFF`, `STATE_DOZE`, `STATE_DOZE_SUSPEND`.
    const DARK: [i32; 3] = [1, 3, 4];
    let now = time.elapsed_secs();
    if now < *next {
        return;
    }
    *next = now + 0.25;
    let Some(state) = with_activity(|env, activity| {
        let manager = env.call_method(activity, "getWindowManager", "()Landroid/view/WindowManager;", &[])?.l()?;
        let display = env.call_method(&manager, "getDefaultDisplay", "()Landroid/view/Display;", &[])?.l()?;
        if display.is_null() {
            return Ok(None);
        }
        env.call_method(&display, "getState", "()I", &[])?.i().map(Some)
    })
    .flatten() else {
        return;
    };
    let now_dark = DARK.contains(&state);
    if now_dark == *dark {
        return;
    }
    *dark = now_dark;
    if now_dark {
        info!("Android: экран погас при открытой игре (датчик приближения?) — пауза");
        pause.write(crate::run::SystemPause);
    } else {
        info!("Android: экран снова горит");
    }
}

fn audio_manager<'local>(
    env: &mut jni::JNIEnv<'local>,
    activity: &jni::objects::JObject,
) -> jni::errors::Result<jni::objects::JObject<'local>> {
    let name = env.new_string("audio")?;
    env.call_method(
        activity,
        "getSystemService",
        "(Ljava/lang/String;)Ljava/lang/Object;",
        &[jni::objects::JValue::Object(&name)],
    )?
    .l()
}

/// Просьба фокуса для игры (`USAGE_GAME`, `AUDIOFOCUS_GAIN`) без слушателя: одна на процесс, чтобы
/// `abandonAudioFocusRequest` снял ту же, что дала `requestAudioFocus`.
static FOCUS_REQUEST: std::sync::OnceLock<jni::objects::GlobalRef> = std::sync::OnceLock::new();

/// `AudioManager.requestAudioFocus` или `abandonAudioFocusRequest` с просьбой игры; ответ системы.
fn audio_focus(method: &'static str) -> Option<i32> {
    use jni::objects::JValue;
    with_activity(|env, activity| {
        let request = match FOCUS_REQUEST.get() {
            Some(request) => request.clone(),
            None => {
                let request = focus_request(env)?;
                FOCUS_REQUEST.get_or_init(|| request).clone()
            }
        };
        let manager = audio_manager(env, activity)?;
        env.call_method(&manager, method, "(Landroid/media/AudioFocusRequest;)I", &[JValue::Object(request.as_obj())])?
            .i()
    })
}

fn focus_request(env: &mut jni::JNIEnv) -> jni::errors::Result<jni::objects::GlobalRef> {
    use jni::objects::JValue;
    /// `AudioAttributes.USAGE_GAME`, `CONTENT_TYPE_SONIFICATION`, `AudioManager.AUDIOFOCUS_GAIN`.
    const USAGE_GAME: i32 = 14;
    const SONIFICATION: i32 = 4;
    const GAIN: i32 = 1;
    let builder = env.new_object("android/media/AudioAttributes$Builder", "()V", &[])?;
    let builder = env
        .call_method(&builder, "setUsage", "(I)Landroid/media/AudioAttributes$Builder;", &[JValue::Int(USAGE_GAME)])?
        .l()?;
    let builder = env
        .call_method(&builder, "setContentType", "(I)Landroid/media/AudioAttributes$Builder;", &[JValue::Int(SONIFICATION)])?
        .l()?;
    let attributes = env.call_method(&builder, "build", "()Landroid/media/AudioAttributes;", &[])?.l()?;
    let request = env.new_object("android/media/AudioFocusRequest$Builder", "(I)V", &[JValue::Int(GAIN)])?;
    let request = env
        .call_method(
            &request,
            "setAudioAttributes",
            "(Landroid/media/AudioAttributes;)Landroid/media/AudioFocusRequest$Builder;",
            &[JValue::Object(&attributes)],
        )?
        .l()?;
    let request = env.call_method(&request, "build", "()Landroid/media/AudioFocusRequest;", &[])?.l()?;
    env.new_global_ref(request)
}

/// `Display.getCutout()` в dp. Вырез берётся у экрана, а не у окна (`View.getRootWindowInsets`):
/// `Display` можно спрашивать из любого потока, а View — только из потока интерфейса, а игра
/// зовёт это из своих потоков. `DisplayInfo` повёрнут вместе с экраном, так что стороны совпадают
/// с окном игры на весь экран.
fn read_cutout() -> Option<Vec4> {
    with_activity(|env, activity| {
        let manager = env.call_method(activity, "getWindowManager", "()Landroid/view/WindowManager;", &[])?.l()?;
        let display = env.call_method(&manager, "getDefaultDisplay", "()Landroid/view/Display;", &[])?.l()?;
        if display.is_null() {
            return Ok(None);
        }
        let cutout = env.call_method(&display, "getCutout", "()Landroid/view/DisplayCutout;", &[])?.l()?;
        if cutout.is_null() {
            return Ok(Some(Vec4::ZERO));
        }
        let density = density(env, activity)?;
        let mut side = |name: &str| env.call_method(&cutout, name, "()I", &[]).and_then(|v| v.i());
        let px = Vec4::new(
            side("getSafeInsetLeft")? as f32,
            side("getSafeInsetTop")? as f32,
            side("getSafeInsetRight")? as f32,
            side("getSafeInsetBottom")? as f32,
        );
        Ok(Some(px / density))
    })
    .flatten()
}
