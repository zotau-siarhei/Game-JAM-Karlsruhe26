//! Игроки: номер игрока на луноходе, свой луноход устройства и ввод лунохода.
//!
//! У каждого лунохода есть [`Player`] (0–3) и [`PlayerInput`]. Ровно у одного лунохода
//! устройства есть [`LocalPlayer`]: за ним идут камера, `Focus`, интерфейс, громкость звука,
//! вибрация и прицел. Езда, оружие, ремонт и авиаудар читают только [`PlayerInput`]: его пишут
//! клавиатура, мышь, геймпад и касания для [`LocalPlayer`] ([`write_local_input`]), бот
//! (`coop::drive_bots`), а позже сеть.
//!
//! Системы, которые пишут ввод, стоят в наборе [`InputWrite`] в начале `GameSet::Input`;
//! читатели — `.after(InputWrite)`.

use bevy::input::mouse::AccumulatedMouseScroll;
use bevy::prelude::*;

use crate::frame::GameSet;
use crate::weapons::CurrentWeapon;

/// Наибольшее число игроков в забеге.
pub const MAX_PLAYERS: u8 = 4;

/// Номер игрока лунохода: 0–3. По нему цвет лунохода и место на старте.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Player(pub u8);

/// Луноход, которым управляет это устройство.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct LocalPlayer;

/// Сколько луноходов в забеге. Один — одиночная игра: всё как раньше.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayerCount(pub u8);

impl Default for PlayerCount {
    fn default() -> Self {
        Self(1)
    }
}

impl PlayerCount {
    /// По параметрам запуска: `--players=N`, N от 1 до [`MAX_PLAYERS`].
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Self {
        let count = args
            .into_iter()
            .find_map(|a| a.strip_prefix("--players=").and_then(|n| n.parse::<u8>().ok()))
            .unwrap_or(1);
        Self(count.clamp(1, MAX_PLAYERS))
    }

    /// Команда: больше одного игрока.
    pub fn team(&self) -> bool {
        self.0 > 1
    }
}

/// Цвет игрока: метки на мини-карте, полосы здоровья, стрелки, подкраска лунохода.
/// Первый — бирюзовый, как прежний луноход; остальные — красный, зелёный, жёлтый.
pub fn player_color(player: Player) -> Color {
    match player.0 {
        0 => Color::srgb(0.2, 0.85, 0.85),
        1 => Color::srgb(0.95, 0.25, 0.2),
        2 => Color::srgb(0.35, 0.9, 0.3),
        _ => Color::srgb(1.0, 0.85, 0.2),
    }
}

/// Ввод лунохода за кадр: что игрок (бот, сеть) хочет от своего лунохода.
///
/// Одиночный выстрел — растущий номер [`shot_seq`](Self::shot_seq): оружие стреляет, когда номер
/// изменился с прошлого кадра ([`shot`](Self::shot)), поэтому клик не теряется, даже если в сети
/// пакет с ним пришёл позже. Зажатый спуск (пулемёт, очередь мортиры и ракет) — флаг `firing`.
/// Писатель меняет поля, а не всю структуру: номер последнего учтённого выстрела хранится здесь же.
#[derive(Component, Debug, Clone, Default)]
pub struct PlayerInput {
    /// Газ с клавиатуры: от −1 (назад) до 1 (вперёд).
    pub throttle: f32,
    /// Поворот с клавиатуры: 1 — против часовой стрелки (влево), −1 — вправо.
    pub turn: f32,
    /// Куда ехать стиком на плоскости мира (x, z), длина — наклон до 1.
    pub drive: Vec2,
    /// Точка прицела на рельефе.
    pub aim: Vec3,
    /// Спуск зажат.
    pub firing: bool,
    /// Номер последнего нажатия спуска: растёт на один за нажатие.
    pub shot_seq: u16,
    /// Номер, учтённый в прошлом кадре.
    shot_seen: u16,
    /// Ремонт зажат.
    pub repair: bool,
    /// Оружие, выбранное клавишей в этом кадре.
    pub select: Option<CurrentWeapon>,
    /// Шаг по оружию бамперами в этом кадре: −1, 0 или 1.
    pub weapon_step: i32,
    /// Прокрутка колеса в этом кадре: больше нуля — вверх.
    pub scroll: f32,
    /// Отмена наведения авиаудара в этом кадре.
    pub cancel: bool,
}

impl PlayerInput {
    /// В этом кадре пришло новое нажатие спуска.
    pub fn shot(&self) -> bool {
        self.shot_seq != self.shot_seen
    }

    /// Спуск зажат или нажат в этом кадре.
    pub fn trigger(&self) -> bool {
        self.firing || self.shot()
    }

    /// Нажатие спуска: номер растёт.
    pub fn press(&mut self) {
        self.shot_seq = self.shot_seq.wrapping_add(1);
    }

    /// Нажатие этого кадра учтено: следующий кадр его уже не видит.
    fn latch(&mut self) {
        self.shot_seen = self.shot_seq;
    }

    /// Гасит спуск этого кадра: ни очередь, ни новое нажатие не стреляют.
    pub fn hold_fire(&mut self) {
        self.firing = false;
        self.latch();
    }

    /// Всё отпущено, кроме точки прицела и номера выстрела.
    pub fn release(&mut self) {
        let aim = self.aim;
        let (seq, seen) = (self.shot_seq, self.shot_seen);
        *self = Self { aim, shot_seq: seq, shot_seen: seen, ..default() };
        self.latch();
    }
}

/// Системы, которые пишут [`PlayerInput`]: в начале `GameSet::Input`.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InputWrite;

/// Плагин ввода игроков.
pub struct PlayerPlugin;

impl Plugin for PlayerPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<PlayerCount>()
            .configure_sets(Update, InputWrite.in_set(GameSet::Input))
            .add_systems(Update, (latch_shots, write_local_input).chain().in_set(InputWrite));
    }
}

/// Нажатия прошлого кадра учтены у всех луноходов: до того, как ввод запишут заново.
pub fn latch_shots(mut inputs: Query<&mut PlayerInput>) {
    for mut input in &mut inputs {
        if input.shot() {
            input.latch();
        }
    }
}

/// Ось управления по двум клавишам с запасными стрелками: от −1 до 1.
fn axis(keys: &ButtonInput<KeyCode>, plus: [KeyCode; 2], minus: [KeyCode; 2]) -> f32 {
    let plus = keys.any_pressed(plus) as i32 as f32;
    let minus = keys.any_pressed(minus) as i32 as f32;
    plus - minus
}

/// Клавиатура, мышь, геймпад и касания пишут ввод своего лунохода. Геймпад и касания нажимают
/// виртуальные клавиши и кнопки мыши (`gamepad.rs`, `touch.rs`), аналоговое — в `PadInput`.
pub fn write_local_input(
    keys: Res<ButtonInput<KeyCode>>,
    mouse: Res<ButtonInput<MouseButton>>,
    pad: Res<crate::gamepad::PadInput>,
    scroll: Res<AccumulatedMouseScroll>,
    mut rover: Query<(&mut PlayerInput, &crate::aim::AimPoint), With<LocalPlayer>>,
    state: Option<Res<State<crate::run::GameState>>>,
    hold: Option<Res<crate::netplay::NetHold>>,
) {
    let Ok((mut input, aim)) = rover.single_mut() else {
        return;
    };
    // Пауза в сетевой игре мир не останавливает: свой луноход стоит, пока открыто меню, и пока нет
    // связи с хостом (`netplay::NetHold`).
    if state.is_some_and(|state| *state.get() != crate::run::GameState::Playing) || hold.is_some_and(|hold| hold.0) {
        input.release();
        return;
    }
    input.throttle = axis(&keys, [KeyCode::KeyW, KeyCode::ArrowUp], [KeyCode::KeyS, KeyCode::ArrowDown]);
    input.turn = axis(&keys, [KeyCode::KeyA, KeyCode::ArrowLeft], [KeyCode::KeyD, KeyCode::ArrowRight]);
    input.drive = pad.drive_world;
    input.aim = aim.position;
    input.firing = mouse.pressed(MouseButton::Left);
    if mouse.just_pressed(MouseButton::Left) {
        input.press();
    }
    input.repair = keys.pressed(KeyCode::Space);
    input.select = CurrentWeapon::ALL
        .iter()
        .copied()
        .find(|w| keys.just_pressed(crate::arsenal::spec(*w).key));
    input.weapon_step = pad.weapon_step;
    input.scroll = scroll.delta.y;
    input.cancel = mouse.just_pressed(MouseButton::Right) || keys.just_pressed(KeyCode::Escape);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn выстрел_по_росту_номера_повтор_не_стреляет() {
        let mut input = PlayerInput::default();
        assert!(!input.shot());
        input.press();
        assert!(input.shot() && input.trigger());
        // Следующий кадр: номер учтён, тот же номер снова не стреляет.
        input.latch();
        assert!(!input.shot() && !input.trigger());
        // Номер пришёл тот же (повтор в следующем пакете) — выстрела нет.
        let repeated = input.shot_seq;
        input.shot_seq = repeated;
        assert!(!input.shot());
        // Два нажатия за кадр — одно новое нажатие в этом кадре.
        input.press();
        input.press();
        assert!(input.shot());
        input.latch();
        assert!(!input.shot());
        // Номер переполняется по кругу и всё равно даёт выстрел.
        input.shot_seq = u16::MAX;
        input.latch();
        input.press();
        assert_eq!(input.shot_seq, 0);
        assert!(input.shot());
    }

    #[test]
    fn зажатый_спуск_стреляет_без_нового_номера() {
        let mut input = PlayerInput::default();
        input.firing = true;
        assert!(input.trigger() && !input.shot());
        input.hold_fire();
        assert!(!input.trigger());
    }

    #[test]
    fn число_игроков_из_параметров() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(PlayerCount::from_args(args(&["sg"])).0, 1);
        assert_eq!(PlayerCount::from_args(args(&["sg", "--players=3"])).0, 3);
        assert_eq!(PlayerCount::from_args(args(&["sg", "--players=9"])).0, MAX_PLAYERS);
        assert_eq!(PlayerCount::from_args(args(&["sg", "--players=0"])).0, 1);
    }
}
