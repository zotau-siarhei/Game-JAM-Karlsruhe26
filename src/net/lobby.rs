//! Лобби сетевой игры (`GameState::Lobby`) и начало сетевого забега.
//!
//! После загрузки с `--host` или `--join` игра открывает лобби, а не меню: планета летит под камерой,
//! на экране — игроки их цветами и именами, кто хост и выбранная хостом сложность. Хост держит
//! список ([`Lobby`]) и шлёт его клиентам по «Управлению», когда он меняется. Начать может только
//! хост, когда игроков от двух ([`can_start`]): `StartRun { seed, difficulty, players }` уходит всем, и
//! каждый начинает забег с сидом хоста ([`begin_run`]). Обрыв в лобби просто убирает строку.
//!
//! Без рук: `SPACE_GUARD_NET_START=секунд` — хост сам начинает забег через столько секунд после того,
//! как в лобби стало двое.

use bevy::prelude::*;

use super::direct::{NetControl, NetPoll, NetStatus, Session};
use super::link::NetLink;
use super::protocol::play::{Control, DeviceClass, Lobby, LobbyPlayer};
use crate::difficulty::{Difficulty, RunDifficulty};
use crate::fade::Appear;
use crate::frame::GameSet;
use crate::netplay::{NetDriven, NetRole};
use crate::player::{LocalPlayer, Player, PlayerCount, player_color};
use crate::rover::Rover;
use crate::run::{self, GameState, HINT_COLOR, RecordsTable, RunWorld, TITLE_COLOR};
use crate::settings::Settings;

/// Что показывает лобби: у хоста — свой список, у клиента — пришедший от хоста.
#[derive(Resource, Debug, Default, Clone, PartialEq)]
pub struct LobbyView {
    pub lobby: Lobby,
    /// Свой номер: хост — 0, клиент — из `Welcome`.
    pub me: Option<u8>,
}

/// Корень экрана лобби.
#[derive(Component)]
struct LobbyScreen;

/// Что сейчас нарисовано: экран перерисовывается, когда это меняется.
#[derive(Resource, Debug, Default, PartialEq)]
struct Drawn(Option<(LobbyView, NetStatus, NetRole)>);

/// Начать может только хост, вдвоём и больше и когда все загрузились.
pub fn can_start(role: NetRole, lobby: &Lobby) -> bool {
    role == NetRole::Host && lobby.players.len() >= 2 && lobby.players.iter().all(|p| p.ready)
}

/// Плагин лобби.
pub struct LobbyPlugin;

impl Plugin for LobbyPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<LobbyView>()
            .init_resource::<Drawn>()
            .add_systems(OnExit(GameState::Lobby), (run::hide_screen::<LobbyScreen>, |mut drawn: ResMut<Drawn>| drawn.0 = None))
            .add_systems(
                Update,
                (
                    // Список хоста и пакеты лобби — в любом состоянии: старт приходит и под занавесом.
                    (host_lobby, client_lobby, send_ready).after(NetPoll),
                    (lobby_input, draw_lobby).chain().after(host_lobby).run_if(in_state(GameState::Lobby)),
                )
                    .in_set(GameSet::Screens)
                    .after(run::fly_over_planet)
                    .run_if(resource_exists::<NetLink>),
            );
    }
}

/// Хост собирает список лобби из принятых игроков и шлёт его, когда он изменился.
fn host_lobby(
    role: Res<NetRole>,
    session: Res<Session>,
    link: Res<NetLink>,
    settings: Res<Settings>,
    records: Res<RecordsTable>,
    state: Res<State<GameState>>,
    mut view: ResMut<LobbyView>,
) {
    if *role != NetRole::Host || *state.get() != GameState::Lobby {
        return;
    }
    let mut players = vec![LobbyPlayer {
        ready: true,
        player: 0,
        name: records.table(settings.difficulty).last_name.clone(),
        device_class: super::device_class(&crate::profile::get().name),
    }];
    let mut remote: Vec<LobbyPlayer> = session
        .players
        .values()
        .map(|p| LobbyPlayer { player: p.player, name: p.name.clone(), device_class: p.device_class, ready: p.ready })
        .collect();
    remote.sort_by_key(|p| p.player);
    players.extend(remote);
    let lobby = Lobby { difficulty: settings.difficulty.index() as u8, players };
    if view.lobby != lobby || view.me != Some(0) {
        view.lobby = lobby.clone();
        view.me = Some(0);
        for peer in session.players.keys() {
            link.send(*peer, &Control::Lobby(lobby.clone()));
        }
    }
}

/// Клиент: загрузка кончилась и экран лобби открыт — хост узнаёт, что можно начинать.
fn send_ready(
    role: Res<NetRole>,
    session: Res<Session>,
    link: Res<NetLink>,
    state: Res<State<GameState>>,
    mut sent: Local<Option<super::link::PeerId>>,
) {
    if *role != NetRole::Client || *state.get() != GameState::Lobby || session.status != NetStatus::Joined {
        return;
    }
    let Some(host) = session.host else { return };
    if *sent != Some(host) {
        *sent = Some(host);
        link.send(host, &Control::Ready);
    }
}

/// Клиент: список лобби и начало забега от хоста.
#[allow(clippy::too_many_arguments)]
fn client_lobby(
    role: Res<NetRole>,
    session: Res<Session>,
    mut controls: MessageReader<NetControl>,
    mut view: ResMut<LobbyView>,
    mut start: StartParams,
    state: Res<State<GameState>>,
    mut pending: Local<Vec<Control>>,
) {
    if *role != NetRole::Client {
        controls.read().count();
        return;
    }
    view.me = session.me;
    // Пока своя загрузка не кончилась, старт от хоста ждёт: забег начнётся из лобби.
    pending.extend(controls.read().map(|message| message.control.clone()));
    if *state.get() == GameState::Loading || start.world.busy() {
        pending.retain(|control| matches!(control, Control::StartRun { .. } | Control::Lobby(_)));
        return;
    }
    for control in std::mem::take(&mut *pending) {
        match &control {
            Control::Lobby(lobby) => {
                if view.lobby != *lobby {
                    info!("Сеть: лобби — {} игрока, сложность {}", lobby.players.len(), lobby.difficulty);
                    view.lobby = lobby.clone();
                }
            }
            Control::StartRun { seed, difficulty, players } => {
                let Some(me) = session.me else { continue };
                info!("Сеть: хост начал забег, сид {seed}, игроков {}", players.len());
                begin_run(&mut start, *seed as u32, *difficulty, players, me);
            }
            _ => {}
        }
    }
}

/// Всё, что меняет начало сетевого забега.
#[derive(bevy::ecs::system::SystemParam)]
pub(crate) struct StartParams<'w, 's> {
    commands: Commands<'w, 's>,
    count: ResMut<'w, PlayerCount>,
    difficulty: ResMut<'w, RunDifficulty>,
    world: RunWorld<'w, 's>,
    rovers: Query<'w, 's, (Entity, &'static Player), With<Rover>>,
}

/// Начинает сетевой забег у этого устройства: луноходы по списку игроков (свой — `LocalPlayer`,
/// чужие — [`NetDriven`], ботов нет), число игроков, сложность и сид хоста.
pub(crate) fn begin_run(start: &mut StartParams, seed: u32, difficulty: u8, players: &[LobbyPlayer], me: u8) {
    let numbers: Vec<u8> = players.iter().map(|p| p.player).collect();
    let mut present = Vec::new();
    for (entity, player) in &start.rovers {
        if !numbers.contains(&player.0) {
            start.commands.entity(entity).despawn();
            continue;
        }
        present.push(player.0);
        arrange(&mut start.commands.entity(entity), player.0 == me);
    }
    for number in numbers.iter().filter(|n| !present.contains(n)) {
        let rover = crate::rover::spawn_player_rover(&mut start.commands, start.world.terrain(), Player(*number));
        let mut rover = start.commands.entity(rover);
        rover.insert(Visibility::Hidden);
        arrange(&mut rover, *number == me);
    }
    start.count.set_if_neq(PlayerCount(players.len() as u8));
    let difficulty = Difficulty::ALL.get(difficulty as usize).copied().unwrap_or_default();
    start.difficulty.set_if_neq(RunDifficulty(difficulty));
    start.world.start_run_seeded(seed);
}

/// Свой луноход — `LocalPlayer`, чужой ведёт сеть; ботов в сетевом забеге нет.
fn arrange(rover: &mut EntityCommands, mine: bool) {
    rover.remove::<crate::coop::Bot>();
    if mine {
        rover.insert(LocalPlayer).remove::<NetDriven>();
    } else {
        rover.insert(NetDriven).remove::<LocalPlayer>();
    }
}

/// Ввод лобби: хост меняет сложность стрелками и начинает забег, Esc выходит в меню без сети.
#[allow(clippy::too_many_arguments)]
fn lobby_input(
    keys: Res<ButtonInput<KeyCode>>,
    tap: Res<crate::touch::TouchTap>,
    role: Res<NetRole>,
    link: Res<NetLink>,
    time: Res<Time<Real>>,
    mut session: ResMut<Session>,
    mut settings: ResMut<Settings>,
    view: Res<LobbyView>,
    mut start: StartParams,
    mut together_since: Local<Option<f32>>,
) {
    if start.world.busy() {
        return;
    }
    if keys.just_pressed(KeyCode::Escape) {
        info!("Сеть: выход из лобби в меню");
        start.commands.remove_resource::<NetLink>();
        start.commands.insert_resource(NetRole::Offline);
        *session = Session::default();
        start.world.leave_lobby();
        return;
    }
    if *role != NetRole::Host {
        return;
    }
    let step = keys.any_just_pressed([KeyCode::ArrowRight, KeyCode::KeyD]) as i32
        - keys.any_just_pressed([KeyCode::ArrowLeft, KeyCode::KeyA]) as i32;
    if step != 0 {
        let index = (settings.difficulty.index() as i32 + step).clamp(0, Difficulty::ALL.len() as i32 - 1);
        settings.difficulty = Difficulty::ALL[index as usize];
    }
    let ready = can_start(*role, &view.lobby);
    let now = time.elapsed_secs();
    *together_since = if ready { Some(together_since.unwrap_or(now)) } else { None };
    let auto = auto_start().zip(*together_since).is_some_and(|(after, since)| now - since >= after);
    let pressed = keys.any_just_pressed([KeyCode::Enter, KeyCode::NumpadEnter]) || tap.0.is_some();
    if ready && (pressed || auto) {
        let seed = crate::terrain::RunSeed::from_clock().0;
        let lobby = &view.lobby;
        info!("Сеть: начало забега, сид {seed}, игроков {}", lobby.players.len());
        for peer in session.players.keys() {
            link.send(
                *peer,
                &Control::StartRun { seed: u64::from(seed), difficulty: lobby.difficulty, players: lobby.players.clone() },
            );
        }
        begin_run(&mut start, seed, lobby.difficulty, &lobby.players, 0);
    }
}

/// `SPACE_GUARD_NET_START`: через сколько секунд вдвоём хост начинает сам.
fn auto_start() -> Option<f32> {
    std::env::var("SPACE_GUARD_NET_START").ok().and_then(|text| text.trim().parse().ok())
}

/// Строка устройства игрока.
fn device_label(class: DeviceClass) -> &'static str {
    match class {
        DeviceClass::Computer => "КОМПЬЮТЕР",
        DeviceClass::PhoneHigh | DeviceClass::Phone | DeviceClass::PhoneLow => "ТЕЛЕФОН",
    }
}

/// Рисует экран лобби заново, когда меняется список, статус или роль.
fn draw_lobby(
    mut commands: Commands,
    view: Res<LobbyView>,
    session: Res<Session>,
    role: Res<NetRole>,
    mut drawn: ResMut<Drawn>,
    screens: Query<Entity, With<LobbyScreen>>,
) {
    let now = Some((view.clone(), session.status.clone(), *role));
    if drawn.0 == now {
        return;
    }
    let first = drawn.0.is_none();
    drawn.0 = now;
    for screen in &screens {
        commands.entity(screen).despawn();
    }
    let mut root = commands.spawn((LobbyScreen, run::screen_root(0.45)));
    if first {
        root.insert(Appear::over(run::MENU_APPEAR));
    }
    root.with_children(|screen| {
        let title = if *role == NetRole::Host { "СЕТЕВАЯ ИГРА: ВЫ ХОСТ" } else { "СЕТЕВАЯ ИГРА" };
        screen.spawn(run::screen_line(title, 48.0, TITLE_COLOR));
        screen.spawn(run::screen_line("", 8.0, Color::NONE));
        if let NetStatus::Failed(reason) = &session.status {
            screen.spawn(run::screen_line(reason.clone(), 30.0, Color::srgb(1.0, 0.4, 0.3)));
        } else if *role == NetRole::Client && session.status != NetStatus::Joined {
            screen.spawn(run::screen_line("ПОДКЛЮЧЕНИЕ К ХОСТУ…", 30.0, HINT_COLOR));
        } else {
            for player in &view.lobby.players {
                let mut label = format!("{:<5}  {}", player.name, device_label(player.device_class));
                if player.player == 0 {
                    label.push_str("  ХОСТ");
                }
                if view.me == Some(player.player) {
                    label.push_str("  (ВЫ)");
                }
                if !player.ready {
                    label.push_str("  ЗАГРУЗКА…");
                }
                screen
                    .spawn(Node { flex_direction: FlexDirection::Row, align_items: AlignItems::Center, column_gap: Val::Px(12.0), ..default() })
                    .with_children(|row| {
                        row.spawn((
                            Node { width: Val::Px(22.0), height: Val::Px(22.0), ..default() },
                            BackgroundColor(player_color(Player(player.player))),
                        ));
                        row.spawn(run::screen_line(label, 30.0, Color::WHITE));
                    });
            }
            screen.spawn(run::screen_line("", 8.0, Color::NONE));
            let difficulty = Difficulty::ALL.get(view.lobby.difficulty as usize).copied().unwrap_or_default();
            let line = if *role == NetRole::Host {
                format!("СЛОЖНОСТЬ  < {} >", difficulty.title())
            } else {
                format!("СЛОЖНОСТЬ  {}", difficulty.title())
            };
            screen.spawn(run::screen_line(line, 26.0, HINT_COLOR));
            screen.spawn(run::screen_line("", 8.0, Color::NONE));
            if can_start(*role, &view.lobby) {
                screen.spawn(run::hint_line("ENTER — НАЧАТЬ", "{A} — НАЧАТЬ", 32.0, TITLE_COLOR));
            } else if *role == NetRole::Host {
                screen.spawn(run::screen_line("ЖДЁМ ИГРОКОВ", 32.0, HINT_COLOR));
                screen.spawn(run::screen_line("НАЧАТЬ (НУЖНО ДВА ИГРОКА)", 22.0, Color::srgb(0.45, 0.45, 0.48)));
            } else {
                screen.spawn(run::screen_line("ЖДЁМ, ПОКА ХОСТ НАЧНЁТ", 30.0, HINT_COLOR));
            }
        }
        screen.spawn(run::screen_line("", 8.0, Color::NONE));
        screen.spawn(run::hint_line("ESC — В МЕНЮ", "{B} — В МЕНЮ", 20.0, HINT_COLOR));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(number: u8) -> LobbyPlayer {
        LobbyPlayer { player: number, name: format!("P{number}"), device_class: DeviceClass::Computer, ready: true }
    }

    #[test]
    fn начать_может_только_хост_вдвоём() {
        let alone = Lobby { difficulty: 1, players: vec![player(0)] };
        let two = Lobby { difficulty: 1, players: vec![player(0), player(1)] };
        assert!(!can_start(NetRole::Host, &alone));
        assert!(can_start(NetRole::Host, &two));
        assert!(!can_start(NetRole::Client, &two));
        let mut loading = two.clone();
        loading.players[1].ready = false;
        assert!(!can_start(NetRole::Host, &loading));
    }
}
