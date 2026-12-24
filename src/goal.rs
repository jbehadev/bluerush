//! Winning and losing, for levels with a `goal:` section in their yaml.
//!
//! You win if enough of the city still stands when the time is up, and lose as
//! soon as too little of it does (buildings don't come back). A panel at the top
//! shows the time left and what has survived; the verdict stays up until R or a
//! new level.
//!
//! Turning the storm off or rebuilding the city would make winning meaningless,
//! so either one makes it just practice until you start over.

use bevy::prelude::*;
use serde::{Deserialize, Serialize};

use crate::cars::{Driving, Fleet};
use crate::flood::{Source, Storm, Wave, PANEL_WIDTH};
use crate::scenery::{ActiveScenery, RebuildScenery, Tally};

/// The `goal:` section of a level yaml.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct GoalConfig {
    /// Share of the buildings (0..1) that must still stand…
    pub save: f32,
    /// …this many seconds into the level.
    pub time: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
enum Attempt {
    #[default]
    Playing,
    Practice,
    Won,
    Lost,
}

/// The current level's goal, if it has one, and how it's going.
#[derive(Resource, Default)]
pub(crate) struct Goal {
    pub(crate) config: Option<GoalConfig>,
    attempt: Attempt,
}

impl Goal {
    pub(crate) fn new(config: Option<GoalConfig>) -> Self {
        Goal { config, attempt: Attempt::Playing }
    }
}

/// How it stands `secs` in, with `standing` of `total` buildings left.
fn judge(goal: &GoalConfig, secs: f32, standing: usize, total: usize) -> Attempt {
    if (standing as f32) < goal.save * total as f32 {
        Attempt::Lost
    } else if secs >= goal.time {
        Attempt::Won
    } else {
        Attempt::Playing
    }
}

fn keep_score(
    mut goal: ResMut<Goal>,
    keys: Res<ButtonInput<KeyCode>>,
    (source, wave, active): (Res<Source>, Res<Wave>, Res<ActiveScenery>),
    storm: Res<Storm>,
    tally: Res<Tally>,
) {
    let Some(config) = goal.config else { return };
    if source.is_changed() || keys.just_pressed(KeyCode::KeyR) {
        goal.attempt = if wave.is_steady() { Attempt::Playing } else { Attempt::Practice };
        return; // the city is being rebuilt; count it from the next frame
    }
    if goal.attempt != Attempt::Playing || tally.homes.1 == 0 {
        return;
    }
    goal.attempt = if active.is_changed() || !wave.is_steady() {
        Attempt::Practice
    } else {
        judge(&config, storm.elapsed, tally.homes.0, tally.homes.1)
    };
}

#[derive(Component)]
struct Panel;

#[derive(Component)]
enum Line {
    Verdict,
    Clock,
    Count,
}

fn setup_panel(mut commands: Commands) {
    let text = |line: Line, size: f32| {
        (line, Text::new(""), TextFont { font_size: FontSize::Px(size), ..default() }, TextColor(Color::WHITE))
    };
    // A strip across the top that keeps the panel in the middle of the view.
    commands
        .spawn((
            Panel,
            Visibility::Hidden,
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(PANEL_WIDTH),
                right: Val::Px(0.0),
                top: Val::Px(8.0),
                justify_content: JustifyContent::Center,
                ..default()
            },
        ))
        .with_children(|strip| {
            strip
                .spawn((
                    Node {
                        flex_direction: FlexDirection::Column,
                        align_items: AlignItems::Center,
                        padding: UiRect::axes(Val::Px(16.0), Val::Px(8.0)),
                        row_gap: Val::Px(4.0),
                        ..default()
                    },
                    BackgroundColor(Color::srgba(0.08, 0.09, 0.12, 0.8)),
                ))
                .with_children(|panel| {
                    panel.spawn(text(Line::Verdict, 34.0));
                    panel.spawn(text(Line::Clock, 18.0));
                    panel.spawn(text(Line::Count, 14.0));
                });
        });
}

/// `secs` as minutes and seconds, rounded up so it reads 0:00 only at the end.
fn clock(secs: f32) -> String {
    let s = secs.max(0.0).ceil() as u32;
    format!("{}:{:02}", s / 60, s % 60)
}

fn update_panel(
    goal: Res<Goal>,
    storm: Res<Storm>,
    tally: Res<Tally>,
    (fleet, driving): (Res<Fleet>, Query<(), With<Driving>>),
    mut panel: Query<&mut Visibility, With<Panel>>,
    mut lines: Query<(&Line, &mut Text, &mut TextColor, &mut Node)>,
) {
    let config = goal.config.filter(|_| tally.homes.1 > 0);
    for mut v in &mut panel {
        v.set_if_neq(if config.is_some() { Visibility::Inherited } else { Visibility::Hidden });
    }
    let Some(config) = config else { return };
    let (standing, total) = tally.homes;
    let need = (config.save * total as f32).ceil() as usize;
    for (line, mut text, mut colour, mut node) in &mut lines {
        let (words, paint) = match (line, goal.attempt) {
            (Line::Verdict, Attempt::Won) => ("City saved!".into(), Color::srgb(0.45, 0.90, 0.50)),
            (Line::Verdict, Attempt::Lost) => ("City lost".into(), Color::srgb(1.0, 0.42, 0.36)),
            (Line::Verdict, _) => (String::new(), Color::WHITE),
            (Line::Clock, Attempt::Playing) => (format!("Hold out for {}", clock(config.time - storm.elapsed)), Color::WHITE),
            (Line::Clock, Attempt::Practice) => ("Practice - set WAVE to Flood and press R to play".into(), Color::srgb(0.98, 0.82, 0.35)),
            (Line::Clock, _) => ("Press R to play again".into(), Color::WHITE),
            (Line::Count, _) => {
                let warn = standing < need + total / 20; // nearly lost
                let paint = if warn { Color::srgb(1.0, 0.62, 0.40) } else { Color::srgb(0.80, 0.82, 0.88) };
                let (up, bridges) = tally.bridges;
                let cars = driving.iter().count();
                (format!("Buildings {standing}/{total} (save {need})    Bridges {up}/{bridges}    Cars {cars}/{}", fleet.0), paint)
            }
        };
        // `set_if_neq`, so the text is only laid out again when it changes.
        node.set_if_neq(Node { display: if words.is_empty() { Display::None } else { Display::Flex }, ..default() });
        text.set_if_neq(Text::new(words));
        colour.set_if_neq(TextColor(paint));
    }
}

pub struct GoalPlugin;

impl Plugin for GoalPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Startup, setup_panel).add_systems(
            Update,
            (keep_score, update_panel)
                .chain()
                .after(RebuildScenery)
                .run_if(resource_exists::<Goal>)
                .run_if(resource_exists::<Source>),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::city::tests::river_x;
    use crate::flood::{build_wall, cell_to_world, headless};

    /// Play River City with walls (each a run of points, in cells) of `weight`
    /// until it's won or lost. Returns the verdict, when, and what stood.
    fn play(walls: &[Vec<Vec2>], weight: f32) -> (Attempt, f32, usize) {
        let mut app = headless("levels/river-city.yaml");
        app.update();
        app.update();
        for run in walls {
            for w in run.windows(2) {
                build_wall(app.world_mut(), cell_to_world(w[0].x, w[0].y), cell_to_world(w[1].x, w[1].y), weight);
            }
        }
        for _ in 0..300 * 60 {
            app.update();
            let attempt = app.world().resource::<Goal>().attempt;
            if attempt != Attempt::Playing {
                return (attempt, app.world().resource::<Storm>().elapsed, app.world().resource::<Tally>().homes.0);
            }
        }
        panic!("the game never ends");
    }

    /// A levee along the left bank from row `from`, drawn as straight walls
    /// `step` rows long, its upstream end turned inland to meet the hills.
    fn left_levee(from: usize, to: usize, step: usize) -> Vec<Vec2> {
        let bank = |z: usize| Vec2::new(river_x(z as f32) - 17.0, z as f32);
        let mut run = vec![Vec2::new(river_x(from as f32) - 60.0, from as f32 - 4.0)];
        run.extend((from..to).step_by(step).map(bank));
        run.push(bank(to));
        run
    }

    /// Straight walls a player could draw in a few drags, on one bank.
    #[test]
    fn a_heavy_levee_tied_into_the_hill_saves_the_city() {
        let (verdict, secs, standing) = play(&[left_levee(126, 270, 24)], 5000.0);
        println!("{verdict:?} at {secs:.0}s with {standing} standing");
        assert_eq!(verdict, Attempt::Won);
    }

    #[test]
    fn a_city_left_alone_is_lost() {
        let (verdict, secs, standing) = play(&[], 0.0);
        println!("{verdict:?} at {secs:.0}s with {standing} standing");
        assert_eq!(verdict, Attempt::Lost);
        assert!(secs > 110.0, "it's over before you can do anything: {secs}");
    }

    #[test]
    fn it_is_won_at_the_end_and_lost_at_once() {
        let goal = GoalConfig { save: 0.8, time: 100.0 };
        assert_eq!(judge(&goal, 50.0, 80, 100), Attempt::Playing);
        assert_eq!(judge(&goal, 50.0, 79, 100), Attempt::Lost);
        assert_eq!(judge(&goal, 100.0, 80, 100), Attempt::Won);
        assert_eq!(judge(&goal, 100.0, 79, 100), Attempt::Lost);
    }

    #[test]
    fn stopping_the_storm_is_only_practice_until_you_start_over() {
        let mut app = headless("levels/river-city.yaml");
        let attempt = |app: &App| app.world().resource::<Goal>().attempt;
        app.update();
        app.update();
        app.update();
        assert_eq!(attempt(&app), Attempt::Playing);
        assert_eq!(app.world().resource::<Tally>().bridges, (2, 2));
        assert!(app.world().resource::<Tally>().homes.0 > 250);
        app.world_mut().resource_mut::<Wave>().stop();
        app.update();
        assert_eq!(attempt(&app), Attempt::Practice);
        app.world_mut().resource_mut::<Wave>().restart();
        app.update();
        assert_eq!(attempt(&app), Attempt::Practice, "turning it back on doesn't undo it");
        app.world_mut().resource_mut::<ButtonInput<KeyCode>>().press(KeyCode::KeyR);
        app.update();
        assert_eq!(attempt(&app), Attempt::Playing);
    }

    #[test]
    fn the_clock_reads_minutes_and_seconds() {
        assert_eq!(clock(195.0), "3:15");
        assert_eq!(clock(59.2), "1:00");
        assert_eq!(clock(0.4), "0:01");
        assert_eq!(clock(-3.0), "0:00");
    }
}
