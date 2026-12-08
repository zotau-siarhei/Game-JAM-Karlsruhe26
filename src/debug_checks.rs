//! Сцены проверки без рук: забег идёт по сценарию, итог пишется в лог, по ходу — снимки.
//!
//! Запуск: `SPACE_GUARD_AUTOSTART=1 SPACE_GUARD_CHECK=<сцена> SPACE_GUARD_SHOT_DIR=/папка
//! CARGO_MANIFEST_DIR=$PWD ./target/release/space_guard --immortal`. Строки лога начинаются
//! с «Проверка», в конце игра закрывается сама.
//!
//! - `ruins` — луноход у посёлка: взрыв рядом с домом пугает жителей, потом посёлок сносится;
//!   луноход уезжает за 450 м и возвращается. В лог — жители по домам: живые, прячутся, в сцене.
//! - `trees` — взрыв у края качает дерево, взрыв рядом валит его, второй взрыв в кратере опускает
//!   пень и ствол; три взрыва у валуна — наклон к склону; надстреленный валун после отъезда
//!   и возвращения хранит здоровье.
//! - `alarm` — враги всех видов, один выезжает из дома; тревога на третьей ступени зовёт Службу,
//!   потом тревога сбрасывается и Служба уезжает. В лог — расстояния, линия прицела танков.
//! - `paths` — тропинки посёлков сверху: стартовый посёлок и два соседних, снимок каждого
//!   жители на тропинках.
//! - `lava_slope` — шахта прорыва на склоне горы (нужен `SPACE_GUARD_SEED=3`, та же расстановка, что
//!   в тесте `lava::tests::pit_on_slope`): шесть выстрелов мортиры пробивают кору, два выстрела
//!   в стенку ниже по склону опускают край ниже уровня лавы. Снимки сверху и сбоку после
//!   наполнения, в лог — замер `lava::Overhang`: сколько лавы за краем ямы и как высоко она там.
//! - `boss_dig` — босс в 20 м от лунохода получает восемь обычных ракет подряд, потом два снаряда мортиры
//!   под ноги. В лог — насколько босс опустился, зазор под ступнями и под туловищем (меньше нуля —
//!   ушли в землю) и глубина ямы под центром, потом гибель и кратер на её месте; снимки сбоку.
//! - `net` — сетевая игра на одном компьютере (хост и клиент через сервер комнат или `--host`/`--join`):
//!   60 с боя, сверка здоровья, врагов, рельефа, разрушенных домов и объектов, задержки (`net_check`).

use bevy::prelude::*;
use bevy::render::view::window::screenshot::{Screenshot, save_to_disk};

use crate::alarm::Alarm;
use crate::buildings::{House, Ruin};
use crate::combat::{Damage, Health, Team};
use crate::enemy::{Enemy, EnemyKind, HeavyTank, Mortarman, SpawnEnemy, SpawnPlace};
use crate::explosion::Explosion;
use crate::frame::GameSet;
use crate::interceptor::Interceptor;
use crate::props::{Prop, PropKind, PropStatus, Props, Remains};
use crate::residents::Resident;
use crate::rover::Rover;
use crate::run::GameState;
use crate::service::ServiceVehicle;
use crate::settlements::Settlements;
use crate::terrain::Terrain;

pub struct DebugChecksPlugin;

impl Plugin for DebugChecksPlugin {
    fn build(&self, app: &mut App) {
        let Ok(scene) = std::env::var("SPACE_GUARD_CHECK") else {
            return;
        };
        app.add_systems(Update, deadline.in_set(GameSet::Presentation));
        if net_check::active() {
            app.init_resource::<net_check::Blasts>()
                .init_resource::<net_check::StatsSeen>()
                .add_systems(
                    Update,
                    (net_check::record_blasts, net_check::record_stats, net_check::check).chain().in_set(GameSet::Presentation),
                )
                .add_systems(
                Update,
                net_check::drive.after(crate::coop::drive_bots).in_set(crate::player::InputWrite),
            );
            return;
        }
        let dir = std::env::var("SPACE_GUARD_SHOT_DIR").unwrap_or_else(|_| ".".into());
        app.insert_resource(Check {
            scene,
            dir,
            clock: 0.0,
            step: 0,
            anchor: Vec3::ZERO,
            away: Vec3::X,
            target: None,
            remains: None,
            shelter: None,
            finished: false,
        })
        .add_systems(
            Update,
            (tick, check_ruins, check_trees, check_alarm, check_paths, check_lava_slope, check_boss_dig)
                .chain()
                .after(crate::camera::follow_focus)
                .in_set(GameSet::Presentation),
        );
    }
}

#[derive(Resource)]
struct Check {
    scene: String,
    dir: String,
    /// Секунды забега.
    clock: f32,
    /// Сколько шагов сценария пройдено.
    step: u32,
    /// Точка сценария: центр посёлка, дерево, валун.
    anchor: Vec3,
    /// Направление от точки к луноходу.
    away: Vec3,
    /// Адрес проверяемого объекта: участок и номер.
    target: Option<(IVec2, usize)>,
    /// Здоровье валуна перед отъездом.
    remains: Option<f32>,
    /// Дом, к которому бегут жители.
    shelter: Option<Entity>,
    /// Выход уже запрошен.
    finished: bool,
}

impl Check {
    /// Шаг `n` наступил: сценарий дошёл до него и время пришло.
    fn at(&mut self, n: u32, time: f32) -> bool {
        if self.step == n && self.clock >= time {
            self.step += 1;
            return true;
        }
        false
    }

    /// Сценарий закончен: выход просится один раз — на iOS winit его не выполняет, и запрос
    /// каждый кадр засорял бы лог.
    fn finish(&mut self, exit: &mut MessageWriter<AppExit>) {
        if !self.finished {
            self.finished = true;
            info!("Проверка {}: закончена", self.scene);
            exit.write(AppExit::Success);
        }
    }

    fn shot(&self, commands: &mut Commands, name: &str) {
        let path = format!("{}/{}_{}.png", self.dir, self.scene, name);
        info!("Проверка: снимок {path}");
        commands
            .spawn(Screenshot::primary_window())
            .observe(save_to_disk(path));
    }
}

/// Сколько секунд от запуска сценарий может идти: самый долгий (`lava_slope`) — около двух минут забега.
const DEADLINE: f32 = 600.0;

/// Сценарий не дошёл до конца (не та сцена для режима, нет нужного лунохода): выход с ошибкой, а не
/// бесконечное ожидание.
fn deadline(time: Res<Time<Real>>, mut exit: MessageWriter<AppExit>, mut done: Local<bool>) {
    if !*done && time.elapsed_secs() > DEADLINE {
        *done = true;
        warn!("Проверка: не закончилась за {DEADLINE} с, выход с ошибкой");
        exit.write(AppExit::error());
    }
}

fn tick(time: Res<Time<Real>>, state: Res<State<GameState>>, mut check: ResMut<Check>) {
    if *state.get() == GameState::Playing {
        check.clock += time.delta_secs();
    }
}

/// Ставит луноход в точку на рельефе лицом к `look`.
fn place_rover(rover: &mut Transform, terrain: &Terrain, at: Vec3, look: Vec3) {
    rover.translation = Vec3::new(at.x, terrain.height_at(at.x, at.z) + 0.5, at.z);
    let d = (at - look).with_y(0.0).normalize_or(Vec3::Z);
    // Перёд лунохода — −Z: смотрит на `look`.
    rover.rotation = Quat::from_rotation_y(d.x.atan2(d.z));
}

fn blast(
    explosions: &mut MessageWriter<Explosion>,
    terrain: &Terrain,
    at: Vec3,
    radius: f32,
    power: f32,
) {
    explosions.write(Explosion {
        position: Vec3::new(at.x, terrain.height_at(at.x, at.z), at.z),
        radius,
        power,
        source_team: Team::Player,
        by: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn check_ruins(
    mut commands: Commands,
    mut check: ResMut<Check>,
    terrain: Res<Terrain>,
    settlements: Res<Settlements>,
    mut rover: Query<&mut Transform, With<Rover>>,
    houses: Query<(Entity, &House, &Transform), Without<Rover>>,
    ruins: Query<(&Ruin, &Transform), Without<Rover>>,
    residents: Query<(&Resident, &Transform), Without<Rover>>,
    mut damage: MessageWriter<Damage>,
    mut explosions: MessageWriter<Explosion>,
    mut exit: MessageWriter<AppExit>,
    mut deaths: MessageReader<crate::residents::ResidentDied>,
    mut dead: Local<u32>,
    mut ids: Local<Vec<crate::settlements::HouseId>>,
    service: Query<&ServiceVehicle>,
) {
    if !check.scene.starts_with("ruins") {
        return;
    }
    *dead += deaths.read().count() as u32;
    let Ok(mut rover) = rover.single_mut() else {
        return;
    };
    const VILLAGE: f32 = 45.0;
    let report = |check: &Check, ids: &[crate::settlements::HouseId], label: &str| {
        let c = check.anchor;
        let near = |p: Vec3| (p - c).with_y(0.0).length() < VILLAGE + 15.0;
        let house_count = houses
            .iter()
            .filter(|(_, _, t)| near(t.translation))
            .count();
        let ruin_ids: Vec<_> = ruins
            .iter()
            .filter(|(_, t)| near(t.translation))
            .map(|(r, _)| r.0)
            .collect();
        let people: Vec<&Resident> = residents
            .iter()
            .filter(|(_, t)| near(t.translation))
            .map(|(r, _)| r)
            .collect();
        let panicking = people.iter().filter(|r| r.is_panicking()).count();
        let chatting = people.iter().filter(|r| r.is_chatting()).count();
        info!(
            "Проверка ruins [{label}]: домов {house_count}, руин {}, жителей в сцене {} (паника {panicking}, болтают {chatting})",
            ruin_ids.len(),
            people.len()
        );
        info!(
            "Проверка ruins [{label}]:   погибло жителей с начала {}, машин Службы {}",
            *dead,
            service.iter().count()
        );
        for &id in ids {
            let Some(state) = settlements.house(id) else {
                continue;
            };
            let present = people.iter().filter(|r| r.home() == id).count();
            let expected = state.residents.saturating_sub(state.hiding);
            info!(
                "Проверка ruins [{label}]:   дом {id:?} {:?}: живых {}, прячутся {}, в сцене {present}{}",
                state.status,
                state.residents,
                state.hiding,
                if present as u8 == expected {
                    ""
                } else {
                    "  <-- НЕ СХОДИТСЯ"
                }
            );
        }
    };

    if check.at(0, 2.0) {
        let me = rover.translation;
        // Самый большой посёлок: дом, у которого больше всего соседей.
        let neighbours = |p: Vec3| {
            houses
                .iter()
                .filter(|(_, _, t)| t.translation.distance(p) < VILLAGE)
                .count()
        };
        let Some((_, _, nearest)) = houses
            .iter()
            .max_by_key(|(_, _, t)| neighbours(t.translation))
        else {
            check.step = 0;
            return;
        };
        check.anchor = nearest.translation;
        check.away = (me - check.anchor).with_y(0.0).normalize_or(Vec3::X);
        let at = check.anchor + check.away * 35.0;
        place_rover(&mut rover, &terrain, at, check.anchor);
        info!("Проверка ruins: посёлок у {:.0?}", check.anchor);
    } else if check.at(1, 7.0) {
        let c = check.anchor;
        *ids = houses
            .iter()
            .filter(|(_, _, t)| (t.translation - c).with_y(0.0).length() < VILLAGE)
            .map(|(_, h, _)| h.0)
            .collect();
        report(&check, &ids, "до");
        if check.scene == "ruins_all" {
            // Вариант: все дома рушатся разом, жители снаружи не успевают спрятаться.
            for (e, _, t) in &houses {
                if (t.translation - c).with_y(0.0).length() < VILLAGE {
                    damage.write(Damage {
                        target: e,
                        amount: 1.0e4,
                        source_team: Team::Player,
                        by: None,
                    });
                }
            }
            check.step = 5;
            return;
        }
        // Хлопок в стороне: жители бегут прятаться в ближайший дом.
        blast(
            &mut explosions,
            &terrain,
            check.anchor + check.away.cross(Vec3::Y) * 16.0,
            3.0,
            0.4,
        );
    } else if check.at(2, 7.15) {
        // Дом, к которому бегут жители (ближайший к ним), рушится, пока они не добежали.
        let c = check.anchor;
        let outside: Vec<Vec3> = residents
            .iter()
            .filter(|(_, t)| (t.translation - c).with_y(0.0).length() < VILLAGE + 15.0)
            .map(|(_, t)| t.translation)
            .collect();
        let mean = outside.iter().copied().sum::<Vec3>() / outside.len().max(1) as f32;
        check.shelter = houses
            .iter()
            .filter(|(_, _, t)| (t.translation - c).with_y(0.0).length() < VILLAGE)
            .min_by(|a, b| {
                a.2.translation
                    .distance_squared(mean)
                    .total_cmp(&b.2.translation.distance_squared(mean))
            })
            .map(|(e, _, _)| e);
        if let Some(shelter) = check.shelter {
            damage.write(Damage {
                target: shelter,
                amount: 1.0e4,
                source_team: Team::Player,
                by: None,
            });
        }
        report(&check, &ids, "испуг, укрытие рушится");
    } else if check.at(3, 9.0) {
        report(&check, &ids, "укрытие снесено +2 с");
    } else if check.at(4, 16.0) {
        report(&check, &ids, "укрытие снесено +9 с");
        let c = check.anchor;
        for (e, _, t) in &houses {
            if (t.translation - c).with_y(0.0).length() < VILLAGE {
                damage.write(Damage {
                    target: e,
                    amount: 1.0e4,
                    source_team: Team::Player,
                    by: None,
                });
            }
        }
    } else if check.at(5, 26.0) {
        report(&check, &ids, "весь посёлок снесён +10 с");
        check.shot(&mut commands, "1_after");
        // Кратер под руинами: руины должны опуститься на новую поверхность.
        if let Some((_, t)) = ruins.iter().next() {
            let p = t.translation;
            info!(
                "Проверка ruins [руины до взрыва]: y {:.2}, рельеф {:.2}",
                p.y,
                terrain.height_at(p.x, p.z)
            );
            blast(
                &mut explosions,
                &terrain,
                p,
                crate::mortar::EXPLOSION_RADIUS,
                crate::mortar::EXPLOSION_POWER,
            );
        }
    } else if check.at(6, 27.0) {
        for (_, t) in ruins.iter().take(1) {
            let p = t.translation;
            info!(
                "Проверка ruins [руины после взрыва]: y {:.2}, рельеф {:.2}",
                p.y,
                terrain.height_at(p.x, p.z)
            );
        }
        report(&check, &ids, "перед отъездом");
        let at = check.anchor + check.away * 450.0;
        place_rover(&mut rover, &terrain, at, check.anchor);
    } else if check.at(7, 35.0) {
        report(&check, &ids, "луноход за 450 м");
    } else if check.at(8, 36.0) {
        let at = check.anchor + check.away * 35.0;
        place_rover(&mut rover, &terrain, at, check.anchor);
    } else if check.at(9, 46.0) {
        report(&check, &ids, "вернулся");
        check.shot(&mut commands, "2_back");
    } else if check.at(10, 48.0) {
        check.finish(&mut exit);
    }
}

/// Наклон от вертикали, градусы.
fn tilt(rotation: Quat) -> f32 {
    (rotation * Vec3::Y).angle_between(Vec3::Y).to_degrees()
}

#[allow(clippy::too_many_arguments)]
fn check_trees(
    mut commands: Commands,
    mut check: ResMut<Check>,
    terrain: Res<Terrain>,
    mut props: ResMut<Props>,
    mut rover: Query<&mut Transform, With<Rover>>,
    objects: Query<(Entity, &Prop, &Transform, Option<&Health>), Without<Rover>>,
    remains: Query<(&Remains, &Transform), Without<Rover>>,
    mut damage: MessageWriter<Damage>,
    mut explosions: MessageWriter<Explosion>,
    mut exit: MessageWriter<AppExit>,
) {
    if check.scene != "trees" {
        return;
    }
    let Ok(mut rover) = rover.single_mut() else {
        return;
    };
    let r = crate::mortar::EXPLOSION_RADIUS;
    let power = crate::mortar::EXPLOSION_POWER;
    let find = |check: &Check| {
        let (chunk, index) = check.target?;
        objects
            .iter()
            .find(|(_, p, _, _)| p.chunk == chunk && p.index == index)
    };
    let remains_report = |check: &Check, label: &str| {
        let Some((chunk, index)) = check.target else {
            return;
        };
        for (rem, t) in &remains {
            if rem.chunk == chunk && rem.index == index {
                let ground = terrain.height_at(t.translation.x, t.translation.z);
                info!(
                    "Проверка trees [{label}]: {} y {:.2}, рельеф {:.2}, наклон {:.0}°",
                    if rem.stump { "пень" } else { "ствол" },
                    t.translation.y,
                    ground,
                    tilt(t.rotation)
                );
            }
        }
    };

    if check.at(0, 2.0) {
        let me = rover.translation;
        let tree = objects
            .iter()
            .filter(|(_, p, t, h)| {
                p.kind == PropKind::Tree && h.is_some() && t.translation.distance(me) > 12.0
            })
            .min_by(|a, b| {
                a.2.translation
                    .distance_squared(me)
                    .total_cmp(&b.2.translation.distance_squared(me))
            });
        let Some((_, prop, t, _)) = tree else {
            check.step = 0;
            return;
        };
        check.target = Some((prop.chunk, prop.index));
        check.anchor = t.translation;
        check.away = (me - check.anchor).with_y(0.0).normalize_or(Vec3::X);
        place_rover(
            &mut rover,
            &terrain,
            check.anchor + check.away * 22.0,
            check.anchor,
        );
        info!(
            "Проверка trees: дерево {:?} у {:.0?}",
            check.target, check.anchor
        );
    } else if check.at(1, 4.0) {
        // Край: дальше радиуса, ближе предела качания.
        let side = check.away.cross(Vec3::Y);
        blast(
            &mut explosions,
            &terrain,
            check.anchor + side * r * 1.35,
            r,
            power,
        );
    } else if (2..=5).contains(&check.step) {
        let times = [4.25, 4.6, 5.2, 6.5];
        let i = (check.step - 2) as usize;
        let step = check.step;
        if check.at(step, times[i]) {
            if let Some((_, _, t, h)) = find(&check) {
                info!(
                    "Проверка trees [качание +{:.2} с]: наклон {:.1}°, здоровье {:?}",
                    times[i] - 4.0,
                    tilt(t.rotation),
                    h.map(|h| h.current)
                );
            }
        }
    } else if check.at(6, 8.0) {
        let side = check.away.cross(Vec3::Y);
        blast(
            &mut explosions,
            &terrain,
            check.anchor + side * 2.0,
            r,
            power,
        );
    } else if check.at(7, 12.0) {
        if let Some((chunk, index)) = check.target {
            let status = props.get_mut(chunk, index).map(|s| s.status);
            info!(
                "Проверка trees [свален]: состояние {}",
                match status {
                    Some(PropStatus::Fallen(_)) => "Fallen",
                    Some(PropStatus::Intact) => "Intact",
                    Some(PropStatus::Destroyed) => "Destroyed",
                    None => "нет",
                }
            );
        }
        remains_report(&check, "свален");
        check.shot(&mut commands, "1_fallen");
    } else if check.at(8, 13.0) {
        let side = check.away.cross(Vec3::Y);
        blast(
            &mut explosions,
            &terrain,
            check.anchor + side * 2.0,
            r,
            power,
        );
    } else if check.at(9, 16.0) {
        remains_report(&check, "второй взрыв");
        check.shot(&mut commands, "2_second");
    } else if check.at(10, 17.0) {
        let me = rover.translation;
        let boulder = objects
            .iter()
            .filter(|(_, p, _, h)| p.kind == PropKind::Boulder && h.is_some())
            .min_by(|a, b| {
                a.2.translation
                    .distance_squared(me)
                    .total_cmp(&b.2.translation.distance_squared(me))
            });
        let Some((_, prop, t, h)) = boulder else {
            info!("Проверка trees: валуна рядом нет");
            check.step = 99;
            return;
        };
        check.target = Some((prop.chunk, prop.index));
        check.anchor = t.translation;
        check.away = (me - check.anchor).with_y(0.0).normalize_or(Vec3::X);
        place_rover(
            &mut rover,
            &terrain,
            check.anchor + check.away * 22.0,
            check.anchor,
        );
        info!(
            "Проверка trees: валун {:?} у {:.0?}, здоровье {:?}, наклон {:.0}°, низ над рельефом {:.2}",
            check.target,
            check.anchor,
            h.map(|h| h.current),
            tilt(t.rotation),
            t.translation.y - terrain.height_at(t.translation.x, t.translation.z)
        );
    } else if (11..=13).contains(&check.step) {
        let times = [19.0, 21.0, 23.0];
        let i = (check.step - 11) as usize;
        let step = check.step;
        if check.at(step, times[i]) {
            let angle = i as f32 * 2.1;
            let dir = Quat::from_rotation_y(angle) * check.away.cross(Vec3::Y);
            blast(
                &mut explosions,
                &terrain,
                check.anchor + dir * (r * 0.6),
                r,
                power,
            );
        }
    } else if check.at(14, 25.5) {
        match find(&check) {
            Some((_, _, t, h)) => {
                let p = t.translation;
                let normal = terrain.normal_at(p.x, p.z);
                let up = t.rotation * Vec3::Y;
                info!(
                    "Проверка trees [валун после трёх взрывов]: от вертикали {:.0}°, от нормали склона {:.0}°, склон {:.0}°, здоровье {:?}, низ над рельефом {:.2}",
                    tilt(t.rotation),
                    up.angle_between(normal).to_degrees(),
                    normal.angle_between(Vec3::Y).to_degrees(),
                    h.map(|h| h.current),
                    p.y - terrain.height_at(p.x, p.z)
                );
            }
            None => info!("Проверка trees [валун после трёх взрывов]: валуна нет (разрушен)"),
        }
        check.shot(&mut commands, "3_boulder");
    } else if check.at(15, 26.0) {
        if let Some((e, _, _, Some(h))) = find(&check) {
            let amount = h.current * 0.5;
            damage.write(Damage {
                target: e,
                amount,
                source_team: Team::Player,
                by: None,
            });
        }
    } else if check.at(16, 27.0) {
        let health = find(&check).and_then(|(_, _, _, h)| h.map(|h| h.current));
        check.remains = health;
        info!("Проверка trees [валун надстрелен]: здоровье {health:?}");
        let at = check.anchor + check.away * 450.0;
        place_rover(&mut rover, &terrain, at, check.anchor);
    } else if check.at(17, 35.0) {
        info!(
            "Проверка trees [луноход за 450 м]: валун в сцене {}",
            find(&check).is_some()
        );
        let at = check.anchor + check.away * 22.0;
        place_rover(&mut rover, &terrain, at, check.anchor);
    } else if check.at(18, 43.0) {
        let health = find(&check).and_then(|(_, _, _, h)| h.map(|h| h.current));
        info!(
            "Проверка trees [вернулся]: здоровье валуна {health:?}, было {:?}{}",
            check.remains,
            if health == check.remains {
                ""
            } else {
                "  <-- НЕ СХОДИТСЯ"
            }
        );
    } else if check.at(19, 44.0) || check.step == 99 {
        check.finish(&mut exit);
    }
}

#[allow(clippy::too_many_arguments)]
fn check_alarm(
    mut commands: Commands,
    mut check: ResMut<Check>,
    mut alarm: ResMut<Alarm>,
    settlements: Res<Settlements>,
    rover: Query<&Transform, With<Rover>>,
    houses: Query<(Entity, &House, &Transform), Without<Rover>>,
    enemies: Query<
        (
            Entity,
            &Transform,
            Has<Mortarman>,
            Option<&HeavyTank>,
            Has<Interceptor>,
        ),
        (With<Enemy>, Without<Rover>),
    >,
    service: Query<(Entity, &ServiceVehicle, &Transform), Without<Rover>>,
    mut spawn: MessageWriter<SpawnEnemy>,
    mut exit: MessageWriter<AppExit>,
    mut next_log: Local<f32>,
    mut door: Local<Option<(Entity, crate::settlements::HouseId)>>,
    mut last: Local<std::collections::HashMap<Entity, (Vec3, u32)>>,
) {
    if check.scene != "alarm" {
        return;
    }
    let Ok(me) = rover.single().map(|t| t.translation) else {
        return;
    };
    if check.at(0, 2.0) {
        let nearest = houses.iter().min_by(|a, b| {
            a.2.translation
                .distance_squared(me)
                .total_cmp(&b.2.translation.distance_squared(me))
        });
        if let Some((e, h, t)) = nearest {
            info!(
                "Проверка alarm: враг выезжает из дома {:?} в {:.0} м",
                h.0,
                t.translation.distance(me)
            );
            *door = Some((e, h.0));
            spawn.write(SpawnEnemy {
                place: SpawnPlace::House(e),
                kind: EnemyKind::RamShooter,
            });
        }
        for (i, kind) in [
            EnemyKind::Mortar,
            EnemyKind::HeavyTank,
            EnemyKind::LaserTank,
            EnemyKind::Interceptor,
        ]
        .into_iter()
        .enumerate()
        {
            spawn.write(SpawnEnemy {
                place: SpawnPlace::Edge {
                    angle: i as f32 * 1.6,
                },
                kind,
            });
        }
    } else if check.at(1, 5.0) {
        if let Some((e, id)) = *door {
            let state = settlements.house(id);
            info!(
                "Проверка alarm: дом после выезда — сущность {}, состояние {:?}, выбитая дверь {:?}",
                if houses.get(e).is_ok() {
                    "есть"
                } else {
                    "нет"
                },
                state.map(|s| s.status),
                state.and_then(|s| s.broken_door)
            );
        }
        alarm.add(30.0);
        info!(
            "Проверка alarm: тревога поднята до ступени {}",
            alarm.level()
        );
    } else if check.at(2, 40.0) {
        *alarm = Alarm::default();
        info!("Проверка alarm: тревога сброшена");
    }
    if check.step == 2 && check.clock >= 20.0 && check.remains.is_none() {
        check.remains = Some(0.0);
        check.shot(&mut commands, "1_ring");
    }
    if check.step == 3 && check.clock >= 58.0 {
        check.finish(&mut exit);
    }

    if check.step == 0 || check.clock < *next_log {
        return;
    }
    *next_log = check.clock + 2.0;
    let mut line = format!(
        "Проверка alarm [{:>4.0} с, ступень {}]:",
        check.clock,
        alarm.level()
    );
    // Сколько замеров подряд машина не сдвинулась больше чем на метр.
    let mut still = |e: Entity, p: Vec3| {
        let entry = last.entry(e).or_insert((p, 0));
        entry.1 = if entry.0.distance(p) < 1.0 {
            entry.1 + 1
        } else {
            0
        };
        entry.0 = p;
        entry.1
    };
    for (e, t, mortar, tank, interceptor) in &enemies {
        let d = t.translation.distance(me);
        let stuck = still(e, t.translation);
        let in_house = houses.iter().any(|(_, h, _)| {
            settlements
                .house(h.0)
                .is_some_and(|s| s.footprint().distance(t.translation.xz()) < 0.5)
        });
        let name = if mortar {
            "мортира"
        } else if let Some(tank) = tank {
            if tank.arm == crate::enemy::TankArm::Laser {
                "лазер-танк"
            } else {
                "ракет-танк"
            }
        } else if interceptor {
            "перехватчик"
        } else {
            "таранщик"
        };
        let aim = tank.is_some_and(|t| t.aiming());
        line += &format!(
            " {name} {d:.0} м{}{}{};",
            if aim { " ЦЕЛИТСЯ" } else { "" },
            if in_house { " В ДОМЕ" } else { "" },
            if stuck >= 3 && d > 25.0 {
                format!(" СТОИТ {}с @{:.0?}", stuck * 2, t.translation.xz())
            } else {
                String::new()
            }
        );
    }
    let ring: Vec<String> = service
        .iter()
        .map(|(e, v, t)| {
            let stuck = still(e, t.translation);
            format!(
                "{:.0}{}{}",
                t.translation.distance(me),
                if v.is_leaving() { "↗" } else { "" },
                if stuck >= 3 && v.is_leaving() {
                    format!(" СТОИТ {}с @{:.0?}", stuck * 2, t.translation.xz())
                } else {
                    String::new()
                }
            )
        })
        .collect();
    line += &format!(" | Служба {}: [{}]", ring.len(), ring.join(" "));
    info!("{line}");
}

/// Тропинки сверху: луноход у посёлка, камера над его серединой, снимок; потом следующий посёлок.
fn check_paths(
    mut commands: Commands,
    mut check: ResMut<Check>,
    terrain: Res<Terrain>,
    mut settlements: ResMut<Settlements>,
    mut rover: Query<&mut Transform, With<Rover>>,
    mut camera: Query<&mut Transform, (With<crate::camera::GameCamera>, Without<Rover>)>,
    mut villages: Local<Vec<Vec2>>,
    mut exit: MessageWriter<AppExit>,
) {
    if check.scene != "paths" {
        return;
    }
    let Ok(mut rover) = rover.single_mut() else {
        return;
    };
    if villages.is_empty() && check.clock > 1.0 {
        // Посёлки ближе всего к старту: стартовый и ещё два.
        let mut found: Vec<Vec2> = Vec::new();
        for r in 1..=3 {
            for z in -r..=r {
                for x in -r..=r {
                    let coord = IVec2::new(x, z);
                    let houses = &settlements.region(coord, &terrain).houses;
                    if houses.len() >= 3 {
                        let c = houses.iter().map(|h| h.position).sum::<Vec2>() / houses.len() as f32;
                        if !found.iter().any(|f| f.distance(c) < 1.0) {
                            found.push(c);
                        }
                    }
                }
            }
        }
        found.sort_by(|a, b| a.length().total_cmp(&b.length()));
        found.truncate(3);
        info!("Проверка paths: посёлков {}", found.len());
        *villages = found;
    }
    if villages.is_empty() {
        return;
    }
    // Каждый посёлок: 4 с на подгрузку и снимок сверху, через 10 с — ближе, жители гуляют.
    const SPAN: f32 = 15.0;
    let index = (check.step / 3) as usize;
    if index >= villages.len() {
        if check.clock > 1.0 + SPAN * villages.len() as f32 {
            check.finish(&mut exit);
        }
        return;
    }
    let c = villages[index];
    let begin = 1.0 + SPAN * index as f32;
    let step = index as u32 * 3;
    if check.at(step, begin) {
        let at = Vec3::new(c.x + 30.0, 0.0, c.y + 30.0);
        place_rover(&mut rover, &terrain, at, Vec3::new(c.x, 0.0, c.y));
    }
    let close = check.step > step + 1;
    if let Ok(mut cam) = camera.single_mut() {
        let h = terrain.height_at(c.x, c.y);
        let (up, back) = if close { (34.0, 10.0) } else { (68.0, 14.0) };
        *cam = Transform::from_xyz(c.x, h + up, c.y + back).looking_at(Vec3::new(c.x, h, c.y), Vec3::NEG_Z);
    }
    if check.at(step + 1, begin + 4.0) {
        check.shot(&mut commands, &format!("village_{index}"));
    }
    if check.at(step + 2, begin + 14.0) {
        check.shot(&mut commands, &format!("village_{index}_close"));
    }
}

/// Место ямы сцены `lava_slope` при сиде 3: склон горы (уклон около 0,73).
const LAVA_PIT: Vec2 = Vec2::new(20.0, -110.0);

/// Сцена `lava_slope`: лава из прорубленной ямы на склоне.
#[allow(clippy::too_many_arguments)]
fn check_lava_slope(
    mut commands: Commands,
    mut check: ResMut<Check>,
    terrain: Res<Terrain>,
    pools: Res<crate::lava::LavaPools>,
    mut explosions: MessageWriter<Explosion>,
    mut rover: Query<&mut Transform, With<Rover>>,
    mut camera: Query<&mut Transform, (With<crate::camera::GameCamera>, Without<Rover>)>,
    trees: Query<(&Prop, &GlobalTransform, &Health)>,
    mut exit: MessageWriter<AppExit>,
) {
    if check.scene != "lava_slope" {
        return;
    }
    let Ok(mut rover) = rover.single_mut() else {
        return;
    };
    let p = LAVA_PIT;
    let h = |dx: f32, dz: f32| terrain.original_height((p.x + dx) as i32, (p.y + dz) as i32);
    let down = -Vec2::new(h(5.0, 0.0) - h(-5.0, 0.0), h(0.0, 5.0) - h(0.0, -5.0)).normalize_or(Vec2::X);
    let pit = Vec3::new(p.x, 0.0, p.y);
    let down3 = Vec3::new(down.x, 0.0, down.y);
    let mortar = |explosions: &mut MessageWriter<Explosion>, at: Vec3| {
        blast(explosions, &terrain, at, crate::mortar::EXPLOSION_RADIUS, crate::mortar::EXPLOSION_POWER);
    };
    if check.at(0, 1.0) {
        if terrain.seed() != 3 {
            warn!("Проверка lava_slope: сид {}, а расстановка подобрана под сид 3", terrain.seed());
        }
        info!("Проверка lava_slope: яма {p}, вниз по склону {down}");
        // Луноход выше по склону, лицом к яме: лава туда не дойдёт.
        place_rover(&mut rover, &terrain, pit - down3 * 25.0, pit);
    }
    // Шесть выстрелов мортиры в яму раз в секунду: на шестом кора пробита.
    for i in 0..6 {
        if check.at(1 + i, 4.0 + i as f32) {
            mortar(&mut explosions, pit);
        }
    }
    // Два выстрела в стенку ниже по склону.
    for i in 0..2 {
        if check.at(7 + i, 11.0 + i as f32) {
            mortar(&mut explosions, pit + down3 * 7.0);
        }
    }
    // Камера: сверху над серединой склона, на втором снимке — сбоку, поперёк склона.
    let side = check.step == 10 || check.step == 12 || check.step == 14;
    if let Ok(mut cam) = camera.single_mut() {
        let mid = pit + down3 * 18.0;
        let look = Vec3::new(mid.x, terrain.height_at(mid.x, mid.z), mid.z);
        *cam = if side {
            let across = Vec3::new(-down.y, 0.0, down.x);
            Transform::from_translation(look + across * 60.0 + Vec3::Y * 25.0).looking_at(look, Vec3::Y)
        } else {
            Transform::from_translation(look + Vec3::new(0.0, 80.0, 14.0)).looking_at(look, Vec3::NEG_Z)
        };
    }
    // Целые деревья в горячей лаве и у её края (2 м): они должны гореть.
    let standing = || {
        let alive = || trees.iter().filter(|(p, _, h)| p.kind == PropKind::Tree && !h.is_dead());
        let inside = alive().filter(|(_, t, _)| pools.lava_at(t.translation().x, t.translation().z).is_some()).count();
        let edge = alive().filter(|(_, t, _)| pools.near(t.translation().xz(), 2.0)).count();
        (inside, edge)
    };
    // Наполнение — 6 с после прорыва.
    if check.at(9, 20.0) {
        info!("Проверка lava_slope: целых деревьев в лаве {}, у края {}", standing().0, standing().1);
        for (i, o) in pools.overhangs(&terrain).iter().enumerate() {
            info!(
                "Проверка lava_slope: озеро {i}: ячеек {}, за краем ямы {} (толще 1 м: {}), толщина за краем до {:.1} м, \
                 выше исходного склона на {:.1} м, дальняя ячейка {:.0} м, на нетронутой земле {} ячеек толщиной до {:.1} м",
                o.cells, o.outside, o.thick, o.max_thickness, o.above_surface, o.reach, o.intact, o.intact_thickness
            );
        }
        info!("Проверка lava_slope: (поверхность у прорыва, цель, горячих ячеек, сетка) {:?}", pools.summary());
        check.shot(&mut commands, "top");
    }
    if check.at(10, 21.0) {
        check.shot(&mut commands, "side");
    }
    // Через минуту поток остановился и застыл.
    if check.at(11, 75.0) {
        info!("Проверка lava_slope через минуту: целых деревьев в лаве {}, у края {}", standing().0, standing().1);
        for (i, o) in pools.overhangs(&terrain).iter().enumerate() {
            info!(
                "Проверка lava_slope через минуту: озеро {i}: за краем ямы {}, дальняя ячейка {:.0} м, на нетронутой земле {} ячеек толщиной до {:.1} м",
                o.outside, o.reach, o.intact, o.intact_thickness
            );
        }
        check.shot(&mut commands, "late_top");
    }
    if check.at(12, 76.0) {
        check.shot(&mut commands, "late_side");
    }
    // Через две минуты источник исчерпан, поток стоит и застыл коркой.
    if check.at(13, 120.0) {
        let crust = pools.crust_cells();
        info!("Проверка lava_slope через две минуты: горячих ячеек {}, застывших {crust}", pools.cells().count());
        check.shot(&mut commands, "cooled_top");
    }
    if check.at(14, 121.0) {
        check.shot(&mut commands, "cooled_side");
    }
    if check.at(15, 123.0) {
        check.finish(&mut exit);
    }
}

/// Сцена `boss_dig`: босс под обстрелом не зарывается.
#[allow(clippy::too_many_arguments)]
fn check_boss_dig(
    mut commands: Commands,
    mut check: ResMut<Check>,
    terrain: Res<Terrain>,
    mut rover: Query<&mut Transform, With<Rover>>,
    mut bosses: Query<
        (Entity, &Transform, &mut Health, &crate::vehicle::GroundVehicle),
        (With<crate::boss::Boss>, Without<Rover>),
    >,
    mut camera: Query<&mut Transform, (With<crate::camera::GameCamera>, Without<Rover>, Without<crate::boss::Boss>)>,
    mut spawn: MessageWriter<crate::boss::SpawnBoss>,
    mut rockets: MessageWriter<crate::rockets::FireRocket>,
    mut explosions: MessageWriter<Explosion>,
    mut damage: MessageWriter<Damage>,
    mut exit: MessageWriter<AppExit>,
) {
    if check.scene != "boss_dig" {
        return;
    }
    let Ok(mut rover) = rover.single_mut() else {
        return;
    };
    if check.at(0, 1.0) {
        spawn.write(crate::boss::SpawnBoss);
    }
    if check.at(18, 15.0) {
        let p = check.anchor;
        let dug = terrain.original_height(p.x.round() as i32, p.z.round() as i32) - terrain.height_at(p.x, p.z);
        info!("Проверка boss_dig: после гибели на её месте вырыто {dug:.2} м");
        check.shot(&mut commands, "death");
    }
    if check.at(19, 16.0) {
        check.finish(&mut exit);
    }
    let Ok((entity, boss, mut health, vehicle)) = bosses.single_mut() else {
        return;
    };
    let at = boss.translation;
    let report = |name: &str, anchor: Vec3| {
        let ground = |x: f32, z: f32| terrain.height_at(x, z);
        let (feet, hull) = crate::boss::STANCE.gaps(ground, at, boss.rotation, vehicle.ride_height);
        let dug = terrain.original_height(at.x.round() as i32, at.z.round() as i32) - ground(at.x, at.z);
        info!(
            "Проверка boss_dig [{name}]: босс опустился на {:.2} м, зазор ступней {feet:.2} м, туловища {hull:.2} м, \
             под центром вырыто {dug:.2} м, ушёл от места на {:.1} м, здоровье {:.0}",
            anchor.y - at.y,
            anchor.xz().distance(at.xz()),
            health.current,
        );
    };
    // Свежее место в стороне от кратера высадки: там босс и стоит, пока луноход ближе 24 м.
    if check.at(1, 5.0) {
        health.max = 1.0e5;
        health.current = 1.0e5;
        let place = at + Vec3::new(30.0, 0.0, 0.0);
        commands.queue(move |world: &mut World| {
            let height = world.resource::<Terrain>().height_at(place.x, place.z);
            let mut query = world.query_filtered::<&mut Transform, With<crate::boss::Boss>>();
            for mut transform in query.iter_mut(world) {
                transform.translation = place.with_y(height + 3.4);
            }
        });
        place_rover(&mut rover, &terrain, place + Vec3::new(0.0, 0.0, 20.0), place);
        return;
    }
    if check.at(2, 5.5) {
        check.anchor = at;
        report("до стрельбы", at);
        check.shot(&mut commands, "before");
    }
    let anchor = check.anchor;
    for i in 0..8 {
        if check.at(3 + i, 5.8 + 0.25 * i as f32) {
            rockets.write(crate::rockets::FireRocket {
                origin: rover.translation + Vec3::Y,
                target: at,
                team: Team::Player,
                by: None,
            });
        }
    }
    if check.at(11, 8.4) {
        report("восемь ракет", anchor);
    }
    if check.at(12, 9.4) {
        check.shot(&mut commands, "rockets");
    }
    for i in 0..2 {
        if check.at(13 + i, 9.8 + 0.3 * i as f32) {
            blast(&mut explosions, &terrain, at, crate::mortar::EXPLOSION_RADIUS, crate::mortar::EXPLOSION_POWER);
        }
    }
    if check.at(15, 10.4) {
        report("ещё два снаряда мортиры", anchor);
    }
    if check.at(16, 11.2) {
        check.shot(&mut commands, "mortar");
    }
    if check.at(17, 11.6) {
        check.anchor = at;
        let dug = terrain.original_height(at.x.round() as i32, at.z.round() as i32) - terrain.height_at(at.x, at.z);
        info!("Проверка boss_dig: перед гибелью под боссом вырыто {dug:.2} м");
        health.current = 0.1;
        damage.write(Damage {
            target: entity,
            amount: 1.0e5,
            source_team: Team::Player,
            by: None,
        });
    }
    if check.step >= 2
        && let Ok(mut cam) = camera.single_mut()
    {
        let look = Vec3::new(at.x, anchor.y, at.z);
        *cam = Transform::from_translation(look + Vec3::new(17.0, 7.0, 6.0)).looking_at(look - Vec3::Y, Vec3::Y);
    }
}

/// Сцена `net` (`net-coop` 9.1): хост и клиент на одном компьютере, у каждого свой луноход едет кругом
/// и стреляет по ближайшему врагу; хост ставит врагов, валит деревья взрывами, рушит дома и лечит
/// луноходы, чтобы забег дожил до конца. На 60-й секунде забега хост пишет сводку в
/// `SPACE_GUARD_SHOT_DIR/net_host.json`; клиент — свою на [`NET_CLIENT_LAG`] позже (события хоста
/// успели дойти), сверяет и пишет итог «Проверка net: совпадает» или что разошлось, и задержки:
/// свой луноход клиента у хоста и луноход хоста у клиента — по истории положений и часам компьютера.
mod net_check {
    use std::collections::{HashMap, HashSet};

    use bevy::prelude::*;
    use serde::{Deserialize, Serialize};

    use crate::buildings::House;
    use crate::combat::{Damage, Heal, Health, SurvivalTime, Team};
    use crate::enemy::{Enemy, EnemyKind, SpawnEnemy, SpawnPlace};
    use crate::explosion::Explosion;
    use crate::netplay::{NetHold, NetRole};
    use crate::player::{LocalPlayer, Player, PlayerInput};
    use crate::props::{Prop, PropKind, Props};
    use crate::rover::Rover;
    use crate::run::GameState;
    use crate::settlements::Settlements;
    use crate::terrain::Terrain;
    use crate::weapons::CurrentWeapon;

    /// Секунда забега, на которой сверяются хост и клиент.
    const NET_AT: f32 = 60.0;
    /// Клиент пишет сводку позже хоста: события и снимки хоста до [`NET_AT`] успели дойти.
    pub const NET_CLIENT_LAG: f32 = 0.8;
    /// Сетка высот для сверки рельефа: от −120 до 120 м с шагом 2 м.
    const GRID_HALF: i32 = 60;
    const GRID_STEP: f32 = 2.0;
    /// Расхождение высоты, которое колеями не объяснить, м.
    const CRATER_DIFF: f32 = 0.4;

    /// Сводка одного устройства.
    #[derive(Serialize, Deserialize, Default)]
    pub struct Summary {
        survival: f32,
        health: Vec<(u8, f32)>,
        enemies: usize,
        houses: Vec<(i32, i32, usize)>,
        /// Участок и разрушенные в нём объекты: номер, `F`/`D`, x, z.
        props: Vec<(i32, i32, Vec<(usize, char, f32, f32)>)>,
        heights: Vec<f32>,
        /// Положения луноходов раз в 50 мс: время компьютера, мс, игрок, x, z.
        history: Vec<(u64, u8, f32, f32)>,
        /// Взрывы и траншеи последних секунд: x, z, радиус. Рельеф вокруг них не сверяется — хост и
        /// клиент пишут сводку в разные моменты.
        #[serde(default)]
        recent: Vec<(f32, f32, f32)>,
        /// Счёт игроков в каждой контрольной точке: номер точки (`tick`) и счёт строкой.
        #[serde(default)]
        stats: Vec<(u32, String)>,
    }

    /// Счёт игроков по контрольным точкам, отправленным (хост) или применённым (клиент).
    #[derive(Resource, Default)]
    pub struct StatsSeen(Vec<(u32, String)>);

    pub fn record_stats(
        #[cfg(not(target_arch = "wasm32"))] last: Option<Res<crate::net::checkpoint::LastCheckpoint>>,
        #[cfg(not(target_arch = "wasm32"))] mut seen: ResMut<StatsSeen>,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(point) = last.as_ref().and_then(|last| last.0.as_ref())
            && seen.0.last().is_none_or(|(tick, _)| *tick != point.tick)
        {
            let stats = crate::player_stats::PlayerStats::from_wire(&point.stats);
            seen.0.push((point.tick, crate::net::lobby::stats_line(&stats)));
        }
    }

    /// Взрывы и траншеи забега: секунда забега, x, z, радиус.
    #[derive(Resource, Default)]
    pub struct Blasts(Vec<(f32, f32, f32, f32)>);

    pub fn record_blasts(
        survival: Res<SurvivalTime>,
        mut blasts: ResMut<Blasts>,
        mut explosions: MessageReader<Explosion>,
        mut cuts: MessageReader<crate::laser::LaserCut>,
    ) {
        let t = survival.0;
        for e in explosions.read() {
            blasts.0.push((t, e.position.x, e.position.z, e.radius));
        }
        for c in cuts.read() {
            // Траншея — кругами вдоль отрезка.
            let n = (c.from.distance(c.to) / 3.0).ceil().max(1.0) as usize;
            for i in 0..=n {
                let p = c.from.lerp(c.to, i as f32 / n as f32);
                blasts.0.push((t, p.x, p.y, c.half_width + 2.0));
            }
        }
    }

    #[derive(Default)]
    pub struct Progress {
        history: Vec<(u64, u8, f32, f32)>,
        last_sample: u64,
        done: bool,
        /// Хост закрывается в этот момент (часы компьютера, мс): клиент успел сверить.
        exit_at: Option<u64>,
        enemies_at: u32,
        blasts: u32,
        ruins: u32,
        heals: u32,
    }

    fn wall_ms() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
    }

    pub fn active() -> bool {
        std::env::var("SPACE_GUARD_CHECK").is_ok_and(|scene| scene == "net")
    }

    /// Свой луноход едет кругом радиуса 12 м вокруг места старта и стреляет по ближайшему врагу.
    pub fn drive(
        state: Res<State<GameState>>,
        hold: Option<Res<NetHold>>,
        mut rover: Query<(&Transform, &mut PlayerInput), With<LocalPlayer>>,
        enemies: Query<(&Transform, &Health), (With<Enemy>, Without<LocalPlayer>)>,
        mut center: Local<Option<Vec2>>,
    ) {
        if *state.get() != GameState::Playing || hold.is_some_and(|hold| hold.0) {
            return;
        }
        let Ok((transform, mut input)) = rover.single_mut() else {
            return;
        };
        let me = transform.translation.xz();
        let c = *center.get_or_insert(me + Vec2::new(-12.0, 0.0));
        let r = me - c;
        let tangent = Vec2::new(-r.y, r.x).normalize_or_zero();
        let radial = -r.normalize_or_zero() * ((r.length() - 12.0) / 12.0).clamp(-1.0, 1.0);
        input.throttle = 0.0;
        input.turn = 0.0;
        input.drive = (tangent + radial).normalize_or_zero() * 0.6;
        let target = enemies
            .iter()
            .filter(|(_, h)| !h.is_dead())
            .map(|(t, _)| t.translation)
            .filter(|p| p.xz().distance(me) < 35.0)
            .min_by(|a, b| a.xz().distance(me).total_cmp(&b.xz().distance(me)));
        if let Some(target) = target {
            input.aim = target;
        }
        input.firing = target.is_some();
        input.select = Some(CurrentWeapon::MachineGun);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn check(
        mut local: Local<Progress>,
        game: Res<State<GameState>>,
        role: Option<Res<NetRole>>,
        survival: Res<SurvivalTime>,
        rovers: Query<(Entity, &Player, &Transform, &Health), With<Rover>>,
        enemies: Query<&Health, With<Enemy>>,
        trees: Query<(&Prop, &Transform, Option<&Health>)>,
        houses: Query<(Entity, &Transform, &Health), With<House>>,
        props: Res<Props>,
        settlements: Res<Settlements>,
        terrain: Res<Terrain>,
        (mut spawn, mut explosions, mut damage, mut heal): (
            MessageWriter<SpawnEnemy>,
            MessageWriter<Explosion>,
            MessageWriter<Damage>,
            MessageWriter<Heal>,
        ),
        mut exit: MessageWriter<AppExit>,
        (blasts, stats_seen): (Res<Blasts>, Res<StatsSeen>),
    ) {
        let st = &mut *local;
        if st.exit_at.is_some_and(|at| wall_ms() >= at) {
            st.exit_at = None;
            exit.write(AppExit::Success);
            return;
        }
        let role = role.map_or(NetRole::Offline, |r| *r);
        if st.done || role == NetRole::Offline || !matches!(game.get(), GameState::Playing | GameState::Paused) {
            return;
        }
        let t = survival.0;
        let now = wall_ms();
        if now >= st.last_sample + 50 {
            st.last_sample = now;
            for (_, player, transform, _) in &rovers {
                st.history.push((now, player.0, transform.translation.x, transform.translation.z));
            }
        }
        let positions: Vec<Vec3> = {
            let mut list: Vec<_> = rovers.iter().map(|(_, p, tr, _)| (p.0, tr.translation)).collect();
            list.sort_by_key(|(p, _)| *p);
            list.into_iter().map(|(_, p)| p).collect()
        };
        if role == NetRole::Host && !positions.is_empty() {
            let ground = |p: Vec3| Vec3::new(p.x, terrain.height_at(p.x, p.z), p.z);
            // Враги у каждого лунохода на 3-й и 30-й секунде.
            for (k, at) in [3.0, 30.0].into_iter().enumerate() {
                if st.enemies_at == k as u32 && t >= at {
                    st.enemies_at += 1;
                    for (i, p) in positions.iter().enumerate() {
                        for (j, kind) in [EnemyKind::RamShooter, EnemyKind::Mortar].into_iter().enumerate() {
                            let a = (i * 2 + j) as f32 * 1.7 + k as f32;
                            let place = SpawnPlace::Point(ground(*p + Vec3::new(a.cos(), 0.0, a.sin()) * 28.0));
                            spawn.write(SpawnEnemy { place, kind });
                        }
                    }
                }
            }
            // Раз в 4 с — взрыв у ближайшего стоящего дерева очередного лунохода.
            if t >= 6.0 + st.blasts as f32 * 4.0 && t < NET_AT - 1.0 {
                let me = positions[st.blasts as usize % positions.len()];
                st.blasts += 1;
                let tree = trees
                    .iter()
                    .filter(|(p, _, h)| p.kind == PropKind::Tree && h.is_some_and(|h| !h.is_dead()))
                    .map(|(_, tr, _)| tr.translation)
                    .filter(|p| p.xz().distance(me.xz()) > 6.0)
                    .min_by(|a, b| a.xz().distance(me.xz()).total_cmp(&b.xz().distance(me.xz())));
                if let Some(tree) = tree.filter(|p| p.xz().distance(me.xz()) < 45.0) {
                    explosions.write(Explosion { position: ground(tree + Vec3::X), radius: 3.5, power: 1.2, source_team: Team::Player, by: None });
                }
            }
            // Раз в 15 с — ближайший к очередному луноходу дом рушится.
            if t >= 10.0 + st.ruins as f32 * 15.0 && t < NET_AT - 2.0 {
                let me = positions[st.ruins as usize % positions.len()];
                st.ruins += 1;
                let house = houses
                    .iter()
                    .filter(|(_, _, h)| !h.is_dead())
                    .min_by(|a, b| a.1.translation.distance(me).total_cmp(&b.1.translation.distance(me)));
                if let Some((house, _, health)) = house.filter(|(_, tr, _)| tr.translation.xz().distance(me.xz()) < 150.0) {
                    damage.write(Damage { target: house, amount: health.max * 2.0, source_team: Team::Player, by: None });
                }
            }
            // Раз в 10 с (на 5-й, 15-й…) — луноходы здоровы: забег доживает до сверки, а лечение не
            // попадает между сводками хоста и клиента.
            if t >= 5.0 + st.heals as f32 * 10.0 {
                st.heals += 1;
                for (entity, ..) in &rovers {
                    heal.write(Heal { target: entity, amount: 10_000.0 });
                }
            }
        }
        let host = role == NetRole::Host;
        let due = if host { NET_AT } else { NET_AT + NET_CLIENT_LAG };
        if t < due {
            return;
        }
        st.done = true;
        let dir = std::env::var("SPACE_GUARD_SHOT_DIR").unwrap_or_else(|_| ".".into());
        let summary = Summary {
            survival: t,
            health: rovers.iter().map(|(_, p, _, h)| (p.0, h.current)).collect(),
            enemies: enemies.iter().filter(|h| !h.is_dead()).count(),
            houses: settlements.destroyed().map(|id| (id.region.x, id.region.y, id.index)).collect(),
            props: props
                .broken()
                .map(|(c, list)| (c.x, c.y, list.into_iter().map(|(i, k, at)| (i, k, at.x, at.y)).collect()))
                .collect(),
            heights: (-GRID_HALF..=GRID_HALF)
                .flat_map(|z| (-GRID_HALF..=GRID_HALF).map(move |x| (x, z)))
                .map(|(x, z)| terrain.height_at(x as f32 * GRID_STEP, z as f32 * GRID_STEP))
                .collect(),
            history: std::mem::take(&mut st.history),
            recent: blasts.0.iter().filter(|b| b.0 > t - 2.5).map(|b| (b.1, b.2, b.3)).collect(),
            stats: stats_seen.0.clone(),
        };
        let name = if host { "net_host.json" } else { "net_client.json" };
        let path = format!("{dir}/{name}");
        match serde_json::to_string(&summary).map(|text| std::fs::write(&path, text)) {
            Ok(Ok(())) => info!("Проверка net: сводка {path} на {t:.1} с"),
            _ => warn!("Проверка net: сводку {path} записать не удалось"),
        }
        if host {
            // Хост ждёт, пока клиент сверится, и закрывается: клиент не должен увидеть ухода хоста раньше.
            st.exit_at = Some(wall_ms() + 8_000);
            return;
        }
        let host_path = format!("{dir}/net_host.json");
        // Сводка этого забега, а не прошлого прогона: записана меньше `t` секунд назад.
        let fresh = |path: &str| {
            std::fs::metadata(path).and_then(|meta| meta.modified()).is_ok_and(|modified| {
                std::time::SystemTime::now().duration_since(modified).map_or(true, |age| age.as_secs_f32() < t)
            })
        };
        let host: Option<Summary> = (0..50).find_map(|_| {
            let found = fresh(&host_path)
                .then(|| std::fs::read_to_string(&host_path).ok().and_then(|text| serde_json::from_str(&text).ok()))
                .flatten();
            if found.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            found
        });
        // Расхождение и отсутствие сводки — код ошибки: скрипт прогона видит итог без чтения лога.
        let matched = match host {
            Some(host) => report(&host, &summary),
            None => {
                warn!("Проверка net: свежей сводки хоста {host_path} нет");
                false
            }
        };
        exit.write(if matched { AppExit::Success } else { AppExit::error() });
    }

    /// Сверка: что разошлось — строками в лог, итог одной строкой; `true` — совпадает.
    fn report(host: &Summary, client: &Summary) -> bool {
        let mut problems = Vec::new();
        // Здоровье: клиент видит его снимками, на задержку показа позже.
        for (player, h) in &host.health {
            match client.health.iter().find(|(p, _)| p == player) {
                Some((_, c)) if (h - c).abs() <= 0.2 * crate::combat::ROVER_MAX_HEALTH => {}
                other => problems.push(format!("здоровье игрока {player}: хост {h:.0}, клиент {:?}", other.map(|(_, c)| *c))),
            }
        }
        info!("Проверка net: здоровье хост {:?}, клиент {:?}", host.health, client.health);
        let enemies = host.enemies.abs_diff(client.enemies);
        info!("Проверка net: врагов хост {}, клиент {}", host.enemies, client.enemies);
        if enemies > 2 {
            problems.push(format!("врагов хост {}, клиент {}", host.enemies, client.enemies));
        }
        let h_houses: HashSet<_> = host.houses.iter().collect();
        let c_houses: HashSet<_> = client.houses.iter().collect();
        let missing = h_houses.difference(&c_houses).count();
        let extra = c_houses.difference(&h_houses).count();
        info!("Проверка net: разрушенных домов хост {}, клиент {} (нет у клиента {missing}, лишних {extra})", h_houses.len(), c_houses.len());
        if missing > 0 || extra > 1 {
            problems.push(format!("дома: нет у клиента {missing}, лишних {extra}"));
        }
        // Объекты — только в участках, построенных у обоих, у места боя: дальние участки клиент мог
        // построить ключом от хоста раньше, чем их меш (а с ним лужи и тропинки) появился в сцене.
        // Объекты у свежих взрывов не считаются: клиент пишет сводку позже хоста.
        let fresh: Vec<_> = host.recent.iter().chain(&client.recent).collect();
        let near_fresh = |x: f32, z: f32| fresh.iter().any(|(fx, fz, r)| Vec2::new(x, z).distance(Vec2::new(*fx, *fz)) < r * 2.0 + 2.0);
        type Broken<'a> = &'a Vec<(usize, char, f32, f32)>;
        let c_props: HashMap<(i32, i32), Broken> = client.props.iter().map(|(x, z, l)| ((*x, *z), l)).collect();
        let (mut both, mut missing, mut extra, mut total) = (0, 0, 0, 0);
        for (x, z, list) in &host.props {
            let middle = crate::terrain::chunk_origin(IVec2::new(*x, *z)) + Vec2::splat(crate::terrain::CHUNK_SIZE as f32 * 0.5);
            if middle.abs().max_element() > GRID_HALF as f32 * GRID_STEP {
                continue;
            }
            let Some(other) = c_props.get(&(*x, *z)) else { continue };
            both += 1;
            let key = |l: Broken| -> HashMap<(usize, char), (f32, f32)> { l.iter().map(|(i, k, x, z)| ((*i, *k), (*x, *z))).collect() };
            let (a, b) = (key(list), key(other));
            total += a.len();
            missing += a.iter().filter(|(k, (x, z))| !b.contains_key(k) && !near_fresh(*x, *z)).count();
            extra += b.iter().filter(|(k, (x, z))| !a.contains_key(k) && !near_fresh(*x, *z)).count();
        }
        info!("Проверка net: объекты в {both} общих участках — разрушенных у хоста {total}, нет у клиента {missing}, лишних у клиента {extra} (у свежих взрывов не считаются)");
        if missing > 0 || extra > 1 {
            problems.push(format!("объекты: нет у клиента {missing}, лишних {extra}"));
        }
        // Колеи у каждого устройства свои (`tracks.rs`): за несколько проходов — до 30 см. Кратер глубже,
        // поэтому расхождением считается больше [`CRATER_DIFF`]; больше 5 см — для сведения.
        let (mut ruts, mut craters, mut skipped) = (0, 0, 0);
        let mut worst = 0.0_f32;
        let mut worst_at = Vec2::ZERO;
        let side = 2 * GRID_HALF as usize + 1;
        // `zip` молча пропустил бы недостающие точки.
        if host.heights.len() != side * side || client.heights.len() != side * side {
            problems.push(format!("рельеф: точек у хоста {}, у клиента {}, нужно {}", host.heights.len(), client.heights.len(), side * side));
        }
        for (i, (h, c)) in host.heights.iter().zip(&client.heights).enumerate() {
            let p = Vec2::new((i % side) as f32, (i / side) as f32) * GRID_STEP - Vec2::splat(GRID_HALF as f32 * GRID_STEP);
            if fresh.iter().any(|(x, z, r)| p.distance(Vec2::new(*x, *z)) < r * 1.5 + 1.0) {
                skipped += 1;
                continue;
            }
            let d = (h - c).abs();
            if d > worst {
                worst = d;
                worst_at = p;
            }
            ruts += usize::from(d > 0.05 && d <= CRATER_DIFF);
            craters += usize::from(d > CRATER_DIFF);
        }
        info!(
            "Проверка net: рельеф — точек сетки {}, у свежих взрывов не сверяется {skipped}, расходятся на 5–{:.0} см (колеи) {ruts}, больше — {craters}, наибольшее {worst:.2} м в {worst_at}",
            host.heights.len(),
            CRATER_DIFF * 100.0
        );
        if craters > 0 {
            problems.push(format!("рельеф: расходятся больше {CRATER_DIFF} м {craters} точек"));
        }
        // Задержки: наблюдение чужого лунохода против истории его владельца (у хоста — игрок 0).
        let (client_lag, host_lag) = (lag(&host.history, &client.history, 1), lag(&client.history, &host.history, 0));
        info!(
            "Проверка net: задержка — луноход клиента у хоста {}, луноход хоста у клиента {}",
            client_lag.map_or("—".into(), |ms| format!("{ms} мс")),
            host_lag.map_or("—".into(), |ms| format!("{ms} мс")),
        );
        // Счёт игроков: клиент получает его в контрольной точке — сверяется последняя общая точка.
        let common = client.stats.iter().rev().find_map(|(tick, line)| {
            host.stats.iter().find(|(t, _)| t == tick).map(|(_, host_line)| (*tick, host_line, line))
        });
        match common {
            Some((tick, h, c)) if h == c => info!("Проверка net: счёт в точке {tick} одинаковый — {h}"),
            Some((tick, h, c)) => problems.push(format!("счёт в точке {tick}: хост «{h}», клиент «{c}»")),
            None => problems.push("счёт: нет общей контрольной точки".into()),
        }
        if problems.is_empty() {
            info!("Проверка net: совпадает");
        } else {
            info!("Проверка net: расходится — {}", problems.join("; "));
        }
        problems.is_empty()
    }

    /// Медианная задержка, мс: наблюдатель видит луноход игрока `player` в точке `p` в момент `w` —
    /// владелец был в ней в момент `t`, задержка `w − t`. Ищется в последних 1,5 с владельца.
    fn lag(observer: &[(u64, u8, f32, f32)], owner: &[(u64, u8, f32, f32)], player: u8) -> Option<i64> {
        let own: Vec<_> = owner.iter().filter(|s| s.1 == player).collect();
        let mut lags: Vec<i64> = observer
            .iter()
            .filter(|s| s.1 == player)
            .step_by(4)
            .filter_map(|&(w, _, x, z)| {
                let seen = Vec2::new(x, z);
                let best = own
                    .iter()
                    .filter(|s| s.0 + 1500 >= w && s.0 <= w + 200)
                    .min_by(|a, b| Vec2::new(a.2, a.3).distance(seen).total_cmp(&Vec2::new(b.2, b.3).distance(seen)))?;
                // Луноход стоит — по положению время не узнать.
                (Vec2::new(best.2, best.3).distance(seen) < 0.5).then_some(w as i64 - best.0 as i64)
            })
            .collect();
        if lags.len() < 10 {
            return None;
        }
        lags.sort_unstable();
        Some(lags[lags.len() / 2])
    }
}
