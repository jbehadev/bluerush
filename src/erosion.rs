//! Erosion — running water wears the land away and drops it somewhere else.
//!
//! Each frame, after the water has moved, `erode`:
//!   1. Works out how hard the water is working on the ground in every cell:
//!      its *stream power*, the current × how steeply its surface falls. A still
//!      lake scores 0 however deep it is; so does a gentle river, nearly.
//!      Water pouring down the face of a dam scores high.
//!   2. Water can carry soil in proportion to its power. With less than that
//!      aboard it picks up more; with too much (it slowed down) it drops some.
//!   3. The carried soil moves along with the water.
//!   4. Banks left too steep slump, so channels widen instead of becoming slots.
//!
//! How easily the ground gives way is up to the level (`erosion:` in its yaml), and
//! bare rock — ground the level made steep, drawn grey — doesn't wear at all.
//!
//! Ground above the height the level started with — dirt the player poured, or
//! soil the water dropped — is always loose, down to the level's own ground.
//!
//! Soil is never made or lost by the water: what leaves the ground is `carried` until it
//! settles again or runs off the front edge (`washed_away`).

use bevy::prelude::*;

use crate::flood::{idx, Obstacle, Paused, Water, CELL, D, W};
use crate::terrain::Terrain;

const LOOSE: f32 = 1.0; // erodibility of loose soil
const POWER_MIN: f32 = 0.03; // stream power loose soil shrugs off (harder ground: more, in proportion)
const POWER_MAX: f32 = 3.0; // more power than this digs no faster (tames spikes)
const SCOUR_DEPTH: f32 = 7.0; // water deeper than this has less and less grip on the ground
const CARRY: f32 = 3.0; // soil (height) a cell's water can carry per unit of power above POWER_MIN
const PICKUP: f32 = 0.1; // share of its spare capacity the water fills each frame
const SETTLE: f32 = 0.05; // share of its excess load the water drops each frame
const MAX_BITE: f32 = 0.2; // most a cell digs per frame, as a share of its height above its lowest neighbour
const DRY: f32 = 0.01; // shallower than this can't carry anything
const TALUS: f32 = CELL * 1.1; // steepest step between neighbouring cells loose soil holds
const ROCK: f32 = CELL * 1.33; // ground the level made at least this steep (per cell) is rock (cf. GROUND_ROCK_SLOPE)
const SLUMP: f32 = 0.2; // share of the excess that slides each frame

/// The Pour Dirt tool: height added per second at the middle of the heap.
pub(crate) const DIRT_RATE: f32 = 40.0;
const DIRT_R: f32 = 4.0; // radius (cells) the dirt lands in, thinning to nothing at the edge

const PIER_SCOUR: f32 = 3.0; // water squeezing past a wall or building digs this much harder at its foot
const FOUNDATION: f32 = 3.0; // soil has to drop this far beside something before it stops holding it up
const HOLDS_WITHOUT: f32 = 0.25; // share of the soil around it a thing can lose before it starts to go

/// The soil in and around something's footprint, as it was when it was put
/// there. Lose enough of it and the thing is undermined.
pub(crate) struct Bedding(Vec<(usize, f32)>);

impl Bedding {
    pub(crate) fn new(cells: &[usize], ground: &[f32]) -> Self {
        Bedding(cells.iter().map(|&c| (c, ground[c])).collect())
    }

    /// How overloaded the remaining soil is (above 1: giving way), and which
    /// way (unit, world x/z) the hole lies — that's the way things lean.
    pub(crate) fn undermined(&self, ground: &[f32]) -> (f32, Vec2) {
        let at = |c: usize| Vec2::new((c % W) as f32, (c / W) as f32);
        let (mut gone, mut hole, mut middle) = (0.0, Vec2::ZERO, Vec2::ZERO);
        for &(c, before) in &self.0 {
            middle += at(c);
            if before - ground[c] > FOUNDATION {
                gone += 1.0;
                hole += at(c);
            }
        }
        if gone == 0.0 {
            return (0.0, Vec2::ZERO);
        }
        let n = self.0.len() as f32;
        (gone / n / HOLDS_WITHOUT, (hole / gone - middle / n).normalize_or_zero())
    }
}

const SILT_LINGER: f32 = 0.9985; // share of the silt still in the water after a frame (half clears in ~8 s)
const MUDDINESS: f32 = 20.0; // how brown a given share of silt turns the water

/// Soil on the move.
#[derive(Resource)]
pub(crate) struct Soil {
    /// Soil in each cell's water, as the height of ground it would make.
    pub(crate) carried: Vec<f32>,
    /// Total that has run off the front edge.
    pub(crate) washed_away: f32,
    /// Fine silt that digging stirs up. Only for looks: it makes the water muddy
    /// and hangs in it long after the soil itself has settled.
    silt: Vec<f32>,
    /// How easily this level's ground washes away: 0 = never, 1 = loose soil.
    erodibility: f32,
}

impl Soil {
    pub(crate) fn new(erodibility: f32) -> Self {
        Soil { carried: vec![0.0; W * D], washed_away: 0.0, silt: vec![0.0; W * D], erodibility }
    }

    /// Forget all the soil on the move (the water it was in is gone).
    pub(crate) fn clear(&mut self) {
        self.carried.fill(0.0);
        self.silt.fill(0.0);
        self.washed_away = 0.0;
    }

    /// How muddy the water in cell `i` looks: 0 = clear, 1 = thick brown.
    pub(crate) fn mud(&self, i: usize, depth: f32) -> f32 {
        // The same silt clouds a shallow stream more than a deep lake.
        1.0 - (-self.silt[i] / depth.max(1.0) * MUDDINESS).exp()
    }
}

pub(crate) fn step_erosion(
    paused: Res<Paused>,
    water: Res<Water>,
    obstacle: Res<Obstacle>,
    mut terrain: ResMut<Terrain>,
    mut soil: ResMut<Soil>,
) {
    if paused.0 {
        return;
    }
    // Only report `Terrain` as changed when some ground really moved, so the
    // mesh and everything standing on it are left alone on a quiet map.
    let land = terrain.bypass_change_detection();
    if erode(land, &mut soil, &water.depth, &water.flow, &obstacle.0) {
        terrain.set_changed();
    }
}

/// Drop dirt on the ground around cell (cx, cz): `amount` of height in the
/// middle, thinning out to the sides. `slump` then lets the heap spread. The
/// map's outermost cells stay as they are, to keep meeting the land around it.
pub(crate) fn pour_dirt(height: &mut [f32], cx: usize, cz: usize, amount: f32) {
    let r = DIRT_R as usize;
    for z in cz.saturating_sub(r).max(1)..=(cz + r).min(D - 2) {
        for x in cx.saturating_sub(r).max(1)..=(cx + r).min(W - 2) {
            let dist = Vec2::new(x as f32 - cx as f32, z as f32 - cz as f32).length();
            height[idx(x, z)] += amount * (1.0 - dist / DIRT_R).max(0.0);
        }
    }
}

/// One frame of erosion. Ground under an `obstacle` (a wall, block or building)
/// is shielded from the current. The outermost cells never change, so the map
/// always meets the land around it. Returns whether any ground moved.
pub(crate) fn erode(land: &mut Terrain, soil: &mut Soil, depth: &[f32], flow: &[Vec2], obstacle: &[f32]) -> bool {
    let dug = dig_and_settle(land, soil, depth, flow, obstacle);
    drift(soil, depth, flow);
    let slid = slump(land);
    dug || slid
}

/// Steps 1 and 2: trade soil between the ground and the water above it.
fn dig_and_settle(
    land: &mut Terrain,
    soil: &mut Soil,
    depth: &[f32],
    flow: &[Vec2],
    obstacle: &[f32],
) -> bool {
    let old = land.height.clone(); // every cell sees the ground as the frame began
    let surface = |i: usize| old[i] + obstacle[i] + depth[i];
    // Stream power per cell, then averaged with its neighbours. A furrow one
    // cell wide draws more water, which digs it deeper, which draws more… Spreading
    // the effort stops the flood combing the ground into parallel grooves.
    let mut raw = vec![0.0f32; W * D];
    for z in 1..D - 1 {
        for x in 1..W - 1 {
            let i = idx(x, z);
            if depth[i] <= DRY {
                continue;
            }
            let fall = Vec2::new(surface(i + 1) - surface(i - 1), surface(i + W) - surface(i - W));
            let slope = (fall.length() / (2.0 * CELL)).min(1.0);
            // Deep water slides over its bed; it's shallow, fast water that scours.
            let grip = (SCOUR_DEPTH / depth[i]).min(1.0);
            raw[i] = (flow[i].length() * slope * grip).min(POWER_MAX);
        }
    }
    let power = |i: usize| {
        let row = |j: usize| raw[j - 1] + raw[j] + raw[j + 1];
        (row(i - W) + row(i) + row(i + W)) / 9.0
    };
    let mut moved = false;
    for z in 1..D - 1 {
        for x in 1..W - 1 {
            let i = idx(x, z);
            let carried = soil.carried[i];
            if depth[i] <= DRY {
                // The water has gone: whatever it held stays here.
                if carried > 0.0 {
                    land.height[i] += carried;
                    soil.carried[i] = 0.0;
                    moved = true;
                }
                continue;
            }
            // Loose soil lying on top of the level's own ground (and nothing under
            // a wall, or solid rock, can be dug).
            let loose = (old[i] - land.original[i]).max(0.0);
            let (erodibility, diggable) = if loose > 0.0 && soil.erodibility < LOOSE {
                (LOOSE, loose)
            } else if is_rock(&land.original, i) {
                (soil.erodibility, 0.0)
            } else {
                (soil.erodibility, f32::INFINITY)
            };
            // Beside something standing in the current the water speeds up and swirls.
            let beside = obstacle[i] <= 0.0 && [i - 1, i + 1, i - W, i + W].iter().any(|&j| obstacle[j] > 0.0);
            let power = if beside { power(i) * PIER_SCOUR } else { power(i) };
            let capacity = CARRY * erodibility * (power - POWER_MIN / erodibility).max(0.0);
            // Positive: ground → water. Negative: water → ground.
            let mut take = 0.0;
            if capacity > carried {
                if obstacle[i] <= 0.0 {
                    // Never dig below the lowest neighbour: water can't scour a
                    // pit it couldn't then run out of. A cut works its way
                    // back upstream from the low end, like a real gully.
                    let lowest = old[i - 1].min(old[i + 1]).min(old[i - W]).min(old[i + W]);
                    take = ((capacity - carried) * PICKUP).min((old[i] - lowest).max(0.0) * MAX_BITE).min(diggable);
                }
            } else {
                // Drop some, but never pile soil above the water it settles out of.
                take = -((carried - capacity) * SETTLE).min(depth[i] * 0.5);
            }
            if take != 0.0 {
                land.height[i] -= take;
                soil.carried[i] += take;
                soil.silt[i] += take.max(0.0);
                moved = true;
            }
        }
    }
    moved
}

/// Did the level make cell `i` part of a cliff (its lip or face)? `i` must not be an edge cell.
fn is_rock(original: &[f32], i: usize) -> bool {
    [i - 1, i + 1, i - W, i + W].iter().any(|&j| original[i] - original[j] > ROCK)
}

/// Step 3: soil and silt go where the water goes; silt also slowly clears.
fn drift(soil: &mut Soil, depth: &[f32], flow: &[Vec2]) {
    let (carried, drained) = flow_along(&soil.carried, depth, flow);
    soil.carried = carried;
    soil.washed_away += drained;
    let (mut silt, _) = flow_along(&soil.silt, depth, flow);
    for (s, d) in silt.iter_mut().zip(depth) {
        *s = if *d <= DRY || *s < 1e-5 { 0.0 } else { *s * SILT_LINGER };
    }
    soil.silt = silt;
}

/// Move `load` (an amount per cell) along with the water. The share of a cell's
/// water that left this frame takes the same share of its load along. Returns
/// the moved load, and how much ran off the front edge.
fn flow_along(load: &[f32], depth: &[f32], flow: &[Vec2]) -> (Vec<f32>, f32) {
    let mut next = vec![0.0; W * D];
    let mut drained = 0.0;
    for z in 0..D {
        for x in 0..W {
            let i = idx(x, z);
            if load[i] <= 0.0 {
                continue;
            }
            if z == D - 1 {
                drained += load[i];
                continue;
            }
            let (fx, fz) = (flow[i].x, flow[i].y);
            let out = fx.abs() + fz.abs();
            if out <= 0.0 {
                next[i] += load[i];
                continue;
            }
            // Work out the share first: rounded, it's still at most 1, so a cell
            // can never send off more than it has.
            let share = out / (depth[i] + out);
            let leaving = load[i] * share;
            next[i] += load[i] - leaving;
            // Water can't leave by the other three sides, so neither does its load.
            let to_x = if fx < 0.0 { x.saturating_sub(1) } else { (x + 1).min(W - 1) };
            let to_z = if fz < 0.0 { z.saturating_sub(1) } else { z + 1 };
            next[idx(to_x, z)] += leaving * fx.abs() / out;
            next[idx(x, to_z)] += leaving * fz.abs() / out;
        }
    }
    (next, drained)
}

/// Step 4: where a step between neighbours is steeper than loose soil can hold,
/// some of the excess slides down. Slopes the level started with are left alone
/// (a cliff is rock): only steepness that erosion added slides.
fn slump(land: &mut Terrain) -> bool {
    let mut moved = false;
    for z in 1..D - 1 {
        for x in 1..W - 1 {
            let i = idx(x, z);
            for (j, inside) in [(i + 1, x + 1 < W - 1), (i + W, z + 1 < D - 1)] {
                if !inside {
                    continue;
                }
                let step = land.height[i] - land.height[j];
                if step.abs() <= TALUS {
                    continue;
                }
                let holds = TALUS.max((land.original[i] - land.original[j]).abs());
                let slide = (step.abs() - holds) * 0.5 * SLUMP;
                if slide > 1e-4 {
                    land.height[i] -= slide * step.signum();
                    land.height[j] += slide * step.signum();
                    moved = true;
                }
            }
        }
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flood::{edge_rim, smoothstep, storm_frame, Source, DT};
    use crate::level::{self, LoadedLevel, ObjectConfig, SourceConfig};
    use crate::scenery::SceneryKind;

    // --- Earth Dam level ----------------------------------------------------

    const DAM_Z: f32 = 95.0; // cell row of the dam's crest
    const DAM_HEIGHT: f32 = 22.0; // crest above the valley floor
    const MID: f32 = (W - 1) as f32 * 0.5;

    /// Height of the valley floor along its centre line, without the dam. It
    /// slopes down to the dam (a short, wedge-shaped lake that a small stream
    /// fills in about a minute), falls away below it so the flood can run instead of
    /// backing up, levels out on a shelf — the only flat ground in the valley,
    /// so that's where the town goes — then falls on to the drain.
    fn valley_floor(z: f32) -> f32 {
        let fall = |from: f32, to: f32, drop: f32| drop * ((z - from) / (to - from)).clamp(0.0, 1.0);
        85.0 + 0.35 * (DAM_Z - z).max(0.0)
            - fall(DAM_Z + 10.0, 160.0, 20.0)
            - fall(160.0, 200.0, 1.0)
            - fall(200.0, (D - 1) as f32, 46.0)
    }

    fn earth_dam_height(x: usize, z: usize) -> f32 {
        let (xf, zf) = (x as f32, z as f32);
        let across = (xf - MID).abs();
        // The valley: narrow behind the dam, so the lake fills quickly, and just
        // wide enough below it for the town — right where the flood comes through.
        let half_width = 14.0 + 10.0 * smoothstep(110.0, 160.0, zf);
        let hills = 65.0 * smoothstep(half_width, half_width + 45.0, across);
        let bed = -3.0 * (-(across / 6.0).powi(2)).exp(); // shallow stream bed
        let land = valley_floor(zf) + bed + hills;
        // The dam: a ridge of soil, flat on top, a touch lower in the middle so
        // the lake spills there first.
        let dip = 2.0 * (-(across / 8.0).powi(2)).exp();
        let crest = valley_floor(DAM_Z) + DAM_HEIGHT - dip;
        let dam = crest - 1.8 * ((zf - DAM_Z).abs() - 3.0).max(0.0);
        land.max(dam) + edge_rim(x, z)
    }

    /// Regenerate the Earth Dam level:
    ///   cargo test generate_earth_dam -- --ignored
    #[test]
    #[ignore]
    fn generate_earth_dam_level() {
        let level = LoadedLevel {
            name: "Earth Dam".into(),
            heights: (0..W * D).map(|i| earth_dam_height(i % W, i / W)).collect(),
            source: SourceConfig { x: 0.5, z: 0.18, radius: 2, rate: 8.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            objects: vec![ObjectConfig { x: 0.5, z: 0.42, weight: 500.0 }],
            scenery: vec![SceneryKind::Trees, SceneryKind::City],
            erosion: 1.0,
            water: None, city: None, goal: None,
        };
        level::write_template("levels/earth-dam.yaml", &level, W, D).unwrap();
    }

    // --- Running a level without the game -----------------------------------

    struct Sim {
        land: Terrain,
        soil: Soil,
        depth: Vec<f32>,
        flow: Vec<Vec2>,
        source: Source,
        frame: usize,
        /// Things standing on the ground (height per cell), as in the game.
        built: Vec<f32>,
    }

    impl Sim {
        /// A shipped level, with its own soil or — `Some` — another one.
        fn load(name: &str, erosion: Option<f32>) -> Self {
            let l = level::load(&format!("levels/{name}.yaml"), W, D).unwrap();
            Sim {
                land: Terrain::new(l.heights),
                soil: Soil::new(erosion.unwrap_or(l.erosion)),
                depth: l.water.unwrap_or_else(|| vec![0.0; W * D]),
                flow: vec![Vec2::ZERO; W * D],
                source: Source::from_config(&l.source),
                frame: 0,
                built: vec![0.0; W * D],
            }
        }

        fn secs(&self) -> f32 {
            self.frame as f32 * DT
        }

        fn step(&mut self) {
            let secs = self.secs();
            let floor: Vec<f32> = self.land.height.iter().zip(&self.built).map(|(g, b)| g + b).collect();
            storm_frame(&mut self.depth, &floor, &self.source, secs, &mut self.flow);
            erode(&mut self.land, &mut self.soil, &self.depth, &self.flow, &self.built);
            self.frame += 1;
        }

        /// Ground now + soil in the water + soil gone down the drain, minus the
        /// ground there was: 0 if none was made or lost. (f64: 90,000 heights.)
        fn soil_error(&self) -> f64 {
            let sum = |v: &[f32]| v.iter().map(|&x| x as f64).sum::<f64>();
            sum(&self.land.height) + sum(&self.soil.carried) + self.soil.washed_away as f64 - sum(&self.land.original)
        }

        /// How far each cell's ground has moved, up or down, smallest first.
        fn changes(&self) -> Vec<f32> {
            let mut c: Vec<f32> =
                self.land.height.iter().zip(&self.land.original).map(|(a, b)| (a - b).abs()).collect();
            c.sort_by(f32::total_cmp);
            c
        }

        fn assert_sane(&self) {
            assert!(self.land.height.iter().all(|h| h.is_finite() && (-1.0..400.0).contains(h)), "ground blew up");
            assert!(self.depth.iter().all(|d| d.is_finite() && *d >= 0.0), "water blew up");
            assert!(self.soil.carried.iter().all(|c| c.is_finite() && *c >= 0.0), "carried soil blew up");
        }
    }

    // --- The Earth Dam does what it's for -----------------------------------

    const DAM_ROWS: std::ops::Range<usize> = 80..112; // rows the dam covers

    /// Top of the dam in column `x`: what water there has to get over.
    fn dam_top(h: &[f32], x: usize) -> f32 {
        DAM_ROWS.map(|z| h[idx(x, z)]).fold(f32::MIN, f32::max)
    }

    /// The lowest way over the dam.
    fn notch(h: &[f32]) -> f32 {
        (110..190).map(|x| dam_top(h, x)).fold(f32::MAX, f32::min)
    }

    /// Water level in the lake just behind the dam.
    fn lake(s: &Sim) -> f32 {
        let i = idx(MID as usize, 82);
        s.land.height[i] + s.depth[i]
    }

    /// Water is over the crest (well over a splash).
    fn spilling(s: &Sim) -> bool {
        s.depth[idx(MID as usize, DAM_Z as usize)] > 0.15
    }

    #[test]
    fn earth_dam_holds_then_breaches_and_drains_the_lake() {
        let mut s = Sim::load("earth-dam", None);
        let full = notch(&s.land.height) - valley_floor(DAM_Z); // how much dam there is to cut through
        let start = notch(&s.land.height);

        // Holds: the lake takes a while to fill, and the dam stands till it spills.
        while !spilling(&s) {
            assert!(s.secs() < 90.0, "the lake never reached the crest");
            s.step();
        }
        let spill = s.secs();
        assert!(spill > 30.0, "no time to look around: spilled after {spill}s");
        assert!(start - notch(&s.land.height) < 0.5, "the dam wore down before the water got over it");

        // Breaches: a minute later most of its height is cut through.
        let mut peak = 0.0f32;
        while s.secs() < spill + 60.0 {
            s.step();
            peak = peak.max(lake(&s));
        }
        s.assert_sane();
        let cut = (start - notch(&s.land.height)) / full;
        assert!(cut > 0.6, "after a minute only {cut:.2} of the dam is cut through");
        // …by a channel, not a slot, and not by melting the whole dam.
        let gone = (110..190).filter(|&x| dam_top(&s.land.height, x) < start - full * 0.5).count();
        assert!((5..=50).contains(&gone), "the breach is {gone} cells wide");

        // Drains: another half minute and the lake has lost much of its depth.
        while s.secs() < spill + 90.0 {
            s.step();
        }
        let fell = (peak - lake(&s)) / (peak - valley_floor(DAM_Z));
        assert!(fell > 0.4, "the lake only fell by {fell:.2} of its depth");
        s.assert_sane();
        assert!(s.soil_error().abs() < 20.0, "soil made or lost: {}", s.soil_error());
        println!("spill {spill:.0}s cut {cut:.2} gone {gone} fell {fell:.2} soil error {:.2}", s.soil_error());
    }

    /// The breach is erosion's doing: on ground that can't wear, the same dam
    /// still stands and the lake stays full.
    #[test]
    fn earth_dam_stands_without_erosion() {
        let mut s = Sim::load("earth-dam", Some(0.0));
        while s.secs() < 120.0 {
            s.step();
        }
        assert!(spilling(&s));
        assert_eq!(s.land.height, s.land.original);
        assert!(lake(&s) > notch(&s.land.height));
    }

    /// A wall runs along the dam's slope next to where it breaches. How badly is
    /// the worst stretch of it undermined, `secs` in?
    fn wall_by_the_breach(erosion: f32, secs: f32) -> f32 {
        let mut s = Sim::load("earth-dam", Some(erosion));
        let mut beds = Vec::new();
        for z in (92..108).step_by(2) {
            for (x, z) in (154..157).flat_map(|x| [(x, z), (x, z + 1)]) {
                s.built[idx(x, z)] = 15.0;
            }
            let cells: Vec<usize> = (152..159).flat_map(|x| (z - 1..z + 3).map(move |z| idx(x, z))).collect();
            beds.push(Bedding::new(&cells, &s.land.height));
        }
        while s.secs() < secs {
            s.step();
        }
        let loads: Vec<f32> = beds.iter().map(|b| b.undermined(&s.land.height).0).collect();
        println!("wall by the breach, erosion {erosion}, {secs}s: {loads:.1?}");
        loads.into_iter().fold(0.0, f32::max)
    }

    #[test]
    fn the_breach_undermines_a_wall_beside_it() {
        std::thread::scope(|scope| {
            scope.spawn(|| assert!(wall_by_the_breach(1.0, 100.0) > 1.0, "the wall kept its footing"));
            scope.spawn(|| assert_eq!(wall_by_the_breach(0.0, 100.0), 0.0));
            scope.spawn(|| assert_eq!(wall_by_the_breach(1.0, 50.0), 0.0, "undermined before the dam even spilled"));
        });
    }

    // --- Other levels keep their shape --------------------------------------

    /// After a minute of storm almost all of the level is as it was: 95% of the
    /// ground has moved less than `most`, and under 5% has changed a lot.
    fn keeps_its_shape(name: &str, most: f32) {
        let mut s = Sim::load(name, None);
        while s.secs() < 60.0 {
            s.step();
        }
        s.assert_sane();
        let c = s.changes();
        let p95 = c[c.len() * 95 / 100];
        let big = c.iter().filter(|&&v| v > 5.0).count() as f32 / c.len() as f32;
        println!("{name}: p95 {p95:.2}, over 5: {big:.3}, most {:.1}, soil error {:.2}", c[c.len() - 1], s.soil_error());
        assert!(p95 < most, "{name}: 5% of the ground moved more than {p95:.2}");
        assert!(big < 0.05, "{name}: {big:.3} of the ground moved more than 5");
    }

    #[test]
    fn valley_keeps_its_shape() {
        keeps_its_shape("valley", 1.0);
    }

    #[test]
    fn waterfall_keeps_its_cliff() {
        keeps_its_shape("waterfall", 2.0);
    }

    /// The rest of the shipped levels (slower, so on request):
    ///   cargo test all_levels_keep -- --ignored --nocapture
    #[test]
    #[ignore]
    fn all_levels_keep_their_shape() {
        std::thread::scope(|scope| {
            for name in ["badlands", "cascades", "highland-lake", "monsoon", "river-city", "river-delta", "town-in-peril", "winding-river"] {
                scope.spawn(move || keeps_its_shape(name, 5.0));
            }
        });
    }

    // --- The rules, one at a time -------------------------------------------

    /// Slope down +z by `drop` per cell, high enough to dig into.
    fn slope(drop: f32) -> Terrain {
        Terrain::new((0..W * D).map(|i| 50.0 + (D - 1 - i / W) as f32 * drop).collect())
    }

    #[test]
    fn still_water_moves_nothing() {
        let mut land = slope(0.0);
        let mut soil = Soil::new(1.0);
        let moved = erode(&mut land, &mut soil, &vec![30.0; W * D], &vec![Vec2::ZERO; W * D], &vec![0.0; W * D]);
        assert!(!moved);
        assert_eq!(land.height, land.original);
    }

    #[test]
    fn fast_water_digs_but_not_under_a_wall_or_into_rock() {
        let i = idx(W / 2, D / 2);
        let flow = vec![Vec2::new(0.0, 2.0); W * D];
        let dig = |drop: f32, wall: f32| {
            let mut land = slope(drop);
            let mut soil = Soil::new(1.0);
            let mut obstacle = vec![0.0; W * D];
            obstacle[i] = wall;
            dig_and_settle(&mut land, &mut soil, &vec![1.0; W * D], &flow, &obstacle);
            land.original[i] - land.height[i]
        };
        assert!(dig(2.0, 0.0) > 0.0);
        assert_eq!(dig(2.0, 5.0), 0.0, "a wall shields the ground under it");
        assert_eq!(dig(ROCK + 1.0, 0.0), 0.0, "a cliff the level made is rock");
    }

    #[test]
    fn poured_dirt_heaps_up_and_slumps_to_a_slope_it_can_hold() {
        let mut land = slope(0.0);
        let mut soil = Soil::new(0.0); // even where the level's own ground never wears
        let (dry, still) = (vec![0.0; W * D], vec![Vec2::ZERO; W * D]);
        let (cx, cz) = (W / 2, D / 2);
        for _ in 0..180 {
            pour_dirt(&mut land.height, cx, cz, DIRT_RATE * DT);
            erode(&mut land, &mut soil, &dry, &still, &dry);
        }
        let top = land.height[idx(cx, cz)] - 50.0;
        assert!((15.0..60.0).contains(&top), "3 seconds of pouring makes a heap {top} high");
        for _ in 0..3000 {
            erode(&mut land, &mut soil, &dry, &still, &dry);
        }
        let steepest = (cx - 30..cx + 30).map(|x| (land.height[idx(x, cz)] - land.height[idx(x + 1, cz)]).abs());
        assert!(steepest.fold(0.0, f32::max) <= TALUS + 0.05, "the heap is still too steep");
    }

    #[test]
    fn pouring_at_the_map_edge_leaves_the_border_alone() {
        let mut land = slope(0.0);
        pour_dirt(&mut land.height, 0, D - 1, 5.0);
        assert_eq!(land.height[idx(0, D - 1)], 50.0);
        assert!(land.height[idx(1, D - 2)] > 50.0);
    }

    /// Dirt poured on firm ground washes off it, and the ground is left as it was.
    #[test]
    fn dirt_washes_away_but_the_ground_under_it_does_not() {
        let mut land = slope(0.5);
        let i = idx(W / 2, D / 2);
        land.height[i] += 2.0;
        let mut soil = Soil::new(0.0);
        let flow = vec![Vec2::new(0.0, 2.0); W * D];
        let none = vec![0.0; W * D];
        for _ in 0..2000 {
            soil.carried.fill(0.0); // the current takes it away
            dig_and_settle(&mut land, &mut soil, &vec![1.0; W * D], &flow, &none);
        }
        assert!(land.height[i] - land.original[i] < 0.05, "dirt left: {}", land.height[i] - land.original[i]);
        assert!(land.height.iter().zip(&land.original).all(|(h, o)| h >= o), "firm ground was dug");
    }

    #[test]
    fn a_hole_beside_something_undermines_it_toward_the_hole() {
        let mut ground = vec![50.0; W * D];
        let cells: Vec<usize> = (0..25).map(|k| idx(100 + k % 5, 100 + k / 5)).collect();
        let bedding = Bedding::new(&cells, &ground);
        assert_eq!(bedding.undermined(&ground), (0.0, Vec2::ZERO));
        // Shallow scour all round it, or soil heaped against it, does no harm.
        cells.iter().for_each(|&c| ground[c] = 50.0 - FOUNDATION * 0.9);
        assert_eq!(bedding.undermined(&ground).0, 0.0);
        cells.iter().for_each(|&c| ground[c] = 70.0);
        assert_eq!(bedding.undermined(&ground).0, 0.0);
        // A deep cut along its +x side: one column holds, two don't.
        cells.iter().for_each(|&c| ground[c] = 50.0);
        (100..105).for_each(|z| ground[idx(104, z)] = 40.0);
        assert!(bedding.undermined(&ground).0 < 1.0);
        (100..105).for_each(|z| ground[idx(103, z)] = 40.0);
        let (load, way) = bedding.undermined(&ground);
        assert!(load > 1.0);
        assert!(way.distance(Vec2::X) < 1e-4, "leans {way}");
    }

    #[test]
    fn silt_drifts_downstream_and_clears() {
        let i = idx(W / 2, D / 2);
        let mut soil = Soil::new(1.0);
        soil.silt[i] = 1.0;
        let (depth, flow) = (vec![2.0; W * D], vec![Vec2::new(0.0, 1.0); W * D]);
        assert!(soil.mud(i, 2.0) > 0.5);
        assert!(soil.mud(i, 40.0) < soil.mud(i, 2.0), "a deep lake clouds less");
        for _ in 0..60 {
            drift(&mut soil, &depth, &flow);
        }
        assert!(soil.mud(i, 2.0) < 0.01, "still muddy where it started");
        assert!((10..40).any(|k| soil.mud(i + k * W, 2.0) > 0.1), "the mud didn't go downstream");
        assert_eq!(soil.washed_away, 0.0, "silt isn't soil");
        for _ in 0..6000 {
            drift(&mut soil, &depth, &vec![Vec2::ZERO; W * D]);
        }
        assert!((0..W * D).all(|i| soil.mud(i, 2.0) < 0.01), "the water never cleared");
    }

    #[test]
    fn soil_settles_where_the_water_dries_up() {
        let i = idx(W / 2, D / 2);
        let mut land = slope(0.0);
        let mut soil = Soil::new(1.0);
        soil.carried[i] = 0.5;
        erode(&mut land, &mut soil, &vec![0.0; W * D], &vec![Vec2::ZERO; W * D], &vec![0.0; W * D]);
        assert_eq!(land.height[i], 50.5);
        assert_eq!(soil.carried[i], 0.0);
    }

    #[test]
    fn dug_banks_slump_but_the_levels_own_cliffs_stand() {
        let mut land = slope(0.0);
        let cliff = |x: usize| if x < 100 { 80.0 } else { 50.0 };
        for i in 0..W * D {
            land.height[i] = cliff(i % W);
        }
        land = Terrain::new(land.height);
        assert!(!slump(&mut land), "the cliff came with the level");
        // Dig a deep hole well away from it: its sides fall in until they can hold.
        let i = idx(200, 150);
        land.height[i] -= 30.0;
        let before: f64 = land.height.iter().map(|&h| h as f64).sum();
        for _ in 0..2000 {
            slump(&mut land);
        }
        for j in [i - 1, i + 1, i - W, i + W] {
            assert!(land.height[j] - land.height[i] <= TALUS + 0.01);
        }
        let after: f64 = land.height.iter().map(|&h| h as f64).sum();
        assert!((before - after).abs() < 0.1, "slumping only moves soil");
    }
}
