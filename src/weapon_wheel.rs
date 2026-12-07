//! Колесо оружия и карточка оружия.
//!
//! Карточка внизу по центру (правый нижний угол на телефоне — стик прицела):
//! строка текущего оружия (название цветом оружия, «LV 2», боезапас «47 / 150») и ряд плиток всех
//! шести видов с постоянными местами. Текущее — в рамке своего цвета, пустое и ещё не найденное —
//! серое, уровень выше первого — золотой номер в углу плитки. Последняя порция (не больше ящика)
//! красная. Касание плитки выбирает оружие.
//!
//! Колесо открывается удержанием Q или L1 (короткое нажатие L1 — предыдущее оружие). Сектор
//! выбирают мышь (от центра экрана) или правый стик; отпустил клавишу или щёлкнул левой кнопкой —
//! выбрано. Правая кнопка закрывает без выбора. Пока колесо открыто, оружие не стреляет, а в
//! одиночной игре время идёт втрое медленнее (в команде время не трогается). Цифры 1–6 и колесо
//! мыши работают как прежде (`arsenal`).
//!
//! Значки — `assets/ui/weapons/*.png`, белые силуэты (делает `scripts/weapon_icons.sh`), цвет даёт
//! игра.

use std::f32::consts::{FRAC_PI_2, TAU};

use bevy::prelude::*;
use bevy::window::PrimaryWindow;

use crate::arsenal::{Inventory, WeaponDenied, spec};
use crate::frame::GameSet;
use crate::player::{InputWrite, LocalPlayer, PlayerCount, PlayerInput};
use crate::run::GameState;
use crate::upgrades::{WeaponLevels, WeaponUpgraded};
use crate::weapons::CurrentWeapon;

/// Дольше этого L1 держится — открывается колесо, короче — шаг к предыдущему оружию, с.
const L1_HOLD: f32 = 0.2;
/// Скорость времени при открытом колесе в одиночной игре.
const WHEEL_TIME: f32 = 0.3;
/// За сколько колесо замедляет и отпускает время, с реального времени.
const BLEND_SECONDS: f32 = 0.12;
/// Ближе к центру экрана курсор сектор не выбирает, точки интерфейса.
const MOUSE_DEADZONE: f32 = 40.0;
/// Наклон стика, с которого он выбирает сектор.
const STICK_PICK: f32 = 0.5;

/// Поперечник диска колеса, точки интерфейса.
const DISC: f32 = 440.0;
/// Расстояние от центра диска до центра сектора.
const RING: f32 = 155.0;
/// Сторона сектора.
const SLOT: f32 = 116.0;
/// Ширина плитки оружия в карточке и промежуток между плитками, точки интерфейса.
const TILE: f32 = 46.0;
const TILE_GAP: f32 = 4.0;

/// Сколько вспыхивает карточка при новом оружии и улучшении, с.
const FLASH_SECONDS: f32 = 1.2;
/// Сколько мигает сектор или карточка пустого оружия, с.
const DENIED_SECONDS: f32 = 0.4;

/// Цвет шеврона уровня и пустого шеврона.
const GOLD: Color = Color::srgb(1.0, 0.78, 0.2);
const LOW: Color = Color::srgb(1.0, 0.3, 0.22);
const HUD: Color = Color::srgba(0.0, 0.0, 0.0, 0.62);

/// Подключает колесо оружия и карточку.
pub struct WeaponWheelPlugin;

impl Plugin for WeaponWheelPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Wheel>()
            .add_systems(Startup, spawn_ui)
            .add_systems(
                Update,
                (
                    // После записи ввода: колесо гасит спуск и подставляет выбор.
                    wheel_input.after(crate::player::write_local_input).in_set(InputWrite),
                    (close_outside_play, wheel_time, update_card, update_wheel).chain().in_set(GameSet::Presentation),
                ),
            );
    }
}

/// Состояние колеса своего лунохода.
#[derive(Resource, Default, Debug)]
pub struct Wheel {
    /// Колесо на экране.
    pub open: bool,
    /// Открыто касанием карточки: закрывается касанием, а не отпусканием клавиши.
    by_touch: bool,
    /// Сектор под курсором или стиком.
    hover: Option<CurrentWeapon>,
    /// Сколько держится L1, с; `None` — не нажат.
    l1: Option<f32>,
    /// Доля замедления времени: 0 — обычное, 1 — замедленное.
    blend: f32,
    /// Вспышка карточки и мигание пустого.
    flash: f32,
    denied: f32,
    denied_weapon: Option<CurrentWeapon>,
}

impl Wheel {
    /// Колесо сейчас держит скорость времени (`impact` её не трогает).
    pub fn owns_time(&self) -> bool {
        self.blend > 0.0
    }

    /// Открывает колесо с сектором `hover` под курсором: для отладочной сцены `wheel`.
    pub fn show(&mut self, hover: CurrentWeapon) {
        self.open = true;
        self.hover = Some(hover);
    }

    fn close(&mut self) {
        self.open = false;
        self.by_touch = false;
        self.hover = None;
    }
}

/// Сектор колеса по направлению на экране (ось y — вниз): сектор 0 сверху, дальше по часовой.
pub fn slot_at(dir: Vec2) -> usize {
    let count = CurrentWeapon::ALL.len() as f32;
    let angle = dir.y.atan2(dir.x) + FRAC_PI_2;
    ((angle / TAU * count).round() as i32).rem_euclid(count as i32) as usize
}

/// Центр сектора `index` относительно центра колеса, точки интерфейса.
fn slot_offset(index: usize) -> Vec2 {
    let angle = index as f32 * TAU / CurrentWeapon::ALL.len() as f32 - FRAC_PI_2;
    Vec2::from_angle(angle) * RING
}

/// Файл значка оружия.
fn icon_path(weapon: CurrentWeapon) -> &'static str {
    match weapon {
        CurrentWeapon::MachineGun => "ui/weapons/mg.png",
        CurrentWeapon::Mortar => "ui/weapons/mortar.png",
        CurrentWeapon::Rockets => "ui/weapons/rockets.png",
        CurrentWeapon::HomingRockets => "ui/weapons/homing.png",
        CurrentWeapon::Laser => "ui/weapons/laser.png",
        CurrentWeapon::Airstrike => "ui/weapons/airstrike.png",
    }
}

/// Последняя порция: зарядов не больше, чем даёт ящик.
fn low(weapon: CurrentWeapon, ammo: u16) -> bool {
    weapon != CurrentWeapon::MachineGun && ammo <= spec(weapon).per_crate.max(1)
}

/// Боезапас текстом: «∞», число или «EMPTY».
fn ammo_label(weapon: CurrentWeapon, inventory: &Inventory) -> String {
    match inventory.ammo(weapon) {
        _ if weapon == CurrentWeapon::MachineGun => "∞".into(),
        Some(0) => "EMPTY".into(),
        Some(a) => a.to_string(),
        None => String::new(),
    }
}

/// Ввод колеса своего лунохода: открытие, выбор сектора, подтверждение.
#[allow(clippy::too_many_arguments)]
fn wheel_input(
    real: Res<Time<Real>>,
    state: Res<State<GameState>>,
    keys: Res<ButtonInput<KeyCode>>,
    mouse: Res<ButtonInput<MouseButton>>,
    device: Res<crate::gamepad::InputDevice>,
    pad: Res<crate::gamepad::PadInput>,
    gamepads: Query<&Gamepad>,
    window: Query<&Window, With<PrimaryWindow>>,
    mut wheel: ResMut<Wheel>,
    mut local: Query<(&mut PlayerInput, &Inventory, &crate::airstrike::Targeting), With<LocalPlayer>>,
) {
    let Ok((mut input, inventory, targeting)) = local.single_mut() else {
        return;
    };
    if *state.get() != GameState::Playing || targeting.open {
        wheel.close();
        wheel.l1 = None;
        return;
    }
    let touch = *device == crate::gamepad::InputDevice::Touch;
    let l1 = pad
        .pad
        .and_then(|entity| gamepads.get(entity).ok())
        .is_some_and(|gamepad| gamepad.pressed(GamepadButton::LeftTrigger));
    let mut commit = false;

    // Q: удержание; на касаниях карточка нажимает Q — тогда это переключатель.
    if keys.just_pressed(KeyCode::KeyQ) {
        if touch {
            if wheel.open {
                wheel.close();
            } else {
                wheel.open = true;
                wheel.by_touch = true;
            }
        } else {
            wheel.open = true;
        }
    }
    if keys.just_released(KeyCode::KeyQ) && wheel.open && !wheel.by_touch {
        commit = true;
    }
    // L1: короткое — предыдущее оружие, долгое — колесо до отпускания.
    match (l1, wheel.l1) {
        (true, held) => {
            let held = held.unwrap_or(0.0) + real.delta_secs();
            if held >= L1_HOLD && !wheel.open {
                wheel.open = true;
            }
            wheel.l1 = Some(held);
        }
        (false, Some(held)) => {
            wheel.l1 = None;
            if held < L1_HOLD {
                input.weapon_step -= 1;
            } else if wheel.open {
                commit = true;
            }
        }
        (false, None) => {}
    }
    if !wheel.open {
        return;
    }

    // Сектор под курсором или стиком; касание выбирает сектор сам (клавиша оружия).
    let dir = if device.gamepad() {
        let stick = pad.aim;
        (stick.length() >= STICK_PICK).then(|| Vec2::new(stick.x, -stick.y))
    } else if !touch {
        window
            .single()
            .ok()
            .and_then(|w| w.cursor_position().map(|c| c - w.size() * 0.5))
            .filter(|d| d.length() >= MOUSE_DEADZONE)
    } else {
        None
    };
    if let Some(dir) = dir {
        wheel.hover = Some(CurrentWeapon::ALL[slot_at(dir)]);
    }
    if mouse.just_pressed(MouseButton::Left) && !touch {
        commit = true;
    }
    // Пока колесо открыто, оружие молчит.
    input.hold_fire();
    if mouse.just_pressed(MouseButton::Right) {
        wheel.close();
        return;
    }
    // Цифра или касание сектора уже выбрали оружие: колесо закрывается.
    if input.select.is_some() {
        wheel.close();
        return;
    }
    if commit {
        if let Some(hover) = wheel.hover
            && inventory.owns(hover)
        {
            input.select = Some(hover);
        }
        wheel.close();
    }
}

/// Вне забега колесо закрыто. `wheel_input` на паузе и на экране конца забега не идёт: отпускание Q там
/// прошло бы мимо, и колесо осталось бы открытым — время замедлено, спуск погашен.
fn close_outside_play(state: Res<State<GameState>>, mut wheel: ResMut<Wheel>) {
    if *state.get() != GameState::Playing && (wheel.open || wheel.l1.is_some()) {
        wheel.close();
        wheel.l1 = None;
    }
}

/// В одиночной игре колесо замедляет время. В команде время общее, его не трогаем. Открытое
/// наведение авиаудара важнее гаснущего колеса: пока оно открыто, скорость времени ведёт оно.
fn wheel_time(
    real: Res<Time<Real>>,
    count: Res<PlayerCount>,
    state: Res<State<GameState>>,
    mut wheel: ResMut<Wheel>,
    mut time: ResMut<Time<Virtual>>,
    targeting: Query<&crate::airstrike::Targeting, With<LocalPlayer>>,
) {
    if count.team() || *state.get() == GameState::Paused {
        return;
    }
    let before = wheel.blend;
    let step = real.delta_secs() / BLEND_SECONDS;
    wheel.blend = if wheel.open { (before + step).min(1.0) } else { (before - step).max(0.0) };
    if targeting.iter().any(|t| t.open) {
        return;
    }
    if wheel.blend > 0.0 {
        let k = wheel.blend * wheel.blend * (3.0 - 2.0 * wheel.blend);
        time.set_relative_speed(1.0 + (WHEEL_TIME - 1.0) * k);
    } else if before > 0.0 {
        time.set_relative_speed(1.0);
    }
}

/// Значки оружия.
#[derive(Resource)]
struct Icons([Handle<Image>; 6]);

impl Icons {
    fn get(&self, weapon: CurrentWeapon) -> Handle<Image> {
        let index = CurrentWeapon::ALL.iter().position(|w| *w == weapon).unwrap_or(0);
        self.0[index].clone()
    }
}

/// Корень карточки.
#[derive(Component)]
struct CardRoot;
/// Карточка: подложка, вспыхивает при новом оружии и улучшении.
#[derive(Component)]
struct Card;
/// Название текущего оружия.
#[derive(Component)]
struct CardName;
/// Уровень текущего оружия: «LV 2».
#[derive(Component)]
struct CardLevel;
/// Боезапас текущего оружия: «47 / 150».
#[derive(Component)]
struct CardCount;
/// Плитка оружия в ряду карточки.
#[derive(Component)]
struct Tile(CurrentWeapon);
#[derive(Component)]
struct TileIcon(CurrentWeapon);
#[derive(Component)]
struct TileAmmo(CurrentWeapon);
/// Значок уровня на плитке: «2», «3»; на первом уровне скрыт.
#[derive(Component)]
struct TileLevel(CurrentWeapon);

/// Корень колеса.
#[derive(Component)]
struct WheelRoot;
/// Сектор колеса.
#[derive(Component)]
struct Slot(CurrentWeapon);
#[derive(Component)]
struct SlotIcon(CurrentWeapon);
#[derive(Component)]
struct SlotAmmo(CurrentWeapon);
#[derive(Component)]
struct WheelName;
#[derive(Component)]
struct WheelLevel;

fn text(value: &str, size: f32, color: Color) -> impl Bundle {
    (
        Text::new(value),
        TextFont {
            font_size: FontSize::Px(size),
            ..default()
        },
        TextColor(color),
    )
}

fn spawn_ui(mut commands: Commands, assets: Res<AssetServer>) {
    let icons = Icons(CurrentWeapon::ALL.map(|w| assets.load(icon_path(w))));

    // Карточка: строка текущего оружия и ряд плиток всего оружия.
    commands
        .spawn((
            CardRoot,
            crate::hud::SafeAnchor { bottom: Some(14.0), ..default() },
            Node {
                position_type: PositionType::Absolute,
                bottom: Val::Px(14.0),
                left: Val::Px(0.0),
                right: Val::Px(0.0),
                justify_content: JustifyContent::Center,
                ..default()
            },
            Visibility::Hidden,
        ))
        .with_children(|root| {
            root.spawn((
                Card,
                Node {
                    flex_direction: FlexDirection::Column,
                    row_gap: Val::Px(6.0),
                    padding: UiRect::all(Val::Px(8.0)),
                    ..default()
                },
                BackgroundColor(HUD),
            ))
            .with_children(|card| {
                card.spawn(Node {
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::Baseline,
                    column_gap: Val::Px(8.0),
                    padding: UiRect::horizontal(Val::Px(2.0)),
                    ..default()
                })
                .with_children(|row| {
                    row.spawn((CardName, text("", 15.0, Color::WHITE)));
                    row.spawn((CardLevel, text("", 13.0, GOLD)));
                    row.spawn(Node {
                        flex_grow: 1.0,
                        ..default()
                    });
                    row.spawn((CardCount, text("", 15.0, Color::WHITE)));
                });
                card.spawn(Node {
                    flex_direction: FlexDirection::Row,
                    column_gap: Val::Px(TILE_GAP),
                    ..default()
                })
                .with_children(|row| {
                    for (index, weapon) in CurrentWeapon::ALL.into_iter().enumerate() {
                        row.spawn((
                            Tile(weapon),
                            // Касание плитки — как клавиша оружия.
                            crate::touch::TapAction::Key(spec(weapon).key),
                            Node {
                                width: Val::Px(TILE),
                                height: Val::Px(TILE + 12.0),
                                flex_direction: FlexDirection::Column,
                                align_items: AlignItems::Center,
                                justify_content: JustifyContent::Center,
                                row_gap: Val::Px(1.0),
                                border: UiRect::all(Val::Px(2.0)),
                                ..default()
                            },
                            BackgroundColor(Color::srgba(1.0, 1.0, 1.0, 0.04)),
                            BorderColor::all(Color::NONE),
                        ))
                        .with_children(|tile| {
                            tile.spawn((
                                text(&(index + 1).to_string(), 10.0, Color::srgb(0.6, 0.6, 0.6)),
                                Node {
                                    position_type: PositionType::Absolute,
                                    left: Val::Px(3.0),
                                    top: Val::Px(1.0),
                                    ..default()
                                },
                            ));
                            tile.spawn((
                                TileLevel(weapon),
                                text("", 10.0, Color::BLACK),
                                Node {
                                    position_type: PositionType::Absolute,
                                    right: Val::Px(1.0),
                                    top: Val::Px(1.0),
                                    padding: UiRect::horizontal(Val::Px(3.0)),
                                    ..default()
                                },
                                BackgroundColor(GOLD),
                                Visibility::Hidden,
                            ));
                            tile.spawn((
                                TileIcon(weapon),
                                ImageNode::new(icons.get(weapon)),
                                Node {
                                    width: Val::Px(28.0),
                                    height: Val::Px(28.0),
                                    margin: UiRect::top(Val::Px(6.0)),
                                    ..default()
                                },
                            ));
                            tile.spawn((TileAmmo(weapon), text("", 11.0, Color::WHITE)));
                        });
                    }
                });
            });
        });

    // Колесо по центру экрана.
    commands
        .spawn((
            WheelRoot,
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(0.0),
                right: Val::Px(0.0),
                top: Val::Px(0.0),
                bottom: Val::Px(0.0),
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                ..default()
            },
            Visibility::Hidden,
            GlobalZIndex(5),
        ))
        .with_children(|root| {
            root.spawn((
                Node {
                    width: Val::Px(DISC),
                    height: Val::Px(DISC),
                    border_radius: BorderRadius::MAX,
                    justify_content: JustifyContent::Center,
                    align_items: AlignItems::Center,
                    flex_direction: FlexDirection::Column,
                    ..default()
                },
                BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.66)),
            ))
            .with_children(|disc| {
                disc.spawn((WheelName, text("", 18.0, Color::WHITE)));
                disc.spawn((WheelLevel, text("", 16.0, GOLD)));
                for (index, weapon) in CurrentWeapon::ALL.into_iter().enumerate() {
                    let at = Vec2::splat(DISC * 0.5) + slot_offset(index) - Vec2::splat(SLOT * 0.5);
                    disc.spawn((
                        Slot(weapon),
                        crate::touch::TapAction::Key(spec(weapon).key),
                        Node {
                            position_type: PositionType::Absolute,
                            left: Val::Px(at.x),
                            top: Val::Px(at.y),
                            width: Val::Px(SLOT),
                            height: Val::Px(SLOT),
                            border_radius: BorderRadius::MAX,
                            border: UiRect::all(Val::Px(3.0)),
                            flex_direction: FlexDirection::Column,
                            align_items: AlignItems::Center,
                            justify_content: JustifyContent::Center,
                            row_gap: Val::Px(2.0),
                            ..default()
                        },
                        BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.35)),
                        BorderColor::all(Color::NONE),
                    ))
                    .with_children(|slot| {
                        slot.spawn((
                            SlotIcon(weapon),
                            ImageNode {
                                color: spec(weapon).color,
                                ..ImageNode::new(icons.get(weapon))
                            },
                            Node {
                                width: Val::Px(48.0),
                                height: Val::Px(48.0),
                                ..default()
                            },
                        ));
                        slot.spawn(text(&format!("{} {}", index + 1, short_name(weapon)), 11.0, Color::WHITE));
                        slot.spawn((SlotAmmo(weapon), text("", 12.0, Color::srgb(0.8, 0.8, 0.8))));
                    });
                }
            });
        });
    commands.insert_resource(icons);
}

/// Короткое имя для сектора: длинные названия в круг 116 точек не входят.
fn short_name(weapon: CurrentWeapon) -> &'static str {
    match weapon {
        CurrentWeapon::MachineGun => "GUN",
        CurrentWeapon::HomingRockets => "HOMING",
        other => other.name(),
    }
}

/// Карточка повторяет боезапас своего лунохода: текущее оружие — в рамке своего цвета, пустое и
/// ещё не найденное — серое, уровень выше первого — золотой номер на плитке и «LV 2» в строке.
/// Карточка вспыхивает при новом оружии и улучшении, плитка пустого оружия мигает при попытке выбрать.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn update_card(
    time: Res<Time<Real>>,
    state: Res<State<GameState>>,
    device: Res<crate::gamepad::InputDevice>,
    mut wheel: ResMut<Wheel>,
    local: Query<(Entity, &Inventory, &WeaponLevels, &CurrentWeapon), With<LocalPlayer>>,
    mut denied: MessageReader<WeaponDenied>,
    mut upgraded: MessageReader<WeaponUpgraded>,
    mut last: Local<usize>,
    mut written: Local<Option<(CurrentWeapon, [(u8, Option<u16>, bool); 6])>>,
    mut root: Query<&mut Visibility, (With<CardRoot>, Without<TileLevel>)>,
    mut card: Query<&mut BackgroundColor, (With<Card>, Without<Tile>, Without<TileLevel>)>,
    ui_scale: Res<UiScale>,
    mut tiles: Query<(&Tile, &mut Node, &mut BorderColor, &mut BackgroundColor), (Without<Card>, Without<TileLevel>)>,
    mut icons: Query<(&TileIcon, &mut ImageNode)>,
    mut texts: ParamSet<(
        Query<(&mut Text, &mut TextColor), With<CardName>>,
        Query<&mut Text, With<CardLevel>>,
        Query<(&mut Text, &mut TextColor), With<CardCount>>,
        Query<(&TileAmmo, &mut Text, &mut TextColor)>,
        Query<(&TileLevel, &mut Text, &mut Visibility), Without<CardRoot>>,
    )>,
) {
    // На экране конца забега низ занят экранной клавиатурой: карточка просвечивала бы сквозь клавиши.
    let touch_keyboard = *state.get() == GameState::GameOver && *device == crate::gamepad::InputDevice::Touch;
    let shown = !(state.get().in_menu() || touch_keyboard);
    for mut visibility in &mut root {
        visibility.set_if_neq(if shown { Visibility::Inherited } else { Visibility::Hidden });
    }
    let Ok((me, inventory, levels, weapon)) = local.single() else {
        return;
    };
    let weapon = *weapon;
    let dt = time.delta_secs();
    for d in denied.read().filter(|d| d.rover == me) {
        wheel.denied = DENIED_SECONDS;
        wheel.denied_weapon = Some(d.weapon);
    }
    let up = upgraded
        .read()
        .any(|u| matches!(u, WeaponUpgraded::Level { rover, .. } if *rover == me));
    // Новое оружие в наборе — тоже вспышка.
    let owned = CurrentWeapon::ALL.iter().filter(|w| inventory.owns(**w)).count();
    if up || owned > *last && *last > 0 {
        wheel.flash = FLASH_SECONDS;
    }
    *last = owned;
    wheel.flash = (wheel.flash - dt).max(0.0);
    wheel.denied = (wheel.denied - dt).max(0.0);
    let flash = wheel.flash > 0.0 && (wheel.flash * 6.0).fract() > 0.5;
    let blink = |w: CurrentWeapon| {
        wheel.denied > 0.0 && wheel.denied_weapon == Some(w) && (wheel.denied * 20.0).sin() > 0.0
    };

    for mut background in &mut card {
        let fill = if flash { Color::srgba(0.3, 0.25, 0.05, 0.75) } else { HUD };
        background.set_if_neq(BackgroundColor(fill));
    }
    let s = spec(weapon);
    for (mut text, mut color) in &mut texts.p0() {
        if text.0 != weapon.name() {
            text.0 = weapon.name().to_string();
        }
        color.set_if_neq(TextColor(s.color));
    }
    // Надписи уровня и боезапаса — только когда изменились оружие, уровни или боезапас: строки не
    // собираются заново каждый кадр.
    let key = (weapon, CurrentWeapon::ALL.map(|w| (levels.level(w), inventory.ammo(w), inventory.owns(w))));
    let texts_stale = *written != Some(key);
    *written = Some(key);
    if texts_stale {
        let level = levels.level(weapon);
        let level_label = format!("LV {level}");
        for mut text in &mut texts.p1() {
            if text.0 != level_label {
                text.0.clone_from(&level_label);
            }
        }
        let ammo = inventory.ammo(weapon).unwrap_or(0);
        let count = if weapon == CurrentWeapon::MachineGun { "∞".to_string() } else { format!("{ammo} / {}", s.limit) };
        for (mut text, mut color) in &mut texts.p2() {
            if text.0 != count {
                text.0.clone_from(&count);
            }
            color.set_if_neq(TextColor(if low(weapon, ammo) { LOW } else { Color::WHITE }));
        }
    }

    // Под палец плитка не меньше 48 dp.
    let side = if *device == crate::gamepad::InputDevice::Touch {
        TILE.max(crate::touch::dp_to_ui(48.0, &ui_scale))
    } else {
        TILE
    };
    for (tile, mut node, mut border, mut background) in &mut tiles {
        if node.width != Val::Px(side) {
            node.width = Val::Px(side);
            node.height = Val::Px(side + 12.0);
        }
        let current = tile.0 == weapon;
        let frame = if blink(tile.0) {
            LOW
        } else if current {
            spec(tile.0).color
        } else {
            Color::NONE
        };
        let frame = BorderColor::all(frame);
        if *border != frame {
            *border = frame;
        }
        let fill = if current { Color::srgba(1.0, 1.0, 1.0, 0.14) } else { Color::srgba(1.0, 1.0, 1.0, 0.04) };
        background.set_if_neq(BackgroundColor(fill));
    }
    for (icon, mut image) in &mut icons {
        // Можно выбрать — цвет оружия; пустое и не найденное — серое.
        let color = if inventory.usable(icon.0) {
            spec(icon.0).color
        } else if inventory.owns(icon.0) {
            Color::srgba(0.6, 0.6, 0.6, 0.45)
        } else {
            Color::srgba(0.6, 0.6, 0.6, 0.18)
        };
        if image.color != color {
            image.color = color;
        }
    }
    if !texts_stale {
        return;
    }
    for (badge, mut text, mut visibility) in &mut texts.p4() {
        let level = levels.level(badge.0);
        let label = level.to_string();
        if text.0 != label {
            text.0 = label;
        }
        visibility.set_if_neq(if level > 1 { Visibility::Inherited } else { Visibility::Hidden });
    }
    for (ammo, mut text, mut color) in &mut texts.p3() {
        let a = inventory.ammo(ammo.0).unwrap_or(0);
        let label = match inventory.ammo(ammo.0) {
            _ if ammo.0 == CurrentWeapon::MachineGun => "∞".to_string(),
            Some(a) => a.to_string(),
            None => "—".to_string(),
        };
        if text.0 != label {
            text.0 = label;
        }
        let wanted = if !inventory.owns(ammo.0) {
            Color::srgba(1.0, 1.0, 1.0, 0.3)
        } else if low(ammo.0, a) {
            LOW
        } else {
            Color::WHITE
        };
        color.set_if_neq(TextColor(wanted));
    }
}

/// Колесо: сектор под курсором и текущее оружие обведены, пустое и отсутствующее приглушены.
#[allow(clippy::type_complexity)]
fn update_wheel(
    wheel: Res<Wheel>,
    local: Query<(&Inventory, &WeaponLevels, &CurrentWeapon), With<LocalPlayer>>,
    mut root: Query<&mut Visibility, With<WheelRoot>>,
    mut slots: Query<(&Slot, &mut BorderColor, &mut BackgroundColor)>,
    mut icons: Query<(&SlotIcon, &mut ImageNode)>,
    mut texts: ParamSet<(
        Query<(&SlotAmmo, &mut Text, &mut TextColor)>,
        Query<&mut Text, With<WheelName>>,
        Query<&mut Text, With<WheelLevel>>,
    )>,
) {
    for mut visibility in &mut root {
        visibility.set_if_neq(if wheel.open { Visibility::Inherited } else { Visibility::Hidden });
    }
    if !wheel.open {
        return;
    }
    let Ok((inventory, levels, current)) = local.single() else {
        return;
    };
    let focus = wheel.hover.unwrap_or(*current);
    for (slot, mut border, mut background) in &mut slots {
        let color = if Some(slot.0) == wheel.hover {
            spec(slot.0).color
        } else if slot.0 == *current {
            Color::srgba(1.0, 1.0, 1.0, 0.45)
        } else {
            Color::NONE
        };
        let frame = BorderColor::all(color);
        if *border != frame {
            *border = frame;
        }
        let fill = if Some(slot.0) == wheel.hover { Color::srgba(0.0, 0.0, 0.0, 0.6) } else { Color::srgba(0.0, 0.0, 0.0, 0.35) };
        background.set_if_neq(BackgroundColor(fill));
    }
    for (icon, mut image) in &mut icons {
        let alpha = if inventory.usable(icon.0) { 1.0 } else { 0.25 };
        let color = spec(icon.0).color.with_alpha(alpha);
        if image.color != color {
            image.color = color;
        }
    }
    for (ammo, mut text, mut color) in &mut texts.p0() {
        let label = match (inventory.owns(ammo.0), levels.level(ammo.0)) {
            (false, _) => "—".to_string(),
            (true, 1) => ammo_label(ammo.0, inventory),
            (true, level) => format!("{}  LV {level}", ammo_label(ammo.0, inventory)),
        };
        if text.0 != label {
            text.0 = label;
        }
        let a = inventory.ammo(ammo.0).unwrap_or(0);
        let wanted = if inventory.owns(ammo.0) && low(ammo.0, a) { LOW } else { Color::srgb(0.8, 0.8, 0.8) };
        color.set_if_neq(TextColor(wanted));
    }
    for mut text in &mut texts.p1() {
        if text.0 != focus.name() {
            text.0 = focus.name().to_string();
        }
    }
    let level = if inventory.owns(focus) { format!("LV {}", levels.level(focus)) } else { String::new() };
    for mut text in &mut texts.p2() {
        if text.0 != level {
            text.0.clone_from(&level);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn сектор_по_направлению_сверху_по_часовой() {
        // Ось y экрана — вниз: «вверх» — отрицательный y.
        assert_eq!(slot_at(Vec2::new(0.0, -1.0)), 0);
        assert_eq!(slot_at(Vec2::new(0.87, -0.5)), 1);
        assert_eq!(slot_at(Vec2::new(0.87, 0.5)), 2);
        assert_eq!(slot_at(Vec2::new(0.0, 1.0)), 3);
        assert_eq!(slot_at(Vec2::new(-0.87, 0.5)), 4);
        assert_eq!(slot_at(Vec2::new(-0.87, -0.5)), 5);
        // Центры секторов лежат там, куда указывает направление.
        for index in 0..6 {
            assert_eq!(slot_at(slot_offset(index)), index);
        }
    }

    #[test]
    fn последняя_порция_красная() {
        assert!(low(CurrentWeapon::Rockets, 10));
        assert!(!low(CurrentWeapon::Rockets, 11));
        assert!(low(CurrentWeapon::Airstrike, 1));
        assert!(!low(CurrentWeapon::MachineGun, 0));
    }
}
