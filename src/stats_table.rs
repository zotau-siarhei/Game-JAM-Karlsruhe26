//! Таблица сравнения игроков на экране конца забега (`run::draw_game_over`): строка на игрока,
//! столбцы — нанесённый урон, всего убийств, убийства по типам врагов (в шапке — живой портрет
//! врага, `portraits`), полученный урон, лечение и время в строю. Лучшее в столбце — цветом,
//! своя строка подсвечена. Числа — из `player_stats::PlayerStats`.

use bevy::prelude::*;

use crate::player_stats::{KILL_KINDS, KILL_NAMES, PlayerLine, PlayerNames, PlayerStats};
use crate::portraits::Portraits;
use crate::run::{TITLE_COLOR, screen_line};

/// Сторона портрета в шапке, пикселей интерфейса.
const PORTRAIT: f32 = 60.0;
/// Размер чисел и шапки.
const FONT: f32 = 20.0;
const LABEL_FONT: f32 = 12.0;
/// Подсветка своей строки.
const OWN_ROW: Color = Color::srgba(1.0, 1.0, 1.0, 0.1);
const NUMBER_COLOR: Color = Color::WHITE;

/// Столбец таблицы: как читать число из строки счёта и какое число лучше.
struct Column {
    /// Шапка: подпись или портрет типа врага.
    head: Head,
    value: Box<dyn Fn(&PlayerLine) -> f32>,
    text: fn(f32) -> String,
    /// Лучше меньше (полученный урон).
    lower_better: bool,
}

enum Head {
    Label(&'static str),
    Portrait(usize),
}

fn whole(value: f32) -> String {
    format!("{:.0}", value)
}

/// Здоровье лунохода — в долях его запаса: «полный запас» — 100 %, за забег бывает больше.
fn percent(value: f32) -> String {
    format!("{:.0}%", value / crate::combat::ROVER_MAX_HEALTH * 100.0)
}

/// Есть ли в таблице столбец типа врага `kind`: его кто-то убил. Портреты (`portraits`) ставят
/// модели только таких типов.
pub fn kind_shown(stats: &PlayerStats, kind: usize) -> bool {
    has_column(&stats.present().collect::<Vec<_>>(), kind)
}

fn has_column(lines: &[(u8, &PlayerLine)], kind: usize) -> bool {
    // Проверка портретов: `SPACE_GUARD_ALL_KINDS=1` — столбцы всех типов врагов.
    std::env::var("SPACE_GUARD_ALL_KINDS").is_ok() || lines.iter().any(|(_, line)| line.kills[kind] > 0)
}

/// Столбцы таблицы: убийства по типу — только тех типов, которых кто-то убил.
fn columns(lines: &[(u8, &PlayerLine)]) -> Vec<Column> {
    let mut columns = vec![
        Column {
            head: Head::Label("DAMAGE"),
            value: Box::new(|l| l.dealt),
            text: whole,
            lower_better: false,
        },
        Column {
            head: Head::Label("KILLS"),
            value: Box::new(|l| l.total_kills() as f32),
            text: whole,
            lower_better: false,
        },
    ];
    for kind in 0..KILL_KINDS {
        if has_column(lines, kind) {
            columns.push(Column {
                head: Head::Portrait(kind),
                value: Box::new(move |l| f32::from(l.kills[kind])),
                text: whole,
                lower_better: false,
            });
        }
    }
    columns.extend([
        Column {
            head: Head::Label("TAKEN"),
            value: Box::new(|l| l.taken),
            text: percent,
            lower_better: true,
        },
        Column {
            head: Head::Label("HEALED"),
            value: Box::new(|l| l.healed),
            text: percent,
            lower_better: false,
        },
        Column {
            head: Head::Label("ALIVE"),
            value: Box::new(|l| l.alive),
            text: crate::hud::format_time,
            lower_better: false,
        },
    ]);
    columns
}

/// Лучшее значение столбца; `None` — выделять нечего (у всех одинаково).
fn best(values: &[f32], lower_better: bool) -> Option<f32> {
    let pick = |a: f32, b: f32| if lower_better { a.min(b) } else { a.max(b) };
    let best = values.iter().copied().reduce(pick)?;
    let rounded = |v: f32| v.round();
    values
        .iter()
        .any(|&v| rounded(v) != rounded(best))
        .then_some(best)
}

fn cell(own: bool) -> impl Bundle {
    (
        Node {
            padding: UiRect::axes(Val::Px(8.0), Val::Px(3.0)),
            justify_content: JustifyContent::Center,
            align_items: AlignItems::Center,
            flex_direction: FlexDirection::Column,
            ..default()
        },
        BackgroundColor(if own { OWN_ROW } else { Color::NONE }),
    )
}

/// Таблица сравнения внутри экрана `screen`. `me` — номер своего игрока.
pub fn spawn(
    screen: &mut ChildSpawnerCommands,
    stats: &PlayerStats,
    names: &PlayerNames,
    me: u8,
    portraits: &Portraits,
) {
    let lines: Vec<(u8, &PlayerLine)> = stats.present().collect();
    let columns = columns(&lines);
    // Одинаковые имена (у всех имя по умолчанию) различает номер игрока.
    let label = |player: u8| {
        let name = names.of(player);
        let twins = lines
            .iter()
            .filter(|(other, _)| names.of(*other) == name)
            .count()
            > 1;
        if twins {
            format!("{name} {}", player + 1)
        } else {
            name
        }
    };
    let mut tracks = vec![GridTrack::auto()];
    tracks.extend(columns.iter().map(|_| GridTrack::auto()));
    screen
        .spawn(Node {
            display: Display::Grid,
            grid_template_columns: tracks,
            row_gap: Val::Px(2.0),
            margin: UiRect::vertical(Val::Px(6.0)),
            ..default()
        })
        .with_children(|grid| {
            // Шапка.
            grid.spawn(cell(false));
            for column in &columns {
                grid.spawn(cell(false))
                    .with_children(|head| match column.head {
                        Head::Label(label) => {
                            head.spawn(screen_line(
                                label,
                                LABEL_FONT + 2.0,
                                crate::run::HINT_COLOR,
                            ));
                        }
                        Head::Portrait(kind) => {
                            head.spawn((
                                ImageNode {
                                    image: portraits.image.clone(),
                                    rect: Some(Portraits::rect(kind)),
                                    ..default()
                                },
                                Node {
                                    width: Val::Px(PORTRAIT),
                                    height: Val::Px(PORTRAIT),
                                    ..default()
                                },
                            ));
                            head.spawn(screen_line(
                                KILL_NAMES[kind],
                                LABEL_FONT,
                                crate::run::HINT_COLOR,
                            ));
                        }
                    });
            }
            let bests: Vec<Option<f32>> = columns
                .iter()
                .map(|column| {
                    let values: Vec<f32> =
                        lines.iter().map(|(_, line)| (column.value)(line)).collect();
                    best(&values, column.lower_better)
                })
                .collect();
            for (player, line) in &lines {
                let own = *player == me;
                let color = crate::player::player_color(crate::player::Player(*player));
                grid.spawn(cell(own)).with_children(|name| {
                    name.spawn(screen_line(label(*player), FONT, color));
                });
                for (column, best) in columns.iter().zip(&bests) {
                    let value = (column.value)(line);
                    let top = best.is_some_and(|best| value.round() == best.round());
                    grid.spawn(cell(own)).with_children(|number| {
                        number.spawn(screen_line(
                            (column.text)(value),
                            FONT,
                            if top { TITLE_COLOR } else { NUMBER_COLOR },
                        ));
                    });
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn лучшее_в_столбце() {
        assert_eq!(best(&[10.0, 30.0, 20.0], false), Some(30.0));
        assert_eq!(best(&[10.0, 30.0, 20.0], true), Some(10.0));
        // У всех поровну — выделять нечего.
        assert_eq!(best(&[0.0, 0.0], false), None);
    }

    #[test]
    fn столбцы_только_тех_типов_что_убиты() {
        let mut a = PlayerLine {
            present: true,
            ..default()
        };
        a.kills[6] = 1;
        let b = PlayerLine {
            present: true,
            ..default()
        };
        let columns = columns(&[(0, &a), (1, &b)]);
        let portraits: Vec<usize> = columns
            .iter()
            .filter_map(|c| match c.head {
                Head::Portrait(kind) => Some(kind),
                Head::Label(_) => None,
            })
            .collect();
        assert_eq!(portraits, vec![6]);
        assert_eq!(columns.len(), 6);
    }
}
