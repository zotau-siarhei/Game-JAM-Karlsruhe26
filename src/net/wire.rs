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

fn v(a: V) -> Vec3 {
    Vec3::from_array(a)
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
                Some(Self { position: v(form) })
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
        Some(Explosion { position: v(f.0), radius: f.1, power: f.2, source_team: team_from(f.3), by: None })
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
        Some(Died { entity: ids.entity(NetId(f.0))?, position: v(f.1), killer: team_from(f.2), by: None })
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
        Some(FireShell { origin: v(f.0), target: v(f.1), team: team_from(f.2), power: f.3, radius: f.4, cluster: f.5, by: None })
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
        Some(FireRocket { origin: v(f.0), target: v(f.1), team: team_from(f.2), by: None })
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
        Some(FireLaser {
            origin: v(f.0),
            direction: v(f.1),
            team: team_from(f.2),
            damage: f.3,
            length: f.4,
            half_width: f.5,
            end_blast: f.6,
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
        Some(FireBullet { origin: v(f.0), direction: v(f.1), team: team_from(f.2), damage: f.3, heavy: f.4, by: None })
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
        Some(LaserCut { from: Vec2::from_array(f.0), to: Vec2::from_array(f.1), beam_y: f.2, half_width: f.3 })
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
        Some(HouseRuined { id, blast: f.3.map(v) })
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
        let houses = f
            .2
            .into_iter()
            .map(|(kind, position, yaw, wall, roof)| crate::settlements::HouseLayout {
                kind: match kind {
                    0 => Hut,
                    1 => TwoStory,
                    _ => Barrack,
                },
                position: Vec2::from_array(position),
                yaw,
                wall_color: wall as usize,
                roof_color: roof as usize,
            })
            .collect();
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
        Some(CapsuleMarked { target: v(f.0), kind: *ENEMY_KINDS.get(f.1 as usize)? })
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
        Some(AirstrikeCalled { center: v(f.0), dir: v(f.1), bombs: f.2, delay: f.3, by: None })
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
        Some(TrainDerailed { position: v(f.0), cause: team_from(f.1) })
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
        Some(BuildingDestroyed { position: v(f.0), cause })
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
        Some(InterceptorHit { position: v(f.0), prongs: f.1.map(v), drone: ids.entity(NetId(f.2))? })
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
        Some(UpgradePicked { position: v(f.0), rover: ids.entity(NetId(f.1))? })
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
