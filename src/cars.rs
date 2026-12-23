//! Cars for a planned city (see `city.rs`): they drive its streets and bridges
//! until the flood takes them.
//!
//! Each car is in one of two states:
//!   * `Driving` — it follows the right-hand lane of a street (`Leg::Street`),
//!     then a curve onto the next one (`Leg::Turn`). It keeps its distance, lets
//!     one car at a time through a crossing, and stops short of deep water, a
//!     missing bridge or anything else in the road, then turns round.
//!   * `Adrift` — water deep enough to lift it picks it up. The current carries it
//!     and it bumps into buildings and other cars, so they pile up. It never
//!     drives again; when the water drops it's left wherever it is.
//!
//! `Roads` is the street map as the cars see it. It's made once per level.

use bevy::prelude::*;
use std::collections::{HashMap, HashSet};
use std::f32::consts::FRAC_PI_2;

use crate::city::{City, CityPlan, Node};
use crate::flood::{cell_of, half, idx, Obstacle, Paused, Source, Water, CELL, DT, WET};
use crate::scenery::{hash01, ActiveScenery, Deck, RebuildScenery, SceneryKind};
use crate::terrain::{ground_at, Terrain};

const LANE: f32 = 2.5; // how far right of the middle of the street they drive
const CORNER: f32 = 8.0; // turns start and end this far from the middle of a crossing
const CRUISE: (f32, f32) = (15.0, 24.0); // top speed, slowest and fastest car (world units/sec)
const TURN_SPEED: f32 = 10.0;
const GRIP: f32 = 25.0; // how hard they speed up and brake
const LENGTH: f32 = 6.5;
const GAP: f32 = 2.5; // left to the car in front
const LOOK: f32 = 9.0; // how far ahead of its middle a car checks the road
const FORD: f32 = 0.6; // deepest water they drive through
const FLOAT_AT: f32 = 1.3; // water this deep lifts a car
const DRAFT: f32 = 1.0; // how deep it sits in the water
const WASHOUT: f32 = 1.5; // the road is gone where this much ground has washed away
const PATIENCE: f32 = 1.5; // seconds stopped at a blocked road before turning round
const BULK: f32 = 5.0; // drifting cars keep their middles this far apart
const DRIFT: f32 = 0.03; // how quickly a drifting car takes up the current's speed (per frame)
const GRAVITY: f32 = 40.0;

/// A street from one crossing to the next, one way.
struct Street {
    points: Vec<Vec2>, // its middle line (world x, z)
    length: f32,
    bridge: bool,
}

#[derive(Resource, Default)]
struct Roads {
    streets: HashMap<(Node, Node), Street>,
    exits: HashMap<Node, Vec<Node>>, // where you can go from each crossing
}

impl Roads {
    fn new(city: &CityPlan) -> Self {
        let mut roads = Roads::default();
        for (a, b, points, bridge) in city.street_lines() {
            let length = points.windows(2).map(|w| w[0].distance(w[1])).sum();
            let back = points.iter().rev().copied().collect();
            roads.streets.insert((a, b), Street { points, length, bridge });
            roads.streets.insert((b, a), Street { points: back, length, bridge });
            roads.exits.entry(a).or_default().push(b);
            roads.exits.entry(b).or_default().push(a);
        }
        // A HashSet has no fixed order; sort so every run is the same.
        roads.exits.values_mut().for_each(|e| e.sort());
        roads
    }
}

impl Street {
    /// The point `s` along it, and the direction it runs there.
    fn at(&self, s: f32) -> (Vec2, Vec2) {
        let mut left = s.max(0.0);
        for (k, w) in self.points.windows(2).enumerate() {
            let long = w[0].distance(w[1]);
            if left <= long || k + 2 == self.points.len() {
                return (w[0].lerp(w[1], left / long.max(1e-6)), (w[1] - w[0]).normalize_or(Vec2::X));
            }
            left -= long;
        }
        (Vec2::ZERO, Vec2::X)
    }

    /// The same, in the right-hand lane.
    fn lane(&self, s: f32) -> (Vec2, Vec2) {
        let (p, dir) = self.at(s);
        // Seen from above with x to the right and z toward you, right of `dir`
        // is a quarter turn clockwise.
        (p + dir.perp() * LANE, dir)
    }
}

/// What a car needs to know about the world this frame.
struct Conditions<'a> {
    terrain: &'a Terrain,
    water: &'a Water,
    obstacle: &'a [f32],
    decks: Vec<&'a Deck>,
}

impl Conditions<'_> {
    fn ground(&self, p: Vec2) -> f32 {
        ground_at(&self.terrain.height, (p.x + half()) / CELL, (p.y + half()) / CELL)
    }

    /// Height of the water's surface, if there's water.
    fn surface(&self, p: Vec2) -> Option<f32> {
        let (x, z) = cell_of(p);
        let i = idx(x, z);
        (self.water.depth[i] > WET).then(|| self.terrain.height[i] + self.water.depth[i])
    }

    /// Height of the road at `p`, or `None` where the bridge is down.
    fn road(&self, street: &Street, p: Vec2) -> Option<f32> {
        if street.bridge {
            let ends = [street.points[0], street.points[street.points.len() - 1]];
            if let Some(y) = self.decks.iter().find_map(|d| d.road_at(p)) {
                return Some(y);
            }
            // The crossings at either end are on solid ground.
            if ends.iter().all(|e| e.distance(p) > CORNER + LANE) {
                return None;
            }
        }
        Some(self.ground(p))
    }

    /// Has a car at `p` lost the road: lifted by the water, or no bridge under it?
    fn swept(&self, street: &Street, p: Vec2) -> bool {
        self.road(street, p).is_none_or(|y| self.surface(p).is_some_and(|w| w - y > FLOAT_AT))
    }

    /// Can a car drive over the point `s` along `street`?
    fn passable(&self, street: &Street, s: f32) -> bool {
        let (p, _) = street.at(s);
        let Some(road) = self.road(street, p) else { return false };
        if self.surface(p).is_some_and(|w| w - road > FORD) {
            return false;
        }
        let (x, z) = cell_of(p);
        let i = idx(x, z);
        // On a bridge, what's below is the river's business.
        street.bridge || (self.obstacle[i] < 0.5 && self.terrain.original[i] - self.terrain.height[i] < WASHOUT)
    }

    /// Is the whole street clear, as far as the driver can tell from its end?
    fn open(&self, street: &Street) -> bool {
        let steps = (street.length / 6.0).ceil() as usize;
        (0..=steps).all(|k| self.passable(street, street.length * k as f32 / steps as f32))
    }
}

/// The bit of road a car is on.
#[derive(Clone, Debug, PartialEq)]
enum Leg {
    Street { from: Node, to: Node, s: f32 },
    /// A curve (quadratic Bézier: from, corner, to), then on along `next` at `s`.
    Turn { curve: [Vec2; 3], done: f32, length: f32, at: Option<Node>, next: (Node, Node), s: f32 },
}

#[derive(Component, Clone, Debug)]
pub(crate) struct Driving {
    leg: Leg,
    speed: f32,
    cruise: f32,
    stuck: f32, // seconds it has been held up by a blocked road
    seed: u32,
    turns: u32, // taken so far; with `seed`, picks the next one
}

impl Driving {
    /// The street it's on, or turning into.
    fn street(&self) -> (Node, Node) {
        match &self.leg {
            Leg::Street { from, to, .. } => (*from, *to),
            Leg::Turn { next, .. } => *next,
        }
    }
}

/// Carried off by the water.
#[derive(Component, Clone, Debug, Default)]
struct Adrift {
    vel: Vec2,
    fall: f32,
    spin: f32,
}

#[derive(Component)]
struct Car;

/// How many cars the city started with.
#[derive(Resource, Default)]
pub(crate) struct Fleet(pub(crate) usize);

/// Who is where: worked out from every car once a frame, then kept up to date
/// as each one moves.
#[derive(Default)]
struct Traffic {
    on: HashMap<(Node, Node), Vec<f32>>, // how far along each street its cars are
    busy: HashSet<Node>,                 // crossings with a car in them
}

impl Traffic {
    fn note(&mut self, d: &Driving) {
        match &d.leg {
            Leg::Street { from, to, s } => self.on.entry((*from, *to)).or_default().push(*s),
            // Turning cars already count where they're going.
            Leg::Turn { next, s, at, .. } => {
                self.on.entry(*next).or_default().push(*s);
                self.busy.extend(*at);
            }
        }
    }

    /// Room to join `street` at `s`?
    fn room(&self, street: (Node, Node), s: f32) -> bool {
        self.on.get(&street).is_none_or(|cars| cars.iter().all(|c| (c - s).abs() > LENGTH + GAP))
    }
}

/// A curve that leaves `a` heading `da` and arrives at `b` heading `db`.
fn curve(a: Vec2, da: Vec2, b: Vec2, db: Vec2) -> ([Vec2; 3], f32) {
    // Its corner is where the two lines cross; if they hardly do (straight on, or
    // back the way it came), a point between the ends will do.
    let cross = da.perp_dot(db);
    let ahead = if cross.abs() > 0.2 { (b - a).perp_dot(db) / cross } else { -1.0 };
    let corner = if ahead > 0.0 && ahead < 3.0 * CORNER {
        a + da * ahead
    } else if da.dot(db) < 0.0 {
        (a + b) / 2.0 + da * 7.0
    } else {
        (a + b) / 2.0
    };
    // Close enough to its real length: halfway between the chord and the corner route.
    let length = (a.distance(b) + a.distance(corner) + corner.distance(b)) / 2.0;
    ([a, corner, b], length.max(1.0))
}

fn on_curve([a, corner, b]: &[Vec2; 3], t: f32) -> (Vec2, Vec2) {
    let (p, q) = (a.lerp(*corner, t), corner.lerp(*b, t));
    (p.lerp(q, t), (q - p).normalize_or((b - a).normalize_or(Vec2::X)))
}

/// One frame of driving. Returns where the car is and which way it's heading.
fn drive(d: &mut Driving, roads: &Roads, now: &Conditions, traffic: &mut Traffic) -> (Vec2, Vec2) {
    // Slow enough to stop within `gap`.
    let safe = |gap: f32| (2.0 * GRIP * gap.max(0.0)).sqrt();
    match d.leg.clone() {
        Leg::Street { from, to, s } => {
            let street = &roads.streets[&(from, to)];
            let end = (street.length - CORNER).max(CORNER);
            // Keep back from the car in front…
            let front = traffic.on.get(&(from, to)).into_iter().flatten().filter(|&&c| c > s + 0.01).fold(f32::MAX, |a, &b| a.min(b));
            let mut gap = front - s - LENGTH - GAP;
            // …and from anything wrong with the road.
            let blocked = [LOOK * 0.6, LOOK, LOOK * 1.5].iter().any(|k| s + k < street.length && !now.passable(street, s + k));
            if blocked {
                gap = gap.min(0.0);
            }
            let mut next = None;
            if s + 6.0 >= end && !blocked {
                next = choose(d, roads, now, traffic, from, to);
                if next.is_none() {
                    gap = gap.min(end - s);
                }
            }
            let held_up = blocked || (next.is_none() && s + 1.0 >= end);
            d.speed = (d.speed + GRIP * DT).min(d.cruise).min(safe(gap));
            if gap <= 0.0 {
                d.speed = 0.0;
            }
            d.stuck = if held_up && d.speed < 1.0 { d.stuck + DT } else { 0.0 };
            let s = (s + d.speed * DT).min(end);
            d.leg = Leg::Street { from, to, s };

            let (p, dir) = street.lane(s);
            if let Some(n) = next.filter(|_| s >= end) {
                let (q, there) = roads.streets[&(to, n)].lane(CORNER);
                let (curve, length) = curve(p, dir, q, there);
                d.leg = Leg::Turn { curve, done: 0.0, length, at: Some(to), next: (to, n), s: CORNER };
                d.turns += 1;
                traffic.note(d);
            } else if d.stuck > PATIENCE {
                // Give up and turn round, if the other lane is free.
                let back = &roads.streets[&(to, from)];
                let s = (street.length - s).clamp(CORNER, (back.length - CORNER).max(CORNER));
                if traffic.room((to, from), s) {
                    let (q, there) = back.lane(s);
                    let (curve, length) = curve(p, dir, q, there);
                    d.leg = Leg::Turn { curve, done: 0.0, length, at: None, next: (to, from), s };
                    d.stuck = 0.0;
                    traffic.note(d);
                }
            }
            (p, dir)
        }
        Leg::Turn { curve, done, length, at, next, s } => {
            d.speed = (d.speed + GRIP * DT).min(TURN_SPEED.min(d.cruise)).max(1.0);
            let done = done + d.speed * DT / length;
            let place = on_curve(&curve, done.min(1.0));
            d.leg = if done >= 1.0 {
                Leg::Street { from: next.0, to: next.1, s }
            } else {
                Leg::Turn { curve, done, length, at, next, s }
            };
            place
        }
    }
}

/// Pick a way on from crossing `at`, if there's one free right now.
fn choose(d: &Driving, roads: &Roads, now: &Conditions, traffic: &Traffic, from: Node, at: Node) -> Option<Node> {
    if traffic.busy.contains(&at) {
        return None;
    }
    let open = |n: &Node| now.open(&roads.streets[&(at, *n)]);
    let ways: Vec<Node> = roads.exits[&at].iter().copied().filter(|&n| n != from && open(&n)).collect();
    if ways.is_empty() {
        // A dead end, or water every way: back where it came from.
        return Some(from).filter(|n| open(n) && traffic.room((at, *n), CORNER));
    }
    let pick = (hash01(d.seed, d.turns, 90) * ways.len() as f32) as usize;
    Some(ways[pick.min(ways.len() - 1)]).filter(|n| traffic.room((at, *n), CORNER))
}

/// Set out up to `count` cars, spread over the streets.
fn park(roads: &Roads, count: usize) -> Vec<Driving> {
    let mut lanes: Vec<(Node, Node)> = roads.streets.iter().filter(|(_, s)| !s.bridge && s.length > 3.0 * CORNER).map(|(k, _)| *k).collect();
    lanes.sort_by(|a, b| {
        let key = |((i, j), (k, l)): (Node, Node)| hash01((i * 64 + j) as u32, (k * 64 + l) as u32, 91);
        key(*a).total_cmp(&key(*b)).then(a.cmp(b))
    });
    lanes
        .into_iter()
        .take(count)
        .enumerate()
        .map(|(n, (from, to))| Driving {
            leg: Leg::Street { from, to, s: roads.streets[&(from, to)].length / 2.0 },
            speed: 0.0,
            cruise: CRUISE.0 + (CRUISE.1 - CRUISE.0) * hash01(n as u32, 0, 92),
            stuck: 0.0,
            seed: n as u32,
            turns: 0,
        })
        .collect()
}

/// One frame of a drifting car. `others` are the other drifting cars.
fn drift(a: &mut Adrift, at: &mut Vec3, now: &Conditions, others: &[Vec2]) {
    let p = Vec2::new(at.x, at.z);
    let ground = now.ground(p);
    let surface = now.surface(p);
    let afloat = surface.filter(|w| w - ground > DRAFT);
    let rest = afloat.map_or(ground, |w| w - DRAFT);

    // Up and down: it bobs up with the water, and falls if there's nothing under it.
    if at.y > rest + 0.5 {
        a.fall += GRAVITY * DT;
        at.y = (at.y - a.fall * DT).max(rest);
    } else {
        a.fall = 0.0;
        at.y += (rest - at.y) * 0.15;
    }

    // Sideways: with the current, or grinding to a halt.
    let (x, z) = cell_of(p);
    if afloat.is_some() {
        a.vel = a.vel.lerp(now.water.current(idx(x, z)).clamp_length_max(40.0), DRIFT);
    } else {
        a.vel *= 0.9;
        a.spin *= 0.9;
    }
    // Shove apart from the others. Aground, it takes a car on top to budge it.
    let mut to = p + a.vel * DT;
    for &o in others {
        let gap = p.distance(o);
        if gap > 0.01 && gap < BULK {
            to += (p - o) / gap * (BULK - gap) * if afloat.is_some() { 0.25 } else { 0.05 };
        }
    }
    // It can't go through anything that stands out of the water.
    let here = idx(x, z);
    let top = at.y + DRAFT;
    let hits = |q: Vec2| {
        let (x, z) = cell_of(q);
        let i = idx(x, z);
        i != here && now.obstacle[i] > 0.5 && now.terrain.height[i] + now.obstacle[i] > top
    };
    // Trying x and z one at a time lets it slide along a wall.
    let mut p = p;
    for axis in [Vec2::X, Vec2::Y] {
        let q = p + (to - p) * axis;
        if hits(q) {
            a.vel -= a.vel * axis * 1.2;
            a.spin = -a.spin;
        } else {
            p = q;
        }
    }
    (at.x, at.z) = (p.x, p.y);
}

#[derive(Resource)]
struct CarAssets {
    shapes: [Handle<Mesh>; 2],
    paints: Vec<Handle<StandardMaterial>>,
}

/// A car facing +x, standing on y = 0, in one mesh. The body is white, so the
/// material's colour shows; glass and tyres are dark.
fn car_mesh(van: bool) -> Mesh {
    let part = |mut mesh: Mesh, at: Vec3, colour: [f32; 4]| {
        let paint = vec![colour; mesh.count_vertices()];
        mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, paint);
        mesh.translated_by(at)
    };
    let block = |size: Vec3, at: Vec3, colour| part(Cuboid::from_size(size).into(), at, colour);
    let (paint, glass, tyre, lamp) = ([1.0; 4], [0.05, 0.07, 0.09, 1.0], [0.03, 0.03, 0.03, 1.0], [2.0, 1.9, 1.5, 1.0]);
    let (cabin, x) = if van { (Vec3::new(4.6, 1.5, 2.8), -0.8) } else { (Vec3::new(3.2, 1.1, 2.6), -0.4) };
    let mut car = block(Vec3::new(LENGTH, 1.2, 3.0), Vec3::Y * 1.2, paint);
    let mut parts = vec![
        block(cabin, Vec3::new(x, 1.8 + cabin.y / 2.0, 0.0), glass),
        block(Vec3::new(cabin.x - 0.4, 0.2, cabin.z), Vec3::new(x, 1.9 + cabin.y, 0.0), paint),
    ];
    if van {
        // A van's sides are solid behind the front seats.
        parts.push(block(Vec3::new(3.0, cabin.y, 2.9), Vec3::new(x - 0.85, 1.8 + cabin.y / 2.0, 0.0), paint));
    }
    for side in [-1.0, 1.0] {
        parts.push(block(Vec3::new(0.1, 0.35, 0.6), Vec3::new(LENGTH / 2.0, 1.35, side * 1.0), lamp));
        for end in [-1.0, 1.0] {
            let wheel = Mesh::from(Cylinder::new(0.75, 0.5).mesh().resolution(10)).rotated_by(Quat::from_rotation_x(FRAC_PI_2));
            parts.push(part(wheel, Vec3::new(end * 2.0, 0.75, side * 1.4), tyre));
        }
    }
    for p in &parts {
        car.merge(p).expect("every part has the same attributes");
    }
    car
}

fn setup_cars(mut commands: Commands, mut meshes: ResMut<Assets<Mesh>>, mut materials: ResMut<Assets<StandardMaterial>>) {
    let paints = [(0.75, 0.10, 0.08), (0.90, 0.90, 0.88), (0.12, 0.25, 0.55), (0.92, 0.70, 0.10), (0.18, 0.19, 0.21), (0.15, 0.42, 0.32), (0.55, 0.57, 0.60)]
        .map(|(r, g, b)| materials.add(StandardMaterial { base_color: Color::srgb(r, g, b), perceptual_roughness: 0.4, ..default() }));
    commands.insert_resource(CarAssets {
        shapes: [meshes.add(car_mesh(false)), meshes.add(car_mesh(true))],
        paints: paints.to_vec(),
    });
}

/// Put the cars out again whenever the city is rebuilt: a new level, R, or the
/// City button.
fn rebuild_cars(
    mut commands: Commands,
    source: Res<Source>,
    active: Res<ActiveScenery>,
    keys: Res<ButtonInput<KeyCode>>,
    city: Res<City>,
    assets: Res<CarAssets>,
    cars: Query<Entity, With<Car>>,
) {
    if !source.is_changed() && !active.is_changed() && !keys.just_pressed(KeyCode::KeyR) {
        return;
    }
    for car in &cars {
        commands.entity(car).try_despawn();
    }
    let plan = city.0.as_ref().filter(|_| active.has(SceneryKind::City));
    let roads = plan.map(Roads::new).unwrap_or_default();
    let cars = park(&roads, plan.map_or(0, |p| p.cars));
    commands.insert_resource(Fleet(cars.len()));
    for d in cars {
        let roll = |salt: u32, n: usize| ((hash01(d.seed, 1, salt) * n as f32) as usize).min(n - 1);
        let shape = usize::from(roll(93, 4) == 0); // one in four is a van
        let paint = roll(94, assets.paints.len());
        commands.spawn((
            Car,
            d,
            Mesh3d(assets.shapes[shape].clone()),
            MeshMaterial3d(assets.paints[paint].clone()),
            // `drive_cars` places it before it's first drawn.
            Transform::from_xyz(0.0, -1000.0, 0.0),
        ));
    }
    commands.insert_resource(roads);
}

fn drive_cars(
    mut commands: Commands,
    roads: Res<Roads>,
    (terrain, water, obstacle): (Res<Terrain>, Res<Water>, Res<Obstacle>),
    decks: Query<&Deck>,
    mut cars: Query<(Entity, &mut Driving, &mut Transform)>,
) {
    let now = Conditions { terrain: &terrain, water: &water, obstacle: &obstacle.0, decks: decks.iter().collect() };
    let mut traffic = Traffic::default();
    cars.iter().for_each(|(_, d, _)| traffic.note(d));
    for (entity, mut d, mut tf) in &mut cars {
        let (p, dir) = drive(&mut d, &roads, &now, &mut traffic);
        let street = &roads.streets[&d.street()];
        if now.swept(street, p) {
            // Lifted off, or the bridge went from under it.
            let spin = (hash01(d.seed, 2, 95) - 0.5) * 1.2;
            commands.entity(entity).try_remove::<Driving>().try_insert(Adrift { vel: dir * d.speed * 0.5, fall: 0.0, spin });
            continue;
        }
        let height = |q: Vec2| now.road(street, q).unwrap_or_else(|| now.ground(q));
        // Nose up or down with the road.
        let rise = height(p + dir * 2.0) - height(p - dir * 2.0);
        *tf = Transform::from_xyz(p.x, height(p) + 0.05, p.y)
            .with_rotation(Quat::from_rotation_y(-dir.to_angle()) * Quat::from_rotation_z(rise.atan2(4.0)));
    }
}

fn drift_cars(
    mut commands: Commands,
    (terrain, water, obstacle): (Res<Terrain>, Res<Water>, Res<Obstacle>),
    mut cars: Query<(Entity, &mut Adrift, &mut Transform)>,
) {
    let now = Conditions { terrain: &terrain, water: &water, obstacle: &obstacle.0, decks: Vec::new() };
    let all: Vec<(Entity, Vec2)> = cars.iter().map(|(e, _, tf)| (e, tf.translation.xz())).collect();
    for (entity, mut a, mut tf) in &mut cars {
        let others: Vec<Vec2> = all.iter().filter(|(e, _)| *e != entity).map(|(_, p)| *p).collect();
        let mut at = tf.translation;
        drift(&mut a, &mut at, &now, &others);
        tf.translation = at;
        tf.rotate_y(a.spin * DT);
        if at.xz().abs().max_element() > half() - 2.0 * CELL {
            commands.entity(entity).try_despawn(); // off the map
        }
    }
}

pub struct CarsPlugin;

impl Plugin for CarsPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Fleet>().add_systems(Startup, setup_cars).add_systems(
            Update,
            (
                rebuild_cars.run_if(resource_exists::<Source>).run_if(resource_exists::<City>),
                (drive_cars, drift_cars)
                    .chain()
                    .run_if(resource_exists::<Roads>)
                    .run_if(resource_exists::<Water>)
                    .run_if(|paused: Res<Paused>| !paused.0),
            )
                .chain()
                .after(RebuildScenery),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flood::{storm_frame, D, W};
    use crate::level;
    use crate::scenery::floor_with_piers;

    struct Town {
        roads: Roads,
        terrain: Terrain,
        obstacle: Vec<f32>,
        source: Source,
        water: Water,
        decks: Vec<Deck>,
    }

    impl Town {
        fn new() -> Self {
            let l = level::load("levels/river-city.yaml", W, D).unwrap();
            let plan = CityPlan::new(l.city.as_ref().unwrap(), (l.source.x, l.source.z), &l.heights);
            let floor = floor_with_piers(&l.heights, &plan);
            let mut water = Water::uniform(0.0, Vec2::ZERO);
            water.depth = l.water.unwrap();
            Town {
                roads: Roads::new(&plan),
                obstacle: floor.iter().zip(&l.heights).map(|(f, h)| f - h).collect(),
                source: Source::from_config(&l.source),
                decks: crate::scenery::decks_of(&l.heights, &plan),
                terrain: Terrain::new(l.heights),
                water,
            }
        }

        fn now(&self) -> Conditions<'_> {
            Conditions { terrain: &self.terrain, water: &self.water, obstacle: &self.obstacle, decks: self.decks.iter().collect() }
        }

        /// One frame for every car; returns where they are.
        fn step(&self, cars: &mut [Driving]) -> Vec<(Vec2, Vec2)> {
            let mut traffic = Traffic::default();
            cars.iter().for_each(|d| traffic.note(d));
            cars.iter_mut().map(|d| drive(d, &self.roads, &self.now(), &mut traffic)).collect()
        }
    }

    #[test]
    fn cars_keep_moving_smoothly_and_apart_all_over_town() {
        let town = Town::new();
        let mut cars = park(&town.roads, 36);
        assert_eq!(cars.len(), 36);
        let mut before = town.step(&mut cars);
        let (mut travelled, mut bumps, mut crossed) = (vec![0.0f32; 36], 0, HashSet::new());
        for n in 0..60 * 60 {
            let places = town.step(&mut cars);
            for (i, (p, _)) in places.iter().enumerate() {
                let moved = p.distance(before[i].0);
                assert!(moved < 1.0, "car {i} jumped {moved} in frame {n}: {:?}", cars[i]);
                travelled[i] += moved;
                assert!(!town.now().swept(&town.roads.streets[&cars[i].street()], *p), "car {i} lost the road: {:?}", cars[i]);
                if let Leg::Street { from, to, .. } = cars[i].leg {
                    if town.roads.streets[&(from, to)].bridge {
                        crossed.insert(i);
                    }
                }
                bumps += places[..i].iter().filter(|q| q.0.distance(*p) < 2.5).count();
            }
            before = places;
        }
        let least = travelled.iter().copied().fold(f32::MAX, f32::min);
        println!("least travelled {least:.0}, {} crossed a bridge, {bumps} car-frames overlapping", crossed.len());
        assert!(least > 200.0, "a car is stuck: {travelled:.0?}");
        assert!(!crossed.is_empty(), "nobody uses the bridges");
        assert!(bumps < 60 * 36, "cars drive through each other: {bumps}");
    }

    #[test]
    fn a_car_stops_at_deep_water_and_turns_round() {
        let mut town = Town::new();
        let mut cars = park(&town.roads, 1);
        let Leg::Street { from, to, s } = cars[0].leg else { panic!() };
        let street = &town.roads.streets[&(from, to)];
        // Flood the far end of its street.
        let far = street.at(street.length).0;
        for i in 0..W * D {
            let p = crate::flood::cell_to_world((i % W) as f32, (i / W) as f32);
            if p.distance(far) < 10.0 {
                town.water.depth[i] = 3.0;
            }
        }
        let mut furthest = s;
        for _ in 0..60 * 8 {
            town.step(&mut cars);
            match cars[0].leg {
                Leg::Street { from: f, to: t, s } if (f, t) == (from, to) => furthest = furthest.max(s),
                Leg::Turn { next, .. } => {
                    assert_eq!(next, (to, from), "it should go back");
                    assert!(furthest < street_len(&town, from, to) - 10.0, "it drove into the water");
                    return;
                }
                _ => {}
            }
        }
        panic!("it never turned round: {:?}", cars[0]);
    }

    fn street_len(town: &Town, a: Node, b: Node) -> f32 {
        town.roads.streets[&(a, b)].length
    }

    #[test]
    fn nobody_drives_onto_a_broken_bridge() {
        let mut town = Town::new();
        let bridge = |t: &Town| t.roads.streets.iter().filter(|(_, s)| s.bridge).filter(|(_, s)| t.now().open(s)).count();
        assert_eq!(bridge(&town), 4, "two bridges, both ways");
        town.decks.remove(1);
        assert_eq!(bridge(&town), 2);
    }

    #[test]
    fn a_drifting_car_follows_the_current_stops_at_walls_and_keeps_its_distance() {
        let mut town = Town::new();
        town.terrain = Terrain::new(vec![10.0; W * D]);
        town.obstacle = vec![0.0; W * D];
        town.water = Water::uniform(4.0, Vec2::new(0.1, 0.0));
        let run = |town: &Town, others: &[Vec2]| {
            let (mut a, mut at) = (Adrift::default(), Vec3::new(0.0, 10.0, 0.0));
            for _ in 0..600 {
                drift(&mut a, &mut at, &town.now(), others);
            }
            at
        };
        let free = run(&town, &[]);
        assert!(free.x > 40.0, "the current carries it: {free}");
        assert!((free.y - 13.0).abs() < 0.1, "it floats: {free}");
        // A wall across its way.
        for z in 0..D {
            let (x, _) = cell_of(Vec2::new(20.0, 0.0));
            town.obstacle[idx(x, z)] = 30.0;
        }
        let stopped = run(&town, &[]);
        assert!(stopped.x < 20.0, "it went through the wall: {stopped}");
        let shoved = run(&town, &[Vec2::new(stopped.x, 0.5)]);
        assert!(shoved.xz().distance(Vec2::new(stopped.x, 0.5)) > 2.0, "cars sit inside each other: {shoved}");
        town.water = Water::uniform(0.0, Vec2::ZERO);
        assert!((run(&town, &[]).y - 10.0).abs() < 0.1, "on dry land it rests on the ground");
    }

    #[test]
    fn the_flood_sweeps_cars_away() {
        let mut town = Town::new();
        let mut cars = park(&town.roads, 36);
        let mut swept: HashMap<usize, f32> = HashMap::new();
        for n in 0..170 * 60 {
            let floor: Vec<f32> = town.terrain.height.iter().zip(&town.obstacle).map(|(h, o)| h + o).collect();
            let Water { depth, flow, .. } = &mut town.water;
            storm_frame(depth, &floor, &town.source, n as f32 * DT, flow);
            let places = town.step(&mut cars);
            for (i, (p, _)) in places.iter().enumerate() {
                if town.now().swept(&town.roads.streets[&cars[i].street()], *p) {
                    swept.entry(i).or_insert(n as f32 * DT);
                }
            }
        }
        let first = swept.values().copied().fold(f32::MAX, f32::min);
        println!("{} of 36 cars swept away, the first at {first:.0}s", swept.len());
        assert!(first > 75.0, "a car floats off before the flood: {first}");
        assert!(swept.len() >= 8, "only {} cars are caught", swept.len());
    }
}
