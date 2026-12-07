//! Какие сообщения игрового мира хост пересылает клиентам (поток «События») и в какой форме.
//!
//! Правило: пересылается первичная причина того, что игрок видит или слышит, а не уведомление о
//! последствии; урон и гибель решает хост. Решение по каждому `add_run_message`:
//!
//! | Сообщение | По сети | Почему |
//! |---|---|---|
//! | `Explosion` | да | кратер (`dig_craters` у клиента), вспышка, звук, тряска |
//! | `Died` | да, только реплицируемых | звук, реплика, обломки; сущность — номером `NetId` |
//! | `FireShell`, `FireRocket`, `FireLaser` | да, кроме `Team::Player` | выстрелы врагов и Службы: снаряд летит у клиента без взрыва; свои и чужие луноходы стреляют у клиента сами по снимку |
//! | `FireBullet` | да, кроме `Team::Player` | очереди врагов и Службы: у них нет `PlayerInput`, флага «стреляет» мало для направления |
//! | `LaserCut` | да | траншея лазера: клиент режет `cut_trench` |
//! | `TunnelOpened` | да | обвал тоннеля (задача 5.5) |
//! | `CrustBreached` | да | источник лавы (задача 5.6) |
//! | `WaveStarted`, `TrainIncoming`, `TrainDerailed`, `ServiceArrived`, `InterceptStarted` | да | реплики, звук, интерфейс |
//! | `ResidentDied`, `ResidentScared` | да | звук и тревога |
//! | `BuildingDestroyed` | да | звук, реплика, тревога |
//! | `HouseRuined` | да, в журнал | руины по ключу дома `HouseId` сразу и при поздней подгрузке (задача 6.2) |
//! | `RegionHouses` | да, в журнал | расстановка домов региона от хоста (задача 6.1) |
//! | `LinkBroken` | да, в журнал | порванное звено пути по ключу `LinkKey` (задача 6.2) |
//! | `PropBroken` | да, в журнал | дерево, куст, камень, валун, кварц, забор, столб, антенна по ключу участка и номера (задача 6.2) |
//! | `InterceptorHit` | да | разряд перехватчика по луноходу |
//! | `MedkitPicked` | да | звук; здоровье приходит снимком |
//! | `WeaponPicked` | да, с числом зарядов | звук, надпись и боезапас своего лунохода у клиента |
//! | `UpgradePicked` | да | клиент сам поднимает уровень (`upgrades::apply_picked`) и пишет `WeaponUpgraded` |
//! | `WeaponUpgraded` | нет | следствие `UpgradePicked` у клиента |
//! | `Damage`, `Heal`, `Rammed` | нет | кухня хоста: здоровье приходит снимком |
//! | `TerrainChanged` | нет | клиент шлёт сам, когда меняет рельеф по причине |
//! | `GroundPressed` | нет | колеи и трава — у каждого свои |
//! | `SpawnDebris` | нет | обломки — косметика устройства |
//! | `SpawnEnemy`, `SpawnBoss`, `SpawnService`, `SpawnCrate`, `SpawnLoot`, `SpawnUpgrade` | нет | просьбы; появление приходит событием `Appear` (`net::snapshot`) |
//! | `DropCapsule` | нет | просьба директора волн; место выбирает хост |
//! | `CapsuleMarked` | да | отметка и падение капсулы у клиента; взрыв — `Explosion`, враг — `Appear` |
//! | `AirstrikeCalled` | да | отметка, самолёт и бомбы у клиента; взрывы бомб — `Explosion` |
//! | `BreakDoor`, `CollapseHouse` | нет | выбитая дверь — облик; обрушение клиент строит сам по `HouseRuined` (`CollapseHouse` несёт ручки материалов) |
//! | `RepairChanged`, `AmmoRanOut`, `WeaponDenied`, `Shot` | нет | свои у каждого устройства |
//!
//! `VoiceCue` — тоже следствие: реплики штаба у клиента выводит `audio_events` из пересланных причин.
//! Читатели в `GameSet::Death` (`voice_enemies`, `sound_train_cars`), которым нужны компоненты погибшего,
//! у клиента работают в `Presentation`: пересланная сущность убирается только в конце кадра.

use bevy::prelude::*;
use serde::{Deserialize, Serialize};

use crate::airstrike::AirstrikeCalled;
use crate::bullet::FireBullet;
use crate::capsule::CapsuleMarked;
use crate::enemy::EnemyKind;
use crate::buildings::{BuildingDestroyed, DestroyCause, HouseRuined, RegionHouses};
use crate::combat::{Died, Team};
use crate::explosion::Explosion;
use crate::interceptor::{InterceptStarted, InterceptorHit};
use crate::laser::{FireLaser, LaserCut};
use crate::lava::CrustBreached;
use crate::mortar::FireShell;
use crate::netplay::{EntityIds, NetId, ReplicateMessage, Wire, team_from, team_u8};
use crate::pickups::WeaponPicked;
use crate::props::{PropBroken, PropKind};
use crate::rails::{LinkBroken, TunnelOpened};
use crate::railway::{Family, LineId};
use crate::repair::MedkitPicked;
use crate::residents::{ResidentDied, ResidentScared};
use crate::rockets::FireRocket;
use crate::service::ServiceArrived;
use crate::trains::{TrainDerailed, TrainIncoming};
use crate::upgrades::UpgradePicked;
use crate::waves::WaveStarted;
use crate::weapons::CurrentWeapon;

type V = [f32; 3];

/// Координаты мира по модулю меньше, м: всё дальше — не точка забега.
const WORLD_LIMIT: f32 = 1.0e6;
/// Радиус взрыва и мощность не больше: у самого большого в игре (гибель лунохода) 9 м и 2,5.
const MAX_BLAST: (f32, f32) = (40.0, 20.0);
/// Луч лазера не длиннее и траншея не шире, м: у верхнего уровня 60 и 3,6.
const MAX_BEAM: (f32, f32) = (200.0, 10.0);
/// Бомб авиаудара не больше (у верхнего уровня 8) и ожидание до него не дольше, с.
const MAX_BOMBS: u32 = 32;
const MAX_STRIKE_DELAY: f32 = 30.0;
/// Домов в регионе не больше: посёлок — до 9.
const MAX_REGION_HOUSES: usize = 64;
/// Кассетных снарядов мортиры не больше.
const MAX_CLUSTER: u8 = 16;

/// Точка из пакета: `None`, если координаты не числа или за пределами мира. Иначе `NaN` или огромное
/// число дошли бы до `Transform` и до обхода вершин рельефа.
fn point(a: V) -> Option<Vec3> {
    let p = Vec3::from_array(a);
    (p.is_finite() && p.abs().max_element() < WORLD_LIMIT).then_some(p)
}

/// Неотрицательное число из пакета не больше `max`.
fn amount(x: f32, max: f32) -> Option<f32> {
    (x.is_finite() && (0.0..=max).contains(&x)).then_some(x)
}

/// Конечное число из пакета (высота, урон).
fn number(x: f32) -> Option<f32> {
    (x.is_finite() && x.abs() < WORLD_LIMIT).then_some(x)
}

fn weapon_u8(weapon: CurrentWeapon) -> u8 {
    CurrentWeapon::ALL.iter().position(|w| *w == weapon).unwrap_or(0) as u8
}

fn weapon_from(index: u8) -> CurrentWeapon {
    CurrentWeapon::ALL.get(index as usize).copied().unwrap_or_default()
}

/// Регистрирует пересылку всех сообщений из таблицы модуля. Порядок — номер типа в протоколе.
pub fn register(app: &mut App) {
    app.replicate_message::<Explosion>()
        .replicate_message::<Died>()
        .replicate_message::<FireShell>()
        .replicate_message::<FireRocket>()
        .replicate_message::<FireLaser>()
        .replicate_message::<FireBullet>()
        .replicate_message::<LaserCut>()
        .replicate_message::<TunnelOpened>()
        .replicate_message::<CrustBreached>()
        .replicate_message::<WaveStarted>()
        .replicate_message::<TrainIncoming>()
        .replicate_message::<TrainDerailed>()
        .replicate_message::<ServiceArrived>()
        .replicate_message::<InterceptStarted>()
        .replicate_message::<ResidentDied>()
        .replicate_message::<ResidentScared>()
        .replicate_message::<BuildingDestroyed>()
        .replicate_message::<InterceptorHit>()
        .replicate_message::<MedkitPicked>()
        .replicate_message::<WeaponPicked>()
        .replicate_message::<UpgradePicked>()
        .replicate_message::<HouseRuined>()
        .replicate_message::<LinkBroken>()
        .replicate_message::<RegionHouses>()
        .replicate_message::<CapsuleMarked>()
        .replicate_message::<AirstrikeCalled>()
        .replicate_message::<PropBroken>();
    // Постоянные изменения забега — в журнал: их досылают вернувшемуся и новому хосту.
    super::events::journal::<Explosion>(app);
    super::events::journal::<LaserCut>(app);
    super::events::journal::<TunnelOpened>(app);
    super::events::journal::<CrustBreached>(app);
    super::events::journal::<HouseRuined>(app);
    super::events::journal::<LinkBroken>(app);
    super::events::journal::<RegionHouses>(app);
    super::events::journal::<PropBroken>(app);
}

/// Сообщение, у которого форма — просто позиция.
macro_rules! at_position {
    ($t:ty) => {
        impl Wire for $t {
            type Form = V;
            fn to_wire(&self, _: &dyn EntityIds) -> Option<V> {
                Some(self.position.to_array())
            }
            fn from_wire(form: V, _: &dyn EntityIds) -> Option<Self> {
                Some(Self { position: point(form)? })
            }
        }
    };
}

at_position!(TrainIncoming);
at_position!(ResidentDied);
at_position!(ResidentScared);
at_position!(ServiceArrived);
at_position!(MedkitPicked);
at_position!(CrustBreached);

#[derive(Serialize, Deserialize)]
pub struct ExplosionForm(V, f32, f32, u8);

impl Wire for Explosion {
    type Form = ExplosionForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<ExplosionForm> {
        Some(ExplosionForm(self.position.to_array(), self.radius, self.power, team_u8(self.source_team)))
    }
    fn from_wire(f: ExplosionForm, _: &dyn EntityIds) -> Option<Self> {
        Some(Explosion {
            position: point(f.0)?,
            radius: amount(f.1, MAX_BLAST.0)?,
            power: amount(f.2, MAX_BLAST.1)?,
            source_team: team_from(f.3),
            by: None,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct DiedForm(u32, V, u8);

impl Wire for Died {
    type Form = DiedForm;
    fn to_wire(&self, ids: &dyn EntityIds) -> Option<DiedForm> {
        Some(DiedForm(ids.net_id(self.entity)?.0, self.position.to_array(), team_u8(self.killer)))
    }
    fn from_wire(f: DiedForm, ids: &dyn EntityIds) -> Option<Self> {
        Some(Died { entity: ids.entity(NetId(f.0))?, position: point(f.1)?, killer: team_from(f.2), by: None })
    }
}

#[derive(Serialize, Deserialize)]
pub struct ShellForm(V, V, u8, f32, f32, u8);

impl Wire for FireShell {
    type Form = ShellForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<ShellForm> {
        (self.team != Team::Player).then(|| {
            ShellForm(self.origin.to_array(), self.target.to_array(), team_u8(self.team), self.power, self.radius, self.cluster)
        })
    }
    fn from_wire(f: ShellForm, _: &dyn EntityIds) -> Option<Self> {
        Some(FireShell {
            origin: point(f.0)?,
            target: point(f.1)?,
            team: team_from(f.2),
            power: amount(f.3, MAX_BLAST.1)?,
            radius: amount(f.4, MAX_BLAST.0)?,
            cluster: f.5.min(MAX_CLUSTER),
            by: None,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct RocketForm(V, V, u8);

impl Wire for FireRocket {
    type Form = RocketForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<RocketForm> {
        (self.team != Team::Player).then(|| RocketForm(self.origin.to_array(), self.target.to_array(), team_u8(self.team)))
    }
    fn from_wire(f: RocketForm, _: &dyn EntityIds) -> Option<Self> {
        Some(FireRocket { origin: point(f.0)?, target: point(f.1)?, team: team_from(f.2), by: None })
    }
}

#[derive(Serialize, Deserialize)]
pub struct LaserForm(V, V, u8, f32, f32, f32, Option<(f32, f32)>);

impl Wire for FireLaser {
    type Form = LaserForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<LaserForm> {
        (self.team != Team::Player).then(|| {
            LaserForm(
                self.origin.to_array(),
                self.direction.to_array(),
                team_u8(self.team),
                self.damage,
                self.length,
                self.half_width,
                self.end_blast,
            )
        })
    }
    fn from_wire(f: LaserForm, _: &dyn EntityIds) -> Option<Self> {
        let end_blast = match f.6 {
            Some((radius, power)) => Some((amount(radius, MAX_BLAST.0)?, amount(power, MAX_BLAST.1)?)),
            None => None,
        };
        Some(FireLaser {
            origin: point(f.0)?,
            direction: point(f.1)?,
            team: team_from(f.2),
            damage: number(f.3)?,
            length: amount(f.4, MAX_BEAM.0)?,
            half_width: amount(f.5, MAX_BEAM.1)?,
            end_blast,
            by: None,
        })
    }
}

#[derive(Serialize, Deserialize)]
pub struct BulletForm(V, V, u8, f32, bool);

impl Wire for FireBullet {
    type Form = BulletForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<BulletForm> {
        (self.team != Team::Player)
            .then(|| BulletForm(self.origin.to_array(), self.direction.to_array(), team_u8(self.team), self.damage, self.heavy))
    }
    fn from_wire(f: BulletForm, _: &dyn EntityIds) -> Option<Self> {
        Some(FireBullet { origin: point(f.0)?, direction: point(f.1)?, team: team_from(f.2), damage: number(f.3)?, heavy: f.4, by: None })
    }
}

#[derive(Serialize, Deserialize)]
pub struct LaserCutForm([f32; 2], [f32; 2], f32, f32);

impl Wire for LaserCut {
    type Form = LaserCutForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<LaserCutForm> {
        Some(LaserCutForm(self.from.to_array(), self.to.to_array(), self.beam_y, self.half_width))
    }
    fn from_wire(f: LaserCutForm, _: &dyn EntityIds) -> Option<Self> {
        // Траншея обходит прямоугольник вершин вокруг отрезка: длина и ширина — в пределах луча.
        let from = point([f.0[0], 0.0, f.0[1]])?.xz();
        let to = point([f.1[0], 0.0, f.1[1]])?.xz();
        if from.distance(to) > MAX_BEAM.0 {
            return None;
        }
        Some(LaserCut { from, to, beam_y: number(f.2)?, half_width: amount(f.3, MAX_BEAM.1)? })
    }
}

#[derive(Serialize, Deserialize)]
pub struct TunnelForm(u8, i32, i32);

impl Wire for TunnelOpened {
    type Form = TunnelForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<TunnelForm> {
        let family = match self.line.family {
            Family::AlongX => 0,
            Family::AlongZ => 1,
        };
        Some(TunnelForm(family, self.line.index, self.segment))
    }
    fn from_wire(f: TunnelForm, _: &dyn EntityIds) -> Option<Self> {
        let family = if f.0 == 0 { Family::AlongX } else { Family::AlongZ };
        Some(TunnelOpened { line: LineId { family, index: f.1 }, segment: f.2 })
    }
}

fn family_u8(family: Family) -> u8 {
    match family {
        Family::AlongX => 0,
        Family::AlongZ => 1,
    }
}

fn family_from(value: u8) -> Family {
    if value == 0 { Family::AlongX } else { Family::AlongZ }
}

#[derive(Serialize, Deserialize)]
pub struct RuinedForm(i32, i32, u32, Option<V>);

impl Wire for HouseRuined {
    type Form = RuinedForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<RuinedForm> {
        Some(RuinedForm(self.id.region.x, self.id.region.y, self.id.index as u32, self.blast.map(|b| b.to_array())))
    }
    fn from_wire(f: RuinedForm, _: &dyn EntityIds) -> Option<Self> {
        let id = crate::settlements::HouseId { region: IVec2::new(f.0, f.1), index: f.2 as usize };
        let blast = match f.3 {
            Some(blast) => Some(point(blast)?),
            None => None,
        };
        Some(HouseRuined { id, blast })
    }
}

#[derive(Serialize, Deserialize)]
pub struct RegionForm(i32, i32, Vec<(u8, [f32; 2], f32, u8, u8)>);

impl Wire for RegionHouses {
    type Form = RegionForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<RegionForm> {
        use crate::settlements::HouseKind::*;
        let houses = self
            .houses
            .iter()
            .map(|h| {
                let kind = match h.kind {
                    Hut => 0,
                    TwoStory => 1,
                    Barrack => 2,
                };
                (kind, h.position.to_array(), h.yaw, h.wall_color as u8, h.roof_color as u8)
            })
            .collect();
        Some(RegionForm(self.region.x, self.region.y, houses))
    }
    fn from_wire(f: RegionForm, _: &dyn EntityIds) -> Option<Self> {
        use crate::settlements::HouseKind::*;
        use crate::settlements::{ROOF_COLORS, WALL_COLORS};
        if f.2.len() > MAX_REGION_HOUSES {
            return None;
        }
        // Цвета — номера в палитрах `buildings`: номер за палитрой уронил бы спавн дома.
        let houses = f
            .2
            .into_iter()
            .map(|(kind, position, yaw, wall, roof)| {
                let fits = usize::from(wall) < WALL_COLORS && usize::from(roof) < ROOF_COLORS && yaw.is_finite();
                fits.then_some(())?;
                Some(crate::settlements::HouseLayout {
                    kind: match kind {
                        0 => Hut,
                        1 => TwoStory,
                        _ => Barrack,
                    },
                    position: point([position[0], 0.0, position[1]])?.xz(),
                    yaw,
                    wall_color: usize::from(wall),
                    roof_color: usize::from(roof),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(RegionHouses { region: IVec2::new(f.0, f.1), houses })
    }
}

const ENEMY_KINDS: [EnemyKind; 5] =
    [EnemyKind::RamShooter, EnemyKind::Mortar, EnemyKind::HeavyTank, EnemyKind::LaserTank, EnemyKind::Interceptor];

#[derive(Serialize, Deserialize)]
pub struct CapsuleForm(V, u8);

impl Wire for CapsuleMarked {
    type Form = CapsuleForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<CapsuleForm> {
        Some(CapsuleForm(self.target.to_array(), ENEMY_KINDS.iter().position(|k| *k == self.kind)? as u8))
    }
    fn from_wire(f: CapsuleForm, _: &dyn EntityIds) -> Option<Self> {
        Some(CapsuleMarked { target: point(f.0)?, kind: *ENEMY_KINDS.get(f.1 as usize)? })
    }
}

#[derive(Serialize, Deserialize)]
pub struct StrikeForm(V, V, u32, f32);

impl Wire for AirstrikeCalled {
    type Form = StrikeForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<StrikeForm> {
        Some(StrikeForm(self.center.to_array(), self.dir.to_array(), self.bombs, self.delay))
    }
    fn from_wire(f: StrikeForm, _: &dyn EntityIds) -> Option<Self> {
        // Число бомб — число отметок и бомб у клиента.
        if f.2 > MAX_BOMBS {
            return None;
        }
        // Курс пролёта — единичный и горизонтальный: по нему поворачиваются отметки и самолёт.
        let dir = point(f.1)?;
        let dir = if (dir.length() - 1.0).abs() < 1e-3 && dir.y.abs() < 1e-3 { dir } else { dir.with_y(0.0).try_normalize()? };
        Some(AirstrikeCalled { center: point(f.0)?, dir, bombs: f.2, delay: amount(f.3, MAX_STRIKE_DELAY)?, by: None })
    }
}

#[derive(Serialize, Deserialize)]
pub struct LinkForm(u8, i32, i32, u8);

impl Wire for LinkBroken {
    type Form = LinkForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<LinkForm> {
        Some(LinkForm(family_u8(self.line.family), self.line.index, self.index, team_u8(self.team)))
    }
    fn from_wire(f: LinkForm, _: &dyn EntityIds) -> Option<Self> {
        Some(LinkBroken { line: LineId { family: family_from(f.0), index: f.1 }, index: f.2, team: team_from(f.3) })
    }
}

/// Объект поверхности: участок, номер, вид, основание (5 см) и направление падения (курс `u8`).
#[derive(Serialize, Deserialize)]
pub struct PropForm(i32, i32, u16, u8, [i32; 3], u8);

impl Wire for PropBroken {
    type Form = PropForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<PropForm> {
        let kind = PropKind::ALL.iter().position(|k| *k == self.kind)? as u8;
        let base = (self.base * 20.0).round().as_ivec3().to_array();
        let heading = (self.away.y.atan2(self.away.x) / std::f32::consts::TAU * 256.0).round() as i32;
        Some(PropForm(self.chunk.x, self.chunk.y, u16::try_from(self.index).ok()?, kind, base, heading.rem_euclid(256) as u8))
    }
    fn from_wire(f: PropForm, _: &dyn EntityIds) -> Option<Self> {
        let angle = f.5 as f32 / 256.0 * std::f32::consts::TAU;
        Some(PropBroken {
            chunk: IVec2::new(f.0, f.1),
            index: u32::from(f.2),
            kind: *PropKind::ALL.get(f.3 as usize)?,
            base: IVec3::from_array(f.4).as_vec3() / 20.0,
            away: Vec2::new(angle.cos(), angle.sin()),
        })
    }
}

impl Wire for WaveStarted {
    type Form = u32;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<u32> {
        Some(self.number)
    }
    fn from_wire(number: u32, _: &dyn EntityIds) -> Option<Self> {
        Some(WaveStarted { number })
    }
}

impl Wire for InterceptStarted {
    type Form = ();
    fn to_wire(&self, _: &dyn EntityIds) -> Option<()> {
        Some(())
    }
    fn from_wire(_: (), _: &dyn EntityIds) -> Option<Self> {
        Some(InterceptStarted)
    }
}

#[derive(Serialize, Deserialize)]
pub struct DerailForm(V, u8);

impl Wire for TrainDerailed {
    type Form = DerailForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<DerailForm> {
        Some(DerailForm(self.position.to_array(), team_u8(self.cause)))
    }
    fn from_wire(f: DerailForm, _: &dyn EntityIds) -> Option<Self> {
        Some(TrainDerailed { position: point(f.0)?, cause: team_from(f.1) })
    }
}

#[derive(Serialize, Deserialize)]
pub struct DestroyedForm(V, u8);

impl Wire for BuildingDestroyed {
    type Form = DestroyedForm;
    fn to_wire(&self, _: &dyn EntityIds) -> Option<DestroyedForm> {
        let cause = match self.cause {
            DestroyCause::Player => 0,
            DestroyCause::Enemy => 1,
            DestroyCause::Collapse => 2,
        };
        Some(DestroyedForm(self.position.to_array(), cause))
    }
    fn from_wire(f: DestroyedForm, _: &dyn EntityIds) -> Option<Self> {
        let cause = match f.1 {
            0 => DestroyCause::Player,
            1 => DestroyCause::Enemy,
            _ => DestroyCause::Collapse,
        };
        Some(BuildingDestroyed { position: point(f.0)?, cause })
    }
}

#[derive(Serialize, Deserialize)]
pub struct ZapForm(V, [V; 2], u32);

impl Wire for InterceptorHit {
    type Form = ZapForm;
    fn to_wire(&self, ids: &dyn EntityIds) -> Option<ZapForm> {
        Some(ZapForm(self.position.to_array(), self.prongs.map(|p| p.to_array()), ids.net_id(self.drone)?.0))
    }
    fn from_wire(f: ZapForm, ids: &dyn EntityIds) -> Option<Self> {
        Some(InterceptorHit { position: point(f.0)?, prongs: [point(f.1[0])?, point(f.1[1])?], drone: ids.entity(NetId(f.2))? })
    }
}

#[derive(Serialize, Deserialize)]
pub struct PickedForm(u8, bool, u32, u16);

impl Wire for WeaponPicked {
    type Form = PickedForm;
    fn to_wire(&self, ids: &dyn EntityIds) -> Option<PickedForm> {
        Some(PickedForm(weapon_u8(self.weapon), self.new, ids.net_id(self.rover)?.0, self.amount))
    }
    fn from_wire(f: PickedForm, ids: &dyn EntityIds) -> Option<Self> {
        Some(WeaponPicked { weapon: weapon_from(f.0), new: f.1, rover: ids.entity(NetId(f.2))?, amount: f.3 })
    }
}

#[derive(Serialize, Deserialize)]
pub struct UpgradeForm(V, u32);

impl Wire for UpgradePicked {
    type Form = UpgradeForm;
    fn to_wire(&self, ids: &dyn EntityIds) -> Option<UpgradeForm> {
        Some(UpgradeForm(self.position.to_array(), ids.net_id(self.rover)?.0))
    }
    fn from_wire(f: UpgradeForm, ids: &dyn EntityIds) -> Option<Self> {
        Some(UpgradePicked { position: point(f.0)?, rover: ids.entity(NetId(f.1))? })
    }
}

/// Клиент: боезапас своего лунохода растёт по подбору у хоста (хост добавил заряды своей копии).
pub fn add_picked_ammo(
    role: Res<crate::netplay::NetRole>,
    mut picked: MessageReader<WeaponPicked>,
    mut rovers: Query<&mut crate::arsenal::Inventory, With<crate::player::LocalPlayer>>,
) {
    if *role != crate::netplay::NetRole::Client {
        picked.clear();
        return;
    }
    for p in picked.read() {
        if let Ok(mut inventory) = rovers.get_mut(p.rover) {
            inventory.add(p.weapon, p.amount);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subsidence::TerrainChanged;
    use crate::terrain::{Terrain, VisibleChunks};

    /// Без реплицируемых: формам кратера и траншеи номера не нужны.
    struct NoIds;

    impl EntityIds for NoIds {
        fn net_id(&self, _: Entity) -> Option<NetId> {
            None
        }
        fn entity(&self, _: NetId) -> Option<Entity> {
            None
        }
    }

    /// Сообщение через пакет и обратно, как его получит клиент.
    fn through_wire<T: Wire>(message: &T) -> T {
        let form = message.to_wire(&NoIds).expect("сообщение пересылается");
        let bytes = postcard::to_stdvec(&form).unwrap();
        T::from_wire(postcard::from_bytes(&bytes).unwrap(), &NoIds).unwrap()
    }

    fn world(seed: u32) -> App {
        let mut app = App::new();
        app.insert_resource(Terrain::new(seed))
            .init_resource::<VisibleChunks>()
            .add_message::<Explosion>()
            .add_message::<TerrainChanged>()
            .add_systems(Update, crate::craters::dig_craters);
        app
    }

    #[test]
    fn недопустимые_числа_из_сети_не_принимаются() {
        // Цвет дома — номер в палитре: за ней спавн дома упал бы.
        assert!(RegionHouses::from_wire(RegionForm(0, 0, vec![(0, [1.0, 2.0], 0.3, 6, 0)]), &NoIds).is_none());
        assert!(RegionHouses::from_wire(RegionForm(0, 0, vec![(0, [1.0, 2.0], 0.3, 5, 4)]), &NoIds).is_some());
        assert!(Explosion::from_wire(ExplosionForm([0.0; 3], f32::INFINITY, 1.0, 0), &NoIds).is_none());
        assert!(Explosion::from_wire(ExplosionForm([f32::NAN, 0.0, 0.0], 5.0, 1.0, 0), &NoIds).is_none());
        assert!(LaserCut::from_wire(LaserCutForm([0.0; 2], [1.0e5, 0.0], 0.0, 1.0), &NoIds).is_none());
        assert!(AirstrikeCalled::from_wire(StrikeForm([0.0; 3], [0.0, 0.0, -1.0], 1_000_000, 0.0), &NoIds).is_none());
        let strike = AirstrikeCalled::from_wire(StrikeForm([0.0; 3], [0.0, 0.0, -1.0], 8, 0.5), &NoIds).unwrap();
        assert_eq!(strike.dir, Vec3::NEG_Z);
    }

    #[test]
    fn кратеры_и_траншея_у_хоста_и_клиента_совпадают() {
        let (mut host, mut client) = (world(11), world(11));
        let ground = |app: &App, x: f32, z: f32| app.world().resource::<Terrain>().height_at(x, z);
        // Серия кратеров по кадрам: залп в одну воронку и рядом, мортира и ракеты разной мощности.
        for frame in 0..6 {
            for k in 0..3 {
                let (x, z) = (10.0 + k as f32 * 2.5, 12.0 - frame as f32 * 0.7);
                let blast = Explosion {
                    position: Vec3::new(x, ground(&host, x, z), z),
                    radius: 3.0 + k as f32,
                    power: 0.8 + 0.2 * k as f32,
                    source_team: Team::Player,
                    by: None,
                };
                host.world_mut().write_message(blast);
                client.world_mut().write_message(through_wire(&blast));
            }
            host.update();
            client.update();
        }
        // Лазерная траншея: хост режет и шлёт `LaserCut`, клиент режет той же функцией.
        let cut = LaserCut { from: Vec2::new(0.0, 0.0), to: Vec2::new(30.0, 20.0), beam_y: ground(&host, 0.0, 0.0) + 1.0, half_width: 1.2 };
        crate::laser::cut_trench(&mut host.world_mut().resource_mut::<Terrain>(), cut.from, cut.to, cut.beam_y, cut.half_width);
        let got = through_wire(&cut);
        crate::laser::cut_trench(&mut client.world_mut().resource_mut::<Terrain>(), got.from, got.to, got.beam_y, got.half_width);
        let mut dug = 0;
        for z in -5..40 {
            for x in -5..40 {
                let (h, c) = (ground(&host, x as f32, z as f32), ground(&client, x as f32, z as f32));
                assert_eq!(h, c, "высота в {x}, {z}");
                let fresh = Terrain::new(11).height_at(x as f32, z as f32);
                dug += usize::from((fresh - h).abs() > 0.05);
            }
        }
        assert!(dug > 50, "рельеф почти не изменился: {dug}");
    }
}
