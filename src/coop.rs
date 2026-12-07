//! Командная игра нескольких луноходов: подбитие вместо гибели, поводок, бот для проверки без сети.
//!
//! Луноход с нулевым здоровьем при живых напарниках не погибает, а становится подбитым
//! ([`Downed`]): `combat::apply_damage` шлёт `Died` как обычно, [`down_rovers`] в `GameSet::Death`
//! раньше `run::watch_rover_death` ставит `Downed` и отмечает гибель в [`DownedThisFrame`] — её
//! пропускают конец забега и реплика гибели. Подбитого поднимает ремонт напарника (`repair.rs`):
//! полная шкала — `Heal` на треть здоровья, [`stand_up`] снимает `Downed`. Последний неподбитый
//! погибает старым путём: взрыв и экран конца забега.
//!
//! Поводок ([`leash`]) не даёт живым луноходам разъехаться дальше [`LEASH_RADIUS`] от центра
//! группы. Бот ([`Bot`], `--players=N`) пишет `PlayerInput` своего лунохода: едет за игроком,
//! стреляет по ближайшему врагу, чинит подбитого.

use bevy::prelude::*;

use crate::combat::{Collider, Died, Health};
use crate::enemy::Enemy;
use crate::frame::GameSet;
use crate::player::{InputWrite, LocalPlayer, Player, PlayerCount, PlayerInput};
use crate::rover::Rover;
use crate::terrain::Terrain;
use crate::weapons::CurrentWeapon;

/// Дальше этого от центра живых луноходов живой луноход не уезжает, м.
pub const LEASH_RADIUS: f32 = 150.0;

/// С этого расстояния от центра своему луноходу показывается предупреждение, м.
pub const LEASH_WARNING: f32 = 120.0;

/// Бот держится от игрока на таком расстоянии, м: ближе — стоит, дальше — догоняет.
const BOT_KEEP: (f32, f32) = (8.0, 15.0);

/// Бот целится и стреляет во врага не дальше этого, м.
const BOT_FIRE_RANGE: f32 = 60.0;

/// Бот едет чинить подбитого напарника не дальше этого, м.
const BOT_RESCUE_RANGE: f32 = 30.0;

/// Луноход подбит: здоровье кончилось, но напарники живы. Стоит, дымит, не стреляет; враги его не
/// выбирают, урон по нему не проходит. Ремонт напарника копит `revive` до единицы.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct Downed {
    /// Шкала подъёма: от 0 до 1.
    pub revive: f32,
}

/// Луноход ведёт простой бот: держится рядом с игроком и стреляет по ближайшему врагу.
#[derive(Component, Debug, Clone, Copy, Default)]
pub struct Bot;

/// Луноходы, которые могут быть целью врагов: без подбитых. Мёртвых отсеивает [`nearest_target`].
/// Запрос с `&mut Transform` рядом с ним должен исключать луноходы: `Without<Rover>`.
pub type TargetRovers<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static Transform, &'static Health, &'static Collider),
    (With<Rover>, Without<Downed>, Without<crate::netplay::Absent>),
>;

/// Луноход-цель: сущность, положение, здоровье и коллайдер.
pub type Target<'a> = (Entity, &'a Transform, &'a Health, &'a Collider);

/// Ближайший к точке живой неподбитый луноход.
pub fn nearest_target<'a>(point: Vec3, rovers: &'a TargetRovers) -> Option<Target<'a>> {
    rovers.iter().filter(|(_, _, h, _)| !h.is_dead()).min_by(|a, b| {
        a.1.translation
            .xz()
            .distance_squared(point.xz())
            .total_cmp(&b.1.translation.xz().distance_squared(point.xz()))
    })
}

/// Центр группы: среднее положение живых неподбитых луноходов. При одном луноходе — он сам.
pub fn group_center(rovers: &TargetRovers) -> Option<Vec3> {
    let alive: Vec<Vec3> = rovers.iter().filter(|(_, _, h, _)| !h.is_dead()).map(|(_, t, _, _)| t.translation).collect();
    (!alive.is_empty()).then(|| alive.iter().sum::<Vec3>() / alive.len() as f32)
}

/// Луноход, к которому приходят враги с направления `angle` (рад): живые неподбитые луноходы
/// по очереди, выбор — по углу, без броска игрового генератора. В одиночной игре — всегда он сам.
pub fn anchor_for(angle: f32, rovers: &TargetRovers) -> Option<Vec3> {
    let mut alive: Vec<(Entity, Vec3)> =
        rovers.iter().filter(|(_, _, h, _)| !h.is_dead()).map(|(e, t, _, _)| (e, t.translation)).collect();
    if alive.is_empty() {
        return None;
    }
    alive.sort_by_key(|(e, _)| *e);
    Some(alive[(angle.to_degrees().abs() as usize / 7) % alive.len()].1)
}

/// Луноходы, подбитые в этом кадре: их `Died` — не гибель. Читают `run::watch_rover_death` и
/// реплика гибели.
#[derive(Resource, Default, Debug)]
pub struct DownedThisFrame(pub Vec<Entity>);

/// Плагин командной игры.
pub struct CoopPlugin;

impl Plugin for CoopPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<DownedThisFrame>()
            .add_systems(
                Update,
                (
                    reset_downed.in_set(GameSet::Reset),
                    drive_bots.after(crate::player::write_local_input).in_set(InputWrite),
                    leash.after(crate::rover::drive_rover).in_set(GameSet::Input),
                    (finish_downed_team, stand_up, down_rovers)
                        .chain()
                        .before(crate::run::watch_rover_death)
                        .in_set(GameSet::Death),
                    show_leash_warning.in_set(GameSet::Presentation),
                    // Как фокус камеры: после уборки, до подгрузки мира.
                    gather_stream_foci.after(GameSet::Cleanup).before(GameSet::Streaming),
                ),
            );
    }
}

/// В командном забеге мир подгружается вокруг всех луноходов, а не только своего (`Focus`).
/// В меню луноходы спрятаны на старте: центров, кроме фокуса, нет.
fn gather_stream_foci(
    state: Res<State<crate::run::GameState>>,
    count: Res<PlayerCount>,
    rovers: Query<&Transform, (With<Rover>, Without<LocalPlayer>)>,
    mut foci: ResMut<crate::terrain::StreamFoci>,
) {
    let wanted: Vec<Vec3> = if count.team() && !state.get().in_menu() {
        rovers.iter().map(|t| t.translation).collect()
    } else {
        Vec::new()
    };
    if foci.0 != wanted {
        foci.0 = wanted;
    }
}

/// Новый мир: подбитых нет.
fn reset_downed(
    mut commands: Commands,
    mut rebuilt: MessageReader<crate::run::WorldRebuilt>,
    downed: Query<Entity, With<Downed>>,
    mut this_frame: ResMut<DownedThisFrame>,
) {
    if rebuilt.read().count() == 0 {
        return;
    }
    this_frame.0.clear();
    for entity in &downed {
        commands.entity(entity).try_remove::<Downed>();
    }
}

/// Луноход, чьё здоровье кончилось при живых напарниках, становится подбитым.
pub fn down_rovers(
    mut commands: Commands,
    mut died: MessageReader<Died>,
    mut this_frame: ResMut<DownedThisFrame>,
    rovers: Query<(Entity, &Health, Has<Downed>), With<Rover>>,
) {
    this_frame.0.clear();
    for death in died.read() {
        if !rovers.contains(death.entity) {
            continue;
        }
        let mates_alive = rovers.iter().any(|(other, health, downed)| {
            other != death.entity && !health.is_dead() && !downed && !this_frame.0.contains(&other)
        });
        if mates_alive {
            info!("Команда: луноход {:?} подбит", death.entity);
            this_frame.0.push(death.entity);
            commands.entity(death.entity).try_insert(Downed::default());
        }
    }
}

/// Подбиты все оставшиеся луноходы: поднять некому. Так бывает, когда последний неподбитый
/// напарник ушёл из сетевой игры (`net::rejoin` убирает его луноход через 30 с без связи). Один
/// из подбитых погибает старым путём: `Died` без подбития — взрыв и экран конца забега
/// (`run::watch_rover_death`), подбитие с него снимается, чтобы прозвучала реплика гибели.
/// Луноход без связи (`netplay::Absent`) не подбит: пока его место ждёт владельца, забег идёт.
fn finish_downed_team(
    mut commands: Commands,
    rovers: Query<(Entity, &Transform, Has<Downed>, Has<LocalPlayer>), With<Rover>>,
    mut died: MessageWriter<Died>,
) {
    if rovers.is_empty() || !rovers.iter().all(|(_, _, downed, _)| downed) {
        return;
    }
    // Свой луноход — первым: экран конца забега показывает место его гибели.
    let Some((entity, transform, ..)) = rovers.iter().max_by_key(|(entity, .., local)| (*local, std::cmp::Reverse(*entity)))
    else {
        return;
    };
    info!("Команда: подбиты все, поднять некому — конец забега");
    commands.entity(entity).try_remove::<Downed>();
    died.write(Died {
        entity,
        position: transform.translation,
        killer: crate::combat::Team::Enemy,
        by: None,
    });
}

/// Подбитый луноход, которому ремонт вернул здоровье, снова в строю.
pub fn stand_up(mut commands: Commands, rovers: Query<(Entity, &Health), (With<Rover>, With<Downed>)>) {
    for (entity, health) in &rovers {
        if !health.is_dead() {
            info!("Команда: луноход {entity:?} поднят");
            commands.entity(entity).try_remove::<Downed>();
        }
    }
}

/// Куда вернуть точку `p`, отъехавшую от центра `center` дальше `radius` (по горизонтали):
/// на окружность в её сторону. Ближе — `None`.
pub fn leash_point(p: Vec2, center: Vec2, radius: f32) -> Option<Vec2> {
    let offset = p - center;
    (offset.length() > radius).then(|| center + offset.normalize() * radius)
}

/// Поводок: живой луноход дальше [`LEASH_RADIUS`] от центра живых возвращается на окружность.
/// Шаг наружу срезается, вдоль окружности и к центру ехать можно. При одном луноходе ничего не делает.
pub fn leash(
    terrain: Res<Terrain>,
    mut rovers: Query<(&mut Transform, &Health, Has<crate::netplay::NetDriven>), (With<Rover>, Without<Downed>)>,
) {
    let alive: Vec<Vec2> = rovers.iter().filter(|(_, h, _)| !h.is_dead()).map(|(t, ..)| t.translation.xz()).collect();
    if alive.len() < 2 {
        return;
    }
    let center = alive.iter().sum::<Vec2>() / alive.len() as f32;
    for (mut transform, health, driven) in &mut rovers {
        // Луноход другого устройства держит на поводке его владелец.
        if health.is_dead() || driven {
            continue;
        }
        if let Some(back) = leash_point(transform.translation.xz(), center, LEASH_RADIUS) {
            let y = terrain.height_at(back.x, back.y) + crate::rover::RIDE_HEIGHT * crate::rover::ROVER_SCALE;
            transform.translation = Vec3::new(back.x, y, back.y);
        }
    }
}

/// Надпись поводка у своего лунохода.
#[derive(Component)]
struct LeashWarning;

/// С [`LEASH_WARNING`] от центра группы свой луноход видит предупреждение.
fn show_leash_warning(
    mut commands: Commands,
    state: Res<State<crate::run::GameState>>,
    count: Res<PlayerCount>,
    time: Res<Time<Real>>,
    rovers: Query<(&Transform, &Health, Has<LocalPlayer>), (With<Rover>, Without<Downed>)>,
    mut shown: Query<(Entity, &mut Visibility), With<LeashWarning>>,
) {
    if !count.team() {
        return;
    }
    let alive: Vec<(Vec2, bool)> =
        rovers.iter().filter(|(_, h, _)| !h.is_dead()).map(|(t, _, local)| (t.translation.xz(), local)).collect();
    let far = *state.get() == crate::run::GameState::Playing
        && alive.len() > 1
        && alive.iter().find(|(_, local)| *local).is_some_and(|(p, _)| {
            let center = alive.iter().map(|(p, _)| *p).sum::<Vec2>() / alive.len() as f32;
            p.distance(center) >= LEASH_WARNING
        });
    let Ok((entity, mut visibility)) = shown.single_mut() else {
        if far {
            commands.spawn((
                LeashWarning,
                crate::run::RunScoped,
                crate::hud::SafeAnchor { top: Some(130.0), ..default() },
                Node {
                    position_type: PositionType::Absolute,
                    top: Val::Px(130.0),
                    left: Val::Px(0.0),
                    right: Val::Px(0.0),
                    justify_content: JustifyContent::Center,
                    ..default()
                },
                Visibility::Inherited,
            ))
            .with_children(|row| {
                row.spawn((
                    Text::new("STAY WITH YOUR TEAM"),
                    TextFont {
                        font_size: FontSize::Px(26.0),
                        ..default()
                    },
                    TextColor(Color::srgb(1.0, 0.55, 0.15)),
                    Node {
                        padding: UiRect::axes(Val::Px(12.0), Val::Px(4.0)),
                        ..default()
                    },
                    BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.55)),
                ));
            });
        }
        return;
    };
    let _ = entity;
    let blink = (time.elapsed_secs() * 3.0).fract() < 0.7;
    visibility.set_if_neq(if far && blink { Visibility::Inherited } else { Visibility::Hidden });
}

/// Что бот хочет от своего лунохода в этом кадре.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BotPlan {
    /// Куда ехать (x, z) и с какой долей газа; `None` — стоять.
    pub drive: Option<Vec2>,
    /// Куда целиться и стрелять ли.
    pub aim: Option<Vec3>,
    /// Чинить.
    pub repair: bool,
}

/// План бота: подбитый напарник ближе [`BOT_RESCUE_RANGE`] — к нему и чинить; иначе держаться
/// в [`BOT_KEEP`] от игрока у своего места `slot` и стрелять по ближайшему врагу в [`BOT_FIRE_RANGE`].
pub fn bot_plan(me: Vec3, leader: Option<Vec3>, slot: Vec2, downed: Option<Vec3>, enemy: Option<Vec3>) -> BotPlan {
    let flat = |v: Vec3| v.xz();
    if let Some(mate) = downed.filter(|m| flat(*m).distance(flat(me)) < BOT_RESCUE_RANGE) {
        let to = flat(mate) - flat(me);
        let close = to.length() < crate::repair::REVIVE_DISTANCE * 0.6;
        return BotPlan {
            drive: (!close).then(|| to.normalize_or_zero() * (to.length() / 6.0).clamp(0.4, 1.0)),
            aim: None,
            repair: close,
        };
    }
    let drive = leader.and_then(|leader| {
        let spot = flat(leader) + slot;
        let to = spot - flat(me);
        let from_leader = flat(me).distance(flat(leader));
        // Рядом с игроком — стоит; отстал — догоняет, тем быстрее, чем дальше.
        (from_leader > BOT_KEEP.1 || (to.length() > 3.0 && from_leader > BOT_KEEP.0))
            .then(|| to.normalize_or_zero() * (to.length() / 10.0).clamp(0.3, 1.0))
    });
    let aim = enemy.filter(|e| flat(*e).distance(flat(me)) <= BOT_FIRE_RANGE);
    BotPlan { drive, aim, repair: false }
}

/// Бот пишет ввод своего лунохода по [`bot_plan`]. Подбитый бот ничего не делает.
pub fn drive_bots(
    mut bots: Query<
        (&Transform, &Player, &mut PlayerInput, &CurrentWeapon, &Health, Has<Downed>),
        (With<Bot>, With<Rover>),
    >,
    leaders: Query<&Transform, (With<LocalPlayer>, With<Rover>, Without<Bot>)>,
    mates: Query<(Entity, &Transform), (With<Rover>, With<Downed>)>,
    enemies: Query<(&Transform, &Health), (With<Enemy>, Without<Rover>)>,
) {
    let leader = leaders.single().ok().map(|t| t.translation);
    for (transform, player, mut input, weapon, health, downed) in &mut bots {
        if downed || health.is_dead() {
            input.release();
            continue;
        }
        let me = transform.translation;
        let nearest_downed = mates
            .iter()
            .map(|(_, t)| t.translation)
            .min_by(|a, b| a.xz().distance(me.xz()).total_cmp(&b.xz().distance(me.xz())));
        let enemy = enemies
            .iter()
            .filter(|(_, h)| !h.is_dead())
            .map(|(t, _)| t.translation)
            .min_by(|a, b| a.xz().distance(me.xz()).total_cmp(&b.xz().distance(me.xz())));
        // Место у игрока: позади и по бокам, у каждого бота своё.
        let slot = crate::rover::start_offset(*player);
        let plan = bot_plan(me, leader, slot, nearest_downed, enemy);
        input.throttle = 0.0;
        input.turn = 0.0;
        input.drive = plan.drive.unwrap_or(Vec2::ZERO);
        if let Some(aim) = plan.aim {
            input.aim = aim;
        }
        input.firing = plan.aim.is_some();
        input.repair = plan.repair;
        input.select = (*weapon != CurrentWeapon::MachineGun).then_some(CurrentWeapon::MachineGun);
        input.weapon_step = 0;
        input.scroll = 0.0;
        input.cancel = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combat::{Damage, ROVER_MAX_HEALTH, Team};
    use crate::run::GameState;

    /// Урон, подбитие и конец забега без окна: шаг — полсекунды.
    fn death_app() -> App {
        let mut app = App::new();
        app.add_plugins(bevy::state::app::StatesPlugin)
            .init_state::<GameState>()
            .init_resource::<Time>()
            .init_resource::<DownedThisFrame>()
            .init_resource::<crate::run::Death>()
            .add_message::<Damage>()
            .add_message::<Died>()
            .add_message::<crate::explosion::Explosion>()
            .add_systems(
                Update,
                (crate::combat::apply_damage, finish_downed_team, stand_up, down_rovers, crate::run::watch_rover_death)
                    .chain(),
            );
        app.world_mut().resource_mut::<NextState<GameState>>().set(GameState::Playing);
        app.update();
        app
    }

    fn step(app: &mut App) {
        app.world_mut().resource_mut::<Time>().advance_by(std::time::Duration::from_millis(500));
        app.update();
    }

    fn kill(app: &mut App, target: Entity) {
        app.world_mut().write_message(Damage { target, amount: ROVER_MAX_HEALTH * 2.0, source_team: Team::Enemy, by: None });
    }

    fn state(app: &App) -> GameState {
        *app.world().resource::<State<GameState>>().get()
    }

    #[test]
    fn в_команде_луноход_подбит_а_забег_кончается_когда_подбиты_все() {
        let mut app = death_app();
        let first = app.world_mut().spawn((Rover, Health::new(ROVER_MAX_HEALTH), Visibility::default(), Transform::default())).id();
        let second = app.world_mut().spawn((Rover, Health::new(ROVER_MAX_HEALTH), Visibility::default(), Transform::default())).id();
        kill(&mut app, first);
        for _ in 0..4 {
            step(&mut app);
        }
        assert!(app.world().get::<Downed>(first).is_some());
        assert_eq!(state(&app), GameState::Playing);
        // Урон по подбитому не проходит: здоровье ноль, `Died` второй раз не приходит.
        kill(&mut app, first);
        step(&mut app);
        assert_eq!(state(&app), GameState::Playing);
        // Подбит последний — взрыв и через секунду конец забега.
        kill(&mut app, second);
        step(&mut app);
        assert!(app.world().get::<Downed>(second).is_none());
        assert_eq!(state(&app), GameState::Playing);
        for _ in 0..3 {
            step(&mut app);
        }
        assert_eq!(state(&app), GameState::GameOver);
    }

    #[test]
    fn подбитый_без_напарников_не_ждёт_вечно() {
        let mut app = death_app();
        let first = app.world_mut().spawn((Rover, Health::new(ROVER_MAX_HEALTH), Visibility::default(), Transform::default())).id();
        let second = app.world_mut().spawn((Rover, Health::new(ROVER_MAX_HEALTH), Visibility::default(), Transform::default())).id();
        kill(&mut app, first);
        step(&mut app);
        assert!(app.world().get::<Downed>(first).is_some());
        // Напарник ушёл из игры: его луноход убран, поднять подбитого некому.
        app.world_mut().despawn(second);
        for _ in 0..4 {
            step(&mut app);
        }
        assert_eq!(state(&app), GameState::GameOver);
    }

    #[test]
    fn одиночный_луноход_гибнет_как_раньше() {
        let mut app = death_app();
        let rover = app.world_mut().spawn((Rover, Health::new(ROVER_MAX_HEALTH), Visibility::default(), Transform::default())).id();
        kill(&mut app, rover);
        step(&mut app);
        assert!(app.world().get::<Downed>(rover).is_none());
        assert_eq!(*app.world().get::<Visibility>(rover).unwrap(), Visibility::Hidden);
        for _ in 0..3 {
            step(&mut app);
        }
        assert_eq!(state(&app), GameState::GameOver);
    }

    #[test]
    fn поводок_держит_луноходы_у_центра_группы() {
        let mut app = App::new();
        app.insert_resource(Terrain::new(3)).add_systems(Update, leash);
        let near = app.world_mut().spawn((Rover, Health::new(10.0), Transform::from_xyz(0.0, 0.0, 0.0))).id();
        let far = app.world_mut().spawn((Rover, Health::new(10.0), Transform::from_xyz(400.0, 0.0, 0.0))).id();
        app.update();
        let x = |e: Entity, app: &App| app.world().get::<Transform>(e).unwrap().translation.x;
        // Центр — 200 м; оба на окружности 150 м.
        assert!((x(far, &app) - 350.0).abs() < 1e-3, "{}", x(far, &app));
        assert!((x(near, &app) - 50.0).abs() < 1e-3, "{}", x(near, &app));
        // Один луноход — поводка нет.
        let mut solo = App::new();
        solo.insert_resource(Terrain::new(3)).add_systems(Update, leash);
        let alone = solo.world_mut().spawn((Rover, Health::new(10.0), Transform::from_xyz(400.0, 0.0, 0.0))).id();
        solo.update();
        assert_eq!(x(alone, &solo), 400.0);
    }

    #[test]
    fn поводок_возвращает_на_окружность_и_не_трогает_внутри() {
        let center = Vec2::ZERO;
        assert_eq!(leash_point(Vec2::new(100.0, 0.0), center, LEASH_RADIUS), None);
        let back = leash_point(Vec2::new(160.0, 0.0), center, LEASH_RADIUS).unwrap();
        assert!((back - Vec2::new(LEASH_RADIUS, 0.0)).length() < 1e-3);
    }

    #[test]
    fn бот_едет_к_игроку_стреляет_и_чинит_подбитого() {
        let me = Vec3::ZERO;
        // Игрок далеко — догоняет.
        let plan = bot_plan(me, Some(Vec3::new(0.0, 0.0, -40.0)), Vec2::ZERO, None, None);
        assert!(plan.drive.is_some_and(|d| d.y < -0.9));
        // Рядом с игроком — стоит.
        let plan = bot_plan(me, Some(Vec3::new(0.0, 0.0, -10.0)), Vec2::new(0.0, 10.0), None, None);
        assert_eq!(plan.drive, None);
        // Враг в 30 м — целится и стреляет; в 80 м — нет.
        let enemy = Vec3::new(30.0, 0.0, 0.0);
        assert_eq!(bot_plan(me, None, Vec2::ZERO, None, Some(enemy)).aim, Some(enemy));
        assert_eq!(bot_plan(me, None, Vec2::ZERO, None, Some(enemy * 3.0)).aim, None);
        // Подбитый напарник в 20 м — едет к нему, рядом — чинит и не стреляет.
        let plan = bot_plan(me, None, Vec2::ZERO, Some(Vec3::new(20.0, 0.0, 0.0)), Some(enemy));
        assert!(plan.drive.is_some() && !plan.repair && plan.aim.is_none());
        let plan = bot_plan(me, None, Vec2::ZERO, Some(Vec3::new(2.0, 0.0, 0.0)), Some(enemy));
        assert!(plan.drive.is_none() && plan.repair);
    }
}
