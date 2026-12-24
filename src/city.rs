//! City planning — streets, bridge sites and building lots for a level with a
//! `city:` section in its yaml.
//!
//! A city is a grid of blocks laid over the land, bent and trimmed until it
//! looks as if it grew there:
//!   * `Bend` curves the grid. Everything is planned in straight "street
//!     coordinates", then moved to its real place on the map: streets follow the
//!     river's bends, and cross streets sway and climb away from it.
//!   * The town's edge is ragged, and a few streets are missing.
//!   * A crossing needs flat ground, and a street needs gentle ground all the way
//!     between two crossings, so riverbeds and hillsides are left out.
//!   * Starting downtown, it follows every street it can. Only the rows listed
//!     as `bridges` may jump over ground that's too low (the river). Whatever
//!     can't be reached that way isn't built, so all the streets connect.
//!
//! `lots` then fills the blocks: towers downtown, shops and flats around it,
//! houses further out, and here and there a park. `scenery.rs` turns the lots
//! into buildings, and terrain.wesl paints the streets on the ground (so they
//! erode with it).

use bevy::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};

use crate::flood::{cell_to_world, idx, smoothstep, CELL, D, W};
use crate::scenery::hash01;
use crate::terrain::{ground_at, Paving};

pub(crate) const BLOCK: usize = 12; // cells from one street to the next
pub(crate) const ROAD_HALF: f32 = 5.0; // half a street's width (world units), kerb to kerb
const PAVE_REACH: f32 = 2.6; // cells either side of a street the ground shader may paint
const MISSING: f32 = 0.13; // share of streets left out, so some blocks run together
const PARKS: f32 = 0.05; // share of blocks left green
const BED_REACH: i32 = 20; // how far from a riverbed cell to look for its banks (cells)
const BED_RISE: (f32, f32) = (3.0, 6.0); // banks this much higher: no gravel → all gravel
const FLAT_ENOUGH: f32 = 1.5; // most a crossing's ground may vary
const MAX_CLIMB: f32 = 0.8; // most a street may climb per cell
const BRIDGE_DROP: f32 = 3.0; // most a bridge's two ends may differ in height
const MAX_BRIDGE: usize = 5; // longest bridge, in blocks
const CORE: f32 = 1.7; // blocks from downtown with towers…
const MIDTOWN: f32 = 3.4; // …and with shops and flats; houses beyond
pub(crate) const FLOOR: f32 = 4.0; // height of a storey

/// The `city:` section of a level yaml. Positions are fractions of the map.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CityConfig {
    /// The ground it may cover: left, right, back and front.
    pub x: [f32; 2],
    pub z: [f32; 2],
    /// Where the towers stand (x, z).
    pub downtown: [f32; 2],
    /// Rows (z) whose street carries on over the river on a bridge.
    #[serde(default)]
    pub bridges: Vec<f32>,
    /// How many cars drive around.
    #[serde(default = "default_cars")]
    pub cars: usize,
}

const DEFAULT_CARS: usize = 36;

fn default_cars() -> usize {
    DEFAULT_CARS
}

pub(crate) type Node = (usize, usize); // a crossing: column and row in the street grid

/// Turns places on the map into street coordinates and back (all in cells).
/// In street coordinates the grid is straight and square, with u = 0 along the
/// river; on the map it curves.
#[derive(Clone, Debug, PartialEq)]
struct Bend {
    course: Vec<f32>, // the river's middle (x) at each row
    middle: f32,      // …and on average
}

impl Bend {
    /// `rows` are the rows the city covers. Without a river it bends round `x`.
    fn new(bed: &[f32], rows: (usize, usize), x: f32) -> Self {
        let mut course = Vec::with_capacity(D);
        let mut last = None;
        for z in 0..D {
            let row = &bed[idx(0, z)..idx(0, z) + W];
            let wet: f32 = row.iter().sum();
            if wet > 1.0 && z >= rows.0 && z <= rows.1 {
                last = Some(row.iter().enumerate().map(|(x, b)| x as f32 * b).sum::<f32>() / wet);
            }
            course.push(last);
        }
        // Rows before the city carry its first value on.
        let first = course.iter().flatten().next().copied().unwrap_or(x);
        let raw: Vec<f32> = course.into_iter().map(|c| c.unwrap_or(first)).collect();
        // Smooth out the wiggles of single rows.
        let course: Vec<f32> = (0..D)
            .map(|z| {
                let near = &raw[z.saturating_sub(5)..(z + 6).min(D)];
                near.iter().sum::<f32>() / near.len() as f32
            })
            .collect();
        let city = &course[rows.0..=rows.1];
        let middle = city.iter().sum::<f32>() / city.len() as f32;
        Bend { course, middle }
    }

    fn to_streets(&self, p: Vec2) -> Vec2 {
        let z = p.y.clamp(0.0, (D - 1) as f32);
        let (row, part) = (z as usize, z.fract());
        let river = self.course[row] + (self.course[(row + 1).min(D - 1)] - self.course[row]) * part;
        // Streets by the river follow it closely, those further off less so.
        let from = p.x - river;
        let follow = 1.0 - 0.6 * smoothstep(20.0, 95.0, from.abs());
        let u = p.x - self.middle - (river - self.middle) * follow + 2.0 * (p.y / 23.0).sin() * smoothstep(20.0, 50.0, from.abs());
        // Cross streets sway, and slant upstream on their way out of town.
        let v = p.y + 0.10 * (from * from + 400.0).sqrt() + 3.5 * (from / 27.0 + 0.8).sin();
        Vec2::new(u, v)
    }

    /// The other way: start from a guess and keep correcting it by how far off
    /// it lands. (The bends are gentle, so each round gets much closer.)
    fn to_map(&self, streets: Vec2) -> Vec2 {
        let mut p = streets + Vec2::new(self.middle, 0.0);
        for _ in 0..40 {
            p += (streets - self.to_streets(p)) * 0.8;
        }
        p
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CityPlan {
    bend: Bend,
    origin: Vec2,         // street coordinates of crossing (0, 0)
    size: (usize, usize), // crossings across and down
    downtown: Vec2,       // street coordinates
    bed: Vec<f32>,        // how much of a riverbed each cell is (see `riverbed`)
    /// Neighbouring crossings joined by a street.
    pub(crate) streets: HashSet<(Node, Node)>,
    /// Crossings joined by a bridge, left end first.
    pub(crate) bridges: Vec<(Node, Node)>,
    pub(crate) cars: usize, // to drive on them
}

/// What stands on a lot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LotKind {
    Tower,
    Flats,
    House,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Lot {
    pub(crate) pos: Vec2, // middle, in cells
    pub(crate) yaw: f32,  // turned to face its street
    pub(crate) size: Vec2, // world units
    pub(crate) floors: usize,
    pub(crate) kind: LotKind,
}

/// The current level's city, if it has one.
#[derive(Resource, Default)]
pub(crate) struct City(pub(crate) Option<CityPlan>);

impl Lot {
    pub(crate) fn cell(&self) -> (usize, usize) {
        (self.pos.x.round() as usize, self.pos.y.round() as usize)
    }

    /// Its corners, in cells.
    pub(crate) fn corners(&self) -> [Vec2; 4] {
        let half = self.size / CELL / 2.0;
        // (Turning by yaw about the y axis takes x toward -z.)
        let turn = Vec2::from_angle(-self.yaw);
        [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)].map(|(x, z)| self.pos + turn.rotate(half * Vec2::new(x, z)))
    }
}

impl CityPlan {
    pub(crate) fn new(c: &CityConfig, spring: (f32, f32), ground: &[f32]) -> Self {
        let cell = |f: f32, n: usize| (f.clamp(0.0, 1.0) * (n - 1) as f32).round() as usize;
        // Keep a margin, so everything around a crossing is on the map.
        let (x0, x1) = (cell(c.x[0], W).max(4), cell(c.x[1], W).min(W - 5));
        let (z0, z1) = (cell(c.z[0], D).max(4), cell(c.z[1], D).min(D - 5));
        let bed = riverbed(ground, idx(cell(spring.0, W), cell(spring.1, D)));
        let bend = Bend::new(&bed, (z0, z1), cell(c.downtown[0], W) as f32);
        // A grid over the whole map, with the river down the middle of a block;
        // `within` keeps the part that lies in town.
        let half = W / 2 / BLOCK + 4;
        let mut plan = CityPlan {
            origin: Vec2::new(-((half * BLOCK + BLOCK / 2) as f32), 0.0),
            size: (2 * half + 2, D / BLOCK + 6),
            downtown: bend.to_streets(Vec2::new(cell(c.downtown[0], W) as f32, cell(c.downtown[1], D) as f32)),
            bed,
            streets: HashSet::new(),
            bridges: Vec::new(),
            cars: c.cars,
            bend,
        };
        let bridge_rows: HashSet<usize> = c
            .bridges
            .iter()
            .map(|&z| {
                let z = cell(z, D);
                let river = Vec2::new(plan.bend.course[z], z as f32);
                (plan.bend.to_streets(river).y / BLOCK as f32).round() as usize
            })
            .collect();
        let box_ = Rect::new(x0 as f32, z0 as f32, x1 as f32, z1 as f32);
        plan.connect(&bridge_rows, box_, ground);
        plan
    }

    /// Where a point of the street grid lies on the map (cells). `at` counts in
    /// blocks from crossing (0, 0), so whole numbers are crossings.
    fn place(&self, at: Vec2) -> Vec2 {
        self.bend.to_map(self.origin + at * BLOCK as f32)
    }

    pub(crate) fn crossing(&self, (i, j): Node) -> Vec2 {
        self.place(Vec2::new(i as f32, j as f32))
    }

    /// The middle line of every street and bridge (world x, z), from the first
    /// crossing to the second, and whether it's a bridge.
    pub(crate) fn street_lines(&self) -> Vec<(Node, Node, Vec<Vec2>, bool)> {
        let mut lines = Vec::new();
        for &(a, b) in &self.streets {
            let (from, to) = (Vec2::new(a.0 as f32, a.1 as f32), Vec2::new(b.0 as f32, b.1 as f32));
            let points = (0..=BLOCK)
                .map(|k| self.place(from.lerp(to, k as f32 / BLOCK as f32)))
                .map(|p| cell_to_world(p.x, p.y))
                .collect();
            lines.push((a, b, points, false));
        }
        for (&(a, b), (from, to)) in self.bridges.iter().zip(self.bridge_ends()) {
            lines.push((a, b, vec![from, to], true));
        }
        lines
    }

    /// Where each bridge starts and ends (world x, z).
    pub(crate) fn bridge_ends(&self) -> Vec<(Vec2, Vec2)> {
        let at = |n: Node| {
            let p = self.crossing(n);
            cell_to_world(p.x, p.y)
        };
        self.bridges.iter().map(|&(a, b)| (at(a), at(b))).collect()
    }

    fn nodes(&self) -> impl Iterator<Item = Node> + use<> {
        let (nx, nz) = self.size;
        (0..nz).flat_map(move |j| (0..nx).map(move |i| (i, j)))
    }

    /// Follow every street outward from the crossing nearest downtown.
    fn connect(&mut self, bridge_rows: &HashSet<usize>, area: Rect, ground: &[f32]) {
        let height = |n: Node| {
            let p = self.crossing(n);
            ground_at(ground, p.x, p.y)
        };
        let open: HashSet<Node> = self
            .nodes()
            .filter(|&n| {
                let p = self.crossing(n);
                within(area, p) && is_flat(ground, (p.x.round() as usize, p.y.round() as usize), 2, FLAT_ENOUGH)
            })
            .collect();
        let far = |&(i, j): &Node| (self.origin + Vec2::new(i as f32, j as f32) * BLOCK as f32).distance(self.downtown);
        // (Ties go to the lower crossing number, so the plan never varies.)
        let Some(start) = self.nodes().filter(|n| open.contains(n)).min_by(|a, b| far(a).total_cmp(&far(b))) else {
            return;
        };
        let (mut streets, mut bridges) = (HashSet::new(), Vec::new());
        let mut seen = HashSet::from([start]);
        let mut queue = VecDeque::from([start]);
        while let Some(at) = queue.pop_front() {
            for (di, dj) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
                let step = |k: i32| {
                    let (i, j) = (at.0 as i32 + di * k, at.1 as i32 + dj * k);
                    (i >= 0 && j >= 0 && i < self.size.0 as i32 && j < self.size.1 as i32).then_some((i as usize, j as usize))
                };
                let Some(next) = step(1) else { continue };
                let main_road = dj == 0 && bridge_rows.contains(&at.1);
                let mut to = None;
                if open.contains(&next) && self.is_gentle(ground, at, next) {
                    // The roads to the bridges are always there.
                    let a = at.min(next);
                    if main_road || hash01(a.0 as u32, a.1 as u32, 70 + dj.unsigned_abs()) > MISSING {
                        to = Some((next, false));
                    }
                } else if main_road {
                    // The far bank: the first crossing at about this height.
                    to = (1..=MAX_BRIDGE as i32)
                        .filter_map(step)
                        .find(|n| open.contains(n) && (height(*n) - height(at)).abs() <= BRIDGE_DROP)
                        .map(|n| (n, true));
                }
                let Some((n, bridge)) = to else { continue };
                let link = (at.min(n), at.max(n)); // each is met from both ends
                if !bridge {
                    streets.insert(link);
                } else if !bridges.contains(&link) {
                    bridges.push(link);
                }
                if seen.insert(n) {
                    queue.push_back(n);
                }
            }
        }
        self.streets = streets;
        self.bridges = bridges;
    }

    /// Is the ground gentle enough for a street, all the way between two
    /// neighbouring crossings?
    fn is_gentle(&self, ground: &[f32], a: Node, b: Node) -> bool {
        let (a, b) = (Vec2::new(a.0 as f32, a.1 as f32), Vec2::new(b.0 as f32, b.1 as f32));
        let line: Vec<f32> = (0..=BLOCK)
            .map(|k| self.place(a.lerp(b, k as f32 / BLOCK as f32)))
            .map(|p| ground_at(ground, p.x, p.y))
            .collect();
        line.windows(2).all(|w| (w[0] - w[1]).abs() <= MAX_CLIMB)
    }

    /// What the ground shader needs to paint the streets (see `Paving`).
    pub(crate) fn paving(&self) -> Paving {
        let block = BLOCK as f32;
        let paved: HashSet<Node> = self.blocks().into_iter().filter(|&b| self.zone(b) < CORE).collect();
        let (mut paint, mut grid) = (Vec::with_capacity(W * D), Vec::with_capacity(W * D));
        for i in 0..W * D {
            let q = self.bend.to_streets(Vec2::new((i % W) as f32, (i / W) as f32)) - self.origin;
            // Is there a street along here? Looking one cell each way along it
            // fills the corners of the crossings.
            let (near, base) = ((q / block).round(), q / block);
            let node = |x: f32, z: f32| (x >= 0.0 && z >= 0.0).then_some((x as usize, z as usize));
            let has = |x: f32, z: f32, dx: usize, dz: usize| {
                node(x, z).is_some_and(|a| self.streets.contains(&(a, (a.0 + dx, a.1 + dz))))
            };
            let one = 1.0 / block;
            let off = (q - near * block).abs();
            let down = off.x <= PAVE_REACH && [-one, one].iter().any(|k| has(near.x, (base.y + k).floor(), 0, 1));
            let across = off.y <= PAVE_REACH && [-one, one].iter().any(|k| has((base.x + k).floor(), near.y, 1, 0));
            let square = node(base.x.floor(), base.y.floor()).is_some_and(|b| paved.contains(&b));
            paint.push([down as u8 as f32, across as u8 as f32, square as u8 as f32, self.bed[i]]);
            grid.push((q * CELL).to_array());
        }
        Paving { paint, grid }
    }

    /// Blocks (by their back left crossing) with streets on at least three sides.
    fn blocks(&self) -> Vec<Node> {
        let has = |a: Node, b: Node| self.streets.contains(&(a, b)) as usize;
        self.nodes()
            .filter(|&(i, j)| {
                let (r, f, rf) = ((i + 1, j), (i, j + 1), (i + 1, j + 1));
                has((i, j), r) + has((i, j), f) + has(f, rf) + has(r, rf) >= 3
            })
            .collect()
    }

    /// Distance from downtown to the middle of a block, in blocks, give or take
    /// a bit so the kinds of building mix where they meet.
    fn zone(&self, (i, j): Node) -> f32 {
        let middle = self.origin + Vec2::new(i as f32 + 0.5, j as f32 + 0.5) * BLOCK as f32;
        middle.distance(self.downtown) / BLOCK as f32 + 0.9 * (hash01(i as u32, j as u32, 72) - 0.5)
    }

    /// How far a point (cells) is from the middle of the nearest line of the
    /// street grid, in world units.
    pub(crate) fn from_street(&self, p: Vec2) -> f32 {
        let q = self.bend.to_streets(p) - self.origin;
        let off = (q - (q / BLOCK as f32).round() * BLOCK as f32).abs();
        // One step in street coordinates isn't quite one cell on the map.
        let dx = self.bend.to_streets(p + Vec2::X) - self.bend.to_streets(p - Vec2::X);
        let dz = self.bend.to_streets(p + Vec2::Y) - self.bend.to_streets(p - Vec2::Y);
        let stretch = Vec2::new(dx.x.hypot(dz.x), dx.y.hypot(dz.y)) / 2.0;
        (off / stretch).min_element() * CELL
    }

    /// Fill the blocks with building lots.
    pub(crate) fn lots(&self) -> Vec<Lot> {
        let mut lots = Vec::new();
        for (i, j) in self.blocks() {
            let away = self.zone((i, j));
            let roll = |k: usize, salt: u32| hash01((i * BLOCK + k) as u32, j as u32, 60 + salt);
            let mut add = |k: usize, dx: f32, dz: f32, cells: f32, floors: (f32, f32), kind: LotKind| {
                // Houses stand a little unevenly.
                let loose = if kind == LotKind::House { 1.0 } else { 0.0 };
                let nudge = Vec2::new(roll(k, 5) - 0.5, roll(k, 6) - 0.5) * 0.7 * loose;
                let at = Vec2::new(i as f32, j as f32) + (Vec2::new(dx, dz) + nudge) / BLOCK as f32;
                let pos = self.place(at);
                // The street grid's own directions here; blocks squeezed or
                // slanted by the bends get smaller buildings.
                let step = 1.0 / BLOCK as f32;
                let along = self.place(at + Vec2::X * step) - pos;
                let down = self.place(at + Vec2::Y * step) - pos;
                let room = (along.perp_dot(down) / along.length().max(down.length())).abs().min(1.0);
                let side = |salt| cells * CELL * room * (0.85 + 0.15 * roll(k, salt));
                let mut lot = Lot {
                    pos,
                    yaw: -along.to_angle() + 0.16 * (roll(k, 7) - 0.5) * loose,
                    size: Vec2::new(side(1), side(2)),
                    floors: (floors.0 + (floors.1 - floors.0) * roll(k, 3)).round() as usize,
                    kind,
                };
                // Shrink it off the street if need be, or give up on it.
                for _ in 0..6 {
                    if lot.corners().iter().all(|&c| self.from_street(c) >= ROAD_HALF + 0.5) {
                        lots.push(lot);
                        return;
                    }
                    lot.size *= 0.88;
                }
            };
            let quarters = [(4.0, 4.0), (8.0, 4.0), (4.0, 8.0), (8.0, 8.0)];
            if away < CORE && roll(0, 0) < 0.45 {
                add(0, 6.0, 6.0, 6.5, (8.0, 12.0), LotKind::Tower);
            } else if away < CORE {
                for (k, (dx, dz)) in quarters.into_iter().enumerate() {
                    add(k, dx, dz, 3.3, (4.0, 8.0), LotKind::Tower);
                }
            } else if roll(0, 8) < PARKS {
                // A park: the trees will find it.
            } else if away < MIDTOWN {
                for (k, (dx, dz)) in quarters.into_iter().enumerate() {
                    add(k, dx, dz, 3.0, (2.0, 4.0), LotKind::Flats);
                }
            } else {
                let plots = [(3.0, 4.0), (6.0, 4.0), (9.0, 4.0), (3.0, 8.0), (6.0, 8.0), (9.0, 8.0)];
                for (k, (dx, dz)) in plots.into_iter().enumerate() {
                    // Gardens in between, and more of them further out.
                    if roll(k, 4) < 1.0 - 0.02 * away {
                        add(k, dx, dz, 2.2, (1.0, 2.0), LotKind::House);
                    }
                }
            }
        }
        lots
    }
}

/// Is `p` in town? `area` is the box the town may fill; its edge wanders in and
/// out inside that, so it doesn't look drawn with a ruler.
fn within(area: Rect, p: Vec2) -> bool {
    if !area.contains(p) {
        return false;
    }
    let q = (p - area.center()) / area.half_size();
    let turn = q.to_angle();
    let edge = 1.0 + 0.12 * (3.0 * turn + 1.0).sin() + 0.09 * (5.0 * turn + 2.5).sin();
    q.length() < edge
}

/// How much each cell looks like a riverbed, 0..1: the ground climbs a few units
/// on both sides of it (both, or the foot of every hill would count) and it
/// joins up with the `spring`, so other dips in the land don't count either.
fn riverbed(ground: &[f32], spring: usize) -> Vec<f32> {
    let bank = |x: usize, z: usize, dx: i32, dz: i32| {
        (1..=BED_REACH)
            .map(|k| (x as i32 + dx * k, z as i32 + dz * k))
            .take_while(|&(x, z)| x >= 0 && z >= 0 && x < W as i32 && z < D as i32)
            .map(|(x, z)| ground[idx(x as usize, z as usize)])
            .fold(f32::NEG_INFINITY, f32::max)
    };
    let hollow: Vec<f32> = (0..W * D)
        .map(|i| {
            let (x, z) = (i % W, i / W);
            // Look across it in each direction, since the river may run any way.
            let rise = [(1, 0), (0, 1), (1, 1), (1, -1)]
                .map(|(dx, dz)| bank(x, z, dx, dz).min(bank(x, z, -dx, -dz)) - ground[i])
                .into_iter()
                .fold(0.0, f32::max);
            smoothstep(BED_RISE.0, BED_RISE.1, rise)
        })
        .collect();
    let mut bed = vec![0.0; W * D];
    let mut todo = vec![spring];
    while let Some(i) = todo.pop() {
        if hollow[i] < 0.3 || bed[i] > 0.0 {
            continue;
        }
        bed[i] = hollow[i];
        let (x, z) = (i % W, i / W);
        todo.extend([(x > 0).then(|| i - 1), (x + 1 < W).then(|| i + 1), (z > 0).then(|| i - W), (z + 1 < D).then(|| i + W)].into_iter().flatten());
    }
    bed
}

/// Does the ground within `r` cells of `at` vary by no more than `most`?
fn is_flat(ground: &[f32], (x, z): (usize, usize), r: usize, most: f32) -> bool {
    let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for zz in z - r..=z + r {
        for xx in x - r..=x + r {
            lo = lo.min(ground[idx(xx, zz)]);
            hi = hi.max(ground[idx(xx, zz)]);
        }
    }
    hi - lo <= most
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::flood::{edge_rim, storm_frame, Source, FLOW_TO_SPEED, DT};
    use crate::goal::GoalConfig;
    use crate::level::{self, LoadedLevel, ObjectConfig, SourceConfig};
    use crate::scenery::{floor_with_piers, SceneryKind};

    // --- River City's land --------------------------------------------------

    const MID: f32 = (W - 1) as f32 * 0.5;
    const CITY_Z: f32 = 150.0; // the river leaves the hills and enters the city here
    const FALLS_Z: f32 = 276.0; // below the city the land drops away to the drain

    /// Lakes in the hills (row, radius in cells). Water races ahead of itself as a
    /// thin film, so distance alone delays nothing: these have to fill and spill,
    /// one into the next, before the river reaches the city.
    const LAKES: [(f32, f32); 2] = [(40.0, 22.0), (92.0, 20.0)];

    const BANK: f32 = 13.0; // how far the city stands above the riverbed

    /// Centre of the river (cells) at row `z`: winds through the hills, then
    /// takes one lazy S through the city.
    pub(crate) fn river_x(z: f32) -> f32 {
        MID + 34.0 * (z / CITY_Z * std::f32::consts::TAU * 1.25).sin() * (1.0 - smoothstep(105.0, CITY_Z, z))
            + 15.0 * ((z - 140.0) / 150.0 * std::f32::consts::TAU).sin() * smoothstep(140.0, 165.0, z)
    }

    fn river_bed(z: f32) -> f32 {
        let fall = |from: f32, to: f32, drop: f32| drop * ((z - from) / (to - from)).clamp(0.0, 1.0);
        75.0 - fall(0.0, CITY_Z, 30.0) - fall(CITY_Z, FALLS_Z, 6.0) - fall(FALLS_Z, (D - 1) as f32, 39.0)
    }

    fn river_city_height(x: usize, z: usize) -> f32 {
        let (xf, zf) = (x as f32, z as f32);
        let away = (xf - river_x(zf)).abs();
        let bank = BANK * smoothstep(9.0, 15.5, away);
        // Hills close in on the river upstream; in the city they stand well back.
        let foot = 18.0 + 82.0 * smoothstep(110.0, 165.0, zf);
        let plain = 0.025 * (away - 15.0).max(0.0);
        let hills = 45.0 * smoothstep(foot, foot + 60.0, away);
        let mut h = river_bed(zf) + bank + plain + hills;
        for (lz, r) in LAKES {
            let from = Vec2::new(xf - river_x(lz), zf - lz).length();
            let floor = river_bed(lz + r) - 11.0;
            let basin = 1.0 - smoothstep(0.65 * r, r, from);
            h += (floor - h) * basin;
        }
        h + edge_rim(x, z)
    }

    /// Regenerate River City:
    ///   cargo test generate_river_city -- --ignored
    #[test]
    #[ignore]
    fn generate_river_city_level() {
        let (wm, dm) = ((W - 1) as f32, (D - 1) as f32);
        // A steady river to begin with; the storm then builds to many times that.
        let source = SourceConfig {
                x: river_x(12.0) / wm, z: 12.0 / dm, radius: 2, rate: 80.0, map_rain: 0.0, start: 0.06, ramp: 130.0, lasts: 115.0,
        };
        let heights: Vec<f32> = (0..W * D).map(|i| river_city_height(i % W, i / W)).collect();
        let city = CityConfig {
            x: [42.0 / wm, 262.0 / wm],
            z: [152.0 / dm, 276.0 / dm],
            downtown: [186.0 / wm, 208.0 / dm],
            bridges: vec![188.0 / dm, 236.0 / dm],
            cars: DEFAULT_CARS,
        };
        let plan = CityPlan::new(&city, (source.x, source.z), &heights);
        let level = LoadedLevel {
            name: "River City".into(),
            water: Some(settled_river(&floor_with_piers(&heights, &plan), &Source::from_config(&source), 240.0)),
            heights,
            source,
            objects: vec![ObjectConfig { x: river_x(130.0) / wm, z: 130.0 / dm, weight: 150.0 }],
            scenery: vec![SceneryKind::Trees, SceneryKind::City],
            erosion: level::DEFAULT_EROSION,
            city: Some(city),
            goal: Some(GoalConfig { save: 0.85, time: 195.0 }),
        };
        level::write_template("levels/river-city.yaml", &level, W, D).unwrap();
    }

    fn river_city() -> (LoadedLevel, CityPlan) {
        let l = level::load("levels/river-city.yaml", W, D).unwrap();
        let plan = CityPlan::new(l.city.as_ref().expect("it has a city"), (l.source.x, l.source.z), &l.heights);
        (l, plan)
    }

    #[test]
    fn the_river_runs_then_rises_then_floods_the_city() {
        let (l, plan) = river_city();
        let source = Source::from_config(&l.source);
        let floor = floor_with_piers(&l.heights, &plan);
        let mut depth = l.water.clone().expect("the river is there from the start");
        let mut flow = vec![Vec2::ZERO; W * D];
        let lots = plan.lots();
        let flooded = |depth: &[f32], over: f32| lots.iter().filter(|b| depth[idx(b.cell().0, b.cell().1)] > over).count() as f32 / lots.len() as f32;
        let mid_town = idx(river_x(212.0).round() as usize, 212); // between the bridges
        // (secs, river depth, share wet, share deep)
        let mut log = vec![(0, depth[mid_town], flooded(&depth, 0.1), flooded(&depth, 1.0))];
        for n in 1..=180 * 60 {
            storm_frame(&mut depth, &floor, &source, n as f32 * DT, &mut flow);
            if n == 60 {
                assert!(flow[mid_town].length() * FLOW_TO_SPEED > 2.0, "the river stands still");
            }
            if n % 1200 == 0 {
                log.push((n / 60, depth[mid_town], flooded(&depth, 0.1), flooded(&depth, 1.0)));
            }
        }
        for (s, d, wet, deep) in &log {
            println!("{s}s: river {d:.1}, wet {wet:.2}, deep {deep:.2}");
        }
        let at = |secs: usize| log[secs / 20];
        assert!(at(0).1 > 3.0 && at(0).2 == 0.0, "it starts with water in the river and none in the streets");
        assert!((at(20).1 - at(0).1).abs() < 1.0, "it starts out steady");
        assert!(at(80).2 < 0.05, "the streets stay dry for the first minute or so");
        assert!(at(100).1 > at(0).1 + 3.0, "you can see it rise");
        assert!((0.3..0.95).contains(&at(180).3), "{} of the city floods", at(180).3);
    }

    /// The river as it runs before the storm: roughly filled, then left to settle.
    fn settled_river(heights: &[f32], source: &Source, secs: f32) -> Vec<f32> {
        let mut depth: Vec<f32> = (0..W * D)
            .map(|i| {
                let (x, z) = ((i % W) as f32, (i / W) as f32);
                let near = (x - river_x(z)).abs() < 40.0;
                if near { (river_bed(z) + 5.0 - heights[i]).max(0.0) } else { 0.0 }
            })
            .collect();
        let mut flow = vec![Vec2::ZERO; W * D];
        for _ in 0..(secs / DT) as usize {
            storm_frame(&mut depth, heights, source, 0.0, &mut flow);
        }
        depth
    }

    #[test]
    fn every_street_connects_and_bridges_join_the_banks() {
        let (_, plan) = river_city();
        assert!(plan.streets.len() > 120, "only {} streets", plan.streets.len());
        assert_eq!(plan.bridges.len(), 2);
        let links: Vec<_> = plan.streets.iter().chain(&plan.bridges).collect();
        let all: HashSet<Node> = links.iter().flat_map(|l| [l.0, l.1]).collect();
        let reach = |links: &[&(Node, Node)]| {
            let mut seen = HashSet::from([links[0].0]);
            loop {
                let before = seen.len();
                for l in links {
                    if seen.contains(&l.0) || seen.contains(&l.1) {
                        seen.extend([l.0, l.1]);
                    }
                }
                if seen.len() == before {
                    return seen.len();
                }
            }
        };
        assert_eq!(reach(&links), all.len(), "some streets can't be reached");
        assert!(reach(&plan.streets.iter().collect::<Vec<_>>()) < all.len(), "the banks join without a bridge");
    }

    #[test]
    fn the_riverbed_is_gravel_and_the_city_is_not() {
        let (_, plan) = river_city();
        let bed = &plan.bed;
        for z in (20..270).step_by(10) {
            assert!(bed[idx(river_x(z as f32) as usize, z)] > 0.8, "the river at z {z} is grass");
        }
        assert!(plan.lots().iter().all(|b| bed[idx(b.cell().0, b.cell().1)] < 0.5), "a building stands in the river");
    }

    #[test]
    fn no_street_runs_through_the_river() {
        let (l, plan) = river_city();
        for &(a, b) in &plan.streets {
            assert!(plan.is_gentle(&l.heights, a, b));
            let p = plan.crossing(a);
            assert!(ground_at(&l.heights, p.x, p.y) > river_bed(p.y) + 10.0, "crossing {a:?} is in the river");
        }
    }

    #[test]
    fn towers_stand_downtown_and_lots_keep_off_the_streets() {
        let (_, plan) = river_city();
        let lots = plan.lots();
        let count = |k: LotKind| lots.iter().filter(|b| b.kind == k).count();
        println!("{} towers, {} flats, {} houses", count(LotKind::Tower), count(LotKind::Flats), count(LotKind::House));
        assert!(count(LotKind::Tower) >= 12 && count(LotKind::Flats) >= 40 && count(LotKind::House) >= 100);
        assert!(lots.iter().any(|b| b.pos.x < MID - 30.0) && lots.iter().any(|b| b.pos.x > MID + 30.0), "both banks are built on");
        for (n, b) in lots.iter().enumerate() {
            let [p, q, r, s] = b.corners();
            for c in [p, q, r, s, (p + q) / 2.0, (r + s) / 2.0, (p + r) / 2.0, (q + s) / 2.0] {
                assert!(plan.from_street(c) >= ROAD_HALF, "{b:?} stands in a street");
                for other in lots[..n].iter().chain(&lots[n + 1..]) {
                    let from = Vec2::from_angle(other.yaw).rotate(c - other.pos).abs() * CELL;
                    assert!(from.cmpgt(other.size / 2.0).any(), "{b:?} runs into {other:?}");
                }
            }
        }
    }

    #[test]
    fn the_city_bends_with_its_river() {
        let (_, plan) = river_city();
        // Street coordinates and back lands on the same spot.
        for n in plan.nodes() {
            let there = plan.origin + Vec2::new(n.0 as f32, n.1 as f32) * BLOCK as f32;
            let p = plan.crossing(n);
            if p.x > 0.0 && p.y > 0.0 && p.x < W as f32 && p.y < D as f32 {
                assert!(plan.bend.to_streets(p).distance(there) < 0.05, "crossing {n:?} is lost");
            }
        }
        // Streets run in many directions, not two.
        let angles: Vec<f32> = plan.streets.iter().filter(|(a, b)| a.0 == b.0)
            .map(|&(a, b)| (plan.crossing(b) - plan.crossing(a)).to_angle().to_degrees()).collect();
        let spread = angles.iter().copied().fold(f32::MIN, f32::max) - angles.iter().copied().fold(f32::MAX, f32::min);
        println!("{} streets, spread {spread:.0} degrees", plan.streets.len());
        assert!(spread > 30.0, "the streets are nearly parallel");
    }
}
