//! Главное меню и его подэкраны: «Одиночная игра», «Мультиплеер» (вход через Google,
//! `google_auth`), «Сложность», «Настройки», «Рекорды», «Авторы», «Выход» (в браузере его нет).
//!
//! Меню — текст на затемнении поверх пролёта над планетой (`run::fly_over_planet`). Страница и
//! выделенная строка — ресурс [`Menu`]; экран перерисовывается целиком, когда меняется страница
//! или значение на ней, а подсветка строки меняется отдельно, как у паузы.
//!
//! Управление одно на все устройства: стрелки и W/S двигают выделение, стрелки влево-вправо (A/D)
//! меняют значения, Enter, пробел или клик выбирают, Esc возвращает из подэкрана. Геймпад нажимает
//! те же клавиши (`gamepad::virtual_for`), мышь выделяет строку наведением.

use bevy::app::AppExit;
use bevy::input::mouse::AccumulatedMouseMotion;
use bevy::picking::hover::Hovered;
use bevy::prelude::*;
use bevy::ui::UiGlobalTransform;

use crate::difficulty::{Difficulty, RunDifficulty};
use crate::fade::Appear;
use crate::gamepad::InputDevice;
use crate::google_auth::{AuthRequest, SignIn};
use crate::rooms::{CODE_LENGTH, CodeEntry, Room, RoomRequest};
use crate::touch::{TouchSwipe, TouchTap, nearest_row, node_contains};
use crate::frame::GameSet;
use crate::quality::Quality;
use crate::run::{self, GameState, RecordsTable, RunWorld, HINT_COLOR, TITLE_COLOR};
use crate::settings::{Settings, VOLUME_STEP};
use crate::sound::PlaySound;

/// Авторы игры по алфавиту фамилий: экран «Авторы».
pub const AUTHORS: &[&str] = &["Nidzhat Guseynov", "Ivan Tsarev", "Sergei Zotov"];

/// Цвет невыделенной строки.
const ROW_COLOR: Color = Color::srgb(0.7, 0.72, 0.76);
/// Размер шрифта строк меню.
const ROW_SIZE: f32 = 30.0;
/// Цвет ссылки и выделенной ссылки.
const LINK_COLOR: Color = Color::srgb(0.35, 0.65, 1.0);
const LINK_SELECTED: Color = Color::srgb(0.6, 0.82, 1.0);
/// Ширина подписи в строке со значением, точек: значения встают в столбик.
const LABEL_WIDTH: f32 = 230.0;
/// Ширина значения в строке настроек, точек: в неё входит самое длинное, «< MEDIUM >».
const VALUE_WIDTH: f32 = 200.0;

/// Плагин главного меню.
pub struct MenuPlugin;

impl Plugin for MenuPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Menu>()
            .add_systems(OnEnter(GameState::Menu), open_main)
            .add_systems(OnExit(GameState::Menu), run::hide_screen::<MenuScreen>)
            .add_systems(
                Update,
                (menu_input, draw_menu, highlight_rows)
                    .chain()
                    // После полёта над планетой: иначе полёт спрятал бы луноход, только что
                    // поставленный на старт.
                    .after(run::fly_over_planet)
                    .run_if(in_state(GameState::Menu))
                    .in_set(MenuInput)
                    .in_set(GameSet::Screens),
            );
    }
}

/// Страница меню.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MenuPage {
    #[default]
    Main,
    Difficulty,
    Settings,
    /// Таблица рекордов этого уровня: переключается стрелками, уровень для игры не меняет.
    Records(Difficulty),
    Authors,
    /// Мультиплеер: вход через Google и комнаты.
    Online,
    /// Ввод кода комнаты.
    JoinCode,
    /// Смена сетевого ника.
    Callsign,
}

/// Ввод, отрисовка и подсветка меню.
#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
pub struct MenuInput;

/// Открытая страница и выделенная строка.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Menu {
    pub page: MenuPage,
    pub selected: usize,
}

/// Действие с комнатой на экране мультиплеера.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoomAction {
    Create,
    /// Открыть ввод кода.
    OpenJoin,
    Quick,
    /// Войти по набранному коду.
    SubmitCode,
    Leave,
}

/// Что показывает экран мультиплеера: вход, комната и набираемый код.
#[derive(Clone, Copy)]
struct Online<'a> {
    sign_in: &'a SignIn,
    room: &'a Room,
    code: &'a str,
}

/// Строка настроек.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setting {
    Quality,
    Master,
    Music,
    Effects,
    Voice,
    Subtitles,
    Vibration,
    TouchSize,
    TouchOpacity,
}

/// Выбираемая строка меню.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    /// Одиночная игра: прежний забег.
    Single,
    /// Мультиплеер: экран входа.
    Online,
    /// Действие входа на экране мультиплеера.
    Auth(AuthRequest),
    /// Действие с комнатой.
    Room(RoomAction),
    OpenDifficulty,
    OpenSettings,
    OpenRecords,
    OpenAuthors,
    Quit,
    Choose(Difficulty),
    Setting(Setting),
    /// Переключатель таблицы на экране рекордов.
    RecordsTable,
    /// Открыть смену сетевого ника.
    EditCallsign,
    /// Сохранить набранный ник.
    SaveCallsign,
    Back,
}

/// Пункты главного меню. «Выход» — по профилю платформы (`menu.quit`): в браузере закрыть вкладку
/// может только сама страница, а на iPhone и iPad приложения не закрывают сами (правила Apple).
fn main_items() -> Vec<Item> {
    let mut items = vec![Item::Single, Item::Online, Item::OpenDifficulty, Item::OpenSettings, Item::OpenRecords, Item::OpenAuthors];
    if crate::profile::get().menu.quit {
        items.push(Item::Quit);
    }
    items
}

/// Строки страницы по порядку выделения. `pad` — подключён геймпад: без него строки вибрации нет;
/// `touch` — игрок пользуется касаниями: тогда есть строки сенсорных элементов; `online` — состояние
/// входа для экрана мультиплеера.
fn items(page: MenuPage, pad: bool, touch: bool, online: Online) -> Vec<Item> {
    match page {
        MenuPage::Online => online_items(online),
        MenuPage::JoinCode => vec![Item::Room(RoomAction::SubmitCode), Item::Back],
        MenuPage::Callsign => vec![Item::SaveCallsign, Item::Back],
        MenuPage::Main => main_items(),
        MenuPage::Difficulty => {
            let mut items: Vec<Item> = Difficulty::ALL.iter().map(|d| Item::Choose(*d)).collect();
            items.push(Item::Back);
            items
        }
        MenuPage::Settings => {
            let mut items: Vec<Item> = [
                Setting::Quality,
                Setting::Master,
                Setting::Music,
                Setting::Effects,
                Setting::Voice,
                Setting::Subtitles,
                Setting::Vibration,
                Setting::TouchSize,
                Setting::TouchOpacity,
            ]
            .map(Item::Setting)
            .to_vec();
            items.retain(|item| match item {
                // Вибрации геймпада на Android нет (`input.rumble` профиля).
                Item::Setting(Setting::Vibration) => pad && crate::profile::get().input.rumble,
                Item::Setting(Setting::TouchSize | Setting::TouchOpacity) => touch,
                _ => true,
            });
            items.push(Item::Back);
            items
        }
        MenuPage::Records(_) => vec![Item::RecordsTable, Item::Back],
        MenuPage::Authors => vec![Item::Back],
    }
}

/// Строки экрана мультиплеера по состоянию входа и комнаты.
fn online_items(online: Online) -> Vec<Item> {
    match online.sign_in {
        SignIn::Unsupported | SignIn::NotConfigured => vec![Item::Back],
        SignIn::SignedOut | SignIn::Failed(_) => vec![Item::Auth(AuthRequest::SignIn), Item::Back],
        SignIn::Requesting => vec![Item::Auth(AuthRequest::Cancel)],
        SignIn::Waiting { .. } => vec![Item::Auth(AuthRequest::OpenPage), Item::Auth(AuthRequest::Cancel)],
        SignIn::SignedIn(_) => match online.room {
            Room::NoServer => vec![Item::EditCallsign, Item::Auth(AuthRequest::SignOut), Item::Back],
            Room::Connecting | Room::InRoom { .. } => vec![Item::Room(RoomAction::Leave), Item::Back],
            // Быстрая игра — первой: самый короткий путь в бой.
            Room::Idle | Room::Failed(_) => vec![
                Item::Room(RoomAction::Quick),
                Item::Room(RoomAction::Create),
                Item::Room(RoomAction::OpenJoin),
                Item::EditCallsign,
                Item::Auth(AuthRequest::SignOut),
                Item::Back,
            ],
        },
    }
}

/// Строка, которая выделяется, когда сменилось состояние входа или комнаты. Если первая строка —
/// «Выйти», то «Назад»: иначе Enter, нажатый в этот миг, сразу вышел бы из аккаунта или комнаты.
fn online_default(online: Online) -> usize {
    let list = online_items(online);
    match list.first() {
        Some(Item::Auth(AuthRequest::SignOut) | Item::Room(RoomAction::Leave)) => {
            list.iter().position(|item| *item == Item::Back).unwrap_or(0)
        }
        _ => 0,
    }
}

/// Номер строки после шага вверх или вниз: список замкнут в кольцо.
fn moved(selected: usize, step: i32, count: usize) -> usize {
    (selected as i32 + step).rem_euclid(count.max(1) as i32) as usize
}

/// Громкость после шага: в пределах 0–100 %, `wrap` — со 100 % на 0 по кругу.
fn stepped_volume(volume: u8, step: i32, wrap: bool) -> u8 {
    let next = i32::from(volume) + step * i32::from(VOLUME_STEP);
    if wrap && next > 100 {
        return 0;
    }
    next.clamp(0, 100) as u8
}

/// Меняет настройку на шаг `step`; `wrap` — по кругу (Enter, клик), иначе громкость упирается в край.
fn change_setting(settings: &mut Settings, setting: Setting, step: i32, wrap: bool) {
    match setting {
        Setting::Quality => settings.quality = settings.quality.step(step),
        Setting::Master => settings.master = stepped_volume(settings.master, step, wrap),
        Setting::Music => settings.music = stepped_volume(settings.music, step, wrap),
        Setting::Effects => settings.effects = stepped_volume(settings.effects, step, wrap),
        Setting::Voice => settings.voice = stepped_volume(settings.voice, step, wrap),
        Setting::Subtitles => settings.subtitles = !settings.subtitles,
        Setting::Vibration => settings.vibration = !settings.vibration,
        Setting::TouchSize => settings.touch_size = settings.touch_size.step(step),
        Setting::TouchOpacity => settings.touch_opacity = stepped_opacity(settings.touch_opacity, step, wrap),
    }
}

/// Непрозрачность сенсорных элементов после шага: 10–100 %, `wrap` — со 100 % на 10 %.
fn stepped_opacity(opacity: u8, step: i32, wrap: bool) -> u8 {
    let next = i32::from(opacity) + step * 10;
    if wrap && next > 100 {
        return 10;
    }
    next.clamp(10, 100) as u8
}

/// Главное меню после возврата с подэкрана: выделен пункт этого подэкрана.
fn back_to_main(from: MenuPage) -> Menu {
    let item = match from {
        MenuPage::Main => Item::Single,
        MenuPage::Online | MenuPage::JoinCode | MenuPage::Callsign => Item::Online,
        MenuPage::Difficulty => Item::OpenDifficulty,
        MenuPage::Settings => Item::OpenSettings,
        MenuPage::Records(_) => Item::OpenRecords,
        MenuPage::Authors => Item::OpenAuthors,
    };
    Menu {
        page: MenuPage::Main,
        selected: main_items().iter().position(|i| *i == item).unwrap_or(0),
    }
}

/// Корень экрана меню.
#[derive(Component)]
struct MenuScreen;

/// Выбираемая строка с её номером.
#[derive(Component)]
struct MenuRow(usize);

/// Текст строки, который подсвечивается.
#[derive(Component)]
struct RowText(usize);

/// Стрелка у выделенной строки.
#[derive(Component)]
struct RowMarker(usize);

/// Текст строки-ссылки (страница Google): синий и подчёркнутый, выделенная — светлее.
#[derive(Component)]
struct LinkText(usize);

/// Значение строки настроек: касание левой половины уменьшает, правой — увеличивает.
#[derive(Component)]
struct RowValue(usize);

/// Вход в меню: главная страница, выделена «Одиночная игра».
/// Возврат из сетевой игры (лобби, забег) — сразу экран мультиплеера: там видна причина, если
/// забег оборвался, и можно войти в комнату снова.
fn open_main(mut menu: ResMut<Menu>, role: Option<Res<crate::netplay::NetRole>>) {
    *menu = if role.is_some_and(|role| role.online()) {
        Menu { page: MenuPage::Online, selected: 0 }
    } else {
        Menu::default()
    };
}

/// Ввод меню: выделение, значения, выбор и возврат.
#[allow(clippy::too_many_arguments)]
fn menu_input(
    keys: Res<ButtonInput<KeyCode>>,
    motion: Res<AccumulatedMouseMotion>,
    bench: Option<Res<crate::perf::Bench>>,
    real: Res<Time<Real>>,
    rows: Query<(&MenuRow, &Hovered, &ComputedNode, &UiGlobalTransform)>,
    (tap, swipe, device, values, window): (
        Res<TouchTap>,
        Res<TouchSwipe>,
        Res<InputDevice>,
        Query<(&RowValue, &ComputedNode, &UiGlobalTransform, Option<&bevy::text::TextLayoutInfo>)>,
        Query<&Window, With<bevy::window::PrimaryWindow>>,
    ),
    gamepads: Query<(), With<Gamepad>>,
    mut last_pad: Local<Option<bool>>,
    mut menu: ResMut<Menu>,
    mut settings: ResMut<Settings>,
    mut quality: ResMut<Quality>,
    mut run_difficulty: ResMut<RunDifficulty>,
    mut world: RunWorld,
    (mut sounds, mut exit, mut auth, mut callsign): (
        MessageWriter<PlaySound>,
        MessageWriter<AppExit>,
        MessageWriter<AuthRequest>,
        MessageWriter<crate::google_auth::SetCallsign>,
    ),
    (sign_in, mut last_online, mut last_page): (
        Res<SignIn>,
        Local<Option<(std::mem::Discriminant<SignIn>, std::mem::Discriminant<Room>)>>,
        Local<Option<MenuPage>>,
    ),
    (room, mut room_requests, mut code): (Res<Room>, MessageWriter<RoomRequest>, ResMut<CodeEntry>),
) {
    if world.busy() {
        return;
    }
    // Экран мультиплеера открылся у вошедшего игрока: вход проверяется в фоне свежим id_token.
    if last_page.replace(menu.page) != Some(MenuPage::Online)
        && menu.page == MenuPage::Online
        && matches!(*sign_in, SignIn::SignedIn(_))
    {
        auth.write(AuthRequest::Check);
    }
    let code_text = code.0.clone();
    let online = Online { sign_in: &sign_in, room: &room, code: &code_text };
    // Состояние входа или комнаты сменилось: на экране мультиплеера другие строки, выделяется подходящая.
    let kind = (std::mem::discriminant(&*sign_in), std::mem::discriminant(&*room));
    if last_online.replace(kind).is_some_and(|last| last != kind) && menu.page == MenuPage::Online {
        menu.set_if_neq(Menu {
            selected: online_default(online),
            ..*menu
        });
    }
    // Ввод кода или ника: буквы и цифры набирают, Backspace стирает. W, A, S, D и пробел здесь — знаки.
    let typing = matches!(menu.page, MenuPage::JoinCode | MenuPage::Callsign);
    if typing {
        let limit = if menu.page == MenuPage::Callsign { crate::google_auth::CALLSIGN_MAX } else { CODE_LENGTH };
        let mut typed = code.0.clone();
        for key in keys.get_just_pressed() {
            if *key == KeyCode::Backspace {
                typed.pop();
            } else if let Some(sign) = code_sign(*key)
                && typed.len() < limit
            {
                typed.push(sign);
            }
        }
        if typed != code.0 {
            code.0 = typed;
            sounds.write(PlaySound::new("ui_click"));
        }
    }
    // Геймпад подключили или отключили: строка вибрации появилась или исчезла, выделение
    // остаётся на той же строке, а с исчезнувшей встаёт на соседнюю выше.
    let pad = !gamepads.is_empty();
    let touch = *device == InputDevice::Touch;
    let was_pad = last_pad.replace(pad).unwrap_or(pad);
    let list = items(menu.page, pad, touch, online);
    if was_pad != pad {
        let old = items(menu.page, was_pad, touch, online);
        let item = old.get(menu.selected).copied();
        let selected = item
            .and_then(|item| list.iter().position(|i| *i == item))
            .unwrap_or(menu.selected.saturating_sub(1));
        menu.set_if_neq(Menu {
            selected: selected.min(list.len().saturating_sub(1)),
            ..*menu
        });
    }
    let mut next = *menu;
    let mut click = false;

    // Наведение мыши выделяет строку, но только когда мышь двигалась: иначе строка под стоящим
    // курсором отбирала бы выделение у клавиатуры.
    let hovered = rows.iter().find(|(_, hovered, ..)| hovered.get()).map(|(row, ..)| row.0);
    let scale = window.single().map_or(1.0, |w| w.scale_factor());
    // Касание строки выбирает её; касание значения настройки — левой или правой половины — меняет его.
    let tapped = tap
        .0
        .and_then(|point| nearest_row(point, scale, rows.iter().map(|(row, _, node, transform)| (row.0, node, transform))));
    let tapped_value = tap.0.and_then(|point| {
        values
            .iter()
            .find(|(_, node, transform, _)| node_contains(node, transform, point, scale))
            .map(|(value, node, transform, text)| {
                // Текст значения прижат к левому краю узла: середина — по ширине текста, а не узла,
                // иначе «>» у короткого значения («0%», «ON») попадала в левую половину и уменьшала.
                let left = transform.translation.x - node.size().x * 0.5;
                let middle = text.map_or(transform.translation.x, |text| left + text.size.x * 0.5);
                (value.0, if point.x * scale < middle { -1 } else { 1 })
            })
    });
    if let Some(row) = tapped.or(tapped_value.map(|(row, _)| row)) {
        next.selected = row;
    }
    if motion.delta != Vec2::ZERO
        && let Some(row) = hovered
    {
        next.selected = row;
    }
    if keys.just_pressed(KeyCode::ArrowUp) || (!typing && keys.just_pressed(KeyCode::KeyW)) {
        next.selected = moved(next.selected, -1, list.len());
    }
    if keys.just_pressed(KeyCode::ArrowDown) || (!typing && keys.just_pressed(KeyCode::KeyS)) {
        next.selected = moved(next.selected, 1, list.len());
    }
    if next.selected != menu.selected {
        click = true;
    }
    let selected = list.get(next.selected.min(list.len().saturating_sub(1))).copied();

    // Влево-вправо: значение настройки или таблица рекордов.
    let mut side = i32::from(keys.just_pressed(KeyCode::ArrowRight) || (!typing && keys.just_pressed(KeyCode::KeyD)))
        - i32::from(keys.just_pressed(KeyCode::ArrowLeft) || (!typing && keys.just_pressed(KeyCode::KeyA)));
    if let Some((_, step)) = tapped_value {
        side = step;
    } else if swipe.0 != 0 && matches!(menu.page, MenuPage::Records(_)) {
        // Свайп влево — следующая таблица, как перелистывание.
        side = -swipe.0;
    }
    if side != 0 {
        match (menu.page, selected) {
            (MenuPage::Records(shown), _) => {
                next.page = MenuPage::Records(shown.step(side));
                click = true;
            }
            (_, Some(Item::Setting(setting))) => {
                let mut changed = settings.clone();
                change_setting(&mut changed, setting, side, false);
                click |= changed != *settings;
                settings.set_if_neq(changed);
            }
            _ => {}
        }
    }

    // Выбор: Enter, пробел, клик по строке. Прогон замера начинает забег сам через секунду.
    let by_mouse = world.clicked() && hovered.is_some();
    if by_mouse {
        next.selected = hovered.unwrap_or(next.selected);
    }
    let by_tap = tapped.is_some() && tapped_value.is_none();
    let chosen = keys.any_just_pressed([KeyCode::Enter, KeyCode::NumpadEnter])
        || (!typing && keys.just_pressed(KeyCode::Space))
        || by_mouse
        || by_tap;
    let bench_start = bench.is_some_and(|b| b.on) && real.elapsed_secs() > 1.0 && menu.page == MenuPage::Main;
    let activated = if bench_start {
        Some(Item::Single)
    } else if chosen {
        list.get(next.selected).copied()
    } else {
        None
    };
    if let Some(item) = activated {
        click = true;
        match item {
            Item::Single => {
                // Запрос комнаты, оставленный на экране мультиплеера, отменяется: поздний ответ
                // службы за занавесом одиночного старта ещё застал бы меню и увёл бы в лобби.
                if *room == Room::Connecting {
                    room_requests.write(RoomRequest::Leave);
                }
                // Забег идёт на уровне, выбранном сейчас; рестарт возьмёт тот же.
                run_difficulty.set_if_neq(RunDifficulty(settings.difficulty));
                world.start_run();
            }
            Item::Online => {
                next = Menu {
                    page: MenuPage::Online,
                    selected: online_default(online),
                };
            }
            Item::Auth(request) => {
                if request == AuthRequest::SignOut {
                    room_requests.write(RoomRequest::Leave);
                }
                auth.write(request);
            }
            Item::Room(action) => {
                let difficulty = settings.difficulty.index() as u8;
                match action {
                    RoomAction::Create => {
                        room_requests.write(RoomRequest::Create { difficulty });
                    }
                    RoomAction::Quick => {
                        room_requests.write(RoomRequest::Quick { difficulty });
                    }
                    RoomAction::Leave => {
                        room_requests.write(RoomRequest::Leave);
                    }
                    RoomAction::OpenJoin => {
                        code.0.clear();
                        next = Menu { page: MenuPage::JoinCode, selected: 0 };
                    }
                    RoomAction::SubmitCode => {
                        if crate::rooms::valid_code(&code.0) {
                            room_requests.write(RoomRequest::Join { code: code.0.clone() });
                            next = Menu { page: MenuPage::Online, selected: 0 };
                        }
                    }
                }
            }
            Item::OpenDifficulty => {
                next = Menu {
                    page: MenuPage::Difficulty,
                    selected: settings.difficulty.index(),
                };
            }
            Item::OpenSettings => next = Menu { page: MenuPage::Settings, selected: 0 },
            Item::OpenRecords => {
                next = Menu {
                    page: MenuPage::Records(settings.difficulty),
                    selected: 0,
                };
            }
            Item::OpenAuthors => next = Menu { page: MenuPage::Authors, selected: 0 },
            Item::Quit => {
                exit.write(AppExit::Success);
            }
            Item::Choose(difficulty) => {
                if settings.difficulty != difficulty {
                    settings.difficulty = difficulty;
                }
                next = back_to_main(MenuPage::Difficulty);
            }
            Item::Setting(setting) => {
                let mut changed = settings.clone();
                change_setting(&mut changed, setting, 1, true);
                settings.set_if_neq(changed);
            }
            Item::RecordsTable => {
                if let MenuPage::Records(shown) = next.page {
                    next.page = MenuPage::Records(shown.step(1));
                }
            }
            Item::EditCallsign => {
                // Набор начинается с нынешнего ника: Backspace стирает его по знаку.
                code.0 = crate::google_auth::callsign(&sign_in).unwrap_or_default();
                next = Menu { page: MenuPage::Callsign, selected: 0 };
            }
            Item::SaveCallsign => {
                if !crate::google_auth::clean_callsign(&code.0).is_empty() {
                    callsign.write(crate::google_auth::SetCallsign(code.0.clone()));
                    next = Menu { page: MenuPage::Online, selected: 0 };
                }
            }
            Item::Back if matches!(menu.page, MenuPage::JoinCode | MenuPage::Callsign) => {
                next = Menu { page: MenuPage::Online, selected: 0 }
            }
            Item::Back => {
                if leaves_search(menu.page, &room) {
                    room_requests.write(RoomRequest::Leave);
                }
                next = back_to_main(menu.page);
            }
        }
    }

    // Esc и «назад» геймпада: из подэкрана — в главное меню, в главном меню — ничего (на Android
    // «назад» там сворачивает игру: `android::back_to_background`).
    // Во время входа Esc сначала отменяет вход, а экран мультиплеера остаётся.
    if keys.just_pressed(KeyCode::Escape) && menu.page != MenuPage::Main {
        if menu.page == MenuPage::Online && sign_in.in_progress() {
            auth.write(AuthRequest::Cancel);
        } else if matches!(menu.page, MenuPage::JoinCode | MenuPage::Callsign) {
            next = Menu { page: MenuPage::Online, selected: 0 };
        } else {
            if leaves_search(menu.page, &room) {
                room_requests.write(RoomRequest::Leave);
            }
            next = back_to_main(menu.page);
        }
        click = true;
    }

    // Качество меняется и ресурсом ступени: его применяет `quality.rs`.
    quality.set_if_neq(settings.quality);
    menu.set_if_neq(next);
    if click {
        sounds.write(PlaySound::new("ui_click"));
    }
}

/// Уход с экрана мультиплеера, пока идёт поиск или вход в комнату, отменяет их: иначе найденная комната
/// перебросила бы в лобби с любой страницы меню (`rooms::client` открывает лобби по `RoomJoined`).
fn leaves_search(page: MenuPage, room: &Room) -> bool {
    page == MenuPage::Online && matches!(room, Room::Connecting | Room::InRoom { .. })
}

/// Знак кода комнаты по клавише: буквы и цифры (алфавит проверяется при входе).
fn code_sign(key: KeyCode) -> Option<char> {
    const LETTERS: [KeyCode; 26] = [
        KeyCode::KeyA, KeyCode::KeyB, KeyCode::KeyC, KeyCode::KeyD, KeyCode::KeyE, KeyCode::KeyF, KeyCode::KeyG,
        KeyCode::KeyH, KeyCode::KeyI, KeyCode::KeyJ, KeyCode::KeyK, KeyCode::KeyL, KeyCode::KeyM, KeyCode::KeyN,
        KeyCode::KeyO, KeyCode::KeyP, KeyCode::KeyQ, KeyCode::KeyR, KeyCode::KeyS, KeyCode::KeyT, KeyCode::KeyU,
        KeyCode::KeyV, KeyCode::KeyW, KeyCode::KeyX, KeyCode::KeyY, KeyCode::KeyZ,
    ];
    const DIGITS: [KeyCode; 10] = [
        KeyCode::Digit0, KeyCode::Digit1, KeyCode::Digit2, KeyCode::Digit3, KeyCode::Digit4, KeyCode::Digit5,
        KeyCode::Digit6, KeyCode::Digit7, KeyCode::Digit8, KeyCode::Digit9,
    ];
    if let Some(index) = LETTERS.iter().position(|letter| *letter == key) {
        return Some((b'A' + index as u8) as char);
    }
    DIGITS.iter().position(|digit| *digit == key).map(|index| (b'0' + index as u8) as char)
}

/// Строка-подпись: подсвечивается, если это выбираемая строка.
fn row_text(text: impl Into<String>, row: usize) -> impl Bundle {
    (RowText(row), run::screen_line(text, ROW_SIZE, ROW_COLOR))
}

/// Строка-ссылка: синий подчёркнутый адрес, выбор и нажатие — как у обычной строки.
fn spawn_link_row(parent: &mut ChildSpawnerCommands, row: usize, address: &str) {
    parent
        .spawn((
            MenuRow(row),
            Hovered::default(),
            Node {
                column_gap: Val::Px(14.0),
                align_items: AlignItems::Center,
                ..default()
            },
        ))
        .with_children(|line| {
            line.spawn(row_marker(">", row));
            line.spawn((
                LinkText(row),
                run::screen_line(address, 34.0, LINK_COLOR),
                bevy::text::Underline,
            ));
            line.spawn(row_marker("<", row));
        });
}

/// Стрелка у выделенной строки.
fn row_marker(text: &str, row: usize) -> impl Bundle {
    (RowMarker(row), run::screen_line(text, ROW_SIZE, TITLE_COLOR), Visibility::Hidden)
}

/// Выбираемая строка: подпись, необязательное значение и описание мелким шрифтом под ней.
fn spawn_row(parent: &mut ChildSpawnerCommands, row: usize, label: &str, value: Option<String>, note: Option<&str>) {
    parent
        .spawn((
            MenuRow(row),
            Hovered::default(),
            Node {
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::Center,
                ..default()
            },
        ))
        .with_children(|row_node| {
            let with_value = value.is_some();
            row_node
                .spawn(Node {
                    column_gap: Val::Px(14.0),
                    align_items: AlignItems::Center,
                    ..default()
                })
                .with_children(|line| {
                    line.spawn(row_marker(">", row));
                    match value {
                        Some(value) => {
                            line.spawn((
                                Node {
                                    width: Val::Px(LABEL_WIDTH),
                                    ..default()
                                },
                                row_text(label, row),
                            ));
                            line.spawn((
                                RowValue(row),
                                Node {
                                    width: Val::Px(VALUE_WIDTH),
                                    justify_content: JustifyContent::Center,
                                    ..default()
                                },
                                TextLayout::no_wrap(),
                                row_text(value, row),
                            ));
                        }
                        None => {
                            line.spawn(row_text(label, row));
                        }
                    }
                    // У строки со значением стрелки «< >» уже стоят вокруг значения.
                    if !with_value {
                        line.spawn(row_marker("<", row));
                    }
                });
            if let Some(note) = note {
                row_node.spawn(run::screen_line(note, 16.0, HINT_COLOR));
            }
        });
}

/// Строка-переключатель «< ЗНАЧЕНИЕ >»: стрелки видны всегда, выделение — цветом.
fn spawn_switch_row(parent: &mut ChildSpawnerCommands, row: usize, label: &str) {
    parent
        .spawn((
            MenuRow(row),
            // Касание левой половины строки — назад, правой — вперёд, как у значения настройки. Поля по
            // краям: палец на «>» у самого края строки тоже попадает в неё.
            RowValue(row),
            Hovered::default(),
            Node {
                column_gap: Val::Px(18.0),
                align_items: AlignItems::Center,
                padding: UiRect::horizontal(Val::Px(24.0)),
                ..default()
            },
        ))
        .with_children(|line| {
            line.spawn(run::screen_line("<", ROW_SIZE, TITLE_COLOR));
            line.spawn(row_text(label, row));
            line.spawn(run::screen_line(">", ROW_SIZE, TITLE_COLOR));
        });
}

/// Пустая строка-отступ.
fn spacer(parent: &mut ChildSpawnerCommands, height: f32) {
    parent.spawn(Node {
        height: Val::Px(height),
        ..default()
    });
}

/// Описание уровня сложности на экране «Сложность».
fn difficulty_note(difficulty: Difficulty) -> &'static str {
    match difficulty {
        Difficulty::Easy => "LESS DAMAGE, SLOWER WAVES, FAST SELF-REPAIR, STRONG GAMEPAD AIM ASSIST",
        Difficulty::Normal => "THE GAME AS DESIGNED",
        Difficulty::Hard => "MORE DAMAGE, FASTER WAVES, SLOW SELF-REPAIR, WEAK GAMEPAD AIM ASSIST",
    }
}

/// Значение строки настроек.
fn setting_value(settings: &Settings, setting: Setting) -> String {
    let percent = |value: u8| format!("{value}%");
    match setting {
        Setting::Quality => settings.quality.name().to_uppercase(),
        Setting::Master => percent(settings.master),
        Setting::Music => percent(settings.music),
        Setting::Effects => percent(settings.effects),
        Setting::Voice => percent(settings.voice),
        Setting::Subtitles => on_off(settings.subtitles),
        Setting::Vibration => on_off(settings.vibration),
        Setting::TouchSize => settings.touch_size.name().to_string(),
        Setting::TouchOpacity => percent(settings.touch_opacity),
    }
}

/// «Вкл» или «выкл».
fn on_off(on: bool) -> String {
    if on { "ON" } else { "OFF" }.to_string()
}

/// Подпись строки настроек.
fn setting_label(setting: Setting) -> &'static str {
    match setting {
        Setting::Quality => "QUALITY",
        Setting::Master => "VOLUME",
        Setting::Music => "MUSIC",
        Setting::Effects => "EFFECTS",
        Setting::Voice => "HQ VOICE",
        Setting::Subtitles => "SUBTITLES",
        Setting::Vibration => "VIBRATION",
        Setting::TouchSize => "CONTROLS",
        Setting::TouchOpacity => "OPACITY",
    }
}

/// Перерисовывает экран, когда сменилась страница или значение на ней.
fn draw_menu(
    mut commands: Commands,
    menu: Res<Menu>,
    settings: Res<Settings>,
    records: Res<RecordsTable>,
    gamepads: Query<(), With<Gamepad>>,
    device: Res<InputDevice>,
    (sign_in, room, code): (Res<SignIn>, Res<Room>, Res<CodeEntry>),
    ui_scale: Res<UiScale>,
    old: Query<Entity, With<MenuScreen>>,
    mut shown: Local<Option<(MenuPage, Settings, bool, bool, SignIn, Room, CodeEntry)>>,
) {
    let pad = !gamepads.is_empty();
    let touch = *device == InputDevice::Touch;
    // Ничего не менялось — без копий настроек, входа и комнаты для сравнения: меню стоит часами.
    let untouched = !menu.is_changed()
        && !settings.is_changed()
        && !sign_in.is_changed()
        && !room.is_changed()
        && !code.is_changed()
        && !records.is_changed();
    if untouched && !old.is_empty() && shown.as_ref().is_some_and(|shown| shown.2 == pad && shown.3 == touch) {
        return;
    }
    let online = Online { sign_in: &sign_in, room: &room, code: &code.0 };
    let wanted = Some((menu.page, settings.clone(), pad, touch, sign_in.clone(), room.clone(), code.clone()));
    if !old.is_empty() && *shown == wanted && !records.is_changed() {
        return;
    }
    // Первый показ проявляется, перерисовка — сразу.
    let appear = if old.is_empty() { Appear::over(run::MENU_APPEAR) } else { Appear::shown() };
    for screen in &old {
        commands.entity(screen).despawn();
    }
    *shown = wanted;

    let list = items(menu.page, pad, touch, online);
    let index_of = |item: Item| list.iter().position(|i| *i == item).unwrap_or(0);
    commands
        .spawn((MenuScreen, run::screen_root(0.45), appear))
        .with_children(|screen| match menu.page {
            MenuPage::Main => {
                screen.spawn(run::screen_line("SPACE GUARD", 96.0, TITLE_COLOR));
                screen.spawn(run::screen_line("SURVIVE AS LONG AS YOU CAN", 26.0, Color::WHITE));
                let best = run::best_line(records.table(settings.difficulty).best());
                screen.spawn(run::screen_line(best.unwrap_or_default(), 22.0, TITLE_COLOR));
                spacer(screen, 4.0);
                for (row, item) in list.iter().enumerate() {
                    let (label, value) = match item {
                        Item::Single => ("SINGLE PLAYER", None),
                        Item::Online => ("MULTIPLAYER", None),
                        Item::OpenDifficulty => ("DIFFICULTY", Some(settings.difficulty.title().to_string())),
                        Item::OpenSettings => ("SETTINGS", None),
                        Item::OpenRecords => ("RECORDS", None),
                        Item::OpenAuthors => ("AUTHORS", None),
                        _ => ("QUIT", None),
                    };
                    match value {
                        // Название сложности — рядом с пунктом, одной строкой.
                        Some(value) => spawn_row(screen, row, &format!("{label}: {value}"), None, None),
                        None => spawn_row(screen, row, label, None, None),
                    }
                }
                spacer(screen, 4.0);
                screen.spawn(run::hint_line_touch(
                    "WASD - DRIVE     MOUSE - AIM     LEFT BUTTON - FIRE",
                    "LEFT STICK - DRIVE     RIGHT STICK - AIM     HOLD {CURSOR} - FREE AIM     {FIRE} - FIRE",
                    "LEFT THUMB - DRIVE     RIGHT THUMB - AIM AND FIRE     QUICK TAP - SHOOT NEAREST",
                    18.0,
                    HINT_COLOR,
                ));
                screen.spawn(run::hint_line_touch(
                    "1-6, HOLD Q - WEAPONS     HOLD SPACE - REPAIR     ESC - PAUSE",
                    "HOLD {WHEEL} - WEAPONS     HOLD {A} - REPAIR     {START} - PAUSE",
                    "TAP A WEAPON - SWITCH     II - PAUSE",
                    18.0,
                    HINT_COLOR,
                ));
                screen.spawn(run::hint_line_touch(
                    "UP, DOWN - SELECT     ENTER - CHOOSE",
                    "D-PAD - SELECT     {A} - CHOOSE",
                    "TAP A LINE - CHOOSE",
                    18.0,
                    HINT_COLOR,
                ));
            }
            MenuPage::Difficulty => {
                screen.spawn(run::screen_line("DIFFICULTY", 56.0, TITLE_COLOR));
                spacer(screen, 4.0);
                for difficulty in Difficulty::ALL {
                    let label = if difficulty == settings.difficulty {
                        format!("{}  (SELECTED)", difficulty.title())
                    } else {
                        difficulty.title().to_string()
                    };
                    spawn_row(screen, index_of(Item::Choose(difficulty)), &label, None, Some(difficulty_note(difficulty)));
                }
                spacer(screen, 4.0);
                spawn_row(screen, index_of(Item::Back), "BACK", None, None);
                back_hint(
                    screen,
                    "UP, DOWN - SELECT     ENTER - CHOOSE     ESC - BACK",
                    "D-PAD - SELECT     {A} - CHOOSE     {B} - BACK",
                    "TAP A LINE - CHOOSE",
                );
            }
            MenuPage::Settings => {
                screen.spawn(run::screen_line("SETTINGS", 56.0, TITLE_COLOR));
                spacer(screen, 4.0);
                for (row, item) in list.iter().enumerate() {
                    if let Item::Setting(setting) = item {
                        let value = format!("< {} >", setting_value(&settings, *setting));
                        spawn_row(screen, row, setting_label(*setting), Some(value), None);
                    }
                }
                spacer(screen, 4.0);
                spawn_row(screen, index_of(Item::Back), "BACK", None, None);
                back_hint(
                    screen,
                    "UP, DOWN - SELECT     LEFT, RIGHT - CHANGE     ESC - BACK",
                    "D-PAD - SELECT     LEFT, RIGHT - CHANGE     {B} - BACK",
                    "TAP < OR > - CHANGE",
                );
            }
            MenuPage::Records(shown) => {
                screen.spawn(run::screen_line("RECORDS", 56.0, TITLE_COLOR));
                spawn_switch_row(screen, index_of(Item::RecordsTable), shown.title());
                screen
                    .spawn(Node {
                        flex_direction: FlexDirection::Column,
                        row_gap: Val::Px(4.0),
                        min_height: Val::Px(250.0),
                        justify_content: JustifyContent::Center,
                        ..default()
                    })
                    .with_children(|table| {
                        let records = &records.table(shown).records;
                        if records.is_empty() {
                            table.spawn(run::screen_line("NO RECORDS YET", 22.0, HINT_COLOR));
                        }
                        for (place, record) in records.iter().enumerate() {
                            table.spawn(run::screen_line(run::table_row(place, record), 22.0, Color::WHITE));
                        }
                    });
                spawn_row(screen, index_of(Item::Back), "BACK", None, None);
                back_hint(
                    screen,
                    "LEFT, RIGHT - DIFFICULTY     ESC - BACK",
                    "LEFT, RIGHT - DIFFICULTY     {B} - BACK",
                    "SWIPE OR TAP < OR > - DIFFICULTY",
                );
            }
            MenuPage::Online => draw_online(screen, online, &list, touch),
            MenuPage::JoinCode => draw_join_code(screen, online.code, &list, touch, &ui_scale),
            MenuPage::Callsign => draw_callsign(screen, online.code, &list, touch, &ui_scale),
            MenuPage::Authors => {
                screen.spawn(run::screen_line("AUTHORS", 56.0, TITLE_COLOR));
                spacer(screen, 4.0);
                screen.spawn(run::screen_line("MADE BY", 20.0, HINT_COLOR));
                for name in AUTHORS {
                    screen.spawn(run::screen_line(*name, 32.0, Color::WHITE));
                }
                spacer(screen, 8.0);
                spawn_row(screen, index_of(Item::Back), "BACK", None, None);
                back_hint(screen, "ENTER, ESC - BACK", "{A}, {B} - BACK", "TAP BACK");
            }
        });
}

/// Экран мультиплеера: состояние входа и его строки.
fn draw_online(screen: &mut ChildSpawnerCommands, view: Online, list: &[Item], touch: bool) {
    let online = view.sign_in;
    screen.spawn(run::screen_line("MULTIPLAYER", 56.0, TITLE_COLOR));
    spacer(screen, 4.0);
    let line = |screen: &mut ChildSpawnerCommands, text: &str, size: f32, color: Color| {
        screen.spawn(run::screen_line(text.to_string(), size, color));
    };
    match online {
        SignIn::Unsupported => {
            line(screen, "ONLINE PLAY IS ONLY IN THE APP", 26.0, Color::WHITE);
            line(screen, "ANDROID, IPHONE, IPAD OR COMPUTER", 18.0, HINT_COLOR);
        }
        SignIn::NotConfigured => {
            line(screen, "GOOGLE SIGN-IN IS NOT SET UP IN THIS BUILD", 26.0, Color::WHITE);
            line(screen, "SINGLE PLAYER WORKS AS USUAL", 18.0, HINT_COLOR);
        }
        SignIn::SignedOut => {
            line(screen, "SIGN IN WITH GOOGLE TO PLAY ONLINE", 26.0, Color::WHITE);
            line(screen, "SINGLE PLAYER NEEDS NO ACCOUNT", 18.0, HINT_COLOR);
        }
        SignIn::Requesting => line(screen, "CONTACTING GOOGLE...", 26.0, Color::WHITE),
        // Адрес страницы — строка-ссылка ниже (`AuthRequest::OpenPage`): нажатие копирует код и открывает её.
        SignIn::Waiting { code, copied, .. } => {
            line(screen, "YOUR GOOGLE CODE", 18.0, HINT_COLOR);
            line(screen, code, 64.0, TITLE_COLOR);
            if *copied {
                line(screen, "COPIED TO THE CLIPBOARD", 16.0, HINT_COLOR);
            }
            spacer(screen, 4.0);
            let open = if touch { "1. TAP THE BLUE LINK BELOW" } else { "1. CLICK THE BLUE LINK BELOW" };
            line(screen, open, 20.0, Color::WHITE);
            line(screen, "2. PASTE THE CODE ON THE GOOGLE PAGE AND CONFIRM", 20.0, Color::WHITE);
            line(screen, "3. COME BACK TO THE GAME - IT SIGNS YOU IN", 20.0, Color::WHITE);
        }
        SignIn::SignedIn(account) => {
            line(screen, "SIGNED IN AS", 18.0, HINT_COLOR);
            let name = if account.name.is_empty() { &account.email } else { &account.name };
            line(screen, name, 24.0, Color::WHITE);
            line(screen, "CALLSIGN", 18.0, HINT_COLOR);
            line(screen, &account.callsign, 40.0, TITLE_COLOR);
            spacer(screen, 4.0);
            match view.room {
                Room::NoServer => {
                    line(screen, "NO GAME SERVER IN THIS BUILD", 22.0, TITLE_COLOR);
                    line(screen, "SET SPACE_GUARD_SERVER=<ENDPOINT ID>@<IP:PORT>", 16.0, HINT_COLOR);
                }
                Room::Idle => line(screen, "PLAY TOGETHER: CREATE A ROOM OR JOIN BY CODE", 22.0, Color::WHITE),
                Room::Connecting => line(screen, "CONNECTING TO THE SERVER...", 22.0, Color::WHITE),
                Room::Failed(reason) => line(screen, reason, 22.0, TITLE_COLOR),
                Room::InRoom { code, player, host, quick, .. } => {
                    line(screen, if *quick { "QUICK GAME ROOM" } else { "ROOM CODE" }, 18.0, HINT_COLOR);
                    line(screen, code, 64.0, TITLE_COLOR);
                    line(screen, &format!("YOU ARE PLAYER {}", player + 1), 22.0, Color::WHITE);
                    let host_line = if player == host {
                        "YOU ARE THE HOST".to_string()
                    } else {
                        format!("HOST: PLAYER {}", host + 1)
                    };
                    line(screen, &host_line, 20.0, HINT_COLOR);
                }
            }
        }
        SignIn::Failed(reason) => {
            line(screen, reason, 26.0, TITLE_COLOR);
            if reason == crate::google_auth::NO_CONNECTION {
                line(screen, "CHECK THE INTERNET AND TRY AGAIN", 18.0, HINT_COLOR);
            }
        }
    }
    spacer(screen, 4.0);
    for (row, item) in list.iter().enumerate() {
        // Страница Google — строка-ссылка: адрес без `https://` и `www.`.
        if let (Item::Auth(AuthRequest::OpenPage), SignIn::Waiting { url, .. }) = (item, online) {
            spawn_link_row(screen, row, url.trim_start_matches("https://").trim_start_matches("www."));
            continue;
        }
        let label = match item {
            Item::Auth(AuthRequest::SignIn) if matches!(online, SignIn::Failed(_)) => "TRY AGAIN",
            Item::Auth(AuthRequest::SignIn) => "SIGN IN WITH GOOGLE",
            Item::Auth(AuthRequest::Cancel) => "CANCEL",
            Item::Auth(AuthRequest::SignOut) => "SIGN OUT",
            Item::Room(RoomAction::Create) => "CREATE GAME",
            Item::Room(RoomAction::OpenJoin) => "JOIN BY CODE",
            Item::Room(RoomAction::Quick) => "QUICK GAME",
            Item::Room(RoomAction::Leave) if matches!(view.room, Room::Connecting) => "CANCEL",
            Item::Room(RoomAction::Leave) => "LEAVE THE ROOM",
            Item::EditCallsign => "CHANGE CALLSIGN",
            _ => "BACK",
        };
        spawn_row(screen, row, label, None, None);
    }
    back_hint(
        screen,
        "UP, DOWN - SELECT     ENTER - CHOOSE     ESC - BACK",
        "D-PAD - SELECT     {A} - CHOOSE     {B} - BACK",
        "TAP A LINE - CHOOSE",
    );
}

/// Экран смены сетевого ника: набранное и прочерки до предела длины.
fn draw_callsign(screen: &mut ChildSpawnerCommands, typed: &str, list: &[Item], touch: bool, ui_scale: &UiScale) {
    screen.spawn(run::screen_line("ONLINE CALLSIGN", 56.0, TITLE_COLOR));
    spacer(screen, 4.0);
    let shown: String = (0..crate::google_auth::CALLSIGN_MAX)
        .map(|index| typed.chars().nth(index).map_or("_".to_string(), |sign| sign.to_string()))
        .collect::<Vec<_>>()
        .join(" ");
    screen.spawn(run::screen_line(shown, 56.0, Color::WHITE));
    screen.spawn(run::screen_line("TEAMMATES SEE THIS NAME. UP TO 8 LETTERS OR DIGITS", 18.0, HINT_COLOR));
    if touch {
        run::spawn_keyboard(screen, ui_scale, "SAVE");
    }
    spacer(screen, 4.0);
    for (row, item) in list.iter().enumerate() {
        // На касаниях «сохранить» — клавиша экранной клавиатуры: строка повторяла бы её и не влезала на телефон.
        if touch && *item != Item::Back {
            continue;
        }
        let label = if *item == Item::Back { "BACK" } else { "SAVE" };
        spawn_row(screen, row, label, None, None);
    }
    back_hint(screen, "LETTERS, DIGITS - TYPE     BACKSPACE - ERASE     ENTER - SAVE     ESC - BACK", "{B} - BACK", "TAP BACK");
}

/// Экран ввода кода комнаты: набранные знаки и прочерки на месте недостающих.
fn draw_join_code(screen: &mut ChildSpawnerCommands, code: &str, list: &[Item], touch: bool, ui_scale: &UiScale) {
    screen.spawn(run::screen_line("JOIN BY CODE", 56.0, TITLE_COLOR));
    spacer(screen, 4.0);
    let shown: String = (0..CODE_LENGTH)
        .map(|index| code.chars().nth(index).map_or("_".to_string(), |sign| sign.to_string()))
        .collect::<Vec<_>>()
        .join(" ");
    screen.spawn(run::screen_line(shown, 64.0, Color::WHITE));
    let note = if code.len() == CODE_LENGTH && !crate::rooms::valid_code(code) {
        "NO SUCH CODE: CODES HAVE NO O, 0, I, 1, L OR U"
    } else {
        "TYPE THE 4 CHARACTERS THE HOST SEES"
    };
    screen.spawn(run::screen_line(note, 18.0, HINT_COLOR));
    // Касаниями код набирается экранной клавиатурой рекордов; её Enter — «войти».
    if touch {
        run::spawn_keyboard(screen, ui_scale, "JOIN");
    }
    spacer(screen, 4.0);
    for (row, item) in list.iter().enumerate() {
        // На касаниях «войти» — клавиша экранной клавиатуры: строка повторяла бы её и не влезала на телефон.
        if touch && *item != Item::Back {
            continue;
        }
        let label = if *item == Item::Back { "BACK" } else { "JOIN" };
        spawn_row(screen, row, label, None, None);
    }
    back_hint(screen, "LETTERS, DIGITS - TYPE     BACKSPACE - ERASE     ENTER - JOIN     ESC - BACK", "{B} - BACK", "TAP BACK");
}

/// Подсказка внизу подэкрана.
fn back_hint(screen: &mut ChildSpawnerCommands, keys: &str, pad: &str, touch: &str) {
    spacer(screen, 4.0);
    screen.spawn(run::hint_line_touch(keys, pad, touch, 18.0, HINT_COLOR));
}

/// Выделенная строка белая со стрелками, остальные серые.
fn highlight_rows(
    menu: Res<Menu>,
    mut texts: Query<(&RowText, &mut TextColor), Without<LinkText>>,
    mut links: Query<(&LinkText, &mut TextColor), Without<RowText>>,
    mut markers: Query<(&RowMarker, &mut Visibility)>,
) {
    for (link, mut color) in &mut links {
        let wanted = if link.0 == menu.selected { LINK_SELECTED } else { LINK_COLOR }.with_alpha(color.0.alpha());
        if color.0 != wanted {
            color.0 = wanted;
        }
    }
    for (row, mut color) in &mut texts {
        // Прозрачность не трогаем: ей управляет проявление экрана.
        let wanted = if row.0 == menu.selected { Color::WHITE } else { ROW_COLOR }.with_alpha(color.0.alpha());
        if color.0 != wanted {
            color.0 = wanted;
        }
    }
    for (marker, mut visibility) in &mut markers {
        let wanted = if marker.0 == menu.selected { Visibility::Inherited } else { Visibility::Hidden };
        if *visibility != wanted {
            *visibility = wanted;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(sign_in: &SignIn) -> Online<'_> {
        Online { sign_in, room: &Room::Idle, code: "" }
    }

    #[test]
    fn трижды_вниз_и_enter_открывают_настройки() {
        let list = items(MenuPage::Main, false, false, view(&SignIn::SignedOut));
        let selected = moved(moved(moved(0, 1, list.len()), 1, list.len()), 1, list.len());
        assert_eq!(list[selected], Item::OpenSettings);
    }

    #[test]
    fn режимы_первыми_строками() {
        assert_eq!(main_items()[..2], [Item::Single, Item::Online]);
        assert_eq!(back_to_main(MenuPage::Online).selected, 1);
    }

    #[test]
    fn после_входа_выделено_назад() {
        let account = SignIn::SignedIn(crate::google_auth::Account {
            id: "1".into(),
            name: "ROVER".into(),
            email: String::new(),
            callsign: "ROVER".into(),
        });
        let no_server = Online { sign_in: &account, room: &Room::NoServer, code: "" };
        assert_eq!(online_items(no_server)[online_default(no_server)], Item::EditCallsign);
        assert_eq!(online_items(view(&SignIn::NotConfigured)), [Item::Back]);
        assert!(!online_items(view(&SignIn::Requesting)).contains(&Item::Back));
        // С сервером первая строка — «Быстрая игра», в комнате выделено «Назад», а не «Покинуть».
        assert_eq!(online_items(view(&account))[online_default(view(&account))], Item::Room(RoomAction::Quick));
        assert!(online_items(view(&account)).contains(&Item::EditCallsign));
        let room = Room::InRoom { code: "KX7Q".into(), player: 0, host: 0, epoch: 1, quick: false, difficulty: 1, token: 0 };
        let inside = Online { sign_in: &account, room: &room, code: "" };
        assert_eq!(online_items(inside)[online_default(inside)], Item::Back);
    }

    #[test]
    fn список_пунктов_замкнут_в_кольцо() {
        let count = items(MenuPage::Main, false, false, view(&SignIn::SignedOut)).len();
        assert_eq!(count, 7);
        assert_eq!(moved(0, -1, count), count - 1);
        assert_eq!(moved(count - 1, 1, count), 0);
    }

    #[test]
    fn громкость_шагами_по_10_и_по_кругу_с_enter() {
        assert_eq!(stepped_volume(100, -1, false), 90);
        assert_eq!(stepped_volume(100, 1, false), 100);
        assert_eq!(stepped_volume(0, -1, false), 0);
        assert_eq!(stepped_volume(100, 1, true), 0);
        let mut settings = Settings::default();
        for _ in 0..3 {
            change_setting(&mut settings, Setting::Music, -1, false);
        }
        assert_eq!(settings.music, 70);
        assert_eq!(setting_value(&settings, Setting::Music), "70%");
    }

    #[test]
    fn клавиши_кода_комнаты() {
        assert_eq!(code_sign(KeyCode::KeyK), Some('K'));
        assert_eq!(code_sign(KeyCode::Digit7), Some('7'));
        assert_eq!(code_sign(KeyCode::Space), None);
    }

    #[test]
    fn без_геймпада_строки_вибрации_нет() {
        let vibration = Item::Setting(Setting::Vibration);
        assert!(items(MenuPage::Settings, true, false, view(&SignIn::SignedOut)).contains(&vibration));
        assert!(!items(MenuPage::Settings, false, false, view(&SignIn::SignedOut)).contains(&vibration));
        assert_eq!(items(MenuPage::Settings, false, false, view(&SignIn::SignedOut)).last(), Some(&Item::Back));
    }

    #[test]
    fn возврат_выделяет_пункт_подэкрана() {
        let menu = back_to_main(MenuPage::Authors);
        assert_eq!(menu.page, MenuPage::Main);
        assert_eq!(main_items()[menu.selected], Item::OpenAuthors);
    }

    #[test]
    fn авторы_по_алфавиту_фамилий() {
        assert_eq!(AUTHORS, ["Nidzhat Guseynov", "Ivan Tsarev", "Sergei Zotov"]);
        let surnames: Vec<_> = AUTHORS.iter().map(|name| name.rsplit(' ').next().unwrap()).collect();
        assert!(surnames.is_sorted());
    }
}
