//! Напарники на экране: короткая полоса здоровья каждого напарника в левом углу, стрелка у края
//! экрана к подбитому напарнику за кадром и надпись своему подбитому луноходу. Только в команде.
//!
//! Узлы создаются при старте на всех возможных напарников и только показываются и прячутся:
//! во время забега интерфейс не создаётся.

use bevy::prelude::*;

use crate::camera::GameCamera;
use crate::combat::Health;
use crate::coop::Downed;
use crate::frame::GameSet;
use crate::hud::{MARGIN, RunUi, SafeAnchor};
use crate::player::{LocalPlayer, MAX_PLAYERS, Player, PlayerCount, player_color};
use crate::rover::Rover;
use crate::run::GameState;

/// Полоса здоровья напарника, точки интерфейса.
const BAR: Vec2 = Vec2::new(120.0, 10.0);

/// Сверху над полосами напарников: под полосой здоровья и тревогой.
const PANEL_TOP: f32 = 100.0;

/// Отступ стрелки от края экрана, точки интерфейса.
const ARROW_INSET: f32 = 36.0;

/// Строка напарника: номер места по порядку игроков без своего.
#[derive(Component)]
struct MateRow(usize);

/// Заполненная часть полосы напарника.
#[derive(Component)]
struct MateFill(usize);

/// Цветной квадрат напарника.
#[derive(Component)]
struct MateSwatch(usize);

/// Стрелка к подбитому напарнику за краем экрана.
#[derive(Component)]
struct MateArrow(usize);

/// Надпись своему подбитому луноходу.
#[derive(Component)]
struct DownedNotice;

/// Шкала подъёма под надписью.
#[derive(Component)]
struct DownedReviveFill;

/// Плагин интерфейса напарников.
pub struct TeamHudPlugin;

impl Plugin for TeamHudPlugin {
    fn build(&self, app: &mut App) {
        // Число игроков сетевого забега приходит из лобби (`net::lobby`): панель строится заново.
        app.add_systems(Startup, spawn_team_hud)
            .add_systems(Update, spawn_team_hud.run_if(resource_changed::<PlayerCount>).in_set(GameSet::Screens))
            .add_systems(Update, (update_mates, update_arrows, update_notice).in_set(GameSet::Presentation));
    }
}

/// Корень панели напарников.
#[derive(Component)]
struct TeamPanel;

fn spawn_team_hud(mut commands: Commands, count: Res<PlayerCount>, panels: Query<Entity, With<TeamPanel>>) {
    for panel in &panels {
        commands.entity(panel).despawn();
    }
    if !count.team() {
        return;
    }
    let mates = (MAX_PLAYERS - 1) as usize;
    commands
        .spawn((
            TeamPanel,
            RunUi,
            SafeAnchor { left: Some(MARGIN), top: Some(PANEL_TOP), ..default() },
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(MARGIN),
                top: Val::Px(PANEL_TOP),
                flex_direction: FlexDirection::Column,
                row_gap: Val::Px(6.0),
                ..default()
            },
        ))
        .with_children(|panel| {
            for slot in 0..mates {
                panel
                    .spawn((
                        MateRow(slot),
                        Node {
                            flex_direction: FlexDirection::Row,
                            align_items: AlignItems::Center,
                            column_gap: Val::Px(6.0),
                            display: Display::None,
                            ..default()
                        },
                    ))
                    .with_children(|row| {
                        row.spawn((
                            MateSwatch(slot),
                            Node {
                                width: Val::Px(12.0),
                                height: Val::Px(12.0),
                                ..default()
                            },
                            BackgroundColor(Color::WHITE),
                        ));
                        row.spawn((
                            Node {
                                width: Val::Px(BAR.x),
                                height: Val::Px(BAR.y),
                                padding: UiRect::all(Val::Px(2.0)),
                                ..default()
                            },
                            BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.6)),
                        ))
                        .with_children(|bar| {
                            bar.spawn((
                                MateFill(slot),
                                Node {
                                    width: Val::Percent(100.0),
                                    height: Val::Percent(100.0),
                                    ..default()
                                },
                                BackgroundColor(Color::WHITE),
                            ));
                        });
                    });
            }
        });
    for slot in 0..mates {
        commands.spawn((
            TeamPanel,
            MateArrow(slot),
            Text::new("↑"),
            TextFont {
                font_size: FontSize::Px(34.0),
                ..default()
            },
            TextColor(Color::WHITE),
            Node {
                position_type: PositionType::Absolute,
                ..default()
            },
            Visibility::Hidden,
        ));
    }
    commands
        .spawn((
            TeamPanel,
            DownedNotice,
            Node {
                position_type: PositionType::Absolute,
                top: Val::Percent(30.0),
                left: Val::Px(0.0),
                right: Val::Px(0.0),
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::Center,
                row_gap: Val::Px(8.0),
                ..default()
            },
            Visibility::Hidden,
        ))
        .with_children(|notice| {
            notice.spawn((
                Text::new("ПОДБИТ: НАПАРНИК ПОДНИМЕТ РЕМОНТОМ"),
                TextFont {
                    font_size: FontSize::Px(26.0),
                    ..default()
                },
                TextColor(Color::srgb(1.0, 0.35, 0.25)),
                Node {
                    padding: UiRect::axes(Val::Px(12.0), Val::Px(4.0)),
                    ..default()
                },
                BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.55)),
            ));
            notice
                .spawn((
                    Node {
                        width: Val::Px(240.0),
                        height: Val::Px(12.0),
                        padding: UiRect::all(Val::Px(2.0)),
                        ..default()
                    },
                    BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.6)),
                ))
                .with_children(|bar| {
                    bar.spawn((
                        DownedReviveFill,
                        Node {
                            width: Val::Percent(0.0),
                            height: Val::Percent(100.0),
                            ..default()
                        },
                        BackgroundColor(Color::WHITE),
                    ));
                });
        });
}

/// Напарники по порядку игроков: здоровье, подбит ли и шкала подъёма.
type Mates<'w, 's> =
    Query<'w, 's, (&'static Player, &'static Health, Option<&'static Downed>, &'static Transform), (With<Rover>, Without<LocalPlayer>)>;

fn sorted_mates<'a>(mates: &'a Mates) -> Vec<(&'a Player, &'a Health, Option<&'a Downed>, &'a Transform)> {
    let mut list: Vec<_> = mates.iter().collect();
    list.sort_by_key(|(player, ..)| **player);
    list
}

/// Цвет полосы здоровья напарника: зелёный, жёлтый, красный.
fn mate_bar_color(fraction: f32) -> Color {
    if fraction > 0.5 {
        Color::srgb(0.3, 0.85, 0.3)
    } else if fraction > 0.25 {
        Color::srgb(0.95, 0.8, 0.2)
    } else {
        Color::srgb(0.95, 0.25, 0.2)
    }
}

/// Полосы напарников: здоровье; у подбитого — пустая полоса мигает, белым растёт шкала подъёма.
fn update_mates(
    time: Res<Time<Real>>,
    mates: Mates,
    mut rows: Query<(&MateRow, &mut Node), (Without<MateFill>, Without<MateSwatch>)>,
    mut fills: Query<(&MateFill, &mut Node, &mut BackgroundColor), (Without<MateRow>, Without<MateSwatch>)>,
    mut swatches: Query<(&MateSwatch, &mut BackgroundColor), (Without<MateFill>, Without<MateRow>)>,
) {
    let list = sorted_mates(&mates);
    let blink = (time.elapsed_secs() * 4.0).fract() < 0.5;
    for (row, mut node) in &mut rows {
        let display = if row.0 < list.len() { Display::Flex } else { Display::None };
        if node.display != display {
            node.display = display;
        }
    }
    for (swatch, mut color) in &mut swatches {
        if let Some((player, ..)) = list.get(swatch.0) {
            color.set_if_neq(BackgroundColor(player_color(**player)));
        }
    }
    for (fill, mut node, mut color) in &mut fills {
        let Some((_, health, downed, _)) = list.get(fill.0) else {
            continue;
        };
        let (share, wanted) = match downed {
            Some(downed) => (downed.revive, if blink { Color::WHITE } else { Color::srgb(1.0, 0.3, 0.25) }),
            None => (health.fraction(), mate_bar_color(health.fraction())),
        };
        // У подбитого без ремонта полоса пустая, но мигает красной чертой.
        let width = Val::Percent(if downed.is_some() { (share * 100.0).max(4.0) } else { share * 100.0 });
        if node.width != width {
            node.width = width;
        }
        color.set_if_neq(BackgroundColor(wanted));
    }
}

/// Стрелка направления на экране для смещения `d` от центра (ось y — вниз).
fn arrow_glyph(d: Vec2) -> &'static str {
    let angle = (-d.y).atan2(d.x).to_degrees();
    let sector = ((angle + 360.0 + 22.5) / 45.0) as i32 % 8;
    ["→", "↗", "↑", "↖", "←", "↙", "↓", "↘"][sector as usize]
}

/// Стрелки к подбитым напарникам за краем кадра: у края экрана, цвета напарника, мигают.
fn update_arrows(
    time: Res<Time<Real>>,
    state: Res<State<GameState>>,
    mates: Mates,
    camera: Query<(&Camera, &GlobalTransform), With<GameCamera>>,
    window: Query<&Window>,
    mut arrows: Query<(&MateArrow, &mut Node, &mut Text, &mut TextColor, &mut Visibility)>,
) {
    let list = sorted_mates(&mates);
    let (Ok((camera, camera_transform)), Ok(window)) = (camera.single(), window.single()) else {
        return;
    };
    let size = window.size();
    let center = size * 0.5;
    let blink = (time.elapsed_secs() * 3.0).fract() < 0.7;
    for (arrow, mut node, mut text, mut color, mut visibility) in &mut arrows {
        let target = list
            .get(arrow.0)
            .filter(|(_, _, downed, _)| downed.is_some() && *state.get() == GameState::Playing);
        let Some((player, _, _, transform)) = target else {
            visibility.set_if_neq(Visibility::Hidden);
            continue;
        };
        let screen = camera.world_to_viewport(camera_transform, transform.translation).ok();
        let inside = screen.is_some_and(|s| s.x > 0.0 && s.y > 0.0 && s.x < size.x && s.y < size.y);
        if inside {
            visibility.set_if_neq(Visibility::Hidden);
            continue;
        }
        // Позади камеры экранной точки нет: направление — по плану мира (север вверху экрана).
        let d = match screen {
            Some(s) => s - center,
            None => {
                let flat = transform.translation - camera_transform.translation();
                Vec2::new(flat.x, flat.z)
            }
        };
        let d = d.normalize_or(Vec2::NEG_Y);
        let k = ((center.x - ARROW_INSET) / d.x.abs().max(1e-3)).min((center.y - ARROW_INSET) / d.y.abs().max(1e-3));
        let at = center + d * k;
        let (left, top) = (Val::Px(at.x - 12.0), Val::Px(at.y - 20.0));
        if node.left != left || node.top != top {
            node.left = left;
            node.top = top;
        }
        let glyph = arrow_glyph(d);
        if text.0 != glyph {
            text.0 = glyph.to_string();
        }
        color.set_if_neq(TextColor(player_color(**player)));
        visibility.set_if_neq(if blink { Visibility::Inherited } else { Visibility::Hidden });
    }
}

/// Свой луноход подбит: надпись и шкала подъёма.
fn update_notice(
    state: Res<State<GameState>>,
    local: Query<Option<&Downed>, (With<Rover>, With<LocalPlayer>)>,
    mut notice: Query<&mut Visibility, With<DownedNotice>>,
    mut fill: Query<&mut Node, With<DownedReviveFill>>,
) {
    let downed = local.single().ok().flatten().filter(|_| *state.get() == GameState::Playing);
    for mut visibility in &mut notice {
        visibility.set_if_neq(if downed.is_some() { Visibility::Inherited } else { Visibility::Hidden });
    }
    if let Some(downed) = downed {
        for mut node in &mut fill {
            let width = Val::Percent(downed.revive * 100.0);
            if node.width != width {
                node.width = width;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn стрелка_смотрит_в_сторону_напарника() {
        assert_eq!(arrow_glyph(Vec2::new(1.0, 0.0)), "→");
        assert_eq!(arrow_glyph(Vec2::new(0.0, -1.0)), "↑");
        assert_eq!(arrow_glyph(Vec2::new(-1.0, 1.0)), "↙");
        assert_eq!(arrow_glyph(Vec2::new(0.0, 1.0)), "↓");
    }
}
