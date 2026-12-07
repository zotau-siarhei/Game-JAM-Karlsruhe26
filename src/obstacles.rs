//! Препятствия: дома, валуны, деревья и кристаллы останавливают машины и пули.
//!
//! Сущность-препятствие получает [`Obstacle`] с формой в плане и высотой верха. Машины
//! (луноход и всё с `GroundVehicle`) после движения выталкиваются из препятствий по нормали:
//! касательная составляющая движения остаётся, поэтому машина скользит вдоль стены.
//! Пули проверяют путь функцией [`segment_hit`].
//!
//! Препятствия разложены по сетке [`ObstacleGrid`]: обход «что рядом с точкой или отрезком»
//! смотрит несколько ячеек, а не все препятствия загруженной области. Системе с пулями или
//! лучами видимости удобнее параметр [`NearObstacles`].

use std::collections::HashMap;

use bevy::ecs::system::SystemParam;
use bevy::prelude::*;

use crate::combat::{Collider, Damage, Health, Team};
use crate::enemy::Enemy;
use crate::frame::{GameSet, RunMessages};
use crate::rover::{Rover, RoverMotion};
use std::f32::consts::{PI, TAU};
use crate::settlements::Footprint;
use crate::vehicle::{self, GroundVehicle};

/// Радиус машины без коллайдера, м.
const DEFAULT_VEHICLE_RADIUS: f32 = 1.0;

/// Зазор после выталкивания, м: машина не остаётся на границе из-за погрешности.
const SKIN: f32 = 1e-3;

/// Шаг проверки пути пули, м.
const STEP: f32 = 0.25;

/// Сторона ячейки сетки препятствий, м. Препятствие лежит в ячейке своего центра; крупнее
/// ячейки — в общем списке, который проверяется всегда.
const CELL: f32 = 8.0;

/// Подключает выталкивание машин из препятствий.
pub struct ObstaclesPlugin;

impl Plugin for ObstaclesPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<ObstacleGrid>().add_run_message::<Rammed>().add_systems(
            Update,
            (
                // До ввода и прицела стиком, в любом состоянии: машины, жители, пули и прицел
                // этого кадра обходят свежую сетку, а трава в меню видит дома нового мира.
                index_obstacles.after(GameSet::Reset).before(GameSet::Input),
                // После того как машины сдвинулись в этом кадре. И у клиента: свой луноход
                // проезжает сквозь сбитое, а разрушение присылает хост.
                ram_obstacles
                    .after(vehicle::move_ground_vehicles)
                    .before(push_vehicles_out)
                    .in_set(GameSet::SimulationShared),
                // И у клиента сетевой игры: свой луноход выталкивает владелец.
                push_vehicles_out.in_set(GameSet::SimulationShared),
            ),
        );
    }
}

/// Форма препятствия в плане (`x`, `z` мира).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shape {
    Circle { center: Vec2, radius: f32 },
    Rect(Footprint),
}

impl Shape {
    /// Куда и насколько сдвинуть круг с центром `p` и радиусом `radius`, чтобы он не пересекал форму.
    pub fn push_out(&self, p: Vec2, radius: f32) -> Option<Vec2> {
        match *self {
            Shape::Circle { center, radius: r } => {
                let d = p - center;
                let len = d.length();
                let need = r + radius;
                if len >= need {
                    return None;
                }
                let dir = if len > 1e-4 { d / len } else { Vec2::X };
                Some(dir * (need - len + SKIN))
            }
            Shape::Rect(rect) => {
                let local = rect.to_local(p);
                let h = rect.half;
                let inside = local.x.abs() < h.x && local.y.abs() < h.y;
                let local_push = if inside {
                    // Центр внутри: наружу через ближайшую сторону.
                    let to_x = h.x - local.x.abs();
                    let to_z = h.y - local.y.abs();
                    if to_x < to_z {
                        Vec2::new((to_x + radius + SKIN) * local.x.signum_or_one(), 0.0)
                    } else {
                        Vec2::new(0.0, (to_z + radius + SKIN) * local.y.signum_or_one())
                    }
                } else {
                    let closest = local.clamp(-h, h);
                    let d = local - closest;
                    let len = d.length();
                    if len >= radius {
                        return None;
                    }
                    d / len.max(1e-4) * (radius - len + SKIN)
                };
                let world = Quat::from_rotation_y(rect.yaw) * Vec3::new(local_push.x, 0.0, local_push.y);
                Some(Vec2::new(world.x, world.z))
            }
        }
    }

    /// Лежит ли точка плана внутри формы.
    pub fn contains(&self, p: Vec2) -> bool {
        match *self {
            Shape::Circle { center, radius } => p.distance_squared(center) <= radius * radius,
            Shape::Rect(rect) => rect.distance(p) == 0.0,
        }
    }

    /// Радиус описанной окружности и её центр: для быстрого отсева.
    pub fn bounds(&self) -> (Vec2, f32) {
        match *self {
            Shape::Circle { center, radius } => (center, radius),
            Shape::Rect(rect) => (rect.center, rect.half.length()),
        }
    }
}

trait SignumOrOne {
    fn signum_or_one(self) -> f32;
}

impl SignumOrOne for f32 {
    fn signum_or_one(self) -> f32 {
        if self < 0.0 { -1.0 } else { 1.0 }
    }
}

/// Препятствие для машин и пуль.
#[derive(Component, Debug, Clone, Copy)]
pub struct Obstacle {
    pub shape: Shape,
    /// Высота верха препятствия в мире: пуля выше пролетает.
    pub top: f32,
}

/// Сетка препятствий в плане: ячейка — сущности, центр формы которых в ней лежит.
///
/// Хранит только сущности: вызывающий берёт само препятствие из своего запроса, поэтому
/// снятое в этом кадре препятствие уже не мешает, даже если сетка ещё не обновлена.
/// Препятствия не двигаются; появившееся, изменившееся или исчезнувшее препятствие переносится
/// в сетке по отдельности, без обхода всех загруженных (кратер опускает верх деревьев вокруг).
#[derive(Resource, Default)]
pub struct ObstacleGrid {
    cells: HashMap<IVec2, Vec<Entity>>,
    /// Препятствия с описанной окружностью больше ячейки.
    large: Vec<Entity>,
    /// Где лежит препятствие: ячейка или `None` — среди крупных.
    slots: HashMap<Entity, Option<IVec2>>,
}

impl ObstacleGrid {
    fn cell_of(p: Vec2) -> IVec2 {
        (p / CELL).floor().as_ivec2()
    }

    /// Место препятствия в сетке: ячейка центра или `None` — крупнее ячейки.
    fn slot_of(obstacle: &Obstacle) -> Option<IVec2> {
        let (center, r) = obstacle.shape.bounds();
        (r <= CELL).then(|| Self::cell_of(center))
    }

    /// Кладёт препятствие в сетку или переносит на новое место. То же место (сменился только верх) —
    /// ничего не делает.
    fn insert(&mut self, entity: Entity, obstacle: &Obstacle) {
        let slot = Self::slot_of(obstacle);
        match self.slots.get(&entity) {
            Some(old) if *old == slot => return,
            Some(_) => self.remove(entity),
            None => {}
        }
        self.slots.insert(entity, slot);
        match slot {
            Some(cell) => self.cells.entry(cell).or_default().push(entity),
            None => self.large.push(entity),
        }
    }

    /// Убирает препятствие из сетки. Опустевшая ячейка удаляется: иначе с каждым новым участком
    /// мира и каждым забегом таблица только росла.
    fn remove(&mut self, entity: Entity) {
        let list = match self.slots.remove(&entity) {
            Some(Some(cell)) => {
                let Some(list) = self.cells.get_mut(&cell) else {
                    return;
                };
                if let Some(i) = list.iter().position(|e| *e == entity) {
                    list.swap_remove(i);
                }
                if list.is_empty() {
                    self.cells.remove(&cell);
                }
                return;
            }
            Some(None) => &mut self.large,
            None => return,
        };
        if let Some(i) = list.iter().position(|e| *e == entity) {
            list.swap_remove(i);
        }
    }

    fn cell(&self, coord: IVec2) -> impl Iterator<Item = Entity> + '_ {
        self.cells.get(&coord).into_iter().flatten().copied()
    }

    /// Препятствия, которые могут задевать круг: каждое не больше одного раза.
    pub fn near(&self, center: Vec2, radius: f32) -> impl Iterator<Item = Entity> + '_ {
        // Центр препятствия, задевающего круг, не дальше `radius + CELL` от его центра.
        let low = Self::cell_of(center - Vec2::splat(radius + CELL));
        let high = Self::cell_of(center + Vec2::splat(radius + CELL));
        (low.y..=high.y)
            .flat_map(move |z| (low.x..=high.x).map(move |x| IVec2::new(x, z)))
            .flat_map(|coord| self.cell(coord))
            .chain(self.large.iter().copied())
    }

    /// Препятствия, которые могут задевать отрезок в плане: каждое не больше одного раза.
    pub fn along(&self, from: Vec3, to: Vec3) -> impl Iterator<Item = Entity> + '_ {
        let a = Vec2::new(from.x, from.z);
        let b = Vec2::new(to.x, to.z);
        let low = Self::cell_of(a.min(b) - Vec2::splat(CELL));
        let high = Self::cell_of(a.max(b) + Vec2::splat(CELL));
        // Ячейка нужна, если её центр не дальше полудиагонали и радиуса препятствия от отрезка.
        let reach = CELL * (1.0 + std::f32::consts::FRAC_1_SQRT_2);
        (low.y..=high.y)
            .flat_map(move |z| (low.x..=high.x).map(move |x| IVec2::new(x, z)))
            .filter(move |coord| {
                let center = (coord.as_vec2() + Vec2::splat(0.5)) * CELL;
                point_segment_distance(center, a, b) <= reach
            })
            .flat_map(|coord| self.cell(coord))
            .chain(self.large.iter().copied())
    }
}

/// Расстояние от точки до отрезка в плане.
fn point_segment_distance(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = b - a;
    let t = if ab.length_squared() > 1e-8 {
        ((p - a).dot(ab) / ab.length_squared()).clamp(0.0, 1.0)
    } else {
        0.0
    };
    p.distance(a + ab * t)
}

/// Обновляет сетку: исчезнувшие препятствия убирает, появившиеся и изменившиеся кладёт на место.
/// Снятое и вновь поставленное за кадр препятствие сначала уходит, потом встаёт заново.
pub(crate) fn index_obstacles(
    mut grid: ResMut<ObstacleGrid>,
    changed: Query<(Entity, &Obstacle), Changed<Obstacle>>,
    mut removed: RemovedComponents<Obstacle>,
) {
    for entity in removed.read() {
        grid.remove(entity);
    }
    for (entity, obstacle) in &changed {
        grid.insert(entity, obstacle);
    }
}

/// Препятствия рядом с точкой или отрезком: сетка и запрос вместе.
///
/// Без сетки (в тестах с отдельными системами) обходит все препятствия.
#[derive(SystemParam)]
pub struct NearObstacles<'w, 's> {
    grid: Option<Res<'w, ObstacleGrid>>,
    obstacles: Query<'w, 's, (Entity, &'static Obstacle)>,
}

impl NearObstacles<'_, '_> {
    /// Препятствия, которые могут задевать круг.
    pub fn near(&self, center: Vec2, radius: f32) -> impl Iterator<Item = (Entity, &Obstacle)> + '_ {
        let grid = self.grid.as_deref();
        let indexed = grid
            .into_iter()
            .flat_map(move |grid| grid.near(center, radius))
            .filter_map(|entity| self.obstacles.get(entity).ok());
        indexed.chain(grid.is_none().then(|| self.obstacles.iter()).into_iter().flatten())
    }

    /// Препятствия, которые могут задевать отрезок: для пуль и лучей видимости.
    pub fn along(&self, from: Vec3, to: Vec3) -> impl Iterator<Item = (Entity, &Obstacle)> + '_ {
        let grid = self.grid.as_deref();
        let indexed = grid
            .into_iter()
            .flat_map(move |grid| grid.along(from, to))
            .filter_map(|entity| self.obstacles.get(entity).ok());
        indexed.chain(grid.is_none().then(|| self.obstacles.iter()).into_iter().flatten())
    }
}

/// Первая точка отрезка, которая попадает в препятствие, и само препятствие.
pub fn segment_hit<'a>(
    from: Vec3,
    to: Vec3,
    obstacles: impl IntoIterator<Item = (Entity, &'a Obstacle)>,
) -> Option<(Entity, Vec3)> {
    let length = from.distance(to);
    let mid = (from + to) * 0.5;
    let mid = Vec2::new(mid.x, mid.z);
    let steps = (length / STEP).ceil().max(1.0) as usize;
    let mut best: Option<(usize, Entity)> = None;
    for (entity, obstacle) in obstacles {
        let (center, r) = obstacle.shape.bounds();
        if center.distance(mid) > r + length * 0.5 {
            continue;
        }
        let limit = best.map_or(steps, |(s, _)| s);
        let hit = (0..=limit).find(|&s| {
            let p = from.lerp(to, s as f32 / steps as f32);
            p.y <= obstacle.top && obstacle.shape.contains(Vec2::new(p.x, p.z))
        });
        if let Some(s) = hit {
            best = Some((s, entity));
        }
    }
    best.map(|(s, entity)| (entity, from.lerp(to, s as f32 / steps as f32)))
}

/// Луноход снёс корпусом препятствие: где и какого размера. По нему звучит «бонк».
#[derive(Message, Debug, Clone, Copy)]
pub struct Rammed {
    pub position: Vec3,
    /// Радиус описанной окружности препятствия, м.
    pub radius: f32,
}

/// Выталкивает луноход и машины из препятствий.
/// Луноход сбивает препятствия со здоровьем на своём пути: деревья падают от него,
/// камни и кристаллы разлетаются, дома рушатся. Враги не сбиваются.
///
/// Сбитое препятствие сразу перестаёт быть стеной, но немного сносит луноход и чуть
/// поворачивает его от себя: крупное — сильнее.
///
/// В сетевой игре луноход ведёт владелец: клиент сбивает своим луноходом сам (снос, поворот,
/// «бонк», препятствие больше не стена), а урон и разрушение — дело хоста, он увидит луноход
/// клиента внутри препятствия. Луноход клиента хост не сносит: это уже сделал владелец, а сдвиг
/// хоста ушёл бы ему поправкой, и луноход дёргался бы. Иначе у клиента деревья и дома были
/// стенами: он скользил вдоль них, а хост, получая точку после выталкивания, их не сбивал.
#[allow(clippy::too_many_arguments)]
fn ram_obstacles(
    mut commands: Commands,
    role: Option<Res<crate::netplay::NetRole>>,
    mut rovers: Query<
        (&mut Transform, &mut RoverMotion, Option<&Collider>, Has<crate::netplay::NetDriven>),
        With<Rover>,
    >,
    grid: Res<ObstacleGrid>,
    obstacles: Query<(Entity, &Obstacle, &Health), Without<Enemy>>,
    mut damages: MessageWriter<Damage>,
    mut rammed: MessageWriter<Rammed>,
) {
    let authority = role.is_none_or(|role| role.authority());
    for (mut transform, mut motion, collider, driven) in &mut rovers {
        // У клиента чужие луноходы приходят снимками: сбивает за них хост.
        if driven && !authority {
            continue;
        }
        let radius = collider.map_or(DEFAULT_VEHICLE_RADIUS, |c| c.radius);
        let mut p = Vec2::new(transform.translation.x, transform.translation.z);
        // Неконечная точка проходит все сравнения расстояний («NaN больше» — ложь) и снесла бы
        // крупные препятствия всего мира, хотя столкновения не было.
        if !p.is_finite() {
            continue;
        }
        let near: Vec<Entity> = grid.near(p, radius).collect();
        for (entity, obstacle, health) in near.into_iter().filter_map(|e| obstacles.get(e).ok()) {
            if health.is_dead() {
                continue;
            }
            let (center, r) = obstacle.shape.bounds();
            if center.distance_squared(p) > (r + radius).powi(2) {
                continue;
            }
            let Some(push) = obstacle.shape.push_out(p, radius).filter(|push| push.is_finite()) else {
                continue;
            };
            // Доля выталкивания и поворот от препятствия растут с его размером.
            if !driven {
                let weight = (0.1 + 0.06 * r).min(0.5);
                p += push * weight;
                if let Some(away) = push.try_normalize() {
                    let wanted = (-away.x).atan2(-away.y);
                    let diff = (wanted - motion.heading + PI).rem_euclid(TAU) - PI;
                    motion.heading += diff.clamp(-1.0, 1.0) * weight * 0.4;
                }
                motion.speed *= 1.0 - weight * 0.5;
            }
            commands
                .entity(entity)
                .try_remove::<Obstacle>()
                .try_insert((
                    crate::props::PropBlastFrom(transform.translation),
                    crate::buildings::BlastFrom(transform.translation),
                ));
            if authority {
                damages.write(Damage {
                    target: entity,
                    amount: health.current + 1.0,
                    source_team: Team::Player,
                    by: None,
                });
            }
            rammed.write(Rammed {
                position: Vec3::new(center.x, transform.translation.y, center.y),
                radius: r,
            });
        }
        transform.translation.x = p.x;
        transform.translation.z = p.y;
    }
}

fn push_vehicles_out(
    grid: Res<ObstacleGrid>,
    obstacles: Query<&Obstacle>,
    mut vehicles: Query<
        (&mut Transform, Option<&Collider>),
        (Or<(With<Rover>, With<GroundVehicle>)>, Without<crate::netplay::NetDriven>),
    >,
) {
    let mut near: Vec<&Obstacle> = Vec::new();
    for (mut transform, collider) in &mut vehicles {
        let radius = collider.map_or(DEFAULT_VEHICLE_RADIUS, |c| c.radius);
        let mut p = Vec2::new(transform.translation.x, transform.translation.z);
        if !p.is_finite() {
            continue;
        }
        // С запасом: выталкивание может сдвинуть машину к соседнему препятствию.
        near.clear();
        near.extend(grid.near(p, radius * 2.0 + 4.0).filter_map(|e| obstacles.get(e).ok()));
        // Два прохода: машина между двумя близкими препятствиями.
        for _ in 0..2 {
            for obstacle in &near {
                let (center, r) = obstacle.shape.bounds();
                if center.distance_squared(p) > (r + radius).powi(2) {
                    continue;
                }
                if let Some(push) = obstacle.shape.push_out(p, radius) {
                    p += push;
                }
            }
        }
        transform.translation.x = p.x;
        transform.translation.z = p.y;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect() -> Shape {
        Shape::Rect(Footprint {
            center: Vec2::new(10.0, 0.0),
            yaw: 0.3,
            half: Vec2::new(2.5, 6.0),
        })
    }

    fn ram_app(role: crate::netplay::NetRole) -> (App, Entity, Entity) {
        let mut app = App::new();
        app.insert_resource(role)
            .init_resource::<ObstacleGrid>()
            .add_message::<Damage>()
            .add_message::<Rammed>()
            .add_systems(Update, (index_obstacles, ram_obstacles).chain());
        let tree = app
            .world_mut()
            .spawn((
                Obstacle { shape: Shape::Circle { center: Vec2::ZERO, radius: 0.5 }, top: 6.0 },
                Health::new(10.0),
            ))
            .id();
        let rover = app
            .world_mut()
            .spawn((
                Rover,
                Transform::from_xyz(1.5, 0.0, 0.0),
                RoverMotion { speed: 10.0, heading: std::f32::consts::FRAC_PI_2, up: Vec3::Y },
                Collider { radius: 2.0 },
            ))
            .id();
        (app, tree, rover)
    }

    fn damage_count(app: &mut App) -> usize {
        app.world_mut().resource_mut::<Messages<Damage>>().drain().count()
    }

    #[test]
    fn клиент_проезжает_сквозь_сбитое_а_урон_шлёт_хост() {
        let (mut app, tree, rover) = ram_app(crate::netplay::NetRole::Client);
        app.update();
        // Свой луноход клиента сбил дерево: стеной оно больше не держит, скорость упала.
        assert!(app.world().get::<Obstacle>(tree).is_none());
        assert!(app.world().get::<RoverMotion>(rover).unwrap().speed < 10.0);
        assert_eq!(damage_count(&mut app), 0, "урон клиент не считает");
    }

    #[test]
    fn хост_сбивает_за_клиента_не_сдвигая_его_луноход() {
        let (mut app, tree, rover) = ram_app(crate::netplay::NetRole::Host);
        app.world_mut().entity_mut(rover).insert(crate::netplay::NetDriven);
        app.update();
        assert!(app.world().get::<Obstacle>(tree).is_none());
        assert_eq!(damage_count(&mut app), 1);
        // Луноход клиента ведёт владелец: хост его не сносит и не тормозит.
        assert_eq!(app.world().get::<Transform>(rover).unwrap().translation.x, 1.5);
        assert_eq!(app.world().get::<RoverMotion>(rover).unwrap().speed, 10.0);
    }

    #[test]
    fn у_клиента_чужой_луноход_не_сбивает() {
        let (mut app, tree, rover) = ram_app(crate::netplay::NetRole::Client);
        app.world_mut().entity_mut(rover).insert(crate::netplay::NetDriven);
        app.update();
        assert!(app.world().get::<Obstacle>(tree).is_some());
    }

    #[test]
    fn circle_crossing_rectangle_is_pushed_outside() {
        let shape = rect();
        let Shape::Rect(r) = shape else { unreachable!() };
        for local in [
            Vec2::new(3.0, 0.0),
            Vec2::new(-2.0, 1.0),
            Vec2::new(0.5, 5.5),
            Vec2::new(2.8, 6.3),
            Vec2::new(0.0, 0.0),
        ] {
            let p = r.to_world(local);
            let push = shape.push_out(p, 1.2).expect("круг пересекает прямоугольник");
            let moved = p + push;
            assert!(r.distance(moved) >= 1.2 - 1e-3, "из {local} вытолкнут на {}", r.distance(moved));
            assert!(shape.push_out(moved, 1.2).is_none());
        }
        assert!(shape.push_out(r.to_world(Vec2::new(5.0, 0.0)), 1.2).is_none());
    }

    #[test]
    fn push_keeps_tangential_motion() {
        // Машина у стены вдоль Z: выталкивание меняет только X.
        let shape = Shape::Rect(Footprint {
            center: Vec2::ZERO,
            yaw: 0.0,
            half: Vec2::new(2.0, 5.0),
        });
        let push = shape.push_out(Vec2::new(2.5, 1.0), 1.0).unwrap();
        assert!(push.y.abs() < 1e-5 && push.x > 0.0);
    }

    fn circle(x: f32, z: f32, radius: f32) -> Obstacle {
        Obstacle {
            shape: Shape::Circle {
                center: Vec2::new(x, z),
                radius,
            },
            top: 3.0,
        }
    }

    #[test]
    fn grid_finds_obstacles_near_point_and_segment_once() {
        let mut world = World::new();
        let near_tree = world.spawn_empty().id();
        let far_tree = world.spawn_empty().id();
        let wide = world.spawn_empty().id();
        let edge = world.spawn_empty().id();
        let mut grid = ObstacleGrid::default();
        grid.insert(near_tree, &circle(3.0, 1.0, 0.4));
        grid.insert(far_tree, &circle(80.0, -60.0, 0.4));
        // Крупнее ячейки: виден отовсюду.
        grid.insert(wide, &circle(200.0, 200.0, 20.0));
        // Центр в соседней ячейке, а край задевает точку.
        grid.insert(edge, &circle(-7.5, 0.0, 7.0));

        let mut near: Vec<_> = grid.near(Vec2::ZERO, 1.0).collect();
        near.sort();
        let mut expected = vec![near_tree, wide, edge];
        expected.sort();
        assert_eq!(near, expected);

        let along: Vec<_> = grid.along(Vec3::new(0.0, 1.0, 0.0), Vec3::new(80.0, 1.0, -60.0)).collect();
        assert!(along.contains(&near_tree) && along.contains(&far_tree));
        let mut unique = along.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), along.len(), "препятствие повторяется");

        // Отрезок далеко от всех мелких препятствий.
        let away: Vec<_> = grid.along(Vec3::new(0.0, 1.0, 100.0), Vec3::new(40.0, 1.0, 100.0)).collect();
        assert_eq!(away, vec![wide]);
    }

    #[test]
    fn сетка_переносит_изменённое_и_убирает_снятое() {
        let mut app = App::new();
        app.init_resource::<ObstacleGrid>().add_systems(Update, index_obstacles);
        let tree = app.world_mut().spawn(circle(3.0, 1.0, 0.4)).id();
        let house = app.world_mut().spawn(circle(100.0, 0.0, 20.0)).id();
        app.update();
        let near = |app: &App, p: Vec2| app.world().resource::<ObstacleGrid>().near(p, 1.0).collect::<Vec<_>>();
        assert!(near(&app, Vec2::ZERO).contains(&tree));
        // Верх опустился: место то же, дерево в сетке один раз.
        app.world_mut().get_mut::<Obstacle>(tree).unwrap().top = 1.0;
        app.update();
        assert_eq!(near(&app, Vec2::ZERO).iter().filter(|e| **e == tree).count(), 1);
        // Перенесено в другую ячейку.
        *app.world_mut().get_mut::<Obstacle>(tree).unwrap() = circle(40.0, 40.0, 0.4);
        app.update();
        assert!(!near(&app, Vec2::ZERO).contains(&tree));
        assert!(near(&app, Vec2::new(40.0, 40.0)).contains(&tree));
        // Снято и удалено.
        app.world_mut().entity_mut(tree).remove::<Obstacle>();
        app.world_mut().despawn(house);
        app.update();
        let grid = app.world().resource::<ObstacleGrid>();
        assert!(grid.cells.is_empty() && grid.large.is_empty() && grid.slots.is_empty());
    }

    #[test]
    fn segment_stops_at_obstacle_below_its_top() {
        let obstacle = Obstacle {
            shape: Shape::Circle {
                center: Vec2::new(5.0, 0.0),
                radius: 1.0,
            },
            top: 3.0,
        };
        let e = Entity::PLACEHOLDER;
        let low = segment_hit(Vec3::new(0.0, 1.0, 0.0), Vec3::new(10.0, 1.0, 0.0), [(e, &obstacle)]);
        let (_, point) = low.expect("пуля на высоте 1 м попадает");
        assert!((point.x - 4.0).abs() < 0.3);
        let high = segment_hit(Vec3::new(0.0, 4.0, 0.0), Vec3::new(10.0, 4.0, 0.0), [(e, &obstacle)]);
        assert!(high.is_none());
    }
}
