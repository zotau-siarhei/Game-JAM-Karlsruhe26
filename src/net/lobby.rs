//! Лобби сетевой игры (`GameState::Lobby`) и начало сетевого забега.
//!
//! После загрузки с `--host` или `--join` игра открывает лобби, а не меню: планета летит под камерой,
//! на экране — игроки их цветами и именами, кто хост и выбранная хостом сложность. Хост держит
//! список ([`Lobby`]) и шлёт его клиентам по «Управлению», когда он меняется. Начать может только
//! хост, когда игроков от двух ([`can_start`]): `StartRun { seed, difficulty, players }` уходит всем, и
//! каждый начинает забег с сидом хоста ([`begin_run`]). Обрыв в лобби просто убирает строку.
//!
//! В комнате службы (`rooms`) лобби показывает код комнаты крупно: C (или кнопка) копирует его в буфер
//! обмена. В комнате быстрой игры сложность не меняется (по ней собирались), пока игрок один —
//! «ищем напарников» и «играть одному» (одиночный забег без сети), а хост начинает сам: через 30 с
//! после второго игрока или сразу, когда собрались четверо. Начиная забег, хост сообщает службе
//! `RunStarted`: комната больше никого не принимает. Вернувшись в лобби (или став хостом в лобби),
//! хост шлёт `RunEnded` ([`reopen_room`]): быстрая игра снова ставит в эту комнату.
//!
//! После забега «ещё раз» (Enter на экране конца забега) возвращает устройство в лобби той же комнаты:
//! сеть и сессия остаются. Начиная забег, хост снимает у всех отметку `ready`, поэтому следующий
//! начнётся, только когда в лобби вернутся все; клиент шлёт `Ready` при каждом входе в лобби.
//! Пока хост сам на экране конца забега, его строка в лобби — «LOADING...».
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
use crate::rooms::Room;
use crate::rover::Rover;
use crate::run::{self, GameState, HINT_COLOR, RunWorld, TITLE_COLOR};
use crate::settings::Settings;
use crate::touch::TapAction;

/// Быстрая игра: хост начинает сам через столько секунд после второго игрока.
pub const QUICK_START: f32 = 30.0;

/// Реванш: после сетевого забега, когда все снова в лобби, хост начинает сам через столько секунд.
pub const REMATCH_START: f32 = 5.0;

/// Время забега от хоста (`RunOver`) больше прошедшего у себя с начала забега не бывает: запас на
/// задержку старта и сети, с.
const RUN_OVER_SLACK: f32 = 30.0;

/// Имя игрока в списке от хоста не длиннее, байт (позывной — до 8 знаков).
const MAX_NAME: usize = 64;

/// Когда это устройство начало сетевой забег (`Time<Real>`, с): по нему проверяется время `RunOver`.
#[derive(Resource, Debug, Default, Clone, Copy)]
pub struct RunClock(Option<f32>);

/// Лобби открыто после сетевого забега «ещё раз» (а не из меню): все готовы — реванш начнётся сам.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Rematch(pub bool);

/// Код комнаты скопирован (строка «скопировано» под кодом).
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Copied(bool);

/// Секунд до автостарта быстрой игры, для экрана (целые: экран перерисовывается раз в секунду).
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Countdown(Option<u32>);

/// Хост: с какого момента все в лобби готовы (`Time<Real>`, с); сбрасывается при каждом входе в лобби,
/// иначе после забега отсчёт быстрой игры шёл бы от прошлого лобби.
#[derive(Resource, Debug, Default)]
struct Together(Option<f32>);

/// Сколько луноходов было при запуске (`--players=N`): после сетевой игры меню возвращает их.
#[derive(Resource, Debug, Clone, Copy)]
struct SoloPlayers(u8);

/// Через сколько секунд хост начинает сам: быстрая игра — 30 с после второго, сразу при четверых;
/// реванш (`rematch`, лобби после забега) — через [`REMATCH_START`], когда вернулись все;
/// `SPACE_GUARD_NET_START` — для проверок без рук. `None` — только по кнопке.
pub fn auto_start_after(quick: bool, players: usize, debug: Option<f32>, rematch: bool) -> Option<f32> {
    if quick && players >= super::protocol::MAX_PLAYERS as usize {
        return Some(0.0);
    }
    match (quick, debug) {
        (_, Some(after)) => Some(after),
        _ if rematch => Some(REMATCH_START),
        (true, None) => Some(QUICK_START),
        (false, None) => None,
    }
}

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
struct Drawn(Option<(LobbyView, NetStatus, NetRole, Room, Copied, Countdown, bool)>);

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
            .init_resource::<Copied>()
            .init_resource::<Countdown>()
            .init_resource::<Together>()
            .init_resource::<Rematch>()
            .init_resource::<RunClock>()
            .add_systems(OnExit(GameState::GameOver), |mut rematch: ResMut<Rematch>| rematch.0 = true)
            .add_systems(OnEnter(GameState::Menu), |mut rematch: ResMut<Rematch>| rematch.0 = false)
            .add_systems(Startup, |mut commands: Commands, count: Res<PlayerCount>| commands.insert_resource(SoloPlayers(count.0)))
            .add_systems(OnEnter(GameState::Lobby), enter_lobby)
            .add_systems(OnEnter(GameState::Menu), restore_solo_rovers)
            .add_systems(OnExit(GameState::Lobby), (run::hide_screen::<LobbyScreen>, |mut drawn: ResMut<Drawn>| drawn.0 = None))
            .add_systems(OnEnter(GameState::GameOver), announce_run_over.run_if(resource_exists::<NetLink>))
            .add_systems(
                Update,
                (
                    // Список хоста и пакеты лобби — в любом состоянии: старт приходит и под занавесом.
                    (host_lobby, client_lobby, send_ready, client_run_over, reopen_room).after(NetPoll),
                    (lobby_input, draw_lobby).chain().after(host_lobby).run_if(in_state(GameState::Lobby)),
                )
                    .in_set(GameSet::Screens)
                    .after(run::fly_over_planet)
                    .run_if(resource_exists::<NetLink>),
            );
    }
}

/// Вход в лобби (и возврат после забега): отсчёт и отметки экрана заново. Хост забывает места
/// ушедших в прошлом забеге: в следующий они не вернутся. Комната, закрытая, пока шёл экран конца
/// забега (ушёл хост), — сразу меню: там видна причина.
fn enter_lobby(
    (mut copied, mut countdown, mut together): (ResMut<Copied>, ResMut<Countdown>, ResMut<Together>),
    session: Option<ResMut<Session>>,
    room: Res<Room>,
    mut next: ResMut<NextState<GameState>>,
) {
    copied.0 = false;
    countdown.0 = None;
    together.0 = None;
    if let Some(mut session) = session {
        session.away.clear();
        session.started = false;
    }
    if let Room::Failed(reason) = &*room {
        info!("Сеть: в лобби не вернуться — {reason}");
        next.set(GameState::Menu);
    }
}

/// Меню после сетевой игры: луноходы чужих игроков убираются, свой снова первый, как при запуске
/// (`rover::spawn_rover`), — одиночный забег без «мёртвых» напарников.
fn restore_solo_rovers(
    mut commands: Commands,
    solo: Res<SoloPlayers>,
    mut count: ResMut<PlayerCount>,
    terrain: Res<crate::terrain::Terrain>,
    rovers: Query<(Entity, &Player, Has<NetDriven>, Has<LocalPlayer>), With<Rover>>,
) {
    let foreign = rovers.iter().any(|(_, player, driven, local)| driven || (local && player.0 != 0));
    if !foreign {
        return;
    }
    info!("Сеть: меню после сетевой игры — луноходы одиночной игры ({})", solo.0);
    let all: Vec<Entity> = rovers.iter().map(|(entity, ..)| entity).collect();
    spawn_solo_rovers(&mut commands, solo.0, &mut count, &terrain, all);
}

/// Луноходы одиночной игры вместо сетевых: все прежние убираются, свой — первый, остальные (`--players`)
/// ведёт бот. Новые спрятаны, как в меню: показывает их начало забега.
fn spawn_solo_rovers(
    commands: &mut Commands,
    solo: u8,
    count: &mut ResMut<PlayerCount>,
    terrain: &crate::terrain::Terrain,
    old: impl IntoIterator<Item = Entity>,
) {
    commands.insert_resource(crate::player_stats::PlayerNames::default());
    for entity in old {
        commands.entity(entity).despawn();
    }
    count.set_if_neq(PlayerCount(solo));
    for index in 0..solo {
        let rover = crate::rover::spawn_player_rover(commands, terrain, Player(index));
        let mut rover = commands.entity(rover);
        rover.insert(Visibility::Hidden);
        if index == 0 {
            rover.insert(LocalPlayer);
        } else {
            rover.insert(crate::coop::Bot::default());
        }
    }
}

/// Хост собирает список лобби из принятых игроков и шлёт его, когда он изменился. И на экране конца
/// забега: вернувшиеся в лобби раньше хоста видят, кто ещё не вернулся (хост — тоже, пока он не в лобби).
fn host_lobby(
    role: Res<NetRole>,
    session: Res<Session>,
    link: Res<NetLink>,
    settings: Res<Settings>,
    net_name: Res<super::NetName>,
    state: Res<State<GameState>>,
    mut view: ResMut<LobbyView>,
) {
    let in_lobby = *state.get() == GameState::Lobby;
    if *role != NetRole::Host || !(in_lobby || *state.get() == GameState::GameOver) {
        return;
    }
    // Свой номер: после смены хоста (`net::migrate`) хост — не игрок 0, а тот, кого назначила служба.
    let me = session.me.unwrap_or(0);
    let mut players = vec![LobbyPlayer {
        ready: in_lobby,
        player: me,
        name: net_name.0.clone(),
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
    if view.lobby != lobby || view.me != Some(me) {
        view.lobby = lobby.clone();
        view.me = Some(me);
        for peer in session.players.keys() {
            link.send(*peer, &Control::Lobby(lobby.clone()));
        }
    }
}

/// Хост комнаты службы в лобби: служба снова пускает в неё быструю игру (`RunEnded`). Раз на эпоху:
/// ставший хостом в лобби тоже шлёт — прежний мог уйти с экрана конца забега, не вернувшись в лобби.
fn reopen_room(
    role: Res<NetRole>,
    state: Res<State<GameState>>,
    room: Res<Room>,
    link: Res<NetLink>,
    mut sent: Local<Option<(String, u16)>>,
) {
    if *state.get() != GameState::Lobby {
        *sent = None;
        return;
    }
    let Room::InRoom { code, player, host, epoch, .. } = &*room else { return };
    if *role != NetRole::Host || player != host {
        return;
    }
    let key = Some((code.clone(), *epoch));
    if *sent != key {
        *sent = key;
        link.send_service(super::protocol::ToService::RunEnded);
    }
}

/// Клиент: загрузка кончилась и экран лобби открыт — хост узнаёт, что можно начинать. И при каждом
/// возврате в лобби после забега: начиная забег, хост снимает отметку.
fn send_ready(
    role: Res<NetRole>,
    session: Res<Session>,
    link: Res<NetLink>,
    state: Res<State<GameState>>,
    mut sent: Local<Option<super::link::PeerId>>,
) {
    if *state.get() != GameState::Lobby {
        *sent = None;
        return;
    }
    if *role != NetRole::Client || session.status != NetStatus::Joined {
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
    // Пока своя загрузка не кончилась, старт от хоста ждёт: забег начнётся из лобби. Ждут только
    // последние список и старт.
    pending.extend(controls.read().map(|message| message.control.clone()));
    keep_latest(&mut pending);
    if *state.get() == GameState::Loading || start.world.busy() {
        return;
    }
    for control in std::mem::take(&mut *pending) {
        match &control {
            Control::Lobby(lobby) => {
                if !valid_players(&lobby.players, None) {
                    warn!("Сеть: список лобби от хоста не годится — пропущен");
                    continue;
                }
                if view.lobby != *lobby {
                    info!("Сеть: лобби — {} игрока, сложность {}", lobby.players.len(), lobby.difficulty);
                    view.lobby = lobby.clone();
                }
            }
            Control::StartRun { seed, difficulty, players } => {
                let Some(me) = session.me else { continue };
                if !valid_players(players, Some(me)) {
                    warn!("Сеть: список игроков старта от хоста не годится — старт пропущен");
                    continue;
                }
                if *state.get() != GameState::Lobby {
                    // Хост начинает, только когда все в лобби: старт на экране конца забега — чужой.
                    warn!("Сеть: старт забега от хоста не в лобби ({:?}) — пропущен", state.get());
                    continue;
                }
                info!("Сеть: хост начал забег, сид {seed}, игроков {}", players.len());
                begin_run(&mut start, *seed as u32, *difficulty, players, me);
            }
            _ => {}
        }
    }
}

/// Из пакетов лобби ждут только последние список и старт, в прежнем порядке.
fn keep_latest(pending: &mut Vec<Control>) {
    let (mut lobby, mut start) = (false, false);
    let mut kept: Vec<Control> = pending
        .drain(..)
        .rev()
        .filter(|control| match control {
            Control::Lobby(_) => !std::mem::replace(&mut lobby, true),
            Control::StartRun { .. } => !std::mem::replace(&mut start, true),
            _ => false,
        })
        .collect();
    kept.reverse();
    *pending = kept;
}

/// Список игроков от хоста: не больше четырёх, номера мест разные и меньше четырёх, имена короткие;
/// `me` — свой номер, если он обязан быть в списке (старт забега).
fn valid_players(players: &[LobbyPlayer], me: Option<u8>) -> bool {
    let max = super::protocol::MAX_PLAYERS;
    let numbers_ok = players.iter().enumerate().all(|(i, p)| p.player < max && players[..i].iter().all(|q| q.player != p.player));
    players.len() <= usize::from(max)
        && numbers_ok
        && players.iter().all(|p| p.name.len() <= MAX_NAME)
        && me.is_none_or(|me| players.iter().any(|p| p.player == me))
}

/// Хост: забег кончился (погиб последний луноход) — у всех экран конца забега с временем хоста.
fn announce_run_over(
    role: Res<NetRole>,
    session: Res<Session>,
    link: Res<NetLink>,
    survival: Res<crate::combat::SurvivalTime>,
    stats: Res<crate::player_stats::PlayerStats>,
) {
    if *role != NetRole::Host {
        return;
    }
    info!("Сеть: конец забега, время {:.1} с, игрокам: {}; счёт {}", survival.0, session.players.len(), stats_line(&stats));
    for peer in session.players.keys() {
        link.send(*peer, &Control::RunOver { survival_time: survival.0, stats: stats.to_wire() });
    }
}

/// Счёт игроков одной строкой для лога: по нему сцена `SPACE_GUARD_CHECK=net` сверяет хоста и клиента.
pub(crate) fn stats_line(stats: &crate::player_stats::PlayerStats) -> String {
    stats
        .present()
        .map(|(player, line)| {
            format!(
                "P{}: урон {:.0}, убийств {} {:?}, получено {:.0}, лечение {:.0}",
                player + 1,
                line.dealt,
                line.total_kills(),
                line.kills,
                line.taken,
                line.healed
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Клиент: конец забега от хоста — время хоста и экран конца забега.
#[allow(clippy::too_many_arguments)]
fn client_run_over(
    role: Res<NetRole>,
    time: Res<Time<Real>>,
    clock: Res<RunClock>,
    mut controls: MessageReader<NetControl>,
    state: Res<State<GameState>>,
    mut survival: ResMut<crate::combat::SurvivalTime>,
    mut stats: ResMut<crate::player_stats::PlayerStats>,
    mut next: ResMut<NextState<GameState>>,
) {
    for message in controls.read() {
        let Control::RunOver { survival_time, stats: host_stats } = &message.control else { continue };
        if *role != NetRole::Client {
            continue;
        }
        // Время забега пишется в рекорды: не больше прошедшего у себя с начала забега.
        let elapsed = clock.0.map(|at| time.elapsed_secs() - at + RUN_OVER_SLACK);
        let survival_time = match elapsed {
            Some(limit) if survival_time.is_finite() => survival_time.clamp(0.0, limit),
            _ => survival.0,
        };
        let mut host_stats = *host_stats;
        for line in &mut host_stats {
            for value in [&mut line.dealt, &mut line.taken, &mut line.healed, &mut line.alive] {
                if !value.is_finite() || *value < 0.0 {
                    *value = 0.0;
                }
            }
        }
        let host_stats = crate::player_stats::PlayerStats::from_wire(&host_stats);
        info!("Сеть: хост закончил забег, время {survival_time:.1} с; счёт {}", stats_line(&host_stats));
        survival.0 = survival_time;
        *stats = host_stats;
        if matches!(state.get(), GameState::Playing | GameState::Paused) {
            next.set(GameState::GameOver);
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
    names: ResMut<'w, crate::player_stats::PlayerNames>,
    clock: ResMut<'w, RunClock>,
    time: Res<'w, Time<Real>>,
}

/// Начинает сетевой забег у этого устройства: луноходы по списку игроков (свой — `LocalPlayer`,
/// чужие — [`NetDriven`], ботов нет), число игроков, сложность и сид хоста.
pub(crate) fn begin_run(start: &mut StartParams, seed: u32, difficulty: u8, players: &[LobbyPlayer], me: u8) {
    let numbers: Vec<u8> = players.iter().map(|p| p.player).collect();
    // Имена для таблицы сравнения на экране конца забега.
    let mut names = crate::player_stats::PlayerNames::default();
    for player in players {
        if let Some(slot) = names.0.get_mut(player.player as usize) {
            *slot = Some(player.name.clone());
        }
    }
    *start.names = names;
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
    start.clock.0 = Some(start.time.elapsed_secs());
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

/// Ввод лобби: хост меняет сложность стрелками и начинает забег, Esc выходит в меню без сети
/// (выход из сети и комнаты — `rooms::client::leave_on_menu`). C копирует код комнаты, P в быстрой
/// игре одного — одиночный забег. На касаниях это кнопки экрана (`draw_lobby`): они нажимают те же
/// клавиши, а касание мимо кнопок ничего не делает — иначе промах мимо «MENU» начинал бы забег.
#[allow(clippy::too_many_arguments)]
fn lobby_input(
    keys: Res<ButtonInput<KeyCode>>,
    role: Res<NetRole>,
    link: Res<NetLink>,
    time: Res<Time<Real>>,
    mut session: ResMut<Session>,
    mut settings: ResMut<Settings>,
    view: Res<LobbyView>,
    room: Res<Room>,
    (mut copied, mut countdown, mut together): (ResMut<Copied>, ResMut<Countdown>, ResMut<Together>),
    mut leave: MessageWriter<crate::rooms::LeaveNetwork>,
    (rematch, solo): (Res<Rematch>, Res<SoloPlayers>),
    mut start: StartParams,
) {
    if start.world.busy() {
        return;
    }
    if keys.just_pressed(KeyCode::Escape) {
        info!("Сеть: выход из лобби в меню");
        start.world.leave_lobby();
        return;
    }
    let (code, quick) = match &*room {
        Room::InRoom { code, quick, .. } => (Some(code.as_str()), *quick),
        _ => (None, false),
    };
    if keys.just_pressed(KeyCode::KeyC)
        && let Some(code) = code
    {
        let done = copy_code(code);
        info!("Сеть: код комнаты {code} скопирован: {done}");
        copied.set_if_neq(Copied(done));
    }
    let alone = view.lobby.players.len() <= 1;
    if quick && alone && keys.just_pressed(KeyCode::KeyP) {
        // Играть одному: из комнаты — в одиночный забег той же сложности.
        info!("Сеть: быстрая игра — играть одному");
        start.difficulty.set_if_neq(RunDifficulty(settings.difficulty));
        // После сетевого забега (лобби реванша, напарник ушёл) луноходы ещё сетевые: без замены
        // одиночный забег шёл бы с неуправляемым «напарником». Заменяются всегда — это дёшево.
        let old: Vec<Entity> = start.rovers.iter().map(|(entity, _)| entity).collect();
        spawn_solo_rovers(&mut start.commands, solo.0, &mut start.count, start.world.terrain(), old);
        start.world.start_run();
        leave.write(crate::rooms::LeaveNetwork);
        return;
    }
    if *role != NetRole::Host {
        return;
    }
    let step = keys.any_just_pressed([KeyCode::ArrowRight, KeyCode::KeyD]) as i32
        - keys.any_just_pressed([KeyCode::ArrowLeft, KeyCode::KeyA]) as i32;
    if step != 0 && !quick {
        let index = (settings.difficulty.index() as i32 + step).clamp(0, Difficulty::ALL.len() as i32 - 1);
        settings.difficulty = Difficulty::ALL[index as usize];
    }
    let ready = can_start(*role, &view.lobby);
    let now = time.elapsed_secs();
    together.0 = if ready { Some(together.0.unwrap_or(now)) } else { None };
    let after = auto_start_after(quick, view.lobby.players.len(), auto_start(), rematch.0);
    let left = after.zip(together.0).map(|(after, since)| after - (now - since));
    let shown = if quick || rematch.0 { left.map(|left| left.max(0.0).ceil() as u32) } else { None };
    countdown.set_if_neq(Countdown(shown));
    let auto = left.is_some_and(|left| left <= 0.0);
    let pressed = keys.any_just_pressed([KeyCode::Enter, KeyCode::NumpadEnter]);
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
        // Комната службы больше не принимает новых игроков (без службы пакет никуда не уходит), и сам
        // хост — тоже: пришедший после старта остался бы без лунохода.
        link.send_service(super::protocol::ToService::RunStarted);
        session.started = true;
        // Следующий забег — когда все снова в лобби: каждый вернувшийся пришлёт `Ready`.
        for player in session.players.values_mut() {
            player.ready = false;
        }
        begin_run(&mut start, seed, lobby.difficulty, &lobby.players, session.me.unwrap_or(0));
    }
}

/// Код комнаты в буфер обмена. На компьютере — `arboard`: буфер живёт, пока жив его владелец, поэтому
/// он хранится до конца игры (на X11 содержимое отдаёт процесс игры). На телефоне — как код входа Google.
fn copy_code(code: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        static CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> = std::sync::Mutex::new(None);
        let Ok(mut slot) = CLIPBOARD.lock() else { return false };
        if slot.is_none() {
            match arboard::Clipboard::new() {
                Ok(clipboard) => *slot = Some(clipboard),
                Err(error) => {
                    warn!("Сеть: буфер обмена недоступен: {error}");
                    return crate::google_auth::copy_text(code);
                }
            }
        }
        match slot.as_mut().map(|clipboard| clipboard.set_text(code)) {
            Some(Ok(())) => true,
            Some(Err(error)) => {
                warn!("Сеть: код не скопирован: {error}");
                crate::google_auth::copy_text(code)
            }
            None => false,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        crate::google_auth::copy_text(code)
    }
}

/// `SPACE_GUARD_NET_START`: через сколько секунд вдвоём хост начинает сам.
fn auto_start() -> Option<f32> {
    std::env::var("SPACE_GUARD_NET_START").ok().and_then(|text| text.trim().parse().ok())
}

/// Строка устройства игрока.
fn device_label(class: DeviceClass) -> &'static str {
    match class {
        DeviceClass::Computer => "COMPUTER",
        DeviceClass::PhoneHigh | DeviceClass::Phone | DeviceClass::PhoneLow => "PHONE",
    }
}

/// Рисует экран лобби заново, когда меняется список, статус, роль, комната или отсчёт.
#[allow(clippy::too_many_arguments)]
fn draw_lobby(
    mut commands: Commands,
    view: Res<LobbyView>,
    session: Res<Session>,
    role: Res<NetRole>,
    room: Res<Room>,
    (copied, countdown): (Res<Copied>, Res<Countdown>),
    device: Res<crate::gamepad::InputDevice>,
    ui_scale: Res<UiScale>,
    mut drawn: ResMut<Drawn>,
    screens: Query<Entity, With<LobbyScreen>>,
) {
    let touch = *device == crate::gamepad::InputDevice::Touch;
    let now = Some((view.clone(), session.status.clone(), *role, room.clone(), *copied, *countdown, touch));
    if drawn.0 == now {
        return;
    }
    let first = drawn.0.is_none();
    drawn.0 = now;
    for screen in &screens {
        commands.entity(screen).despawn();
    }
    let (code, quick) = match &*room {
        Room::InRoom { code, quick, .. } => (Some(code.clone()), *quick),
        _ => (None, false),
    };
    let alone = view.lobby.players.len() <= 1;
    let mut root = commands.spawn((LobbyScreen, run::screen_root(0.45)));
    if first {
        root.insert(Appear::over(run::MENU_APPEAR));
    }
    root.with_children(|screen| {
        let title = match (quick, *role == NetRole::Host) {
            (true, _) => "QUICK GAME",
            (false, true) => "MULTIPLAYER: YOU ARE THE HOST",
            (false, false) => "MULTIPLAYER",
        };
        screen.spawn(run::screen_line(title, 48.0, TITLE_COLOR));
        // Код комнаты крупно: его называют напарникам.
        if let Some(code) = &code
            && !quick
        {
            screen.spawn(run::screen_line("ROOM CODE", 18.0, HINT_COLOR));
            screen.spawn(run::screen_line(code.clone(), 72.0, TITLE_COLOR));
            let note = if copied.0 { "COPIED" } else { "" };
            screen.spawn(run::hint_line_touch(
                format!("C - COPY THE CODE   {note}"),
                format!("TELL YOUR FRIENDS THE CODE   {note}"),
                format!("TELL YOUR FRIENDS THE CODE   {note}"),
                18.0,
                HINT_COLOR,
            ));
            if touch {
                screen.spawn(run::touch_key(TapAction::Key(KeyCode::KeyC), "COPY", 110.0, &ui_scale, Color::WHITE));
            }
        }
        screen.spawn(run::screen_line("", 8.0, Color::NONE));
        if let NetStatus::Failed(reason) = &session.status {
            screen.spawn(run::screen_line(reason.clone(), 30.0, Color::srgb(1.0, 0.4, 0.3)));
        } else if *role == NetRole::Client && session.status != NetStatus::Joined {
            screen.spawn(run::screen_line("CONNECTING TO THE HOST...", 30.0, HINT_COLOR));
        } else {
            // Хост в списке первый (`host_lobby`); после смены хоста его номер не 0.
            for (index, player) in view.lobby.players.iter().enumerate() {
                let mut label = format!("{:<8}  {}", player.name, device_label(player.device_class));
                if index == 0 {
                    label.push_str("  HOST");
                }
                if view.me == Some(player.player) {
                    label.push_str("  (YOU)");
                }
                if !player.ready {
                    label.push_str("  LOADING...");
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
            let choose = *role == NetRole::Host && !quick;
            if choose && touch {
                let gap = Val::Px(crate::touch::dp_to_ui(12.0, &ui_scale));
                screen
                    .spawn(Node { column_gap: gap, align_items: AlignItems::Center, ..default() })
                    .with_children(|row| {
                        row.spawn(run::touch_key(TapAction::Key(KeyCode::ArrowLeft), "<", 56.0, &ui_scale, Color::WHITE));
                        row.spawn(run::screen_line(format!("DIFFICULTY  {}", difficulty.title()), 26.0, HINT_COLOR));
                        row.spawn(run::touch_key(TapAction::Key(KeyCode::ArrowRight), ">", 56.0, &ui_scale, Color::WHITE));
                    });
            } else {
                let line = if choose {
                    format!("DIFFICULTY  < {} >", difficulty.title())
                } else {
                    format!("DIFFICULTY  {}", difficulty.title())
                };
                screen.spawn(run::screen_line(line, 26.0, HINT_COLOR));
            }
            screen.spawn(run::screen_line("", 8.0, Color::NONE));
            if quick && alone {
                screen.spawn(run::screen_line("LOOKING FOR TEAMMATES...", 32.0, HINT_COLOR));
                if !touch {
                    screen.spawn(run::hint_line("P - PLAY ALONE", "P - PLAY ALONE", 22.0, Color::WHITE));
                }
            } else if let Some(left) = countdown.0 {
                screen.spawn(run::screen_line(format!("THE RUN STARTS IN {left} S"), 32.0, TITLE_COLOR));
                if can_start(*role, &view.lobby) && !touch {
                    screen.spawn(run::hint_line("ENTER - START NOW", "{A} - START NOW", 22.0, HINT_COLOR));
                }
            } else if can_start(*role, &view.lobby) {
                if !touch {
                    screen.spawn(run::hint_line("ENTER - START", "{A} - START", 32.0, TITLE_COLOR));
                }
            } else if *role == NetRole::Host {
                screen.spawn(run::screen_line("WAITING FOR PLAYERS", 32.0, HINT_COLOR));
                screen.spawn(run::screen_line("START (NEEDS TWO PLAYERS)", 22.0, Color::srgb(0.45, 0.45, 0.48)));
            } else if quick {
                screen.spawn(run::screen_line("WAITING FOR THE TEAM", 30.0, HINT_COLOR));
            } else {
                screen.spawn(run::screen_line("WAITING FOR THE HOST TO START", 30.0, HINT_COLOR));
            }
        }
        screen.spawn(run::screen_line("", 8.0, Color::NONE));
        if !touch {
            screen.spawn(run::hint_line("ESC - MENU", "{B} - MENU", 20.0, HINT_COLOR));
            return;
        }
        // Касания: кнопки вместо клавиш — главное действие экрана и выход в меню (всегда, в том числе пока
        // идёт соединение с хостом или оно не удалось).
        let gap = Val::Px(crate::touch::dp_to_ui(16.0, &ui_scale));
        screen.spawn(Node { column_gap: gap, ..default() }).with_children(|buttons| {
            let failed = matches!(session.status, NetStatus::Failed(_));
            if !failed && quick && alone {
                buttons.spawn(run::touch_key(TapAction::Key(KeyCode::KeyP), "PLAY ALONE", 170.0, &ui_scale, Color::WHITE));
            } else if !failed && can_start(*role, &view.lobby) {
                let label = if countdown.0.is_some() { "START NOW" } else { "START" };
                buttons.spawn(run::touch_key(TapAction::Key(KeyCode::Enter), label, 150.0, &ui_scale, TITLE_COLOR));
            }
            buttons.spawn(run::touch_key(TapAction::Key(KeyCode::Escape), "MENU", 130.0, &ui_scale, Color::WHITE));
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(number: u8) -> LobbyPlayer {
        LobbyPlayer { player: number, name: format!("P{number}"), device_class: DeviceClass::Computer, ready: true }
    }

    #[test]
    fn автостарт_быстрой_игры() {
        assert_eq!(auto_start_after(true, 2, None, false), Some(QUICK_START));
        assert_eq!(auto_start_after(true, 4, None, false), Some(0.0), "четверо — сразу");
        assert_eq!(auto_start_after(false, 2, None, false), None, "комната по коду — по кнопке");
        assert_eq!(auto_start_after(false, 2, Some(5.0), false), Some(5.0));
        // Реванш после забега — сам и быстро, и в комнате по коду, и в быстрой игре.
        assert_eq!(auto_start_after(false, 2, None, true), Some(REMATCH_START));
        assert_eq!(auto_start_after(true, 2, None, true), Some(REMATCH_START));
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
