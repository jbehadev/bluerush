//! Bridges: a deck in sections, resting on piers that stand in the river.
//!
//! This is a child module of `scenery`, so it can use its parent's private
//! helpers (`use super::*`) without them being visible to the rest of the game.
//!
//! The water has one surface per grid cell, so it can't run both under and over
//! something. That suits a bridge:
//!   * Piers block the water (a `Blocker`), so it squeezes through between them.
//!     They are ordinary `Breakable`s: a strong current or soil washed away from
//!     around the foot brings one down.
//!   * The deck blocks nothing. It hangs above the river until the water rises to
//!     its underside; from then on the current drags at it and lifts it.
//!   * A section falls when that wears it out, or when a pier under it goes. The
//!     wreck lies in the river and holds the water back a little.

use super::*;

const SECTIONS: usize = 4; // per bridge, with a pier at each join
const WIDTH: f32 = 16.0; // a street and its pavements
const THICK: f32 = 2.0; // of the deck
const RISE: f32 = 0.3; // how far its top lies above the highest ground under it
const PIER_THICK: f32 = 4.0;
const PIER_FOOT: f32 = 6.0; // how far a pier reaches down into the ground
const PIER_STRENGTH: f32 = 220.0; // load it bears (see `water_load`)
const DECK_STRENGTH: f32 = 5.0; // load it bears (see `deck_load`)
const LIFT: f32 = 0.4; // how much even still water pushes at a deck it has reached
const FALL_SECS: f32 = 1.2;
const WRECK: f32 = 2.5; // how high a fallen section lies above the riverbed

/// One stretch of deck. `a` and `b` are the ends of its road surface.
#[derive(Clone, Debug)]
pub(super) struct Section {
    a: Vec3,
    b: Vec3,
    cells: Vec<usize>, // under it
}

#[derive(Clone, Debug)]
pub(super) struct Bridge {
    sections: Vec<Section>, // from one bank to the other
    piers: Vec<Vec3>,       // tops; pier k holds up sections k and k + 1
}

impl Section {
    fn middle(&self) -> Vec3 {
        (self.a + self.b) / 2.0
    }

    /// Turned to run from `a` to `b` along its own x axis.
    fn rotation(&self) -> Quat {
        let d = self.b - self.a;
        Quat::from_rotation_y((-d.z).atan2(d.x)) * Quat::from_rotation_z(d.y.atan2(d.x.hypot(d.z)))
    }

    /// Height of the underside.
    fn under(&self) -> f32 {
        self.a.y.min(self.b.y) - THICK
    }
}

impl Bridge {
    /// A bridge between two street crossings (world x, z).
    pub(super) fn new(ground: &[f32], (from, to): (Vec2, Vec2)) -> Self {
        let height = |p: Vec2| {
            let half = (W - 1) as f32 / 2.0;
            ground_at(ground, p.x / CELL + half, p.y / CELL + (D - 1) as f32 / 2.0)
        };
        let along = (to - from).normalize_or(Vec2::X);
        // Start at the edge of each crossing, not in the middle of it.
        let (from, to) = (from + along * ROAD_HALF, to - along * ROAD_HALF);
        let (start, end) = (height(from), height(to));
        // Level with the street at both ends, raised enough to clear any bumps.
        let line = |t: f32| start + (end - start) * t;
        let bump = (0..=40)
            .map(|k| k as f32 / 40.0)
            .map(|t| height(from.lerp(to, t)) - line(t))
            .fold(0.0, f32::max);
        // The piers share out the river, not the banks: find where the ground
        // first and last lies well below the deck.
        let over_river: Vec<f32> =
            (0..=80).map(|k| k as f32 / 80.0).filter(|&t| line(t) - height(from.lerp(to, t)) > 6.0).collect();
        let (first, last) = match over_river[..] {
            [first, .., last] => (first, last),
            _ => (0.0, 1.0),
        };
        let point = |k: usize| {
            let t = match k {
                0 => 0.0,
                SECTIONS => 1.0,
                _ => first + (last - first) * k as f32 / SECTIONS as f32,
            };
            let p = from.lerp(to, t);
            Vec3::new(p.x, line(t) + bump + RISE, p.y)
        };
        let sections = (0..SECTIONS)
            .map(|k| {
                let mut s = Section { a: point(k), b: point(k + 1), cells: Vec::new() };
                let half = Vec2::new(s.a.distance(s.b), WIDTH) / 2.0;
                s.cells = cells_under(s.middle(), half, s.rotation());
                s
            })
            .collect();
        Bridge { sections, piers: (1..SECTIONS).map(|k| point(k) - Vec3::Y * THICK).collect() }
    }

    /// Everywhere it covers, so no trees grow through it.
    pub(super) fn cells(&self) -> impl Iterator<Item = usize> + '_ {
        self.sections.iter().flat_map(|s| s.cells.iter().copied())
    }

    fn pier_cells(&self, k: usize) -> Vec<usize> {
        // Piers stand square to the deck, so they're turned the same way.
        cells_under(self.piers[k], Vec2::new(PIER_THICK, WIDTH) / 2.0, self.sections[k].rotation())
    }

    /// Every cell a pier stands on.
    pub(super) fn all_pier_cells(&self) -> Vec<usize> {
        (0..self.piers.len()).flat_map(|k| self.pier_cells(k)).collect()
    }

    fn pier_feels(&self, k: usize) -> Vec<usize> {
        cells_near(Vec2::new(self.piers[k].x, self.piers[k].z), WIDTH / 2.0 + CELL)
    }
}

/// The ground with the bridges' piers standing on it.
#[cfg(test)]
pub(super) fn with_piers(bridges: &[Bridge], ground: &[f32]) -> Vec<f32> {
    let mut floor = ground.to_vec();
    for b in bridges {
        for k in 0..b.piers.len() {
            b.pier_cells(k).into_iter().for_each(|c| floor[c] = floor[c].max(b.piers[k].y));
        }
    }
    floor
}

/// How hard the water pulls at a deck with its underside at height `under`, and
/// which way. Nothing until the surface gets that high; then more the deeper the
/// deck is in it and the faster it runs.
fn deck_load(cells: &[usize], under: f32, ground: &[f32], depth: &[f32], current: impl Fn(usize) -> Vec2) -> (f32, Vec2) {
    let (mut load, mut push) = (0.0f32, Vec2::ZERO);
    for &c in cells {
        let over = ground[c] + depth[c] - under;
        if over > 0.0 && depth[c] > WET {
            let v = current(c);
            load = load.max(over * (LIFT + (v.length() / LOAD_SPEED).powi(2)));
            push += v * over;
        }
    }
    (load, push.normalize_or_zero())
}

/// Which bridge a section belongs to. It keeps this when it falls.
#[derive(Component)]
pub(super) struct Span(pub(super) usize);

/// A standing section of deck.
#[derive(Component)]
pub(crate) struct Deck {
    section: Section,
    piers: [Option<Entity>; 2], // what it rests on (`None`: the bank)
    health: f32,
}

impl Deck {
    /// Height of its road at `p` (world x, z), if `p` is on it.
    pub(crate) fn road_at(&self, p: Vec2) -> Option<f32> {
        let (a, b) = (self.section.a, self.section.b);
        let along = b.xz() - a.xz();
        let t = (p - a.xz()).dot(along) / along.length_squared();
        let aside = (p - a.xz()).perp_dot(along.normalize_or(Vec2::X)).abs();
        // (A hair over each end, so there's no crack between sections.)
        ((-0.01..=1.01).contains(&t) && aside <= WIDTH / 2.0).then(|| a.y + (b.y - a.y) * t)
    }
}

/// Every section of a city's bridges, standing. For running cars without the game.
#[cfg(test)]
pub(crate) fn decks_of(ground: &[f32], city: &CityPlan) -> Vec<Deck> {
    let bridges = city.bridge_ends().into_iter().map(|ends| Bridge::new(ground, ends));
    bridges.flat_map(|b| b.sections).map(|section| Deck { section, piers: [None, None], health: 1.0 }).collect()
}

/// A section on its way down.
#[derive(Component)]
pub(super) struct Falling {
    t: f32,
    from: Transform,
    to: Transform,
    cells: Vec<usize>, // where it will lie
}

pub(super) fn spawn_bridge(commands: &mut Commands, assets: &SceneryAssets, terrain: &[f32], number: usize, bridge: &Bridge) {
    let concrete = &assets.walls[4];
    let piers: Vec<Entity> = (0..bridge.piers.len())
        .map(|k| {
            let top = bridge.piers[k];
            let cells = bridge.pier_cells(k);
            let foot = lowest(&cells, terrain) - PIER_FOOT;
            let d = bridge.sections[k].b - bridge.sections[k].a;
            let rest = Transform {
                translation: Vec3::new(top.x, (top.y + foot) / 2.0, top.z),
                rotation: Quat::from_rotation_y((-d.z).atan2(d.x)),
                scale: Vec3::new(PIER_THICK, top.y - foot, WIDTH * 0.85),
            };
            let pivot = Vec3::new(top.x, foot + PIER_FOOT, top.z);
            commands
                .spawn((
                    Scenery,
                    Breakable::new(PIER_STRENGTH, bridge.pier_feels(k), terrain, rest, pivot, Fate::Topple { floats: false }),
                    Blocker { cells, top: top.y },
                    Mesh3d(assets.cube.clone()),
                    MeshMaterial3d(concrete.clone()),
                    rest,
                ))
                .id()
        })
        .collect();
    for (k, s) in bridge.sections.iter().enumerate() {
        let long = s.a.distance(s.b);
        let root = Transform::from_translation(s.middle()).with_rotation(s.rotation());
        let left = k.checked_sub(1).map(|k| piers[k]);
        let deck = Deck { section: s.clone(), piers: [left, piers.get(k).copied()], health: 1.0 };
        commands.spawn((Scenery, Span(number), deck, root, Visibility::default())).with_children(|parts| {
            let mut slab = |material: &Handle<StandardMaterial>, at: Vec3, size: Vec3| {
                parts.spawn((
                    Mesh3d(assets.cube.clone()),
                    MeshMaterial3d(material.clone()),
                    Transform::from_translation(at).with_scale(size),
                ));
            };
            slab(concrete, Vec3::Y * (-THICK / 2.0), Vec3::new(long, THICK, WIDTH));
            slab(&assets.asphalt, Vec3::Y * 0.03, Vec3::new(long, 0.1, ROAD_HALF * 2.0));
            for side in [-1.0, 1.0] {
                slab(concrete, Vec3::new(0.0, 1.0, side * (WIDTH / 2.0 - 0.4)), Vec3::new(long, 2.0, 0.8));
            }
            let dashes = (long / 8.0).round().max(1.0);
            for n in 0..dashes as usize {
                let x = ((n as f32 + 0.5) / dashes - 0.5) * long;
                slab(&assets.road_paint, Vec3::new(x, 0.07, 0.0), Vec3::new(4.0, 0.1, 0.5));
            }
        });
    }
}

/// Let the river work on the decks, and drop the ones it wears out or that have
/// lost a pier.
pub(super) fn wear_decks(
    mut commands: Commands,
    terrain: Res<Terrain>,
    water: Res<Water>,
    assets: Res<SceneryAssets>,
    standing: Query<(), With<Breakable>>,
    mut decks: Query<(Entity, &mut Deck, &Transform)>,
) {
    for (entity, mut deck, tf) in &mut decks {
        let s = &deck.section;
        let (load, push) = deck_load(&s.cells, s.under(), &terrain.height, &water.depth, |c| water.current(c));
        // A pier that gives way loses its `Breakable` (see `wear_scenery`).
        let dropped = deck.piers.iter().flatten().any(|&p| !standing.contains(p));
        if load > DECK_STRENGTH {
            deck.health = wear(deck.health, load, DECK_STRENGTH, DT);
        }
        if deck.health > 0.0 && !dropped {
            continue;
        }
        let s = &deck.section;
        let push = push.normalize_or(Vec2::Y);
        // It comes to rest on the bed a little downstream, tipped over.
        let mut to = *tf;
        to.translation += Vec3::new(push.x, 0.0, push.y) * CELL * 1.5;
        let half = Vec2::new(s.a.distance(s.b), WIDTH) / 2.0;
        let cells = cells_under(to.translation, half, tf.rotation);
        let bed = cells.iter().map(|&c| terrain.height[c]).sum::<f32>() / cells.len().max(1) as f32;
        to.translation.y = bed + WRECK / 2.0;
        to.rotation *= Quat::from_rotation_x(0.2) * Quat::from_rotation_z(0.06);
        let size = Vec3::new(s.a.distance(s.b), THICK, WIDTH);
        shed_chunks(&mut commands, &assets, s.middle() - Vec3::Y * THICK, size, 4, 2, push);
        commands.entity(entity).try_remove::<Deck>().try_insert(Falling { t: 0.0, from: *tf, to, cells });
    }
}

pub(super) fn drop_decks(mut commands: Commands, terrain: Res<Terrain>, mut q: Query<(Entity, &mut Falling, &mut Transform)>) {
    for (entity, mut f, mut tf) in &mut q {
        f.t += DT;
        let k = (f.t / FALL_SECS).min(1.0);
        let fallen = k * k; // faster and faster
        tf.translation = f.from.translation.lerp(f.to.translation, fallen);
        tf.rotation = f.from.rotation.slerp(f.to.rotation, fallen);
        if k >= 1.0 {
            // Only where it lies in the riverbed; the rest hangs on the bank.
            let top = f.to.translation.y + WRECK / 2.0;
            let cells = f.cells.iter().copied().filter(|&c| terrain.height[c] < top).collect();
            commands.entity(entity).try_remove::<Falling>().try_insert(Blocker { cells, top });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::erosion::{erode, Soil};
    use crate::flood::{storm_frame, FLOW_TO_SPEED};
    use bevy::ecs::system::RunSystemOnce;
    use crate::level;

    fn river_city() -> (level::LoadedLevel, Vec<Bridge>) {
        let l = level::load("levels/river-city.yaml", W, D).unwrap();
        let plan = CityPlan::new(l.city.as_ref().unwrap(), (l.source.x, l.source.z), &l.heights);
        let bridges = plan.bridge_ends().into_iter().map(|e| Bridge::new(&l.heights, e)).collect();
        (l, bridges)
    }

    /// The game's rules without the game: the storm, erosion and wear, all on
    /// the real level.
    #[test]
    fn bridges_stand_in_the_calm_and_the_flood_takes_them() {
        let (l, bridges) = river_city();
        assert_eq!(bridges.len(), 2);
        let source = Source::from_config(&l.source);
        let floor = with_piers(&bridges, &l.heights);
        let built: Vec<f32> = floor.iter().zip(&l.heights).map(|(f, h)| f - h).collect();
        let mut land = Terrain::new(l.heights);
        let mut soil = Soil::new(l.erosion);
        let mut depth = l.water.unwrap();
        let mut flow = vec![Vec2::ZERO; W * D];
        let beds: Vec<Vec<Bedding>> = bridges
            .iter()
            .map(|b| (0..b.piers.len()).map(|k| Bedding::new(&b.pier_feels(k), &land.height)).collect())
            .collect();
        let mut piers = [[1.0f32; SECTIONS - 1]; 2];
        let mut decks = [[1.0f32; SECTIONS]; 2];
        let mut fell: [Option<(f32, String)>; 2] = [None, None];
        let mut calm = 0.0f32; // worst load on a pier in the first 50 s
        for n in 0..180 * 60 {
            let secs = n as f32 * DT;
            let floor: Vec<f32> = land.height.iter().zip(&built).map(|(g, b)| g + b).collect();
            storm_frame(&mut depth, &floor, &source, secs, &mut flow);
            erode(&mut land, &mut soil, &depth, &flow, &built);
            let speed = |c: usize| flow[c] * FLOW_TO_SPEED;
            for (i, b) in bridges.iter().enumerate() {
                for k in 0..b.piers.len() {
                    let load = water_load(&b.pier_feels(k), &land.height, &depth, speed).0 / PIER_STRENGTH;
                    let hollow = beds[i][k].undermined(&land.height).0;
                    if secs < 50.0 {
                        calm = calm.max(load.max(hollow));
                    }
                    piers[i][k] = wear(piers[i][k], load.max(hollow), 1.0, DT);
                    if piers[i][k] == 0.0 && fell[i].is_none() {
                        fell[i] = Some((secs, format!("pier {k} (load {load:.1}, hollow {hollow:.1})")));
                    }
                }
                for (k, s) in b.sections.iter().enumerate() {
                    let load = deck_load(&s.cells, s.under(), &land.height, &depth, speed).0;
                    decks[i][k] = wear(decks[i][k], load, DECK_STRENGTH, DT);
                    if decks[i][k] == 0.0 && fell[i].is_none() {
                        fell[i] = Some((secs, format!("deck {k} (load {load:.1})")));
                    }
                }
            }
        }
        println!("calm load {calm:.2}, fell {fell:.1?}, piers {piers:.1?}, decks {decks:.1?}");
        assert!(calm < 0.8, "the calm river strains the piers: {calm}");
        for f in fell {
            let (secs, why) = f.expect("the flood never takes the bridge");
            assert!((75.0..170.0).contains(&secs), "it fell at {secs}: {why}");
        }
    }

    #[test]
    fn piers_stand_in_the_river_and_the_deck_clears_the_ground() {
        let (l, bridges) = river_city();
        for b in &bridges {
            for p in &b.piers {
                let c = cells_near(Vec2::new(p.x, p.z), CELL)[0];
                assert!(p.y - l.heights[c] > 4.0, "a pier stands on the bank");
            }
            for s in &b.sections {
                assert!(s.cells.iter().all(|&c| l.heights[c] < s.a.y.max(s.b.y) + 0.5), "the deck is buried");
            }
        }
    }

    #[test]
    fn a_deck_feels_nothing_until_the_water_reaches_it() {
        let ground = vec![10.0; W * D];
        let cells = [idx(50, 50), idx(51, 50)];
        let load = |depth: f32, v: f32| deck_load(&cells, 20.0, &ground, &vec![depth; W * D], |_| Vec2::new(0.0, v));
        assert_eq!(load(9.0, 30.0).0, 0.0);
        assert!(load(12.0, 0.0).0 > 0.0, "it lifts even in still water");
        assert!(load(12.0, 20.0).0 > load(12.0, 5.0).0);
        assert_eq!(load(12.0, 20.0).1, Vec2::Y);
    }

    #[test]
    fn a_deck_falls_with_its_pier() {
        let mut world = World::new();
        world.insert_resource(Terrain::new(vec![10.0; W * D]));
        world.insert_resource(Water::uniform(0.0, Vec2::ZERO));
        world.insert_resource(crate::scenery::SceneryAssets::blank());
        let bed = Transform::from_xyz(0.0, 20.0, 0.0);
        let pier = world.spawn(Breakable::new(1.0, vec![0], &vec![10.0; W * D], bed, Vec3::ZERO, Fate::Topple { floats: false })).id();
        let section = Section { a: Vec3::new(-15.0, 30.0, 0.0), b: Vec3::new(15.0, 30.0, 0.0), cells: vec![idx(150, 150)] };
        let deck = world.spawn((Deck { section, piers: [None, Some(pier)], health: 1.0 }, Transform::from_xyz(0.0, 30.0, 0.0))).id();
        world.run_system_once(wear_decks).unwrap();
        assert!(world.get::<Deck>(deck).is_some(), "it rests on its pier");
        world.entity_mut(pier).remove::<Breakable>();
        world.run_system_once(wear_decks).unwrap();
        assert!(world.get::<Falling>(deck).is_some(), "the pier is gone, so it falls");
        for _ in 0..(FALL_SECS / DT) as usize + 2 {
            world.run_system_once(drop_decks).unwrap();
        }
        assert!(world.get::<Blocker>(deck).is_some(), "the wreck lies in the water");
        assert!(world.get::<Transform>(deck).unwrap().translation.y < 15.0);
    }
}
