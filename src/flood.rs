//! Flood spike — terrain + shallow-water flooding on the heightfield surface.
//!
//! Run with:  cargo run --bin flood_demo
//!
//! Builds on the approved heightfield look and adds the core gameplay sim:
//!   * a bowl-shaped TERRAIN the water sits in,
//!   * a per-column WATER DEPTH evolved by a mass-conserving "water finds its
//!     level" flow (each column sends water to lower-surface neighbours),
//!   * a SOURCE in the middle that fills the bowl over time,
//!   * a small RIPPLE layer on top (purely visual) so the pooled surface
//!     shimmers and catches the light like real water.
//!
//! Controls:  hold LEFT MOUSE to pour water at the cursor   •   R to drain

use bevy::asset::RenderAssetUsages;
use bevy::camera::Exposure;
use bevy::core_pipeline::prepass::DepthPrepass;
use bevy::core_pipeline::tonemapping::Tonemapping;
use bevy::input::mouse::{AccumulatedMouseMotion, AccumulatedMouseScroll};
use bevy::light::atmosphere::ScatteringMedium;
use bevy::light::{light_consts::lux, Atmosphere, AtmosphereEnvironmentMapLight, CascadeShadowConfigBuilder};
use bevy::mesh::{Indices, PrimitiveTopology};
use bevy::pbr::{AtmosphereSettings, ExtendedMaterial, MaterialExtension};
use bevy::post_process::bloom::Bloom;
use bevy::prelude::*;
use bevy::render::render_resource::{AsBindGroup, ShaderType};
use bevy::asset::embedded_asset;
use bevy::shader::ShaderRef;
use bevy::ui::Pressed;
use bevy::ui_widgets::Button;
use std::collections::HashMap;

use crate::ball::{is_ball, spawn_ball, Ball, BALL_SIZE, BALL_WEIGHT};
use crate::city::{City, CityPlan};
use crate::goal::Goal;
use crate::erosion::{self, Bedding, Soil};
use crate::level::{self, LoadedLevel, ObjectConfig, SourceConfig};
use crate::terrain::{
    build_terrain_mesh, ground_material, update_terrain_mesh, SurroundMesh, Terrain, TerrainMaterial, TerrainMesh,
};
use crate::scenery::{self, cells_near, wear, ActiveScenery, SceneryKind};
use crate::surround;

// ---------------------------------------------------------------------------
// Tunables
// ---------------------------------------------------------------------------

// Grid resolution + cell size. The world span is ≈ W·CELL.
// MAP_SCALE grows the map: the grid gets MAP_SCALE× more cells along each side
// at the same CELL size, so the world is MAP_SCALE× wider and deeper (heights
// are unchanged). Levels are stored as map fractions, so they stretch to fit;
// anything a level gives in *cells* (the source radius) is multiplied by it.
// The channel-shape constants below (MEANDER_AMPL, CHANNEL_HW, BANK_K) are in
// cell units too, and are scaled with it so the built-in valley keeps its shape.
pub(crate) const MAP_SCALE: usize = 2;
pub(crate) const W: usize = 150 * MAP_SCALE;
pub(crate) const D: usize = 150 * MAP_SCALE;
pub(crate) const CELL: f32 = 4.0;
const MS: f32 = MAP_SCALE as f32;
const SLOPE_HEIGHT: f32 = 45.0; // stream bed drops this much from back (z=0) to front
const MEANDER_AMPL: f32 = 32.0 * MS; // how far (cells) the stream snakes left/right
const MEANDER_FREQ: f32 = 2.0 * std::f32::consts::PI * 2.5 / D as f32; // ~2.5 S-curves down the length
const CHANNEL_HW: f32 = 10.5 * MS; // half-width (cells) of the low stream bed
const BANK_K: f32 = 0.018 / (MS * MS); // how steeply the banks rise beyond the channel (∝ 1/CELL²)
const BANK_MAX: f32 = 55.0; // cap on bank height
const RIM_WIDTH: f32 = 4.0; // cells of raised containing wall along the left/right/back edges
const RIM_HEIGHT: f32 = 60.0; // how tall that wall rises (world units) so water can't spill off the map

const SOURCE_RATE: f32 = 110.0; // water depth/sec added at the source (spread over a patch)
const SOURCE_R: i32 = 5; // source patch radius in cells (wider = gentler, no spike)
const POUR_RATE: f32 = 220.0; // water depth/sec added under the mouse

// Weighted objects the flood pushes and floats. Size scales with weight, so a
// heavier block is bigger and taller (and dams the water higher).
const OBJ_FOOTPRINT_MIN: f32 = 9.0; // XZ size of the lightest block
const OBJ_FOOTPRINT_MAX: f32 = 18.0; // XZ size of the heaviest block
const OBJ_HEIGHT_MIN: f32 = 6.0; // height of the lightest block
const OBJ_HEIGHT_MAX: f32 = 28.0; // height of the heaviest block
const BUOYANCY: f32 = 400.0; // water depth × this = weight it can float (generous; contrast comes from mobility)
const DRAFT: f32 = 2.5; // how deep a floating object sits below the surface
const VERT_EASE: f32 = 0.15; // how fast an object eases toward its target height
pub(crate) const FLOW_TO_SPEED: f32 = 80.0; // converts the local current into a drift speed
const FLOW_EASE: f32 = 0.12; // how fast an object's velocity matches the current
const REF_WEIGHT: f32 = 150.0; // a "light" object; mobility = REF_WEIGHT / weight (capped at 1)

// Walls give way. Each piece of a wall feels the water piled up against it
// (`wall_head`) and wears while that beats its strength.
const WALL_STRENGTH: f32 = 0.75; // water a piece holds back, as a share of its current height
const WALL_WET: f32 = 0.5; // water shallower than this (a thin sheet running downhill) doesn't press on a wall
const WALL_SCOUR_SPEED: f32 = 5.0; // water running over a wall's top faster than this (world units/sec) scours it
const WALL_ERODE: f32 = 0.5; // share of its height a piece wears away before it breaches
const WALL_CHUNK: f32 = 0.3; // a breached piece washes off as a block this share of the wall's weight
const WALL_EXTRA_HEIGHT: f32 = 0.3; // the heaviest wall stands this much taller than its block (lightest: same)

// UI / controls.
// Pumps lift water from an intake to an outlet through a pipe.
const PUMP_RATE: f32 = 3000.0; // water a pump moves per second (depth summed over its cells; the source is ~13000)
const PUMP_R: i32 = 3; // intake/outlet patch radius in cells (a single cell would drain into a pit)
const PUMP_MIN_LEN: f32 = CELL * 4.0; // a drag shorter than this (world units) doesn't place a pump
const PUMP_HOUSING: Vec3 = Vec3::new(8.0, 6.0, 8.0); // size of the box at each end
const PIPE_RADIUS: f32 = 1.5;
const PIPE_CLEARANCE: f32 = 4.0; // how far the pipe runs above the highest ground along its route

pub(crate) const PANEL_WIDTH: f32 = 120.0; // left toolbar width (world clicks under it are ignored)
const WEIGHTS: [f32; 5] = [200.0, 500.0, 1000.0, 2000.0, 5000.0]; // selectable object weights
const SINE_FREQ: f32 = 1.2; // rad/sec for the Sine wave pattern
const RANDOM_INTERVAL: f32 = 0.6; // seconds between re-rolls for the Random wave pattern
const SURGE_SECS: f32 = 3.0; // how long the FLOOD! button's surge lasts
const SURGE_MULT: f32 = 5.0; // extra source output (× SOURCE rate) during a surge
// The source is a rain cloud whose storm builds: inflow starts at the
// level's `start` share of its rate and eases up to the full rate over the level's `ramp` seconds.
// Rain falls over a patch this many times wider than the level's source radius
// (same total water), so it spreads out instead of piling into a hill.
const RAIN_SPREAD: f32 = 2.5;
const STORM_EASE: f32 = 25.0; // seconds a storm takes to die down once it passes
const RAIN_RATE_SCALE: f32 = 0.75; // overall rain volume vs each level's yaml `rate` (all levels)
const FLOW_RATE: f32 = 0.5; // fraction of the surface gap equalised per iteration
const FLOW_ITERS: usize = 8; // flow iterations per frame (faster spreading = no spike)
pub(crate) const DT: f32 = 1.0 / 60.0;
pub(crate) const WET: f32 = 0.15; // depth below which a column is treated as dry

// Visual-only ripple layer.
const RIPPLE_SPEED: f32 = 0.25;
const RIPPLE_DAMP: f32 = 0.96;
const MAX_RIPPLE: f32 = 4.0;
const RIPPLE_FADE: f32 = 5.0; // ripples fade out in water shallower than this

// Water look (see src/shaders/water.wesl).
const WATER_ABSORPTION: f32 = 0.10; // murkiness per world unit of water the view ray crosses
const SHORE_FADE: f32 = 1.5; // water this thin (world units) fades into the terrain
const RIPPLE_STRENGTH: f32 = 0.12; // how far ripples tilt the surface normal
const RIPPLE_SIZE: f32 = 10.0; // world units per ripple-noise cell
// Shore foam: fast water churns white where it runs thin — along banks and
// around blocks. "Thin" is the water the view ray crosses (as for the shore fade).
const FOAM_WIDTH: f32 = 4.0; // water thinner than this (world units) can foam
const FOAM_SPEED: (f32, f32) = (9.0, 22.0); // current (world units/sec): no foam → full foam
const FOAM_SIZE: f32 = 3.0; // world units per foam-noise cell (size of the clumps)


// Waterfalls. Steep water is normally hidden (it's the surface stretched up the
// side of a block), but steep, fast water flowing *downhill* from wet ground is a
// fall: it's lifted off the rock and drawn as white water. Worked out per vertex
// in `update_water_mesh` and handed to water.wesl through the mesh's UV_1.
const FALL_STEEP: (f32, f32) = (0.3, 0.65); // normal.y range: below = steep, above = flat
const FALL_SPEED: (f32, f32) = (5.0, 20.0); // current (world units/sec) range: slow → fast
const FALL_DOWNHILL: (f32, f32) = (0.3, 0.7); // cos(angle) between current and downhill: across → straight down
const FALL_STANDOFF: f32 = 1.5; // how far a fall's surface is pushed off the rock face
const FALL_FULL_DEPTH: f32 = 2.0; // lip water this deep (or more) makes a solid white fall; thinner is wispy

fn span() -> f32 {
    (W - 1) as f32 * CELL
}
pub(crate) fn half() -> f32 {
    span() * 0.5
}
pub(crate) fn idx(x: usize, z: usize) -> usize {
    z * W + x
}

/// The X (cell) the stream bed runs through at depth `z` — a sine meander.
fn channel_center(z: usize) -> f32 {
    (W - 1) as f32 * 0.5 + MEANDER_AMPL * (z as f32 * MEANDER_FREQ).sin()
}

/// Convert a (cell-space) position to a world position.
pub(crate) fn cell_to_world(cx: f32, cz: f32) -> Vec2 {
    Vec2::new(cx * CELL - half(), cz * CELL - half())
}

/// Stream-bed terrain: a low winding channel (following `channel_center`) that
/// slopes downhill from the back (z=0, high) to the front (z=D-1, low), with
/// banks rising on either side. Water snakes down the channel as a current.
/// This is the BUILT-IN fallback terrain — normally the terrain comes from a
/// level's heightmap PNG (see `level.rs`); this also seeds the first level
/// template written to disk.
fn terrain_height(x: usize, z: usize) -> f32 {
    let slope = (1.0 - z as f32 / (D - 1) as f32) * SLOPE_HEIGHT;
    let dist = (x as f32 - channel_center(z)).abs();
    let over = (dist - CHANNEL_HW).max(0.0);
    let bank = (over * over * BANK_K).min(BANK_MAX);
    slope + bank + edge_rim(x, z)
}

/// Containing rim along the left/right/back edges so water visibly can't
/// escape the map. The front edge (z = D-1) stays open — it's the drain.
/// Shared by the built-in valley and the level-generator tests.
pub(crate) fn edge_rim(x: usize, z: usize) -> f32 {
    let edge = (x.min(W - 1 - x) as f32).min(z as f32);
    let rim_t = (1.0 - edge / RIM_WIDTH).clamp(0.0, 1.0);
    rim_t * rim_t * RIM_HEIGHT
}

/// The built-in valley as a level: procedural heights plus the default source
/// (top of the stream bed) and starter object trio (light / medium / heavy in
/// the channel). Used when the configured level can't be loaded, and baked out
/// as the first editable level template.
fn builtin_level() -> LoadedLevel {
    let heights = (0..W * D).map(|i| terrain_height(i % W, i / W)).collect();
    let fx = |cx: f32| cx / (W - 1) as f32;
    let fz = |cz: usize| cz as f32 / (D - 1) as f32;
    LoadedLevel {
        name: "Valley".into(),
        heights,
        source: SourceConfig { x: fx(channel_center(4)), z: fz(4), radius: SOURCE_R, rate: SOURCE_RATE, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
        objects: vec![
            ObjectConfig { x: fx(channel_center(D / 2)), z: fz(D / 2), weight: 4000.0 },
            ObjectConfig { x: fx(channel_center(D / 3)), z: fz(D / 3), weight: 150.0 },
            ObjectConfig { x: fx(channel_center(2 * D / 3)), z: fz(2 * D / 3), weight: 800.0 },
        ],
        scenery: vec![SceneryKind::Trees, SceneryKind::City],
        erosion: level::DEFAULT_EROSION,
        water: None, city: None, goal: None,
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// Path of the level yaml to load (from `config.yaml`), set by `FloodPlugin`.
#[derive(Resource)]
struct LevelPath(String);

/// All levels found next to the configured one, for the in-game selector.
#[derive(Resource)]
struct LevelLibrary {
    entries: Vec<LevelEntry>,
    /// Display name of the level currently playing (shown on the dropdown).
    current_name: String,
}

struct LevelEntry {
    name: String,
    path: String,
}

/// Index into `LevelLibrary.entries` to switch to next frame (set by the
/// dropdown, consumed by `switch_level`).
#[derive(Resource, Default)]
struct PendingLevel(Option<usize>);

/// Scan a directory for level yamls, labelled by their `name:` field (file
/// stem if the yaml doesn't parse). Sorted by name for a stable dropdown.
fn scan_levels(dir: &std::path::Path) -> Vec<LevelEntry> {
    let mut entries = Vec::new();
    let Ok(read_dir) = std::fs::read_dir(dir) else { return entries };
    for entry in read_dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let name = std::fs::read_to_string(&path)
            .ok()
            .and_then(|y| serde_yaml::from_str::<level::LevelConfig>(&y).ok())
            .map(|c| c.name)
            .unwrap_or_else(|| {
                path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
            });
        entries.push(LevelEntry { name, path: path.to_string_lossy().into_owned() });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Where (and how fast) water enters the map, resolved from the level to grid
/// cells. `run_source` feeds this patch every frame.
#[derive(Resource, Default)]
pub(crate) struct Source {
    pub(crate) x: usize,
    pub(crate) z: usize,
    pub(crate) radius: i32,
    rate: f32,
    /// Depth/sec added to every cell of the map (0 = rain only under the cloud).
    pub(crate) map_rain: f32,
    /// Share of the full rate the storm starts at.
    pub(crate) start: f32,
    /// Seconds the storm takes to build to its full rate.
    pub(crate) ramp: f32,
    /// Seconds after which it passes (0 = never).
    pub(crate) lasts: f32,
}

impl Source {
    /// Resolve a level's source from map fractions to grid cells.
    pub(crate) fn from_config(c: &SourceConfig) -> Self {
        Source {
            x: (c.x * (W - 1) as f32).round().clamp(0.0, (W - 1) as f32) as usize,
            z: (c.z * (D - 1) as f32).round().clamp(0.0, (D - 1) as f32) as usize,
            radius: c.radius * MAP_SCALE as i32,
            rate: c.rate,
            map_rain: c.map_rain,
            start: c.start,
            ramp: c.ramp,
            lasts: c.lasts,
        }
    }
}

#[derive(Resource)]
pub(crate) struct Water {
    pub(crate) depth: Vec<f32>,
    ripple: Vec<f32>,
    rvel: Vec<f32>,
    /// Net water movement at each cell this frame (the local current), used to
    /// carry floating objects.
    pub(crate) flow: Vec<Vec2>,
    pub(crate) start: Vec<f32>, // depth when the level starts; R goes back to it
}

impl Water {
    /// Back to how the level starts: dry, or its river running.
    fn reset(&mut self) {
        self.depth.clone_from(&self.start);
        self.ripple.fill(0.0);
        self.rvel.fill(0.0);
        self.flow.fill(Vec2::ZERO);
    }

    /// Water `depth` deep everywhere, moving by `flow`.
    #[cfg(test)]
    pub(crate) fn uniform(depth: f32, flow: Vec2) -> Self {
        let zero = vec![0.0; W * D];
        Water { start: vec![depth; W * D], depth: vec![depth; W * D], ripple: zero.clone(), rvel: zero, flow: vec![flow; W * D] }
    }

    /// The current at cell `i` in world units/sec (x, z) — what carries a
    /// floating object along.
    pub(crate) fn current(&self, i: usize) -> Vec2 {
        self.flow[i] * FLOW_TO_SPEED
    }
}

#[derive(Resource)]
struct WaterMesh(Handle<Mesh>);

/// The water's material: Bevy's StandardMaterial (lighting, reflections) plus
/// our own fragment shader that adds ripples, depth colour and a soft shore.
type WaterMaterial = ExtendedMaterial<StandardMaterial, WaterExt>;

/// Extra data the water shader reads on top of StandardMaterial. Binding 100+
/// keeps clear of the slots StandardMaterial itself uses.
#[derive(Asset, AsBindGroup, TypePath, Debug, Clone)]
struct WaterExt {
    #[uniform(100)]
    settings: WaterSettings,
}

/// GPU-side layout must match `struct WaterSettings` in water.wesl.
#[derive(ShaderType, Debug, Clone)]
struct WaterSettings {
    shallow_color: Vec4,
    deep_color: Vec4,
    /// x = absorption, y = shore fade, z = ripple strength, w = ripple size
    params: Vec4,
    /// x = foam width, y/z = foam speed range, w = foam clump size
    foam: Vec4,
    /// Colour + opacity of thick muddy water.
    mud_color: Vec4,
}

impl MaterialExtension for WaterExt {
    fn fragment_shader() -> ShaderRef {
        "embedded://BlueRush/shaders/water.wesl".into()
    }
}

/// A weighted object that rests on the terrain and floats / gets carried once
/// the water is deep enough to lift its weight.
#[derive(Component)]
pub(crate) struct FloatObject {
    pub(crate) pos: Vec2, // world (x, z)
    pub(crate) vel: Vec2, // horizontal (x, z) velocity
    pub(crate) weight: f32,
    pub(crate) y: f32, // current height of the object's underside
}

/// A player-drawn wall: a straight, static barrier from `a` to `b` (world x, z).
/// Its thickness and height come from the weight selected when it was drawn.
/// Unlike blocks, walls never float or move — they're levees for steering water.
/// The rendered cubes are child `WallPiece`s, so despawning the wall removes them too.
#[derive(Component)]
struct Wall {
    a: Vec2,
    b: Vec2,
    weight: f32,
}

/// One short run of a wall, from `a` to `b`. Pieces dam and collide on their
/// own, so when the water wears one through it leaves a breach in the wall.
#[derive(Component)]
struct WallPiece {
    a: Vec2,
    b: Vec2,
    weight: f32,
    health: f32,       // 1 = sound, 0 = breached
    cells: Vec<usize>, // where it feels the water: its footprint and a ring around it
    bedding: Bedding,  // the soil there that holds it up
}

impl WallPiece {
    /// How high it dams above the ground right now: it wears down as it's damaged.
    fn dam(&self) -> f32 {
        wall_height(self.weight) * (1.0 - WALL_ERODE * (1.0 - self.health))
    }

    /// The ground at its middle: water against the piece is measured from here.
    fn ground(&self, terrain: &[f32]) -> f32 {
        ground_under(terrain, (self.a + self.b) * 0.5)
    }

    /// World y of the cube's bottom and top on the ground as it is now. It spans
    /// the lowest to highest ground under the piece, so neighbouring pieces
    /// overlap vertically with no gaps.
    fn extent(&self, terrain: &[f32]) -> (f32, f32) {
        let (g0, g1, gm) = (ground_under(terrain, self.a), ground_under(terrain, self.b), self.ground(terrain));
        (g0.min(g1).min(gm) - 1.0, g0.max(g1).max(gm) + self.dam())
    }

    /// `tf` with the cube stood on the ground as it is now.
    fn stand(&self, terrain: &[f32], mut tf: Transform) -> Transform {
        let (base, top) = self.extent(terrain);
        tf.translation.y = (base + top) * 0.5;
        tf.scale.y = top - base;
        tf
    }
}

/// A pump: each frame it draws up to `PUMP_RATE` of water from the `intake`
/// cells and lets it out over the `outlet` cells, at the far end of a pipe
/// from `a` (intake, world x, z) to `b` (outlet). Its housings and pipe are
/// child meshes, so despawning the pump removes them too.
#[derive(Component)]
struct Pump {
    a: Vec2,
    b: Vec2,
    intake: Vec<usize>,
    outlet: Vec<usize>,
}

/// A piece of a pump that stands on the ground at `at` (world x, z).
#[derive(Component)]
struct PumpFoot {
    at: Vec2,
    pipe_y: Option<f32>, // the upright pipe runs up to here; `None` for the housing
}

impl PumpFoot {
    /// Where it goes on the ground as it is now.
    fn stand(&self, terrain: &[f32]) -> Transform {
        let g = ground_under(terrain, self.at);
        let at = |y: f32| Vec3::new(self.at.x, y, self.at.y);
        match self.pipe_y {
            Some(top) => pipe_run(at(g), at(top)),
            None => Transform::from_translation(at(g + PUMP_HOUSING.y * 0.5 - 1.0)).with_scale(PUMP_HOUSING),
        }
    }
}

/// An in-progress left-button drag with the block or pump tool. `start` is where the
/// button went down; `last` tracks the latest cursor hit so a release over the
/// UI panel / off the map still knows where the drag ended.
#[derive(Resource, Default)]
struct WallDrag {
    start: Option<Vec2>,
    last: Vec2,
}

/// Shared cube mesh for spawning objects at runtime (right-click).
#[derive(Resource)]
struct ObjectAssets {
    cube: Handle<Mesh>,
    pipe: Handle<Mesh>, // unit cylinder (radius 1, height 1, along +Y), scaled per pipe run
}

/// Something that dams the flow besides blocks and walls (standing scenery):
/// each cell in `cells` is walled up to world height `top`. Remove it (or
/// lower `top`) and the water flows through again.
#[derive(Component)]
pub(crate) struct Blocker {
    pub(crate) cells: Vec<usize>,
    pub(crate) top: f32,
}

/// Per-cell extra floor height contributed by grounded objects. Raises the
/// effective terrain in the flow so water dams behind and diverts around them.
#[derive(Resource)]
pub(crate) struct Obstacle(pub(crate) Vec<f32>);

/// The active tool: drop an object of the chosen weight, or pour water.
#[derive(Resource, Clone, Copy, PartialEq)]
enum SelectedTool {
    Object(f32),
    Pour,
    Dirt,
    Erase,
    Pump,
}

impl Wave {
    /// Is the storm running as the level means it to?
    pub(crate) fn is_steady(&self) -> bool {
        self.pattern == WavePattern::Flood
    }

    #[cfg(test)]
    pub(crate) fn stop(&mut self) {
        self.pattern = WavePattern::Off;
    }

    #[cfg(test)]
    pub(crate) fn restart(&mut self) {
        self.pattern = WavePattern::Flood;
    }
}

/// How the water source feeds the stream.
#[derive(Clone, Copy, PartialEq)]
enum WavePattern {
    Flood,  // steady
    Sine,   // smoothly pulsing
    Random, // gusty
    Off,    // source shut off (a FLOOD! surge still works)
}

impl WavePattern {
    /// The next pattern in the W-key cycle.
    fn next(self) -> Self {
        match self {
            WavePattern::Flood => WavePattern::Sine,
            WavePattern::Sine => WavePattern::Random,
            WavePattern::Random => WavePattern::Off,
            WavePattern::Off => WavePattern::Flood,
        }
    }
}

#[derive(Resource)]
pub(crate) struct Wave {
    pattern: WavePattern,
    rng_level: f32,  // current Random multiplier
    since_roll: f32, // seconds since the last Random re-roll
}

/// A one-shot flood surge: while `remaining` > 0 the source pours out
/// `SURGE_MULT` × extra on top of the wave pattern. Set by the FLOOD! button / F key.
#[derive(Resource, Default)]
struct Surge {
    remaining: f32, // seconds left in the current surge
}

/// Orbit camera state: a spherical position around a focus point on the ground.
#[derive(Resource)]
struct OrbitCamera {
    focus: Vec3,
    yaw: f32,
    pitch: f32,
    distance: f32,
}

#[derive(Component)]
struct WeightButton(f32);
#[derive(Component)]
struct PourButton;
#[derive(Component)]
struct DirtButton;
#[derive(Component)]
struct EraseButton;
#[derive(Component)]
struct PumpButton;
#[derive(Component)]
struct WaveButton(WavePattern);
#[derive(Component)]
struct FloodButton;
/// The collapsed dropdown button showing the current level's name.
#[derive(Component)]
struct LevelDropdownButton;
#[derive(Component)]
struct LevelDropdownLabel;
/// The (initially hidden) container holding one button per level.
#[derive(Component)]
struct LevelOptions;
/// A level choice; the index points into `LevelLibrary.entries`.
#[derive(Component)]
struct LevelOptionButton(usize);

/// Whether the simulation is paused. Input, camera, and rendering keep running;
/// only the water + object simulation freezes.
#[derive(Resource, Default)]
pub(crate) struct Paused(pub(crate) bool);

/// How long the storm has been building (sim seconds — stops while paused).
/// Reset on a level switch and by the drain key.
#[derive(Resource, Default)]
pub(crate) struct Storm {
    pub(crate) elapsed: f32,
}

/// How hard it's raining right now, as a multiple of the level's base rate
/// (wave pattern × storm build-up, plus any FLOOD! surge). Written by
/// `run_source`; the rain cloud in rain.rs reads it to draw the rain.
#[derive(Resource, Default)]
pub(crate) struct Rainfall(pub(crate) f32);

#[derive(Component)]
struct PauseButton;
#[derive(Component)]
struct PauseLabel;

/// Object colour by weight: light = pale wood, heavy = dark stone.
fn weight_color(weight: f32) -> Color {
    let t = (weight / 4000.0).clamp(0.0, 1.0).sqrt();
    let c = 0.82 - t * 0.58;
    Color::srgb(c, c * 0.9, c * 0.75)
}

/// GLSL-style smoothstep: 0 below `e0`, 1 above `e1`, smooth in between.
pub(crate) fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How much a patch of water surface is a waterfall, 0..1, from its surface
/// `normal` and its current `flow` (world units/sec). It has to be steep, fast,
/// *and* flowing downhill — the normal's horizontal part points the way the
/// surface drops. Flat water, still water, and fast water piling up a block's
/// upstream face (flowing uphill into it) all score 0.
fn fall_factor(normal: Vec3, flow: Vec2) -> f32 {
    let steep = 1.0 - smoothstep(FALL_STEEP.0, FALL_STEEP.1, normal.y);
    let speed = flow.length();
    let fast = smoothstep(FALL_SPEED.0, FALL_SPEED.1, speed);
    let downhill = Vec2::new(normal.x, normal.z).normalize_or_zero();
    let along = smoothstep(FALL_DOWNHILL.0, FALL_DOWNHILL.1, (flow / speed.max(1e-3)).dot(downhill));
    steep * fast * along
}

/// The grid cell one step *uphill* from (x, z), given the surface normal there
/// (its horizontal part points downhill), along whichever axis is steeper.
fn uphill_cell(x: usize, z: usize, normal: Vec3) -> (usize, usize) {
    let step = |c: usize, downhill: f32, max: usize| {
        if downhill > 0.0 { c.saturating_sub(1) } else { (c + 1).min(max - 1) }
    };
    if normal.x.abs() > normal.z.abs() {
        (step(x, normal.x, W), z)
    } else {
        (x, step(z, normal.z, D))
    }
}

/// Normalised 0..1 size factor for a weight (200kg → 0, 5000kg → 1, sqrt-spaced
/// so the lighter weights still differ visibly).
fn weight_t(weight: f32) -> f32 {
    ((weight - 200.0) / 4800.0).clamp(0.0, 1.0).sqrt()
}

/// A block's XZ footprint (world units), scaled by weight.
fn obj_footprint(weight: f32) -> f32 {
    if is_ball(weight) {
        return BALL_SIZE;
    }
    OBJ_FOOTPRINT_MIN + weight_t(weight) * (OBJ_FOOTPRINT_MAX - OBJ_FOOTPRINT_MIN)
}

/// A block's height (world units), scaled by weight.
fn obj_height(weight: f32) -> f32 {
    if is_ball(weight) {
        return BALL_SIZE;
    }
    OBJ_HEIGHT_MIN + weight_t(weight) * (OBJ_HEIGHT_MAX - OBJ_HEIGHT_MIN)
}

/// A wall's height (world units): heavier walls stand taller than a block of
/// the same weight, so they hold back more water.
fn wall_height(weight: f32) -> f32 {
    obj_height(weight) * (1.0 + WALL_EXTRA_HEIGHT * weight_t(weight))
}

/// Can water this deep hold up an object this heavy? Too-shallow water (≤ WET)
/// never floats anything. Grounded objects rest on the terrain and dam the flow.
fn is_floating(depth: f32, weight: f32) -> bool {
    depth > WET && weight <= depth * BUOYANCY
}

/// How readily a floating object follows the current: 1.0 for anything at or
/// below REF_WEIGHT, falling off as 1/weight for heavier objects.
fn mobility(weight: f32) -> f32 {
    (REF_WEIGHT / weight).min(1.0)
}

/// Mass-weighted push-apart for two overlapping objects at `pa` / `pb`.
/// Returns the corrections to add to each position; the lighter object moves
/// more, and together they remove exactly the overlap. Zero if not overlapping.
fn separate_pair(pa: Vec2, wa: f32, pb: Vec2, wb: f32) -> (Vec2, Vec2) {
    let d = pa - pb;
    let dist = d.length();
    let min_dist = (obj_footprint(wa) + obj_footprint(wb)) * 0.5;
    if dist >= min_dist || dist <= 1e-4 {
        return (Vec2::ZERO, Vec2::ZERO);
    }
    let overlap = min_dist - dist;
    let dir = d / dist;
    let total = wa + wb;
    (dir * (overlap * wb / total), -dir * (overlap * wa / total))
}

/// Clamp a world position to a grid cell.
pub(crate) fn cell_of(pos: Vec2) -> (usize, usize) {
    let off = half();
    let gx = (((pos.x + off) / CELL).round() as i32).clamp(0, W as i32 - 1) as usize;
    let gz = (((pos.y + off) / CELL).round() as i32).clamp(0, D as i32 - 1) as usize;
    (gx, gz)
}

/// Ground height of the cell under world (x, z).
fn ground_under(terrain: &[f32], p: Vec2) -> f32 {
    let (gx, gz) = cell_of(p);
    terrain[idx(gx, gz)]
}

/// Height of the visible surface (terrain, plus any water on it) at world (x, z),
/// or `None` if the point is off the grid.
fn surface_height(terrain: &[f32], water: &Water, pos: Vec2) -> Option<f32> {
    let off = half();
    if pos.x.abs() > off || pos.y.abs() > off {
        return None;
    }
    let (gx, gz) = cell_of(pos);
    let i = idx(gx, gz);
    Some(terrain[i] + water.depth[i])
}

/// Cast the mouse ray onto the visible terrain/water surface. Marches along the
/// ray from the top of the heightfield in sub-cell steps until it dips below the
/// surface, then bisects to refine — so the hit is where the cursor *looks*.
fn cursor_hit(
    window: &Window,
    camera: &Camera,
    cam_t: &GlobalTransform,
    terrain: &[f32],
    water: &Water,
) -> Option<Vec3> {
    let cursor = window.cursor_position()?;
    if cursor.x < PANEL_WIDTH {
        return None; // over the UI panel, not the world
    }
    let ray = camera.viewport_to_world(cam_t, cursor).ok()?;
    let dir = *ray.direction;
    if dir.y >= -1e-5 {
        return None; // looking up / level: never meets the ground
    }
    // Start where the ray drops to the highest point of the surface, end where
    // it falls below the lowest — the hit must lie between.
    let (lo, hi) = terrain
        .iter()
        .zip(&water.depth)
        .map(|(t, d)| t + d)
        .fold((f32::MAX, f32::MIN), |(lo, hi), h| (lo.min(h), hi.max(h)));
    let t_start = ((hi - ray.origin.y) / dir.y).max(0.0);
    let t_end = (lo - ray.origin.y) / dir.y;
    let step = CELL * 0.5;

    let above = |t: f32| {
        let p = ray.origin + dir * t;
        surface_height(terrain, water, Vec2::new(p.x, p.z)).map(|h| p.y > h)
    };
    let mut prev = t_start;
    let mut t = t_start;
    while t <= t_end + step {
        if above(t) == Some(false) {
            // Crossed the surface between `prev` and `t`: bisect to pin it down.
            let (mut a, mut b) = (prev, t);
            for _ in 0..8 {
                let m = (a + b) * 0.5;
                if above(m) == Some(false) { b = m } else { a = m }
            }
            return Some(ray.origin + dir * b);
        }
        prev = t;
        t += step;
    }
    None
}

/// Where `tool` acts: the point the cursor looks at. For dirt that's the point
/// on the ground *without* what has been heaped on it — otherwise the heap
/// growing under the cursor would keep pulling the aim toward the camera.
fn tool_hit(
    tool: SelectedTool,
    window: &Window,
    camera: &Camera,
    cam_t: &GlobalTransform,
    terrain: &Terrain,
    water: &Water,
) -> Option<Vec3> {
    if tool != SelectedTool::Dirt {
        return cursor_hit(window, camera, cam_t, &terrain.height, water);
    }
    let bare: Vec<f32> = terrain.height.iter().zip(&terrain.original).map(|(h, o)| h.min(*o)).collect();
    cursor_hit(window, camera, cam_t, &bare, water)
}

fn spawn_object(
    commands: &mut Commands,
    cube: Handle<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    terrain: &[f32],
    pos: Vec2,
    weight: f32,
) {
    let (gx, gz) = cell_of(pos);
    let y = terrain[idx(gx, gz)];
    let h = obj_height(weight);
    let fp = obj_footprint(weight);
    commands.spawn((
        FloatObject { pos, vel: Vec2::ZERO, weight, y },
        Mesh3d(cube),
        MeshMaterial3d(materials.add(weight_color(weight))),
        Transform {
            translation: Vec3::new(pos.x, y + h * 0.5, pos.y),
            scale: Vec3::new(fp, h, fp),
            ..default()
        },
    ));
}

/// Distance from point `p` to the segment `a`–`b`, plus the closest point on it.
fn closest_on_segment(p: Vec2, a: Vec2, b: Vec2) -> (f32, Vec2) {
    let ab = b - a;
    let len2 = ab.length_squared();
    let t = if len2 < 1e-6 { 0.0 } else { ((p - a).dot(ab) / len2).clamp(0.0, 1.0) };
    let q = a + ab * t;
    (p.distance(q), q)
}

/// A drag shorter than this (world units) counts as a click → drop one block.
fn wall_min_len(weight: f32) -> f32 {
    if is_ball(weight) {
        return f32::INFINITY; // no walls of beach balls
    }
    obj_footprint(weight)
}

/// Spawn a wall from `a` to `b`. It's rendered as a run of short cubes, each
/// sitting on the terrain under it, so the wall hugs slopes instead of floating
/// over dips or burying itself in rises.
fn spawn_wall(
    commands: &mut Commands,
    cube: Handle<Mesh>,
    materials: &mut Assets<StandardMaterial>,
    terrain: &[f32],
    a: Vec2,
    b: Vec2,
    weight: f32,
) {
    let len = a.distance(b);
    let dir = (b - a) / len.max(1e-6);
    let thick = obj_footprint(weight);
    let rot = Quat::from_rotation_y(-dir.y.atan2(dir.x)); // local +X → along the wall
    let n = (len / (CELL * 2.0)).ceil().max(1.0) as usize;
    let seg = len / n as f32;
    let material = materials.add(weight_color(weight));

    commands
        .spawn((Wall { a, b, weight }, Transform::default(), Visibility::default()))
        .with_children(|parent| {
            for k in 0..n {
                let s0 = a + dir * (seg * k as f32);
                let s1 = s0 + dir * seg;
                let mid = (s0 + s1) * 0.5;
                let reach = seg.max(thick) * 0.5 + CELL * 1.5;
                let cells = cells_near(mid, reach);
                let bedding = Bedding::new(&cells, terrain);
                let piece = WallPiece { a: s0, b: s1, weight, health: 1.0, cells, bedding };
                // A hair longer than the piece so neighbours overlap (no seams).
                let tf = Transform {
                    translation: Vec3::new(mid.x, 0.0, mid.y),
                    rotation: rot,
                    scale: Vec3::new(seg + 0.5, 1.0, thick),
                };
                let tf = piece.stand(terrain, tf);
                parent.spawn((piece, Mesh3d(cube.clone()), MeshMaterial3d(material.clone()), tf));
            }
        });
}

/// The cells of the square patch of radius `r` around (cx, cz) that lie on the grid.
fn patch_cells(cx: usize, cz: usize, r: i32) -> Vec<usize> {
    let mut cells = Vec::new();
    for dz in -r..=r {
        for dx in -r..=r {
            let (x, z) = (cx as i32 + dx, cz as i32 + dz);
            if x >= 0 && z >= 0 && x < W as i32 && z < D as i32 {
                cells.push(idx(x as usize, z as usize));
            }
        }
    }
    cells
}

/// A transform that stretches the unit `pipe` cylinder from `p0` to `p1`.
fn pipe_run(p0: Vec3, p1: Vec3) -> Transform {
    let len = p0.distance(p1);
    let dir = (p1 - p0) / len.max(1e-6);
    Transform {
        translation: (p0 + p1) * 0.5,
        rotation: Quat::from_rotation_arc(Vec3::Y, dir),
        scale: Vec3::new(PIPE_RADIUS, len, PIPE_RADIUS),
    }
}

/// Spawn a pump with its intake at `a` and outlet at `b`: a housing on the
/// ground at each end, joined by a pipe that rises up out of the intake,
/// runs across above the highest ground between them, and drops into the outlet.
fn spawn_pump(
    commands: &mut Commands,
    assets: &ObjectAssets,
    materials: &mut Assets<StandardMaterial>,
    terrain: &[f32],
    a: Vec2,
    b: Vec2,
) {
    let ground = |p: Vec2| ground_under(terrain, p);
    let steps = (a.distance(b) / CELL).ceil().max(1.0) as usize;
    let peak = (0..=steps)
        .map(|k| ground(a.lerp(b, k as f32 / steps as f32)))
        .fold(f32::MIN, f32::max)
        + PIPE_CLEARANCE;
    let (ca, cb) = (cell_of(a), cell_of(b));
    let housing = materials.add(StandardMaterial {
        base_color: Color::srgb(0.30, 0.32, 0.36),
        metallic: 0.6,
        perceptual_roughness: 0.45,
        ..default()
    });
    let pipe = materials.add(StandardMaterial {
        base_color: Color::srgb(0.55, 0.57, 0.60),
        metallic: 0.8,
        perceptual_roughness: 0.35,
        ..default()
    });
    let at = |p: Vec2, y: f32| Vec3::new(p.x, y, p.y);

    commands
        .spawn((
            Pump { a, b, intake: patch_cells(ca.0, ca.1, PUMP_R), outlet: patch_cells(cb.0, cb.1, PUMP_R) },
            Transform::default(),
            Visibility::default(),
        ))
        .with_children(|parent| {
            for p in [a, b] {
                let foot = PumpFoot { at: p, pipe_y: None };
                let tf = foot.stand(terrain);
                parent.spawn((foot, Mesh3d(assets.cube.clone()), MeshMaterial3d(housing.clone()), tf));
                let riser = PumpFoot { at: p, pipe_y: Some(peak + PIPE_RADIUS) };
                let tf = riser.stand(terrain);
                parent.spawn((riser, Mesh3d(assets.pipe.clone()), MeshMaterial3d(pipe.clone()), tf));
            }
            parent.spawn((Mesh3d(assets.pipe.clone()), MeshMaterial3d(pipe), pipe_run(at(a, peak), at(b, peak))));
        });
}

/// Move up to `want` water from the `intake` cells to the `outlet` cells.
/// Each intake cell gives up the same share of what it holds (so none goes
/// negative), and the outlet cells split it evenly. Returns how much moved.
fn pump_step(depth: &mut [f32], intake: &[usize], outlet: &[usize], want: f32) -> f32 {
    let held: f32 = intake.iter().map(|&i| depth[i].max(0.0)).sum();
    if held <= 0.0 || outlet.is_empty() {
        return 0.0;
    }
    let share = (want / held).min(1.0);
    let moved = held * share;
    for &i in intake {
        depth[i] -= depth[i].max(0.0) * share;
    }
    let each = moved / outlet.len() as f32;
    for &i in outlet {
        depth[i] += each;
    }
    moved
}

/// Run every pump for one frame; the outflow kicks ripples so the outlet looks alive.
fn run_pumps(paused: Res<Paused>, pumps: Query<&Pump>, mut water: ResMut<Water>) {
    if paused.0 {
        return;
    }
    for pump in &pumps {
        if pump_step(&mut water.depth, &pump.intake, &pump.outlet, PUMP_RATE * DT) > 0.0 {
            for &i in &pump.outlet {
                water.rvel[i] -= 0.6;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Plugin
// ---------------------------------------------------------------------------

/// The heightfield flood game: a meandering stream bed that floods, carries
/// weighted objects on its current, and lets grounded objects dam the flow.
/// Add this to the app; the window/config live in `main.rs`.
pub struct FloodPlugin {
    /// Path of the level yaml to load (from `config.yaml`).
    pub level: String,
}

impl Plugin for FloodPlugin {
    fn build(&self, app: &mut App) {
        // Bake the shaders into the binary (served as `embedded://BlueRush/shaders/..`)
        // so a release build runs without an `assets/` folder beside it.
        embedded_asset!(app, "shaders/water.wesl");
        embedded_asset!(app, "shaders/terrain.wesl");

        app.insert_resource(LevelPath(self.level.clone()))
            .insert_resource(ClearColor(Color::srgb(0.45, 0.62, 0.78)))
            .add_plugins(MaterialPlugin::<WaterMaterial>::default())
            .add_plugins(MaterialPlugin::<TerrainMaterial>::default())
            .insert_resource(SelectedTool::Object(500.0))
            .insert_resource(Wave { pattern: WavePattern::Flood, rng_level: 1.0, since_roll: 0.0 })
            .insert_resource(Paused(false))
            .insert_resource(Surge::default())
            .init_resource::<Storm>()
            .init_resource::<Rainfall>()
            .insert_resource(PendingLevel::default())
            .insert_resource(WallDrag::default())
            // setup builds the LevelLibrary that setup_ui's dropdown lists.
            .add_systems(Startup, (setup, setup_ui).chain())
            // UI / camera / input handling (order-independent).
            .add_systems(
                Update,
                (
                    handle_weight_buttons,
                    handle_pour_button,
                    handle_dirt_button,
                    handle_erase_button,
                    handle_pump_button,
                    handle_wave_buttons,
                    handle_flood_button,
                    update_flood_button,
                    handle_level_dropdown,
                    handle_level_option,
                    update_tool_highlight,
                    update_wave_highlight,
                    toggle_pause,
                    handle_pause_button,
                    update_pause_button,
                    camera_controls,
                    draw_placement_cursor,
                ),
            )
            // Input + simulation, in a fixed order each frame.
            .add_systems(
                Update,
                (
                    switch_level,
                    drain_on_key,
                    run_source,
                    handle_click,
                    run_pumps,
                    build_obstacles,
                    wear_walls,
                    settle_built,
                    step_flow,
                    erosion::step_erosion,
                    step_ripples,
                    object_physics,
                    object_collision,
                    sync_objects,
                    update_water_mesh,
                    update_terrain_mesh,
                )
                    .chain(),
            );
    }
}

/// The game's rules without a window: the level at `path`, its scenery, cars and
/// goal, one frame per `app.update()`. For playing a level in tests.
#[cfg(test)]
pub(crate) fn headless(path: &str) -> App {
    let l = level::load(path, W, D).unwrap();
    let plan = l.city.as_ref().map(|c| CityPlan::new(c, (l.source.x, l.source.z), &l.heights));
    let mut water = Water::uniform(0.0, Vec2::ZERO);
    water.start = l.water.unwrap_or_else(|| vec![0.0; W * D]);
    water.reset();
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, AssetPlugin::default()))
        .init_asset::<Mesh>()
        .init_asset::<StandardMaterial>()
        .init_resource::<ButtonInput<KeyCode>>()
        .insert_resource(Wave { pattern: WavePattern::Flood, rng_level: 1.0, since_roll: 0.0 })
        .insert_resource(Paused(false))
        .insert_resource(Surge::default())
        .init_resource::<Storm>()
        .init_resource::<Rainfall>()
        .insert_resource(ObjectAssets { cube: default(), pipe: default() })
        .insert_resource(Obstacle(vec![0.0; W * D]))
        .insert_resource(Terrain::new(l.heights))
        .insert_resource(Soil::new(l.erosion))
        .insert_resource(water)
        .insert_resource(City(plan))
        .insert_resource(Goal::new(l.goal))
        .insert_resource(Source::from_config(&l.source))
        .add_plugins((crate::scenery::SceneryPlugin, crate::cars::CarsPlugin, crate::goal::GoalPlugin))
        .insert_resource(ActiveScenery(l.scenery))
        .add_systems(
            Update,
            (drain_on_key, run_source, run_pumps, build_obstacles, wear_walls, step_flow, erosion::step_erosion, object_physics, object_collision)
                .chain(),
        );
    app
}

/// Build a wall as the player would.
#[cfg(test)]
pub(crate) fn build_wall(world: &mut World, a: Vec2, b: Vec2, weight: f32) {
    let ground = world.resource::<Terrain>().height.clone();
    world.resource_scope(|world, mut materials: Mut<Assets<StandardMaterial>>| {
        spawn_wall(&mut world.commands(), default(), &mut materials, &ground, a, b, weight);
    });
    world.flush();
}

fn setup(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut water_materials: ResMut<Assets<WaterMaterial>>,
    mut terrain_materials: ResMut<Assets<TerrainMaterial>>,
    mut scattering_mediums: ResMut<Assets<ScatteringMedium>>,
    level_path: Res<LevelPath>,
) {
    // Physically based sky + haze: the atmosphere is its own "planet" entity
    // (auto-placed one Earth radius below the origin); cameras with
    // `AtmosphereSettings` render the nearest one. World units are metres.
    commands.spawn(Atmosphere::earth(scattering_mediums.add(ScatteringMedium::default())));

    commands.spawn((
        Camera3d::default(),
        // See out to the surround's distant mountains (the default 1000 would
        // clip them; Bevy's depth is infinite-reverse-Z, so `far` only culls).
        Projection::Perspective(PerspectiveProjection { far: 20_000.0, ..default() }),
        Transform::from_xyz(0.0, 360.0, 470.0).looking_at(Vec3::ZERO, Vec3::Y),
        AtmosphereSettings::default(),
        // Light the scene (and the water's reflections) from that sky.
        AtmosphereEnvironmentMapLight::default(),
        // Real sunlight is ~100k lux, so expose like a camera on a sunny day.
        Exposure { ev100: 14.2 },
        Tonemapping::AcesFitted,
        Bloom::NATURAL,
        // Depth of the terrain/objects, so the water shader can tell how deep
        // the water is at each pixel.
        DepthPrepass,
    ));
    commands.insert_resource(OrbitCamera { focus: Vec3::ZERO, yaw: 0.0, pitch: 0.65, distance: 592.0 * MS });
    commands.spawn((
        DirectionalLight { illuminance: lux::RAW_SUNLIGHT, shadow_maps_enabled: true, ..default() },
        Transform::from_rotation(Quat::from_euler(EulerRot::XYZ, -0.9, 0.5, 0.0)),
        // Spread the shadow map over the whole map (~600 units × MAP_SCALE).
        CascadeShadowConfigBuilder {
            first_cascade_far_bound: 300.0 * MS,
            maximum_distance: 1500.0 * MS,
            ..default()
        }
        .build(),
    ));

    // Terrain comes from the configured level (heightmap PNG + yaml). If the
    // level file doesn't exist yet, bake the built-in valley out as an editable
    // template — edit the PNG in any image editor to reshape the terrain.
    let loaded = match level::load(&level_path.0, W, D) {
        Ok(l) => {
            println!("Loaded level '{}' from {}", l.name, level_path.0);
            l
        }
        Err(e) => {
            let l = builtin_level();
            if std::path::Path::new(&level_path.0).exists() {
                eprintln!("Failed to load level {}: {e} — using built-in valley", level_path.0);
            } else {
                match level::write_template(&level_path.0, &l, W, D) {
                    Ok(()) => println!(
                        "Wrote level template to {} — edit the PNG next to it to reshape the terrain",
                        level_path.0
                    ),
                    Err(e) => eprintln!("Failed to write level template {}: {e}", level_path.0),
                }
            }
            l
        }
    };
    let city = loaded.city.as_ref().map(|c| CityPlan::new(c, (loaded.source.x, loaded.source.z), &loaded.heights));
    let start_water = loaded.water.unwrap_or_else(|| vec![0.0; W * D]);
    let mut terrain = Terrain::new(loaded.heights);
    if let Some(plan) = &city {
        terrain.paving = plan.paving();
    }
    commands.insert_resource(City(city));
    commands.insert_resource(Goal::new(loaded.goal));
    let terrain_mesh = meshes.add(build_terrain_mesh(&terrain));
    commands.insert_resource(TerrainMesh(terrain_mesh.clone()));
    let surround_mesh = meshes.add(surround::build_surround_mesh(&terrain));
    commands.insert_resource(SurroundMesh(surround_mesh.clone()));
    let terrain_material = terrain_materials.add(ground_material());
    commands.spawn((Mesh3d(terrain_mesh), MeshMaterial3d(terrain_material.clone()), Transform::IDENTITY));
    // The land past the map edge shares the ground-cover material. It's far
    // outside the shadow cascades, so it needn't cast shadows.
    commands.spawn((
        Mesh3d(surround_mesh),
        MeshMaterial3d(terrain_material),
        Transform::IDENTITY,
        bevy::light::NotShadowCaster,
    ));

    // Water surface mesh — starts empty, rebuilt each frame from the depth field.
    let water = Water {
        start: start_water.clone(),
        depth: start_water,
        ripple: vec![0.0; W * D],
        rvel: vec![0.0; W * D],
        flow: vec![Vec2::ZERO; W * D],
    };
    let mut mesh = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default());
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, vec![[0.0f32; 3]; W * D]);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0f32, 1.0, 0.0]; W * D]);
    // UV_0 doesn't hold texture coordinates here: it carries the local current
    // (world units/sec) so the shader can make ripples flow downstream.
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, vec![[0.0f32; 2]; W * D]);
    // UV_1 carries the waterfall amount (x, 0..1) and how much water is going over (y, 0..1).
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_1, vec![[0.0f32; 2]; W * D]);
    // The vertex colour's red carries how muddy the water is (0..1).
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, vec![[0.0f32, 0.0, 0.0, 1.0]; W * D]);
    mesh.insert_indices(Indices::U32(Vec::new()));
    let water_handle = meshes.add(mesh);
    commands.spawn((
        Mesh3d(water_handle.clone()),
        MeshMaterial3d(water_materials.add(WaterMaterial {
            base: StandardMaterial {
                alpha_mode: AlphaMode::Blend,
                perceptual_roughness: 0.06,
                reflectance: 0.7, // real water is ~0.35; exaggerated so ripples read from up high
                cull_mode: None,
                ..default()
            },
            extension: WaterExt {
                settings: WaterSettings {
                    shallow_color: linear_vec4(Color::srgba(0.36, 0.62, 0.56, 0.30)),
                    deep_color: linear_vec4(Color::srgba(0.07, 0.30, 0.29, 0.95)),
                    params: Vec4::new(WATER_ABSORPTION, SHORE_FADE, RIPPLE_STRENGTH, RIPPLE_SIZE),
                    foam: Vec4::new(FOAM_WIDTH, FOAM_SPEED.0, FOAM_SPEED.1, FOAM_SIZE),
                    mud_color: linear_vec4(Color::srgba(0.50, 0.39, 0.26, 0.97)),
                },
            },
        })),
        Transform::IDENTITY,
        // A transparent surface shouldn't darken the bed with a solid shadow.
        bevy::light::NotShadowCaster,
    ));

    // Object spawning assets + the level's starting objects (the built-in
    // valley places a light / medium / heavy trio in the stream bed so the
    // weight difference is visible as it floods).
    let cube = meshes.add(Cuboid::new(1.0, 1.0, 1.0)); // unit cube, scaled per object by weight
    for obj in &loaded.objects {
        let cx = obj.x * (W - 1) as f32;
        let cz = obj.z * (D - 1) as f32;
        spawn_object(&mut commands, cube.clone(), &mut materials, &terrain.height,
            cell_to_world(cx, cz), obj.weight);
    }

    // The water source, resolved from map fractions to grid cells.
    let source = Source::from_config(&loaded.source);

    // Catalogue every level sitting next to the configured one (after the
    // template write above, so a fresh template lists itself too).
    let level_dir = std::path::Path::new(&level_path.0)
        .parent()
        .unwrap_or(std::path::Path::new("levels"));
    commands.insert_resource(LevelLibrary {
        entries: scan_levels(level_dir),
        current_name: loaded.name.clone(),
    });

    commands.insert_resource(ActiveScenery(loaded.scenery.clone()));
    commands.insert_resource(Soil::new(loaded.erosion));
    commands.insert_resource(terrain);
    commands.insert_resource(water);
    commands.insert_resource(WaterMesh(water_handle));
    let pipe = meshes.add(Cylinder::new(1.0, 1.0));
    commands.insert_resource(ObjectAssets { cube, pipe });
    commands.insert_resource(Obstacle(vec![0.0; W * D]));
    commands.insert_resource(source);
}

/// Mark cells under grounded (can't-float) objects, walls and standing scenery
/// as raised floor, so the flow dams behind them and diverts around. Floating
/// objects don't obstruct.
fn build_obstacles(
    terrain: Res<Terrain>,
    water: Res<Water>,
    objs: Query<&FloatObject>,
    pieces: Query<&WallPiece>,
    blockers: Query<&Blocker>,
    mut obstacle: ResMut<Obstacle>,
) {
    for o in obstacle.0.iter_mut() {
        *o = 0.0;
    }
    // Standing scenery (buildings, ruin walls): raise each cell up to its top.
    for b in &blockers {
        for &c in &b.cells {
            obstacle.0[c] = obstacle.0[c].max(b.top - terrain.height[c]);
        }
    }
    // Walls always dam: raise every cell whose centre lies inside the wall's
    // rectangle (within half the thickness of the a–b line, between the ends).
    let off = half();
    for wall in &pieces {
        let hw = obj_footprint(wall.weight) * 0.5;
        let dam = wall.dam();
        let (lo, hi) = (wall.a.min(wall.b) - Vec2::splat(hw), wall.a.max(wall.b) + Vec2::splat(hw));
        let (x0, z0) = cell_of(lo);
        let (x1, z1) = cell_of(hi);
        let ab = wall.b - wall.a;
        let len = ab.length().max(1e-6);
        let dir = ab / len;
        for z in z0..=z1 {
            for x in x0..=x1 {
                let rel = Vec2::new(x as f32 * CELL - off, z as f32 * CELL - off) - wall.a;
                let along = rel.dot(dir);
                let across = rel.perp_dot(dir).abs();
                if along >= 0.0 && along <= len && across <= hw {
                    let c = idx(x, z);
                    obstacle.0[c] = obstacle.0[c].max(dam);
                }
            }
        }
    }
    for obj in &objs {
        let (gx, gz) = cell_of(obj.pos);
        let depth = water.depth[idx(gx, gz)];
        if is_ball(obj.weight) || is_floating(depth, obj.weight) {
            // Balls and floating objects ride the water; only grounded ones dam it.
            continue;
        }
        // Dam height tied to weight (taller blocks dam higher). Only raise cells
        // whose centre actually lies under the block footprint — no extra margin —
        // so the dammed (dry) area matches the cube and doesn't poke up through the
        // backed-up water as an oversized sandy shelf.
        let dam = obj_height(obj.weight);
        let hw = obj_footprint(obj.weight) * 0.5; // block half-width (world units)
        let r = (hw / CELL).ceil() as i32;
        let off = half();
        for dz in -r..=r {
            for dx in -r..=r {
                let x = gx as i32 + dx;
                let z = gz as i32 + dz;
                if x < 0 || z < 0 || x >= W as i32 || z >= D as i32 {
                    continue;
                }
                let cxw = x as f32 * CELL - off;
                let czw = z as f32 * CELL - off;
                if (cxw - obj.pos.x).abs() <= hw && (czw - obj.pos.y).abs() <= hw {
                    let c = idx(x as usize, z as usize);
                    obstacle.0[c] = obstacle.0[c].max(dam);
                }
            }
        }
    }
}

/// How high (world units) water stands up a wall whose ground is at `ground`,
/// beyond the water on its other side. Looks over `cells` around the wall:
/// the highest water surface there is the high side; the lowest surface (or the
/// wall's own ground, if that's higher) is the low side. `floor` includes the
/// walls themselves, so water level over the crest on both sides gives 0.
fn wall_head(cells: &[usize], floor: &[f32], depth: &[f32], ground: f32) -> f32 {
    let (mut high, mut low) = (f32::NEG_INFINITY, f32::INFINITY);
    for &c in cells {
        let surface = floor[c] + depth[c];
        if depth[c] > WALL_WET {
            high = high.max(surface);
        }
        low = low.min(surface);
    }
    (high - low.max(ground)).max(0.0) // no water at all: high is -∞ → 0
}

/// Is water pouring over the top of a wall? True if any cell in `cells` that's
/// under something (`obstacle` > 0 — the wall itself) has water deeper than
/// WALL_WET on it running faster than WALL_SCOUR_SPEED. Still water lying over
/// a wall (a calm lake) doesn't count.
fn wall_overtopped(cells: &[usize], obstacle: &[f32], depth: &[f32], speed: impl Fn(usize) -> f32) -> bool {
    cells.iter().any(|&c| obstacle[c] > 0.0 && depth[c] > WALL_WET && speed(c) > WALL_SCOUR_SPEED)
}

/// Let the water push on every wall piece. A piece holds until the water piled
/// up on one side stands WALL_STRENGTH of its height above the other side; past
/// that — or once the soil around it washes out — it wears down (and dams lower); at zero health it breaches: the
/// piece is gone and a lighter block of it is left for the current to sweep off.
fn wear_walls(
    mut commands: Commands,
    paused: Res<Paused>,
    terrain: Res<Terrain>,
    water: Res<Water>,
    obstacle: Res<Obstacle>,
    assets: Res<ObjectAssets>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    mut pieces: Query<(Entity, &mut WallPiece)>,
) {
    if paused.0 || pieces.is_empty() {
        return;
    }
    // The floor the water stands on, walls included: water level with a wall's
    // crest on both sides pushes evenly, so a wall in a calm lake holds.
    let floor: Vec<f32> = terrain.height.iter().zip(&obstacle.0).map(|(t, o)| t + o).collect();
    for (entity, mut piece) in &mut pieces {
        // Only water piled up counts: water running along a wall doesn't wear it.
        // Water pouring over the top does — it's piled higher than the crest.
        let mut load = wall_head(&piece.cells, &floor, &water.depth, piece.ground(&terrain.height));
        // Water pouring over the top scours it as hard as water piled to its full
        // height — even when the far side has flooded too and the head is small.
        if wall_overtopped(&piece.cells, &obstacle.0, &water.depth, |c| water.current(c).length()) {
            load = load.max(piece.dam());
        }
        // An eroded piece is weaker too, so once it starts going it keeps going.
        let strength = WALL_STRENGTH * piece.dam();
        // Or the soil it stands on has washed out.
        let (hollow, _) = piece.bedding.undermined(&terrain.height);
        let overload = hollow.max(load / strength);
        if overload <= 1.0 {
            continue; // holding
        }
        piece.health = wear(piece.health, overload, 1.0, DT);
        if piece.health > 0.0 {
            continue; // `settle_built` draws it lower
        }
        // Breached. `try_despawn`: a level switch this frame may already have removed it.
        commands.entity(entity).try_despawn();
        let chunk = (piece.weight * WALL_CHUNK).max(WEIGHTS[0]);
        spawn_object(&mut commands, assets.cube.clone(), &mut materials, &terrain.height, (piece.a + piece.b) * 0.5, chunk);
    }
}

/// Keep walls and pumps standing on the ground as it changes under them (and
/// draw worn walls lower). `set_if_neq` leaves a transform that hasn't moved alone.
fn settle_built(
    terrain: Res<Terrain>,
    mut pieces: Query<(&WallPiece, &mut Transform), Without<PumpFoot>>,
    mut feet: Query<(&PumpFoot, &mut Transform), Without<WallPiece>>,
) {
    for (piece, mut tf) in &mut pieces {
        let stood = piece.stand(&terrain.height, *tf);
        tf.set_if_neq(stood);
    }
    if terrain.is_changed() {
        for (foot, mut tf) in &mut feet {
            tf.set_if_neq(foot.stand(&terrain.height));
        }
    }
}

/// Separate overlapping objects (mass-weighted): the lighter one gets shoved
/// more, so a heavy block holds its ground and others pile against it.
fn object_collision(
    paused: Res<Paused>,
    walls: Query<&WallPiece>,
    mut q: Query<(Entity, &mut FloatObject)>,
) {
    if paused.0 {
        return;
    }
    let items: Vec<(Entity, Vec2, f32)> = q.iter().map(|(e, o)| (e, o.pos, o.weight)).collect();
    let n = items.len();
    let mut corr: HashMap<Entity, Vec2> = HashMap::new();

    for a in 0..n {
        for b in (a + 1)..n {
            let (ca, cb) = separate_pair(items[a].1, items[a].2, items[b].1, items[b].2);
            if ca != Vec2::ZERO {
                *corr.entry(items[a].0).or_default() += ca;
                *corr.entry(items[b].0).or_default() += cb;
            }
        }
    }

    let bound = half() - CELL;
    for (e, mut obj) in &mut q {
        if let Some(c) = corr.get(&e) {
            obj.pos += *c;
        }
        // Walls are immovable: shove the object fully clear of each one and
        // kill the velocity component driving it into the wall.
        for wall in &walls {
            let min_dist = (obj_footprint(obj.weight) + obj_footprint(wall.weight)) * 0.5;
            let (dist, q) = closest_on_segment(obj.pos, wall.a, wall.b);
            if dist < min_dist {
                let n = if dist > 1e-4 { (obj.pos - q) / dist } else { (wall.b - wall.a).perp().normalize_or(Vec2::X) };
                obj.pos = q + n * min_dist;
                let into = obj.vel.dot(n);
                if into < 0.0 {
                    obj.vel -= n * into;
                }
            }
        }
        obj.pos.x = obj.pos.x.clamp(-bound, bound);
        obj.pos.y = obj.pos.y.clamp(-bound, bound);
    }
}

/// Apply the selected tool at the cursor with the left mouse button: pour water
/// (while held), or with a block weight selected either click to drop one block
/// or click-drag-release to build a wall along the drag. Clicks over the left
/// toolbar, or while a camera modifier is held, are ignored.
fn handle_click(
    mouse: Res<ButtonInput<MouseButton>>,
    keys: Res<ButtonInput<KeyCode>>,
    windows: Query<&Window>,
    cameras: Query<(&Camera, &GlobalTransform)>,
    tool: Res<SelectedTool>,
    mut terrain: ResMut<Terrain>,
    mut water: ResMut<Water>,
    assets: Res<ObjectAssets>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    objects: Query<(Entity, &FloatObject)>,
    walls: Query<(Entity, &Wall)>,
    pumps: Query<(Entity, &Pump)>,
    mut drag: ResMut<WallDrag>,
    mut commands: Commands,
) {
    if camera_modifier_held(&keys) {
        drag.start = None; // left-drag is steering the camera
        return;
    }
    let Ok(window) = windows.single() else { return };
    let Ok((camera, cam_t)) = cameras.single() else { return };
    let hit = tool_hit(*tool, window, camera, cam_t, &terrain, &water);

    // Block and pump tools: the press only remembers where the drag began; the
    // release decides — for blocks a short drag drops one block and a long one
    // builds a wall; for pumps the drag runs the pipe from intake to outlet.
    // The release works even off the map, using the last point the cursor was over.
    if matches!(*tool, SelectedTool::Object(_) | SelectedTool::Pump) {
        if let Some(h) = hit {
            drag.last = Vec2::new(h.x, h.z);
            if mouse.just_pressed(MouseButton::Left) {
                drag.start = Some(drag.last);
            }
        }
        if mouse.just_released(MouseButton::Left) {
            if let Some(start) = drag.start.take() {
                let end = drag.last;
                match *tool {
                    SelectedTool::Object(w) if is_ball(w) => {
                        spawn_ball(&mut commands, &terrain.height, &water, end);
                    }
                    SelectedTool::Object(w) if start.distance(end) < wall_min_len(w) => {
                        spawn_object(&mut commands, assets.cube.clone(), &mut materials, &terrain.height, start, w);
                    }
                    SelectedTool::Object(w) => {
                        spawn_wall(&mut commands, assets.cube.clone(), &mut materials, &terrain.height, start, end, w);
                    }
                    SelectedTool::Pump if start.distance(end) >= PUMP_MIN_LEN => {
                        spawn_pump(&mut commands, &assets, &mut materials, &terrain.height, start, end);
                    }
                    _ => {} // a pump drag too short to tell intake from outlet
                }
            }
        }
        return;
    }
    drag.start = None;

    let Some(hit) = hit else { return };

    match *tool {
        SelectedTool::Pour => {
            if mouse.pressed(MouseButton::Left) {
                let off = half();
                let gx = ((hit.x + off) / CELL).round() as i32;
                let gz = ((hit.z + off) / CELL).round() as i32;
                if gx >= 0 && gz >= 0 && gx < W as i32 && gz < D as i32 {
                    add_water(&mut water, gx as usize, gz as usize, 3, POUR_RATE * DT, -2.0);
                }
            }
        }
        SelectedTool::Dirt => {
            if mouse.pressed(MouseButton::Left) {
                let (gx, gz) = cell_of(Vec2::new(hit.x, hit.z));
                erosion::pour_dirt(&mut terrain.height, gx, gz, erosion::DIRT_RATE * DT);
            }
        }
        SelectedTool::Object(_) | SelectedTool::Pump => {} // handled above
        SelectedTool::Erase => {
            if mouse.just_pressed(MouseButton::Left) {
                // Delete the object nearest the cursor (within ~its footprint).
                let target = Vec2::new(hit.x, hit.z);
                let mut best: Option<(Entity, f32)> = None;
                for (e, obj) in &objects {
                    let dist = obj.pos.distance(target);
                    if dist < (obj_footprint(obj.weight) * 0.7).max(CELL * 1.5)
                        && best.map_or(true, |(_, bd)| dist < bd)
                    {
                        best = Some((e, dist));
                    }
                }
                // Walls count too: measure to the nearest point along the wall.
                for (e, wall) in &walls {
                    let (dist, _) = closest_on_segment(target, wall.a, wall.b);
                    if dist < obj_footprint(wall.weight) * 0.7
                        && best.map_or(true, |(_, bd)| dist < bd)
                    {
                        best = Some((e, dist));
                    }
                }
                // And pumps: anywhere along the pipe.
                for (e, pump) in &pumps {
                    let (dist, _) = closest_on_segment(target, pump.a, pump.b);
                    if dist < CELL * 2.5 && best.map_or(true, |(_, bd)| dist < bd) {
                        best = Some((e, dist));
                    }
                }
                if let Some((e, _)) = best {
                    commands.entity(e).despawn(); // also removes a wall's pieces / a pump's pipe
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// UI panel: object weights + wave patterns
// ---------------------------------------------------------------------------

pub(crate) const BTN_OFF: Color = Color::srgb(0.22, 0.24, 0.30);
const BTN_ON: Color = Color::srgb(0.85, 0.72, 0.20);
const POUR_OFF: Color = Color::srgb(0.15, 0.35, 0.55);
const DIRT_OFF: Color = Color::srgb(0.34, 0.24, 0.15);
const DIRT_ON: Color = Color::srgb(0.72, 0.50, 0.30);
pub(crate) const POUR_ON: Color = Color::srgb(0.25, 0.65, 0.95);
const PUMP_OFF: Color = Color::srgb(0.30, 0.32, 0.36);
const PUMP_ON: Color = Color::srgb(0.60, 0.64, 0.72);

fn setup_ui(mut commands: Commands, library: Res<LevelLibrary>) {
    commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(0.0),
                top: Val::Px(0.0),
                width: Val::Px(PANEL_WIDTH),
                height: Val::Percent(100.0),
                flex_direction: FlexDirection::Column,
                padding: UiRect::all(Val::Px(8.0)),
                row_gap: Val::Px(4.0),
                ..default()
            },
            BackgroundColor(Color::srgb(0.10, 0.11, 0.14)),
        ))
        .with_children(|panel| {
            // Level dropdown: the button shows the current level; clicking it
            // expands the list of levels found in the levels directory.
            panel.spawn((
                Text::new("LEVEL"),
                TextFont { font_size: FontSize::Px(11.0), ..default() },
                TextColor(Color::srgb(0.65, 0.66, 0.72)),
            ));
            panel
                .spawn((
                    Button,
                    Node {
                        width: Val::Percent(100.0),
                        height: Val::Px(26.0),
                        align_items: AlignItems::Center,
                        justify_content: JustifyContent::Center,
                        ..default()
                    },
                    BackgroundColor(Color::srgb(0.28, 0.30, 0.38)),
                    LevelDropdownButton,
                ))
                .with_children(|b| {
                    b.spawn((
                        Text::new(library.current_name.clone()),
                        TextFont { font_size: FontSize::Px(11.0), ..default() },
                        TextColor(Color::WHITE),
                        LevelDropdownLabel,
                    ));
                });
            panel
                .spawn((
                    Node {
                        width: Val::Percent(100.0),
                        flex_direction: FlexDirection::Column,
                        row_gap: Val::Px(2.0),
                        display: Display::None, // closed until the button is clicked
                        ..default()
                    },
                    LevelOptions,
                ))
                .with_children(|opts| {
                    for (i, entry) in library.entries.iter().enumerate() {
                        opts.spawn((
                            Button,
                            Node {
                                width: Val::Percent(100.0),
                                height: Val::Px(22.0),
                                align_items: AlignItems::Center,
                                justify_content: JustifyContent::Center,
                                ..default()
                            },
                            BackgroundColor(Color::srgb(0.16, 0.18, 0.24)),
                            LevelOptionButton(i),
                        ))
                        .with_children(|b| {
                            b.spawn((
                                Text::new(entry.name.clone()),
                                TextFont { font_size: FontSize::Px(10.0), ..default() },
                                TextColor(Color::srgb(0.85, 0.86, 0.90)),
                            ));
                        });
                    }
                });

            // Pause / Run toggle.
            panel
                .spawn((
                    Button,
                    Node {
                        width: Val::Percent(100.0),
                        height: Val::Px(30.0),
                        align_items: AlignItems::Center,
                        justify_content: JustifyContent::Center,
                        margin: UiRect::bottom(Val::Px(6.0)),
                        ..default()
                    },
                    BackgroundColor(Color::srgb(0.20, 0.50, 0.30)),
                    PauseButton,
                ))
                .with_children(|b| {
                    b.spawn((
                        Text::new("Running"),
                        TextFont { font_size: FontSize::Px(12.0), ..default() },
                        TextColor(Color::WHITE),
                        PauseLabel,
                    ));
                });

            panel.spawn((
                Text::new("OBJECTS"),
                TextFont { font_size: FontSize::Px(11.0), ..default() },
                TextColor(Color::srgb(0.65, 0.66, 0.72)),
            ));
            for w in WEIGHTS.into_iter().chain([BALL_WEIGHT]) {
                let label = if is_ball(w) { "Beach Ball".to_string() } else { format!("{w:.0} kg") };
                panel
                    .spawn((
                        Button,
                        Node {
                            width: Val::Percent(100.0),
                            height: Val::Px(26.0),
                            align_items: AlignItems::Center,
                            justify_content: JustifyContent::Center,
                            ..default()
                        },
                        BackgroundColor(BTN_OFF),
                        WeightButton(w),
                    ))
                    .with_children(|b| {
                        b.spawn((
                            Text::new(label),
                            TextFont { font_size: FontSize::Px(11.0), ..default() },
                            TextColor(Color::WHITE),
                        ));
                    });
            }
            panel
                .spawn((
                    Button,
                    Node {
                        width: Val::Percent(100.0),
                        height: Val::Px(26.0),
                        align_items: AlignItems::Center,
                        justify_content: JustifyContent::Center,
                        margin: UiRect::top(Val::Px(4.0)),
                        ..default()
                    },
                    BackgroundColor(POUR_OFF),
                    PourButton,
                ))
                .with_children(|b| {
                    b.spawn((
                        Text::new("Pour Water"),
                        TextFont { font_size: FontSize::Px(11.0), ..default() },
                        TextColor(Color::WHITE),
                    ));
                });
            panel
                .spawn((
                    Button,
                    Node {
                        width: Val::Percent(100.0),
                        height: Val::Px(26.0),
                        align_items: AlignItems::Center,
                        justify_content: JustifyContent::Center,
                        margin: UiRect::top(Val::Px(2.0)),
                        ..default()
                    },
                    BackgroundColor(DIRT_OFF),
                    DirtButton,
                ))
                .with_children(|b| {
                    b.spawn((
                        Text::new("Pour Dirt"),
                        TextFont { font_size: FontSize::Px(11.0), ..default() },
                        TextColor(Color::WHITE),
                    ));
                });
            panel
                .spawn((
                    Button,
                    Node {
                        width: Val::Percent(100.0),
                        height: Val::Px(26.0),
                        align_items: AlignItems::Center,
                        justify_content: JustifyContent::Center,
                        margin: UiRect::top(Val::Px(2.0)),
                        ..default()
                    },
                    BackgroundColor(Color::srgb(0.45, 0.20, 0.18)),
                    EraseButton,
                ))
                .with_children(|b| {
                    b.spawn((
                        Text::new("Erase"),
                        TextFont { font_size: FontSize::Px(11.0), ..default() },
                        TextColor(Color::WHITE),
                    ));
                });
            panel
                .spawn((
                    Button,
                    Node {
                        width: Val::Percent(100.0),
                        height: Val::Px(26.0),
                        align_items: AlignItems::Center,
                        justify_content: JustifyContent::Center,
                        margin: UiRect::top(Val::Px(2.0)),
                        ..default()
                    },
                    BackgroundColor(PUMP_OFF),
                    PumpButton,
                ))
                .with_children(|b| {
                    b.spawn((
                        Text::new("Pump"),
                        TextFont { font_size: FontSize::Px(11.0), ..default() },
                        TextColor(Color::WHITE),
                    ));
                });

            panel.spawn((
                Text::new("WAVE"),
                TextFont { font_size: FontSize::Px(11.0), ..default() },
                TextColor(Color::srgb(0.65, 0.66, 0.72)),
                Node { margin: UiRect::top(Val::Px(8.0)), ..default() },
            ));
            for (pat, name) in [
                (WavePattern::Flood, "Flood"),
                (WavePattern::Sine, "Sine"),
                (WavePattern::Random, "Random"),
                (WavePattern::Off, "Off"),
            ] {
                panel
                    .spawn((
                        Button,
                        Node {
                            width: Val::Percent(100.0),
                            height: Val::Px(26.0),
                            align_items: AlignItems::Center,
                            justify_content: JustifyContent::Center,
                            ..default()
                        },
                        BackgroundColor(BTN_OFF),
                        WaveButton(pat),
                    ))
                    .with_children(|b| {
                        b.spawn((
                            Text::new(name),
                            TextFont { font_size: FontSize::Px(11.0), ..default() },
                            TextColor(Color::WHITE),
                        ));
                    });
            }

            // One-shot surge: a short burst of extra water from the source.
            panel
                .spawn((
                    Button,
                    Node {
                        width: Val::Percent(100.0),
                        height: Val::Px(30.0),
                        align_items: AlignItems::Center,
                        justify_content: JustifyContent::Center,
                        margin: UiRect::top(Val::Px(6.0)),
                        ..default()
                    },
                    BackgroundColor(FLOOD_IDLE),
                    FloodButton,
                ))
                .with_children(|b| {
                    b.spawn((
                        Text::new("FLOOD!"),
                        TextFont { font_size: FontSize::Px(12.0), ..default() },
                        TextColor(Color::WHITE),
                    ));
                });

            scenery::spawn_panel_section(panel);

            panel.spawn((
                Text::new("[Space] pause\n[R] reset water + land\n[F] flood"),
                TextFont { font_size: FontSize::Px(11.0), ..default() },
                TextColor(Color::srgb(0.65, 0.66, 0.72)),
                Node { margin: UiRect::top(Val::Px(8.0)), ..default() },
            ));
        });
}

/// Space toggles pause.
fn toggle_pause(keys: Res<ButtonInput<KeyCode>>, mut paused: ResMut<Paused>) {
    if keys.just_pressed(KeyCode::Space) {
        paused.0 = !paused.0;
    }
}

fn handle_pause_button(
    q: Query<(), (Added<Pressed>, With<PauseButton>)>,
    mut paused: ResMut<Paused>,
) {
    if !q.is_empty() {
        paused.0 = !paused.0;
    }
}

fn update_pause_button(
    paused: Res<Paused>,
    mut btn: Query<&mut BackgroundColor, With<PauseButton>>,
    mut label: Query<&mut Text, With<PauseLabel>>,
) {
    if !paused.is_changed() {
        return;
    }
    let (color, text) = if paused.0 {
        (Color::srgb(0.60, 0.25, 0.20), "Paused")
    } else {
        (Color::srgb(0.20, 0.50, 0.30), "Running")
    };
    for mut bg in &mut btn {
        *bg = BackgroundColor(color);
    }
    for mut t in &mut label {
        *t = Text::new(text);
    }
}

fn handle_weight_buttons(
    q: Query<&WeightButton, Added<Pressed>>,
    mut tool: ResMut<SelectedTool>,
) {
    for w in &q {
        *tool = SelectedTool::Object(w.0);
    }
}

fn handle_pour_button(
    q: Query<(), (Added<Pressed>, With<PourButton>)>,
    mut tool: ResMut<SelectedTool>,
) {
    if !q.is_empty() {
        *tool = SelectedTool::Pour;
    }
}

fn handle_dirt_button(
    q: Query<(), (Added<Pressed>, With<DirtButton>)>,
    mut tool: ResMut<SelectedTool>,
) {
    if !q.is_empty() {
        *tool = SelectedTool::Dirt;
    }
}

fn handle_erase_button(
    q: Query<(), (Added<Pressed>, With<EraseButton>)>,
    mut tool: ResMut<SelectedTool>,
) {
    if !q.is_empty() {
        *tool = SelectedTool::Erase;
    }
}

fn handle_pump_button(
    q: Query<(), (Added<Pressed>, With<PumpButton>)>,
    mut tool: ResMut<SelectedTool>,
) {
    if !q.is_empty() {
        *tool = SelectedTool::Pump;
    }
}

/// Pick a wave pattern from the panel, or press W to cycle
/// Flood → Sine → Random → Off.
fn handle_wave_buttons(
    q: Query<&WaveButton, Added<Pressed>>,
    keys: Res<ButtonInput<KeyCode>>,
    mut wave: ResMut<Wave>,
) {
    for b in &q {
        wave.pattern = b.0;
    }
    if keys.just_pressed(KeyCode::KeyQ) {
        wave.pattern = wave.pattern.next();
    }
}

const FLOOD_IDLE: Color = Color::srgb(0.15, 0.30, 0.65);
const FLOOD_ACTIVE: Color = Color::srgb(0.30, 0.65, 1.00);

/// The FLOOD! button (or F) starts a surge. Pressing again mid-surge restarts
/// the timer rather than stacking.
fn handle_flood_button(
    q: Query<(), (Added<Pressed>, With<FloodButton>)>,
    keys: Res<ButtonInput<KeyCode>>,
    mut surge: ResMut<Surge>,
) {
    let clicked = !q.is_empty();
    if clicked || keys.just_pressed(KeyCode::KeyF) {
        surge.remaining = SURGE_SECS;
    }
}

/// Light the FLOOD! button up while a surge is running.
fn update_flood_button(surge: Res<Surge>, mut q: Query<&mut BackgroundColor, With<FloodButton>>) {
    if !surge.is_changed() {
        return;
    }
    for mut bg in &mut q {
        *bg = BackgroundColor(if surge.remaining > 0.0 { FLOOD_ACTIVE } else { FLOOD_IDLE });
    }
}

/// Clicking the dropdown button opens/closes the level list.
fn handle_level_dropdown(
    q: Query<(), (Added<Pressed>, With<LevelDropdownButton>)>,
    mut options: Query<&mut Node, With<LevelOptions>>,
) {
    if !q.is_empty() {
        for mut node in &mut options {
            node.display =
                if node.display == Display::None { Display::Flex } else { Display::None };
        }
    }
}

/// Clicking a level in the list queues the switch and closes the dropdown.
fn handle_level_option(
    q: Query<&LevelOptionButton, Added<Pressed>>,
    mut pending: ResMut<PendingLevel>,
    mut options: Query<&mut Node, With<LevelOptions>>,
) {
    for choice in &q {
        pending.0 = Some(choice.0);
        for mut node in &mut options {
            node.display = Display::None;
        }
    }
}

/// Apply a queued level switch: rebuild the terrain mesh in place, reset the
/// water, replace the objects with the level's starting set, and move the
/// source. On a load error the current level stays and the error is printed.
fn switch_level(
    mut pending: ResMut<PendingLevel>,
    library: Res<LevelLibrary>,
    (mut terrain, mut soil, mut city, mut goal): (ResMut<Terrain>, ResMut<Soil>, ResMut<City>, ResMut<Goal>),
    mut water: ResMut<Water>,
    mut source: ResMut<Source>,
    mut meshes: ResMut<Assets<Mesh>>,
    terrain_mesh: Res<TerrainMesh>,
    surround_mesh: Res<SurroundMesh>,
    assets: Res<ObjectAssets>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    objects: Query<Entity, With<FloatObject>>,
    built: Query<Entity, Or<(With<Wall>, With<Pump>)>>,
    mut scenery: ResMut<ActiveScenery>,
    mut storm: ResMut<Storm>,
    mut label: Query<&mut Text, With<LevelDropdownLabel>>,
    mut commands: Commands,
) {
    let Some(i) = pending.0.take() else { return };
    let entry = &library.entries[i];
    let loaded = match level::load(&entry.path, W, D) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Failed to load level {}: {e} — keeping the current level", entry.path);
            return;
        }
    };

    let plan = loaded.city.as_ref().map(|c| CityPlan::new(c, (loaded.source.x, loaded.source.z), &loaded.heights));
    let mut land = Terrain::new(loaded.heights);
    if let Some(plan) = &plan {
        land.paving = plan.paving();
    }
    if let Err(e) = meshes.insert(terrain_mesh.0.id(), build_terrain_mesh(&land)) {
        eprintln!("Failed to swap terrain mesh: {e} — keeping the current level");
        return;
    }
    if let Err(e) = meshes.insert(surround_mesh.0.id(), surround::build_surround_mesh(&land)) {
        eprintln!("Failed to swap surround mesh: {e}");
    }
    *terrain = land;
    city.0 = plan;
    *goal = Goal::new(loaded.goal);
    *soil = Soil::new(loaded.erosion);

    water.start = loaded.water.unwrap_or_else(|| vec![0.0; W * D]);
    water.reset();
    storm.elapsed = 0.0;

    for entity in objects.iter().chain(built.iter()) {
        commands.entity(entity).despawn();
    }
    // The new `source` below + scenery list trigger `scenery::rebuild_scenery`.
    scenery.0 = loaded.scenery.clone();
    for obj in &loaded.objects {
        let cx = obj.x * (W - 1) as f32;
        let cz = obj.z * (D - 1) as f32;
        spawn_object(&mut commands, assets.cube.clone(), &mut materials, &terrain.height,
            cell_to_world(cx, cz), obj.weight);
    }

    *source = Source::from_config(&loaded.source);

    for mut text in &mut label {
        *text = Text::new(loaded.name.clone());
    }
    println!("Loaded level '{}' from {}", loaded.name, entry.path);
}

fn update_tool_highlight(
    tool: Res<SelectedTool>,
    mut weights: Query<(&WeightButton, &mut BackgroundColor)>,
    mut pour: Query<&mut BackgroundColor, (With<PourButton>, Without<WeightButton>)>,
    mut erase: Query<
        &mut BackgroundColor,
        (With<EraseButton>, Without<WeightButton>, Without<PourButton>),
    >,
    mut pump: Query<
        &mut BackgroundColor,
        (With<PumpButton>, Without<WeightButton>, Without<PourButton>, Without<EraseButton>),
    >,
    mut dirt: Query<
        &mut BackgroundColor,
        (
            With<DirtButton>,
            Without<WeightButton>,
            Without<PourButton>,
            Without<EraseButton>,
            Without<PumpButton>,
        ),
    >,
) {
    if !tool.is_changed() {
        return;
    }
    for (w, mut bg) in &mut weights {
        *bg = BackgroundColor(if *tool == SelectedTool::Object(w.0) { BTN_ON } else { BTN_OFF });
    }
    for mut bg in &mut pour {
        *bg = BackgroundColor(if *tool == SelectedTool::Pour { POUR_ON } else { POUR_OFF });
    }
    for mut bg in &mut dirt {
        *bg = BackgroundColor(if *tool == SelectedTool::Dirt { DIRT_ON } else { DIRT_OFF });
    }
    for mut bg in &mut erase {
        let on = Color::srgb(0.90, 0.35, 0.30);
        let off = Color::srgb(0.45, 0.20, 0.18);
        *bg = BackgroundColor(if *tool == SelectedTool::Erase { on } else { off });
    }
    for mut bg in &mut pump {
        *bg = BackgroundColor(if *tool == SelectedTool::Pump { PUMP_ON } else { PUMP_OFF });
    }
}

fn update_wave_highlight(wave: Res<Wave>, mut q: Query<(&WaveButton, &mut BackgroundColor)>) {
    for (b, mut bg) in &mut q {
        *bg = BackgroundColor(if wave.pattern == b.0 { POUR_ON } else { BTN_OFF });
    }
}

/// Buoyancy + flow-push for every object. An object floats when the water is
/// deep enough to support its weight; while floating it's carried along the
/// water-surface gradient, with heavier objects resisting the current more.
fn object_physics(
    terrain: Res<Terrain>,
    water: Res<Water>,
    paused: Res<Paused>,
    mut q: Query<&mut FloatObject, Without<Ball>>,
) {
    if paused.0 {
        return;
    }
    let t = &terrain.height;
    let d = &water.depth;
    let bound = half() - CELL;

    for mut obj in &mut q {
        let (gx, gz) = cell_of(obj.pos);
        let i = idx(gx, gz);
        let depth = d[i];
        let surface = t[i] + depth;

        // Vertical: float at the surface if the water can support the weight,
        // otherwise rest on the terrain.
        let floating = is_floating(depth, obj.weight);
        let target_y = if floating { surface - DRAFT } else { t[i] };
        obj.y += (target_y - obj.y) * VERT_EASE;

        // Horizontal: a floating object drifts toward the local current's speed,
        // scaled by mobility — light objects match the flow, heavy ones lag.
        if floating {
            let target_vel = water.flow[i] * FLOW_TO_SPEED * mobility(obj.weight);
            let new_vel = obj.vel.lerp(target_vel, FLOW_EASE);
            obj.vel = new_vel;
        } else {
            obj.vel *= 0.85; // ground friction
        }

        let step = obj.vel * DT;
        obj.pos += step;
        obj.pos.x = obj.pos.x.clamp(-bound, bound);
        obj.pos.y = obj.pos.y.clamp(-bound, bound);
    }
}

/// True while a camera modifier (Option/Alt or Shift) is held. Left-drag then
/// steers the camera instead of placing/pouring — needed on a Magic Mouse,
/// which has no middle button and an unreliable right-drag.
fn camera_modifier_held(keys: &ButtonInput<KeyCode>) -> bool {
    keys.any_pressed([KeyCode::AltLeft, KeyCode::AltRight, KeyCode::ShiftLeft, KeyCode::ShiftRight])
}

/// Ground-plane directions for a camera at `yaw`: (screen-right, screen-forward).
/// Both are flat (y = 0) unit vectors, so panning never changes height.
fn pan_axes(yaw: f32) -> (Vec3, Vec3) {
    let right = Vec3::new(yaw.cos(), 0.0, -yaw.sin());
    let fwd = Vec3::new(-yaw.sin(), 0.0, -yaw.cos());
    (right, fwd)
}

/// WASD as a (right, forward) input axis, each in -1..=1.
fn wasd_axis(keys: &ButtonInput<KeyCode>) -> Vec2 {
    let mut v = Vec2::ZERO;
    if keys.pressed(KeyCode::KeyD) { v.x += 1.0; }
    if keys.pressed(KeyCode::KeyA) { v.x -= 1.0; }
    if keys.pressed(KeyCode::KeyW) { v.y += 1.0; }
    if keys.pressed(KeyCode::KeyS) { v.y -= 1.0; }
    v
}

/// Orbit / pan / zoom the camera. Right-drag or Option+left-drag orbits;
/// middle-drag, Shift+left-drag or WASD pans across the ground; the scroll
/// wheel zooms. Plain left-drag is reserved for placing/pouring.
fn camera_controls(
    time: Res<Time>,
    buttons: Res<ButtonInput<MouseButton>>,
    keys: Res<ButtonInput<KeyCode>>,
    motion: Res<AccumulatedMouseMotion>,
    scroll: Res<AccumulatedMouseScroll>,
    mut orbit: ResMut<OrbitCamera>,
    mut cam: Query<&mut Transform, With<Camera3d>>,
) {
    let d = motion.delta;
    let left = buttons.pressed(MouseButton::Left);
    let alt = keys.any_pressed([KeyCode::AltLeft, KeyCode::AltRight]);
    let shift = keys.any_pressed([KeyCode::ShiftLeft, KeyCode::ShiftRight]);
    if buttons.pressed(MouseButton::Right) || (left && alt) {
        orbit.yaw -= d.x * 0.005;
        orbit.pitch = (orbit.pitch - d.y * 0.005).clamp(0.15, 1.5);
    }
    let (right, fwd) = pan_axes(orbit.yaw);
    if buttons.pressed(MouseButton::Middle) || (left && shift && !alt) {
        let pan = orbit.distance * 0.0015;
        orbit.focus += right * (-d.x * pan) + fwd * (-d.y * pan);
    }
    // WASD pans at a speed proportional to zoom, so it feels the same close up
    // and far out (~0.8 screen-heights per second).
    let axis = wasd_axis(&keys);
    if axis != Vec2::ZERO {
        let speed = orbit.distance * 0.8 * time.delta_secs();
        orbit.focus += (right * axis.x + fwd * axis.y).normalize() * speed;
    }
    if scroll.delta.y != 0.0 {
        // Gentle zoom; clamp the per-event step so trackpads don't lurch.
        let z = (scroll.delta.y * 0.04).clamp(-0.25, 0.25);
        orbit.distance = (orbit.distance * (1.0 - z)).clamp(120.0, 1400.0 * MS);
    }

    let (cp, sp) = (orbit.pitch.cos(), orbit.pitch.sin());
    let (cy, sy) = (orbit.yaw.cos(), orbit.yaw.sin());
    let offset = Vec3::new(orbit.distance * cp * sy, orbit.distance * sp, orbit.distance * cp * cy);
    if let Ok(mut t) = cam.single_mut() {
        *t = Transform::from_translation(orbit.focus + offset).looking_at(orbit.focus, Vec3::Y);
    }
}

/// Draw a wireframe preview at the cursor showing where (and how big) the next
/// placement lands: a box sized to the selected weight, or a flat square for pouring.
fn draw_placement_cursor(
    windows: Query<&Window>,
    cameras: Query<(&Camera, &GlobalTransform)>,
    tool: Res<SelectedTool>,
    terrain: Res<Terrain>,
    water: Res<Water>,
    drag: Res<WallDrag>,
    mut gizmos: Gizmos,
) {
    let Ok(window) = windows.single() else { return };
    let Ok((camera, cam_t)) = cameras.single() else { return };
    let Some(hit) = tool_hit(*tool, window, camera, cam_t, &terrain, &water) else { return };
    let (gx, gz) = cell_of(Vec2::new(hit.x, hit.z));
    let ground = terrain.height[idx(gx, gz)];

    let mut edge = |a: Vec3, b: Vec3, c: Color| {
        gizmos.line(a, b, c);
    };

    match *tool {
        // Mid-drag and long enough to be a wall: outline the wall instead of a block.
        SelectedTool::Object(w)
            if drag.start.is_some_and(|s| s.distance(Vec2::new(hit.x, hit.z)) >= wall_min_len(w)) =>
        {
            let a = drag.start.unwrap();
            let b = Vec2::new(hit.x, hit.z);
            let dir = (b - a).normalize();
            let side = dir.perp() * obj_footprint(w) * 0.5;
            let h = wall_height(w);
            let col = Color::srgb(1.0, 0.95, 0.30);
            let ground = |p: Vec2| { let (gx, gz) = cell_of(p); terrain.height[idx(gx, gz)] };
            let corners = [a - side, b - side, b + side, a + side];
            let at = |p: Vec2, y: f32| Vec3::new(p.x, y, p.y);
            for k in 0..4 {
                let (p, q) = (corners[k], corners[(k + 1) % 4]);
                edge(at(p, ground(p) + 0.5), at(q, ground(q) + 0.5), col);
                edge(at(p, ground(p) + h), at(q, ground(q) + h), col);
                edge(at(p, ground(p) + 0.5), at(p, ground(p) + h), col);
            }
        }
        SelectedTool::Object(w) => {
            let hx = obj_footprint(w) * 0.5;
            let hy = obj_height(w) * 0.5;
            let cy = ground + hy;
            let col = Color::srgb(1.0, 0.95, 0.30);
            let corner = |sx: f32, sy: f32, sz: f32| {
                Vec3::new(hit.x + sx * hx, cy + sy * hy, hit.z + sz * hx)
            };
            let (b00, b10, b11, b01) = (
                corner(-1., -1., -1.),
                corner(1., -1., -1.),
                corner(1., -1., 1.),
                corner(-1., -1., 1.),
            );
            let (t00, t10, t11, t01) = (
                corner(-1., 1., -1.),
                corner(1., 1., -1.),
                corner(1., 1., 1.),
                corner(-1., 1., 1.),
            );
            edge(b00, b10, col);
            edge(b10, b11, col);
            edge(b11, b01, col);
            edge(b01, b00, col);
            edge(t00, t10, col);
            edge(t10, t11, col);
            edge(t11, t01, col);
            edge(t01, t00, col);
            edge(b00, t00, col);
            edge(b10, t10, col);
            edge(b11, t11, col);
            edge(b01, t01, col);
        }
        SelectedTool::Pour | SelectedTool::Dirt => {
            let col = if *tool == SelectedTool::Dirt { DIRT_ON } else { Color::srgb(0.30, 0.80, 1.0) };
            let y = ground + 0.5;
            let s = 12.0;
            let p = |dx: f32, dz: f32| Vec3::new(hit.x + dx, y, hit.z + dz);
            edge(p(-s, -s), p(s, -s), col);
            edge(p(s, -s), p(s, s), col);
            edge(p(s, s), p(-s, s), col);
            edge(p(-s, s), p(-s, -s), col);
        }
        SelectedTool::Erase => {
            let col = Color::srgb(0.95, 0.30, 0.25);
            let y = ground + 0.5;
            let s = 12.0;
            let p = |dx: f32, dz: f32| Vec3::new(hit.x + dx, y, hit.z + dz);
            edge(p(-s, -s), p(s, s), col);
            edge(p(s, -s), p(-s, s), col); // an X to read as "delete"
            edge(p(-s, -s), p(s, -s), col);
            edge(p(s, -s), p(s, s), col);
            edge(p(s, s), p(-s, s), col);
            edge(p(-s, s), p(-s, -s), col);
        }
        // A square over the intake patch at the drag start (or the cursor before
        // the press), and while dragging the pipe and the outlet patch.
        SelectedTool::Pump => {
            let col = Color::srgb(0.80, 0.85, 0.95);
            let end = Vec2::new(hit.x, hit.z);
            let start = drag.start.unwrap_or(end);
            let s = (PUMP_R as f32 + 0.5) * CELL;
            let at = |p: Vec2| { let (gx, gz) = cell_of(p); Vec3::new(p.x, terrain.height[idx(gx, gz)] + 0.5, p.y) };
            let mut square = |c: Vec2| {
                let k = [Vec2::new(-s, -s), Vec2::new(s, -s), Vec2::new(s, s), Vec2::new(-s, s)];
                for n in 0..4 {
                    edge(at(c + k[n]), at(c + k[(n + 1) % 4]), col);
                }
            };
            square(start);
            if start.distance(end) >= PUMP_MIN_LEN {
                square(end);
                edge(at(start), at(end), col);
            }
        }
    }
}

/// Copy each object's logical position onto its rendered cube.
fn sync_objects(mut q: Query<(&FloatObject, &mut Transform)>) {
    for (obj, mut tf) in &mut q {
        let h = obj_height(obj.weight);
        let fp = obj_footprint(obj.weight);
        tf.translation = Vec3::new(obj.pos.x, obj.y + h * 0.5, obj.pos.y);
        tf.scale = Vec3::new(fp, h, fp);
    }
}

/// Feed the level's source patch every frame, modulated by the selected wave
/// pattern (steady / pulsing / gusty). Each injection also kicks the ripple
/// field so the inflow looks alive.
fn run_source(
    time: Res<Time>,
    paused: Res<Paused>,
    source: Res<Source>,
    mut wave: ResMut<Wave>,
    mut surge: ResMut<Surge>,
    mut storm: ResMut<Storm>,
    mut rainfall: ResMut<Rainfall>,
    mut water: ResMut<Water>,
) {
    if paused.0 {
        return;
    }
    storm.elapsed += DT;
    let wave_mult = match wave.pattern {
        WavePattern::Flood => 1.0,
        WavePattern::Sine => (0.5 + 0.5 * (time.elapsed_secs() * SINE_FREQ).sin()).max(0.0),
        WavePattern::Random => {
            wave.since_roll += DT;
            if wave.since_roll > RANDOM_INTERVAL {
                wave.since_roll = 0.0;
                wave.rng_level = 0.15 + rand::random::<f32>() * 1.5;
            }
            wave.rng_level
        }
        WavePattern::Off => 0.0,
    };
    let mut mult = wave_mult * storm_intensity(storm.elapsed, &source);
    // Only touch `surge` when a surge is running, so its change detection
    // (which drives the button colour) fires just on start and end.
    if surge.remaining > 0.0 {
        mult += SURGE_MULT;
        surge.remaining = (surge.remaining - DT).max(0.0);
    }
    if mult > 0.0 {
        let (r, rate) = rain_patch(&source);
        add_water(&mut water, source.x, source.z, r, rate * mult * DT, -0.8);
        rain_on_map(&mut water.depth, &source, mult * DT);
    }
    rainfall.0 = mult;
}

/// The patch the rain falls on: (radius in cells, depth/sec per cell). It's
/// `RAIN_SPREAD` × wider than the level's source and pours the same total —
/// scaled by `RAIN_RATE_SCALE` for every level.
pub(crate) fn rain_patch(source: &Source) -> (i32, f32) {
    let r = (source.radius as f32 * RAIN_SPREAD).round() as i32;
    let narrow = (2 * source.radius + 1) as f32;
    let wide = (2 * r + 1) as f32;
    (r, source.rate * RAIN_RATE_SCALE * (narrow / wide).powi(2))
}

/// Map-wide rain: `frac` of a second's worth of the level's `map_rain` on
/// every cell. No ripple kick — a kick on every cell at once would just
/// jitter the whole surface.
fn rain_on_map(depth: &mut [f32], source: &Source, frac: f32) {
    let amount = source.map_rain * RAIN_RATE_SCALE * frac;
    if amount > 0.0 {
        depth.iter_mut().for_each(|d| *d += amount);
    }
}

/// The storm's strength `secs` into a level: the level's `start` share at first, easing up to
/// 1.0 (the level's full rate) after `ramp` seconds. If the storm `lasts` only so long, it then
/// eases back down.
fn storm_intensity(secs: f32, source: &Source) -> f32 {
    let passed = if source.lasts > 0.0 { smoothstep(source.lasts, source.lasts + STORM_EASE, secs) } else { 0.0 };
    source.start + (1.0 - source.start) * smoothstep(0.0, source.ramp, secs) * (1.0 - passed)
}

/// R puts the water back as it was at the start, puts the land back as it was, and restarts the
/// storm from a light shower.
fn drain_on_key(
    keys: Res<ButtonInput<KeyCode>>,
    mut water: ResMut<Water>,
    mut storm: ResMut<Storm>,
    mut terrain: ResMut<Terrain>,
    mut soil: ResMut<Soil>,
) {
    if keys.just_pressed(KeyCode::KeyR) {
        storm.elapsed = 0.0;
        water.reset();
        terrain.restore();
        soil.clear();
    }
}

/// Add `amount` water depth over a patch and kick the ripple velocity there.
fn add_water(water: &mut Water, cx: usize, cz: usize, r: i32, amount: f32, ripple_kick: f32) {
    for dz in -r..=r {
        for dx in -r..=r {
            let x = cx as i32 + dx;
            let z = cz as i32 + dz;
            if x < 0 || z < 0 || x >= W as i32 || z >= D as i32 {
                continue;
            }
            let i = idx(x as usize, z as usize);
            water.depth[i] += amount;
            water.rvel[i] += ripple_kick;
        }
    }
}

/// Shallow "water finds its level" flow. Each column distributes water to its
/// lower-surface neighbours, capped so it never sends more than it holds — so
/// water flows downhill, pools in the bowl, and settles to a flat surface.
/// Mass-conserving via a delta buffer (all transfers applied at once).
/// Add `amount` of water depth to every cell of the square patch of radius `r`
/// around (cx, cz) — `add_water` without the ripple kick, for `predict_wet`.
fn pour(depth: &mut [f32], cx: usize, cz: usize, r: i32, amount: f32) {
    for dz in -r..=r {
        for dx in -r..=r {
            let (x, z) = (cx as i32 + dx, cz as i32 + dz);
            if x >= 0 && z >= 0 && x < W as i32 && z < D as i32 {
                depth[idx(x as usize, z as usize)] += amount;
            }
        }
    }
}

/// Which cells the water reaches in the first `secs` seconds of a Flood-pattern
/// storm (building up as in play) — the same sim the game runs, just without drawing.
/// Scenery uses it to stay out of the river and the first lakes. Costs ~0.2s
/// for 8 seconds of sim (see the `opt-level` note in Cargo.toml).
pub(crate) fn predict_wet(terrain: &[f32], source: &Source, secs: f32) -> Vec<bool> {
    let mut depth = vec![0.0; W * D];
    let mut flow = vec![Vec2::ZERO; W * D];
    for frame in 0..(secs / DT) as usize {
        storm_frame(&mut depth, terrain, source, frame as f32 * DT, &mut flow);
    }
    depth.iter().map(|&d| d > WET).collect()
}

/// One frame of a Flood-pattern storm, `secs` in: rain, then flow. For running
/// the water without the game around it (`predict_wet`, tests).
pub(crate) fn storm_frame(depth: &mut [f32], floor: &[f32], source: &Source, secs: f32, flow: &mut [Vec2]) {
    let (r, rate) = rain_patch(source);
    let mult = storm_intensity(secs, source);
    pour(depth, source.x, source.z, r, rate * mult * DT);
    rain_on_map(depth, source, mult * DT);
    flow_frame(depth, floor, flow);
}

/// One frame of flow over `floor`. `flow` comes back as the net water movement
/// (the current) at each cell.
fn flow_frame(depth: &mut [f32], floor: &[f32], flow: &mut [Vec2]) {
    flow.fill(Vec2::ZERO);
    for _ in 0..FLOW_ITERS {
        flow_iteration(depth, floor, W, D, flow);
    }
    // Outflow: water reaching the low front edge runs off, so the channel keeps
    // a sustained downhill current instead of pooling to a standstill.
    for x in 0..W {
        depth[idx(x, D - 1)] = 0.0;
    }
}

fn step_flow(terrain: Res<Terrain>, obstacle: Res<Obstacle>, paused: Res<Paused>, mut water: ResMut<Water>) {
    if paused.0 {
        return;
    }
    // Effective floor = terrain raised by any grounded-object obstacle.
    let floor: Vec<f32> = terrain.height.iter().zip(&obstacle.0).map(|(t, o)| t + o).collect();

    let water = &mut *water; // one borrow of the resource, so its fields can be lent out separately
    flow_frame(&mut water.depth, &floor, &mut water.flow);
}

/// One pass of the flow on a `w` × `d` grid: every column sends water to its
/// lower neighbours, all transfers applied at once (a delta buffer), so total
/// water is conserved. `flow` accumulates the water each cell sent and which
/// way. Pure (no Bevy resources) so tests can run it on a tiny grid.
fn flow_iteration(depth: &mut [f32], floor: &[f32], w: usize, d: usize, flow: &mut [Vec2]) {
    const NB: [(i32, i32); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
    let old = depth.to_vec();
    let mut delta = vec![0.0f32; w * d];

    for z in 0..d {
        for x in 0..w {
            let i = z * w + x;
            let avail = old[i];
            if avail <= 0.0 {
                continue;
            }
            let floor_i = floor[i];
            let si = floor_i + old[i];

            let mut lower: [(usize, f32, Vec2); 4] = [(0, 0.0, Vec2::ZERO); 4];
            let mut count = 0;
            let mut total_gap = 0.0;
            for (dx, dz) in NB {
                let nx = x as i32 + dx;
                let nz = z as i32 + dz;
                if nx < 0 || nz < 0 || nx >= w as i32 || nz >= d as i32 {
                    continue;
                }
                let j = nz as usize * w + nx as usize;
                let fj = floor[j];
                let sj = fj + old[j];
                // Weir flux: water can only move over the higher of the two
                // floors (the "sill"). The drivable head is the surface above
                // that sill, so a tall obstacle dams the flow until water backs
                // up to its crest, then spills only the thin overtopping layer.
                // (The old `si - sj` gap dumped the whole column over a block in
                // one step — draining the crest to a dry dip and surging below.)
                let sill = floor_i.max(fj);
                let head_i = (si - sill).max(0.0);
                let head_j = (sj - sill).max(0.0);
                if head_i > head_j {
                    let gap = head_i - head_j;
                    lower[count] = (j, gap, Vec2::new(dx as f32, dz as f32));
                    total_gap += gap;
                    count += 1;
                }
            }
            if count == 0 {
                continue;
            }

            // Move ~half each gap; scale down so total outflow ≤ avail.
            let desired = total_gap * 0.5 * FLOW_RATE;
            let scale = if desired > avail { avail / desired } else { 1.0 };
            for &(j, gap, dir) in lower.iter().take(count) {
                let out = gap * 0.5 * FLOW_RATE * scale;
                delta[i] -= out;
                delta[j] += out;
                flow[i] += dir * out; // water leaving cell i in this direction
            }
        }
    }

    for i in 0..w * d {
        depth[i] = (depth[i] + delta[i]).max(0.0);
    }
}

/// Advance the visual-only ripple field (a damped wave equation) on wet cells.
/// Dry cells are reset so ripples never linger on bare terrain.
fn step_ripples(paused: Res<Paused>, mut water: ResMut<Water>) {
    if paused.0 {
        return;
    }
    let depth = water.depth.clone();
    let r = water.ripple.clone();
    for z in 0..D {
        for x in 0..W {
            let i = idx(x, z);
            if depth[i] < WET {
                water.ripple[i] = 0.0;
                water.rvel[i] = 0.0;
                continue;
            }
            let l = r[idx(x.saturating_sub(1), z)];
            let ri = r[idx((x + 1).min(W - 1), z)];
            let u = r[idx(x, z.saturating_sub(1))];
            let dn = r[idx(x, (z + 1).min(D - 1))];
            let lap = (l + ri + u + dn) * 0.25 - r[i];
            water.rvel[i] = (water.rvel[i] + lap * RIPPLE_SPEED) * RIPPLE_DAMP;
        }
    }
    for i in 0..W * D {
        water.ripple[i] = (water.ripple[i] + water.rvel[i]).clamp(-MAX_RIPPLE, MAX_RIPPLE);
    }
}

/// A colour as linear RGBA, the space shaders do their maths in.
pub(crate) fn linear_vec4(c: Color) -> Vec4 {
    let l = c.to_linear();
    Vec4::new(l.red, l.green, l.blue, l.alpha)
}

/// Rebuild the water surface mesh from depth (+ visual ripple). Vertex height =
/// terrain + depth + ripple; only quads with water are emitted (clean shore).
fn update_water_mesh(
    terrain: Res<Terrain>,
    obstacle: Res<Obstacle>,
    water: Res<Water>,
    soil: Res<Soil>,
    handle: Res<WaterMesh>,
    mut meshes: ResMut<Assets<Mesh>>,
) {
    let Some(mut mesh) = meshes.get_mut(handle.0.id()) else { return };
    let t = &terrain.height;
    let obs = &obstacle.0;
    let d = &water.depth;
    let off = half();

    // Surface elevation per vertex; ripple fades out in shallow water. Water rests
    // on the obstacle top (terrain + obstacle), matching the flow sim, so water that
    // crests a block is drawn on top of it as a continuous sheet rather than dropping
    // back to bare ground. Dry obstacle cells stay below WET and aren't emitted, so
    // there's no water "tent" over an un-flooded block.
    let surf = |i: usize| {
        let fade = (d[i] / RIPPLE_FADE).clamp(0.0, 1.0);
        t[i] + obs[i] + d[i] + water.ripple[i] * fade
    };

    let mut positions = vec![[0.0f32; 3]; W * D];
    let mut normals = vec![[0.0f32, 1.0, 0.0]; W * D];
    // Colour now comes from the shader (true per-pixel depth); per vertex we
    // only send the current (so ripples can flow with it) and how much of a
    // waterfall the vertex is.
    let mut currents = vec![[0.0f32; 2]; W * D];
    let mut falls = vec![[0.0f32; 2]; W * D];
    // The vertex "colour" isn't one: red carries how muddy the water is.
    let mut mud = vec![[0.0f32, 0.0, 0.0, 1.0]; W * D];
    for z in 0..D {
        for x in 0..W {
            let i = idx(x, z);
            positions[i] = [x as f32 * CELL - off, surf(i), z as f32 * CELL - off];
            let hl = surf(idx(x.saturating_sub(1), z));
            let hr = surf(idx((x + 1).min(W - 1), z));
            let hu = surf(idx(x, z.saturating_sub(1)));
            let hd = surf(idx(x, (z + 1).min(D - 1)));
            let n = Vec3::new(hl - hr, 2.0 * CELL, hu - hd).normalize();
            normals[i] = [n.x, n.y, n.z];
            let v = water.flow[i] * FLOW_TO_SPEED; // same speed floating objects drift at
            currents[i] = [v.x, v.y];
            // Only water coming *from* somewhere wet can fall: this stops the sheet
            // stretched from a dry block top down to the fast river behind it
            // from turning white.
            let (ux, uz) = uphill_cell(x, z, n);
            let up_depth = d[idx(ux, uz)];
            let fall = if up_depth > WET { fall_factor(n, v) } else { 0.0 };
            // How much water is going over: a thin film spilling off a plateau
            // should be wispy, not a solid white wall.
            let volume = smoothstep(WET, FALL_FULL_DEPTH, up_depth);
            falls[i] = [fall, volume];
            mud[i][0] = soil.mud(i, d[i]);
            // A waterfall's surface lies almost on the cliff face (the film is thin),
            // so push it off the rock — downstream, the way water leaves a lip. (The
            // current is much smoother than the surface normal, which flips back
            // and forth along a stair-stepped cliff edge and folded the sheet.)
            let out = v.normalize_or_zero();
            let lift = Vec3::new(out.x, 0.0, out.y) * (FALL_STANDOFF * fall);
            positions[i] = [positions[i][0] + lift.x, positions[i][1] + lift.y, positions[i][2] + lift.z];
        }
    }

    let mut indices: Vec<u32> = Vec::new();
    for z in 0..D - 1 {
        for x in 0..W - 1 {
            let v00 = idx(x, z);
            let v10 = idx(x + 1, z);
            let v01 = idx(x, z + 1);
            let v11 = idx(x + 1, z + 1);
            let wet = d[v00].max(d[v10]).max(d[v01]).max(d[v11]) > WET;
            if !wet {
                continue;
            }
            indices.extend_from_slice(&[
                v00 as u32, v01 as u32, v11 as u32, v00 as u32, v11 as u32, v10 as u32,
            ]);
        }
    }

    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, currents);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_1, falls);
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, mud);
    mesh.insert_indices(Indices::U32(indices));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::level::{DEFAULT_RAMP as RAIN_RAMP_SECS, DEFAULT_START as RAIN_START};
    use std::f32::consts::{PI, TAU};

    #[test]
    fn pan_forward_matches_camera_view() {
        for yaw in [0.0, 0.7, PI / 2.0, -2.3] {
            let (right, fwd) = pan_axes(yaw);
            // The camera sits at +(sin, cos) from the focus, so it looks along -(sin, cos).
            let look = -Vec3::new(f32::sin(yaw), 0.0, f32::cos(yaw));
            assert!(fwd.distance(look) < 1e-5, "yaw {yaw}: fwd {fwd} != look {look}");
            assert!(right.distance(fwd.cross(Vec3::Y)) < 1e-5, "yaw {yaw}: right not screen-right");
            assert_eq!(right.y, 0.0);
        }
    }

    #[test]
    fn wasd_axis_combines_keys() {
        let mut keys = ButtonInput::<KeyCode>::default();
        assert_eq!(wasd_axis(&keys), Vec2::ZERO);
        keys.press(KeyCode::KeyW);
        keys.press(KeyCode::KeyD);
        assert_eq!(wasd_axis(&keys), Vec2::new(1.0, 1.0));
        keys.press(KeyCode::KeyS); // W + S cancel out
        assert_eq!(wasd_axis(&keys), Vec2::new(1.0, 0.0));
    }

    #[test]
    fn wave_cycle_visits_every_pattern_including_off() {
        let mut p = WavePattern::Flood;
        let mut seen = vec![p];
        for _ in 0..3 {
            p = p.next();
            seen.push(p);
        }
        assert!(seen == [WavePattern::Flood, WavePattern::Sine, WavePattern::Random, WavePattern::Off]);
        assert!(p.next() == WavePattern::Flood);
    }

    #[test]
    fn predict_wet_reaches_downhill_but_not_the_hills() {
        let t = builtin_level().heights;
        let source = Source { x: channel_center(4).round() as usize, z: 4, radius: SOURCE_R, rate: SOURCE_RATE, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 };
        let wet = predict_wet(&t, &source, 4.0);
        assert!(wet[idx(source.x, source.z)], "the source itself is wet");
        assert!(!wet[idx(2, D / 2)], "the high bank at the map's side stays dry");
        assert_eq!(wet, predict_wet(&t, &source, 4.0), "same terrain → same prediction");
    }

    #[test]
    fn map_rain_wets_every_cell_evenly_and_is_off_by_default() {
        let mut source = Source { x: 50, z: 50, radius: 5, rate: 110.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 };
        let mut depth = vec![0.0; W * D];
        rain_on_map(&mut depth, &source, 1.0);
        assert!(depth.iter().all(|&d| d == 0.0), "no map_rain → no water");
        source.map_rain = 0.2;
        rain_on_map(&mut depth, &source, 0.5);
        let want = 0.2 * RAIN_RATE_SCALE * 0.5;
        assert!(depth.iter().all(|&d| (d - want).abs() < 1e-6));
    }

    #[test]
    fn rain_patch_is_wider_and_pours_the_scaled_total() {
        let source = Source { x: 50, z: 50, radius: 5, rate: 110.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 };
        let (r, rate) = rain_patch(&source);
        assert!(r > source.radius);
        let total = |radius: i32, rate: f32| ((2 * radius + 1) as f32).powi(2) * rate;
        assert!((total(r, rate) - RAIN_RATE_SCALE * total(source.radius, source.rate)).abs() < 1e-2);
    }

    fn wall_piece(weight: f32, health: f32) -> WallPiece {
        WallPiece { a: Vec2::ZERO, b: Vec2::X, weight, health, cells: vec![], bedding: Bedding::new(&[], &[]) }
    }

    #[test]
    fn a_wall_piece_dams_lower_as_it_wears() {
        let h = wall_height(1000.0);
        assert_eq!(wall_piece(1000.0, 1.0).dam(), h, "a sound piece dams its full height");
        assert_eq!(wall_piece(1000.0, 0.0).dam(), h * (1.0 - WALL_ERODE));
        assert!(wall_piece(1000.0, 0.5).dam() < h);
    }

    #[test]
    fn heavy_walls_stand_taller_than_their_blocks() {
        assert_eq!(wall_height(200.0), obj_height(200.0), "the lightest wall is block height");
        assert!(wall_height(5000.0) > obj_height(5000.0));
    }

    /// Water head on an `h`-high wall standing on flat ground at 0, with an
    /// upstream and a downstream neighbour, each given as a water depth.
    /// `up_ground` raises the upstream ground (a wall across a slope).
    fn wall_load(up: f32, on: f32, down: f32, h: f32, up_ground: f32) -> f32 {
        let cells = [idx(10, 10), idx(10, 11), idx(10, 12)];
        let mut floor = vec![0.0; W * D];
        let mut depth = vec![0.0; W * D];
        floor[cells[0]] = up_ground;
        floor[cells[1]] = h;
        depth[cells[0]] = up;
        depth[cells[1]] = on;
        depth[cells[2]] = down;
        wall_head(&cells, &floor, &depth, 0.0)
    }

    #[test]
    fn a_wall_holds_in_a_calm_lake_but_not_with_water_piled_on_one_side() {
        let h = wall_height(1000.0);
        let strength = WALL_STRENGTH * h;
        // Level water over the crest on both sides: no push at all.
        assert_eq!(wall_load(h + 1.0, 1.0, h + 1.0, h, 0.0), 0.0);
        // Water up to ¾ of the wall on one side: it holds.
        assert!(wall_load(h * 0.74, 0.0, 0.0, h, 0.0) <= strength);
        // Past ¾ of the way up, dry on the other side: it starts to give.
        assert!(wall_load(h * 0.8, 0.0, 0.0, h, 0.0) > strength);
        // Water on the other side takes some of the push off.
        assert!(wall_load(h * 0.8, 0.0, h * 0.5, h, 0.0) <= strength);
        // No water anywhere: nothing.
        assert_eq!(wall_load(0.0, 0.0, 0.0, h, 0.0), 0.0);
    }

    #[test]
    fn only_fast_water_over_the_top_scours_a_wall() {
        let (on, beside) = (idx(10, 11), idx(10, 10));
        let cells = [beside, on];
        let mut obstacle = vec![0.0; W * D];
        let mut depth = vec![0.0; W * D];
        obstacle[on] = 10.0;
        depth[on] = 2.0;
        depth[beside] = 2.0;
        let fast = WALL_SCOUR_SPEED + 1.0;
        assert!(wall_overtopped(&cells, &obstacle, &depth, |_| fast), "water racing over the top");
        assert!(!wall_overtopped(&cells, &obstacle, &depth, |_| 0.0), "a calm lake lying over it");
        // Fast water only beside the wall, none on top: not overtopped.
        depth[on] = 0.0;
        assert!(!wall_overtopped(&cells, &obstacle, &depth, |_| fast));
    }

    #[test]
    fn a_wall_across_a_slope_feels_the_full_height_of_the_water() {
        // Upstream ground is half the wall's height up the slope, so the water
        // there is only 0.3·h deep — but it stands 0.8·h up the wall.
        let h = wall_height(1000.0);
        assert!(wall_load(h * 0.3, 0.0, 0.0, h, h * 0.5) > WALL_STRENGTH * h);
    }

    #[test]
    fn storm_starts_light_and_builds_to_the_full_rate() {
        let source = Source::from_config(&builtin_level().source);
        assert_eq!(storm_intensity(0.0, &source), RAIN_START);
        assert_eq!(storm_intensity(RAIN_RAMP_SECS, &source), 1.0);
        assert_eq!(storm_intensity(RAIN_RAMP_SECS * 3.0, &source), 1.0, "stays at full strength");
        let passing = Source { lasts: RAIN_RAMP_SECS * 2.0, ..Source::from_config(&builtin_level().source) };
        assert!(storm_intensity(RAIN_RAMP_SECS * 2.0, &passing) > 0.99);
        assert!((storm_intensity(RAIN_RAMP_SECS * 2.0 + STORM_EASE, &passing) - passing.start).abs() < 1e-5, "it passes");
        let mut prev = 0.0;
        for i in 0..=100 {
            let now = storm_intensity(i as f32 * RAIN_RAMP_SECS / 100.0, &source);
            assert!(now >= prev, "never eases off while building");
            prev = now;
        }
    }

    #[test]
    fn closest_on_segment_clamps_to_ends() {
        let (a, b) = (Vec2::new(0.0, 0.0), Vec2::new(10.0, 0.0));
        // Beside the middle: perpendicular distance, foot of the perpendicular.
        let (d, q) = closest_on_segment(Vec2::new(4.0, 3.0), a, b);
        assert!((d - 3.0).abs() < 1e-5 && q == Vec2::new(4.0, 0.0));
        // Past an end: distance to that endpoint.
        let (d, q) = closest_on_segment(Vec2::new(13.0, 4.0), a, b);
        assert!((d - 5.0).abs() < 1e-5 && q == b);
        // Degenerate (zero-length) wall behaves like a point.
        let (d, _) = closest_on_segment(Vec2::new(3.0, 4.0), a, a);
        assert!((d - 5.0).abs() < 1e-5);
    }

    // --- Water flow -------------------------------------------------------

    /// Run `n` flow iterations on a `w` × `d` grid; returns the accumulated flow.
    fn run_flow(depth: &mut [f32], floor: &[f32], w: usize, d: usize, n: usize) -> Vec<Vec2> {
        let mut flow = vec![Vec2::ZERO; w * d];
        for _ in 0..n {
            flow_iteration(depth, floor, w, d, &mut flow);
        }
        flow
    }

    fn total(depth: &[f32]) -> f32 {
        depth.iter().sum()
    }

    #[test]
    fn flow_conserves_water() {
        // Uneven floor and uneven water on a 4×3 grid: water moves, none is lost.
        let floor = [0.0, 1.0, 2.0, 0.5, 3.0, 0.0, 1.5, 2.0, 0.0, 0.0, 4.0, 1.0];
        let mut depth = [5.0, 0.0, 1.0, 0.0, 0.0, 2.0, 0.0, 0.0, 3.0, 0.0, 0.0, 0.5];
        let before = total(&depth);
        run_flow(&mut depth, &floor, 4, 3, 50);
        assert!((total(&depth) - before).abs() < 1e-3, "water total changed");
    }

    #[test]
    fn flow_never_makes_negative_depth() {
        // A thin film next to a deep drop can't send more than it holds.
        let floor = [10.0, 0.0, 0.0];
        let mut depth = [0.01, 0.0, 0.0];
        run_flow(&mut depth, &floor, 3, 1, 20);
        assert!(depth.iter().all(|&h| h >= 0.0));
    }

    #[test]
    fn flow_levels_out_on_flat_ground() {
        // A column dropped in the middle of a flat 5-cell trough spreads evenly.
        let floor = [0.0; 5];
        let mut depth = [0.0, 0.0, 10.0, 0.0, 0.0];
        run_flow(&mut depth, &floor, 5, 1, 200);
        for h in depth {
            assert!((h - 2.0).abs() < 0.05, "depth {h} not ~2.0");
        }
    }

    #[test]
    fn flow_runs_downhill_and_reports_current() {
        // Water on the high end of a slope ends up mostly at the low end, and
        // the recorded current at the top cell points downhill (+x).
        let floor = [3.0, 2.0, 1.0, 0.0];
        let mut depth = [4.0, 0.0, 0.0, 0.0];
        let flow = run_flow(&mut depth, &floor, 4, 1, 100);
        assert!(depth[3] > depth[0], "low end {} vs high end {}", depth[3], depth[0]);
        assert!(flow[0].x > 0.0 && flow[0].y == 0.0);
    }

    #[test]
    fn obstacle_dams_until_water_reaches_its_crest() {
        // Floor: [pool][wall 5 high][empty]. With the pool surface below the
        // crest, nothing gets past the wall.
        let floor = [0.0, 5.0, 0.0];
        let mut depth = [4.0, 0.0, 0.0];
        run_flow(&mut depth, &floor, 3, 1, 100);
        assert_eq!(depth[2], 0.0, "water leaked past the wall");
        assert!((depth[0] - 4.0).abs() < 1e-5);
    }

    #[test]
    fn obstacle_spills_only_the_overtopping_layer() {
        // Pool surface at 7 against a 5-high wall: only the ~2 units above the
        // crest spill over; the pool keeps (about) the 5 units below it.
        let floor = [0.0, 5.0, 0.0];
        let mut depth = [7.0, 0.0, 0.0];
        run_flow(&mut depth, &floor, 3, 1, 500);
        assert!(depth[2] > 0.5, "nothing spilled over: {:?}", depth);
        assert!(depth[0] >= 5.0 - 1e-3, "pool drained below the crest: {:?}", depth);
    }

    #[test]
    fn crest_water_is_not_dumped_in_one_step() {
        // Regression (session 19): water sitting on top of a block used to see
        // the block's full height as its "gap" and drain to a dry dip in one
        // step. The weir rule only moves the head above the crest, gradually.
        let floor = [0.0, 5.0, 0.0];
        let mut depth = [0.0, 1.0, 0.0];
        run_flow(&mut depth, &floor, 3, 1, 1);
        assert!(depth[1] >= 0.5, "crest drained to {} in one step", depth[1]);
    }

    // --- Waterfalls -------------------------------------------------------

    /// A surface normal tilted `ny` toward +z (the way the surface drops).
    fn tilted(ny: f32) -> Vec3 {
        Vec3::new(0.0, ny, (1.0 - ny * ny).sqrt())
    }

    #[test]
    fn fast_water_down_a_cliff_is_a_fall() {
        // n.y 0.13 / speed 35 downhill: the Waterfall level's cliff, measured in the sim.
        assert!(fall_factor(tilted(0.13), Vec2::new(0.0, 35.0)) > 0.99);
    }

    #[test]
    fn still_water_on_a_steep_face_is_not_a_fall() {
        assert_eq!(fall_factor(tilted(0.13), Vec2::ZERO), 0.0);
    }

    #[test]
    fn fast_water_piling_up_a_block_is_not_a_fall() {
        // Upstream face of a block: steep, fast, but the current runs *uphill*
        // into the face. (Running along its side doesn't count either.)
        assert_eq!(fall_factor(tilted(0.13), Vec2::new(0.0, -35.0)), 0.0);
        assert_eq!(fall_factor(tilted(0.13), Vec2::new(35.0, 0.0)), 0.0);
    }

    #[test]
    fn fast_water_on_flat_ground_is_not_a_fall() {
        assert_eq!(fall_factor(Vec3::Y, Vec2::new(0.0, 45.0)), 0.0);
    }

    #[test]
    fn uphill_cell_steps_against_the_slope() {
        // Surface dropping toward +z → uphill is z - 1; toward -x → uphill is x + 1.
        assert_eq!(uphill_cell(10, 10, tilted(0.13)), (10, 9));
        assert_eq!(uphill_cell(10, 10, Vec3::new(-0.9, 0.3, 0.1)), (11, 10));
        // Clamped at the map edge instead of wrapping.
        assert_eq!(uphill_cell(10, 0, tilted(0.13)), (10, 0));
    }

    #[test]
    fn fall_factor_ramps_smoothly() {
        // Halfway along the steepness and speed ranges → a partial fall, no hard edge.
        let ny = (FALL_STEEP.0 + FALL_STEEP.1) * 0.5;
        let speed = (FALL_SPEED.0 + FALL_SPEED.1) * 0.5;
        let f = fall_factor(tilted(ny), Vec2::new(0.0, speed));
        assert!((f - 0.25).abs() < 1e-3, "{f}");
    }

    // --- Buoyancy ----------------------------------------------------------

    #[test]
    fn light_object_floats_in_deep_water() {
        assert!(is_floating(5.0, 200.0));
    }

    #[test]
    fn heavy_object_grounds_in_shallow_water() {
        // 5000 kg needs depth ≥ 5000 / BUOYANCY to lift off.
        assert!(!is_floating(1.0, 5000.0));
        assert!(is_floating(5000.0 / BUOYANCY + 0.1, 5000.0));
    }

    #[test]
    fn nothing_floats_on_a_dry_cell() {
        assert!(!is_floating(WET, 1.0));
        assert!(!is_floating(0.0, 1.0));
    }

    #[test]
    fn heavier_objects_are_less_mobile() {
        assert_eq!(mobility(REF_WEIGHT / 2.0), 1.0, "mobility is capped at 1");
        assert_eq!(mobility(REF_WEIGHT), 1.0);
        assert!(mobility(500.0) > mobility(5000.0));
    }

    // --- Collision ---------------------------------------------------------

    #[test]
    fn separate_pair_shoves_the_lighter_object_more() {
        let (wa, wb) = (200.0, 2000.0);
        let (pa, pb) = (Vec2::new(0.0, 0.0), Vec2::new(5.0, 0.0));
        let (ca, cb) = separate_pair(pa, wa, pb, wb);
        assert!(ca.length() > cb.length());
        // Pushed in opposite directions along the line between them.
        assert!(ca.x < 0.0 && cb.x > 0.0);
        // Afterwards they're exactly touching: overlap fully removed.
        let min_dist = (obj_footprint(wa) + obj_footprint(wb)) * 0.5;
        assert!(((pa + ca).distance(pb + cb) - min_dist).abs() < 1e-4);
    }

    #[test]
    fn separate_pair_ignores_objects_that_do_not_touch() {
        let far = Vec2::new(100.0, 0.0);
        assert_eq!(separate_pair(Vec2::ZERO, 500.0, far, 500.0), (Vec2::ZERO, Vec2::ZERO));
    }

    /// Regenerate the shipped valley level files from the procedural terrain:
    ///   cargo test generate_valley_level -- --ignored
    /// Ignored by default so a plain `cargo test` never rewrites level assets.
    #[test]
    #[ignore]
    fn generate_valley_level() {
        let level = builtin_level();
        level::write_template("levels/valley.yaml", &level, W, D).unwrap();
    }

    /// Bake a height function out as an editable level (yaml + heightmap PNG).
    fn bake(
        path: &str,
        name: &str,
        h: &dyn Fn(usize, usize) -> f32,
        source: SourceConfig,
        objects: Vec<ObjectConfig>,
    ) {
        bake_with(path, name, h, source, objects, vec![SceneryKind::Trees]);
    }

    /// `bake`, choosing the level's scenery sets.
    fn bake_with(
        path: &str,
        name: &str,
        h: &dyn Fn(usize, usize) -> f32,
        source: SourceConfig,
        objects: Vec<ObjectConfig>,
        scenery: Vec<SceneryKind>,
    ) {
        let heights = (0..W * D).map(|i| h(i % W, i / W)).collect();
        let level = LoadedLevel { name: name.into(), heights, source, objects, scenery, erosion: level::DEFAULT_EROSION, water: None, city: None, goal: None };
        level::write_template(path, &level, W, D).unwrap();
    }

    /// Map a cell x / z to the 0..1 map fraction used by level files.
    fn fx(cx: f32) -> f32 {
        cx / (W - 1) as f32
    }
    fn fz(cz: f32) -> f32 {
        cz / (D - 1) as f32
    }

    /// Regenerate the extra shipped levels (winding river, river delta,
    /// highland lake):
    ///   cargo test generate_extra_levels -- --ignored
    /// Like the valley, these are seeds for hand-editing — the PNGs on disk
    /// are the source of truth at runtime.
    #[test]
    #[ignore]
    fn generate_extra_levels() {
        let mid = (W - 1) as f32 * 0.5;
        let dmax = (D - 1) as f32;

        // --- Winding River: tighter, deeper S-curves than the valley. The
        // current whips around four full bends; light blocks race them, the
        // heavy block grounds at a bend and forces the water over its banks.
        let center = |z: f32| mid + 42.0 * (z * 2.0 * PI * 4.0 / D as f32).sin();
        let winding = |x: usize, z: usize| {
            let slope = (1.0 - z as f32 / dmax) * 55.0;
            let over = ((x as f32 - center(z as f32)).abs() - 6.5).max(0.0);
            slope + (over * over * 0.05).min(60.0) + edge_rim(x, z)
        };
        bake(
            "levels/winding-river.yaml",
            "Winding River",
            &winding,
            SourceConfig { x: fx(center(4.0)), z: fz(4.0), radius: 4, rate: 120.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            vec![
                ObjectConfig { x: fx(center(0.20 * dmax)), z: 0.20, weight: 150.0 },
                ObjectConfig { x: fx(center(0.45 * dmax)), z: 0.45, weight: 800.0 },
                ObjectConfig { x: fx(center(0.65 * dmax)), z: 0.65, weight: 3000.0 },
            ],
        );

        // --- River Delta: one stem meanders down a steep upper valley, then
        // splits into three distributaries fanning across a flat marshy mouth.
        // Banks shrink across the fan, so backed-up water spills between the
        // branches. The heavy block sits right on the split — nudge the flow.
        let split = 0.40; // map fraction where the stem divides
        let main_c = |z: f32| mid + 10.0 * (z * 2.0 * PI / D as f32).sin();
        let stem_end = main_c(split * dmax);
        let targets = [0.16 * (W - 1) as f32, mid, 0.84 * (W - 1) as f32];
        // 0 → just split, 1 → river mouth, smoothstepped so branches peel away gently.
        let fan = move |zf: f32| {
            let t = ((zf - split) / (1.0 - split)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let branch_x = move |k: usize, zf: f32| stem_end + (targets[k] - stem_end) * fan(zf);
        let delta = |x: usize, z: usize| {
            let zf = z as f32 / dmax;
            let slope = 60.0 * (1.0 - zf).powf(1.6); // steep valley, flat fan
            let dist = if zf < split {
                (x as f32 - main_c(z as f32)).abs()
            } else {
                (0..3).map(|k| (x as f32 - branch_x(k, zf)).abs()).fold(f32::MAX, f32::min)
            };
            let s = fan(zf);
            let over = (dist - (9.0 - 3.5 * s)).max(0.0); // branches narrower than the stem
            let bank_max = 55.0 - 37.0 * s; // banks fade out across the fan
            slope + (over * over * 0.045).min(bank_max) + edge_rim(x, z)
        };
        bake(
            "levels/river-delta.yaml",
            "River Delta",
            &delta,
            SourceConfig { x: fx(main_c(4.0)), z: fz(4.0), radius: 5, rate: 140.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            vec![
                ObjectConfig { x: fx(stem_end), z: split, weight: 2500.0 },
                ObjectConfig { x: fx(branch_x(0, 0.75)), z: 0.75, weight: 150.0 },
                ObjectConfig { x: fx(branch_x(2, 0.75)), z: 0.75, weight: 300.0 },
            ],
        );

        // --- Highland Lake: the source fills a deep basin behind a ridge.
        // The only way out is a narrow spill notch — the lake rises to the
        // sill, then pours down a guided runout channel. A heavy block starts
        // as a plug in the notch; floats ride the lake up and out.
        let ridge_z = 0.67 * dmax;
        let lake = |x: usize, z: usize| {
            let (xf, zf) = (x as f32, z as f32);
            let mut h = (1.0 - zf / dmax) * 35.0 + 20.0;
            // Basin: a paraboloid dip, floor well below the spill sill.
            let r2 = (xf - mid).powi(2) + (zf - 0.37 * dmax).powi(2);
            h -= 26.0 * (1.0 - r2 / (38.0f32 * 38.0)).max(0.0);
            // Ridge wall with a notch at the centre — the spillway sill.
            let ridge = 60.0 * (-((zf - ridge_z) / 7.0).powi(2)).exp();
            let notch = 1.0 - 0.92 * (-((xf - mid) / 7.0).powi(2)).exp();
            h += ridge * notch;
            // Runout banks guiding the spill from the notch to the drain.
            if zf > ridge_z {
                let over = ((xf - mid).abs() - 7.0).max(0.0);
                let guide = ((zf - ridge_z) / 30.0).clamp(0.0, 1.0);
                h += (over * over * 0.03).min(25.0) * guide;
            }
            h + edge_rim(x, z)
        };
        bake(
            "levels/highland-lake.yaml",
            "Highland Lake",
            &lake,
            SourceConfig { x: 0.5, z: fz(4.0), radius: 5, rate: 120.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            vec![
                ObjectConfig { x: 0.45, z: 0.32, weight: 150.0 },
                ObjectConfig { x: 0.56, z: 0.40, weight: 300.0 },
                ObjectConfig { x: 0.5, z: fz(ridge_z), weight: 2000.0 },
            ],
        );
    }

    /// Regenerate the cliff levels (waterfall, cascades):
    ///   cargo test generate_cliff_levels -- --ignored
    /// A cliff is just a hard edge in the heightmap — one cell high, the next
    /// one far lower. The weir flux in `step_flow` spills the water over the
    /// lip, and the water mesh stretches from the lip down to the pool below,
    /// which draws the falling sheet for free.
    #[test]
    #[ignore]
    fn generate_cliff_levels() {
        let mid = (W - 1) as f32 * 0.5;
        let dmax = (D - 1) as f32;
        // Smooth 0→1 ramp, used to blend channels and pools into the ground.
        let smooth = |t: f32| {
            let t = t.clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };

        // --- Waterfall: a river crosses a high plateau and pours off a ~60 wu
        // cliff into a plunge pool, then winds down a lower valley to the drain.
        let cliff_z = 0.42 * dmax; // last row of the plateau (the lip)
        let pool_z = cliff_z + 11.0; // centre of the plunge pool
        let upper_c = move |z: f32| mid + 18.0 * (PI * z / cliff_z).sin();
        let lower_c = move |z: f32| mid + 22.0 * (1.5 * PI * (z - cliff_z) / (dmax - cliff_z)).sin();
        let waterfall = |x: usize, z: usize| {
            let (xf, zf) = (x as f32, z as f32);
            let h = if zf <= cliff_z {
                // Plateau: gentle tilt toward the lip, river cut into high banks.
                let base = 95.0 + 12.0 * (1.0 - zf / cliff_z);
                let over = ((xf - upper_c(zf)).abs() - 7.0).max(0.0);
                base + (over * over * 0.05).min(30.0)
            } else {
                // Lower valley: starts ~60 below the lip and slopes to the drain.
                let base = 35.0 * (1.0 - (zf - cliff_z) / (dmax - cliff_z));
                let over = ((xf - lower_c(zf)).abs() - 9.0).max(0.0);
                let bank = (over * over * 0.04).min(35.0);
                // Plunge pool: a bowl at the cliff foot; banks fade out inside it.
                let r = ((xf - mid).powi(2) + (zf - pool_z).powi(2)).sqrt();
                let pool = 1.0 - smooth(r / 16.0);
                base + bank * (1.0 - pool) - 18.0 * pool
            };
            h.max(0.0) + edge_rim(x, z)
        };
        bake(
            "levels/waterfall.yaml",
            "Waterfall",
            &waterfall,
            SourceConfig { x: fx(upper_c(4.0)), z: fz(4.0), radius: 5, rate: 120.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            vec![
                ObjectConfig { x: fx(upper_c(0.20 * dmax)), z: 0.20, weight: 150.0 },
                ObjectConfig { x: fx(upper_c(0.34 * dmax)), z: 0.34, weight: 300.0 },
                ObjectConfig { x: fx(lower_c(0.80 * dmax)), z: 0.80, weight: 2500.0 },
            ],
        );

        // --- Cascades: four terraces stepping down ~25 wu each. Every lip has
        // a notch on alternating sides, so the stream zig-zags across the map,
        // dropping into a small pool at the foot of each fall.
        let edges = [0.0, 0.28 * dmax, 0.50 * dmax, 0.72 * dmax, dmax]; // terrace boundaries (rows)
        let bases = [100.0, 72.0, 44.0, 16.0]; // height at each terrace's lip
        let xs = [0.5, 0.33, 0.67, 0.33, 0.5].map(|f| f * (W - 1) as f32); // stream x at each boundary
        let cascades = |x: usize, z: usize| {
            let (xf, zf) = (x as f32, z as f32);
            let k = (0..4).rev().find(|&k| zf >= edges[k]).unwrap_or(0);
            let t = (zf - edges[k]) / (edges[k + 1] - edges[k]); // 0 at the foot, 1 at the lip
            let base = bases[k] + 5.0 * (1.0 - t); // slight tilt toward the lip
            // Channel bends from where the last fall landed over to this lip's notch.
            let c = xs[k] + (xs[k + 1] - xs[k]) * smooth(t);
            let over = ((xf - c).abs() - 6.0).max(0.0);
            let bank = (over * over * 0.05).min(22.0);
            // Small plunge pool just below each fall (not on the top terrace).
            let pool = if k > 0 {
                let r = ((xf - xs[k]).powi(2) + (zf - edges[k] - 5.0).powi(2)).sqrt();
                1.0 - smooth(r / 9.0)
            } else {
                0.0
            };
            (base + bank * (1.0 - pool) - 8.0 * pool).max(0.0) + edge_rim(x, z)
        };
        bake(
            "levels/cascades.yaml",
            "Cascades",
            &cascades,
            SourceConfig { x: fx(xs[0]), z: fz(4.0), radius: 5, rate: 120.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            vec![
                ObjectConfig { x: fx(xs[1]), z: 0.24, weight: 150.0 },
                ObjectConfig { x: fx(xs[2]), z: 0.47, weight: 300.0 },
                ObjectConfig { x: fx(xs[3]), z: 0.69, weight: 2000.0 },
            ],
        );
    }

    /// Lumpy ground, roughly 0..1, at map fraction `p` (0..1 across the map).
    /// Domain warping: the noise is read at a position that is itself pushed
    /// around by noise, so hills bend, pinch and wander instead of lining up
    /// in rows. A ridged layer (noise folded at its midpoint) adds sharp
    /// crests — the saddles and lips water has to find its way over.
    fn rough_ground(p: Vec2) -> f32 {
        let q = p * 4.0;
        let warp = Vec2::new(
            surround::fbm(q + Vec2::new(5.2, 1.3)),
            surround::fbm(q + Vec2::new(-8.3, 2.8)),
        ) - 0.5;
        let r = q + warp * 3.0;
        let hills = surround::fbm(r);
        let ridge = 1.0 - (surround::fbm(r * 1.7 + Vec2::new(31.0, 7.0)) - 0.5).abs() * 2.0;
        hills + 0.3 * ridge.powi(3)
    }

    /// Badlands: no carved channel at all, just a lumpy, gently tilted land.
    /// Shared by the generator and the pit-count test.
    fn badlands_height(x: usize, z: usize) -> f32 {
        let p = Vec2::new(x as f32 / (W - 1) as f32, z as f32 / (D - 1) as f32);
        let tilt = 30.0 * (1.0 - p.y); // just enough that the water drifts toward the drain overall
        tilt + 110.0 * rough_ground(p) + edge_rim(x, z)
    }

    /// Town in Peril: the same lumpy land, milder, with a town on a flat
    /// terrace in a low pocket near the front. A shallow gully leads from the
    /// spring straight into the pocket. Partway down, a side gully peels off
    /// toward the drain behind a low saddle — dam the main gully below the
    /// fork and the water backs up over the saddle and around the town.
    const TOWN_Z: f32 = 0.70; // map fraction of the town square (centred left/right)
    const FORK_Z: f32 = 0.38; // where the side gully leaves the main one
    const BYPASS_END_X: f32 = 0.86; // map fraction where the side gully meets the drain
    const TOWN_RATE: f32 = 60.0; // a gentler storm than most levels: the gullies can carry it

    /// Main gully centre (cells) at row `z`: wiggles from the spring to the town.
    fn town_gully_x(z: f32) -> f32 {
        let mid = (W - 1) as f32 * 0.5;
        mid + 26.0 * (PI * z / (TOWN_Z * (D - 1) as f32)).sin()
    }

    /// Side gully centre (cells) at row `z` (only meaningful below the fork).
    fn town_bypass_x(z: f32) -> f32 {
        let dmax = (D - 1) as f32;
        let fork = FORK_Z * dmax;
        // √t: leaves the main gully almost sideways, so the two split cleanly.
        let t = ((z - fork) / (dmax - fork)).clamp(0.0, 1.0).sqrt();
        town_gully_x(fork) + (BYPASS_END_X * (W - 1) as f32 - town_gully_x(fork)) * t
    }

    fn town_height(x: usize, z: usize) -> f32 {
        let (xf, zf) = (x as f32, z as f32);
        let dmax = (D - 1) as f32;
        let mid = (W - 1) as f32 * 0.5;
        let p = Vec2::new(xf / (W - 1) as f32, zf / dmax);
        let (town_z, fork) = (TOWN_Z * dmax, FORK_Z * dmax);
        // A trough's cross-section: `depth` at its centre line, fading out over ~`width` cells.
        let trough = |dist: f32, width: f32| (-(dist / width).powi(2)).exp();

        // The land tilts toward the drain, then drops off an escarpment below
        // the town — so the town sits on a shelf, well above the drain.
        let tilt = |zf: f32| {
            let t = zf / dmax;
            35.0 * (1.0 - t) + 45.0 * (1.0 - smoothstep(TOWN_Z + 0.1, 0.97, t))
        };
        let mut h = tilt(zf) + 45.0 * rough_ground(p);

        // Main gully: spring → town. Damp the bumps inside it so no stray lump
        // turns the water away before it reaches the town.
        if zf <= town_z {
            let g = trough((xf - town_gully_x(zf)).abs(), 16.0);
            h = h * (1.0 - 0.5 * g) - 22.0 * g;
        }
        // Side gully: fork → drain. Shallow at the fork (that's the saddle the
        // dammed water has to top), full depth a little further on.
        if zf >= fork {
            let b = trough((xf - town_bypass_x(zf)).abs(), 16.0);
            let saddle = ((zf - fork) / 30.0).clamp(0.0, 1.0);
            h = h * (1.0 - 0.5 * b) - 30.0 * saddle * b;
        }
        // The town's pocket: flat terrace (buildable) with a soft edge.
        let r = Vec2::new(xf - mid, zf - town_z).length();
        let flat = 1.0 - smoothstep(22.0, 40.0, r);
        let floor = tilt(town_z) - 8.0; // below where the gully arrives — the water pools in town
        h = h * (1.0 - flat) + floor * flat;
        // A low ridge below the town holds the water in the pocket — the
        // town floods before the water finds its way on to the drain.
        let below = (-((zf - town_z - 30.0) / 7.0).powi(2)).exp();
        let across = 1.0 - smoothstep(50.0, 75.0, (xf - mid).abs());
        h += 14.0 * below * across;

        h.max(0.0) + edge_rim(x, z)
    }

    /// Fraction of the town's terrace (within 20 cells of the square) that the
    /// water reaches in `secs` of storm on `terrain`.
    fn town_wet_share(terrain: &[f32], secs: f32) -> f32 {
        let dmax = (D - 1) as f32;
        let source = Source { x: town_gully_x(6.0).round() as usize, z: 6, radius: 5, rate: TOWN_RATE, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 };
        let wet = predict_wet(terrain, &source, secs);
        let square = Vec2::new((W - 1) as f32 * 0.5, TOWN_Z * dmax);
        let terrace: Vec<usize> = (0..W * D)
            .filter(|&i| Vec2::new((i % W) as f32, (i / W) as f32).distance(square) < 20.0)
            .collect();
        terrace.iter().filter(|&&i| wet[i]).count() as f32 / terrace.len() as f32
    }

    /// The Town in Peril puzzle works: left alone, the storm floods the town;
    /// a dam across the main gully just below the fork turns the water down
    /// the side gully and the town stays dry.
    #[test]
    fn town_floods_unless_the_gully_is_dammed() {
        let open: Vec<f32> = (0..W * D).map(|i| town_height(i % W, i / W)).collect();
        let flooded = town_wet_share(&open, 90.0);
        assert!(flooded > 0.5, "undammed, the town should flood (wet share {flooded})");

        // A dam ~30 high (a heavy block is 28) across the gully below the fork.
        let dam_z = FORK_Z * (D - 1) as f32 + 28.0;
        let mut dammed = open.clone();
        for z in (dam_z as usize)..(dam_z as usize + 5) {
            let c = town_gully_x(z as f32);
            for x in (c - 15.0) as usize..=(c + 15.0) as usize {
                dammed[idx(x, z)] += 30.0;
            }
        }
        let saved = town_wet_share(&dammed, 90.0);
        assert!(saved < 0.1, "dammed, the town should stay dry (wet share {saved})");
    }

    /// Regenerate the rough-country levels (badlands, town in peril):
    ///   cargo test generate_rough_levels -- --ignored
    /// Water fills each hollow until it finds the lowest lip, then spills on to
    /// the next — so where it ends up is only clear once it gets there.
    #[test]
    #[ignore]
    fn generate_rough_levels() {
        // The spring sits on the highest ground in the back quarter of the
        // map, so the water has a choice of slopes to run down from the start.
        let back = D / 4;
        let (sx, sz) = (12..W - 12)
            .flat_map(|x| (8..back).map(move |z| (x, z)))
            .max_by(|a, b| badlands_height(a.0, a.1).total_cmp(&badlands_height(b.0, b.1)))
            .unwrap();
        bake_with(
            "levels/badlands.yaml",
            "Badlands",
            &badlands_height,
            SourceConfig { x: fx(sx as f32), z: fz(sz as f32), radius: 5, rate: 130.0, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            vec![
                ObjectConfig { x: 0.30, z: 0.45, weight: 150.0 },
                ObjectConfig { x: 0.62, z: 0.55, weight: 300.0 },
                ObjectConfig { x: 0.45, z: 0.75, weight: 1000.0 },
            ],
            vec![SceneryKind::Trees, SceneryKind::Ruins],
        );

        bake_with(
            "levels/town-in-peril.yaml",
            "Town in Peril",
            &town_height,
            SourceConfig { x: fx(town_gully_x(6.0)), z: fz(6.0), radius: 5, rate: TOWN_RATE, map_rain: 0.0, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            vec![ObjectConfig { x: fx(town_gully_x(0.2 * (D - 1) as f32)), z: 0.2, weight: 150.0 }],
            vec![SceneryKind::Trees, SceneryKind::City],
        );
    }

    /// Monsoon: rain falls everywhere, so the land is a catchment. Hillsides
    /// shed into two side valleys that join a winding main valley; down it sit
    /// MONSOON_PONDS, each a bowl that fills, spills over its downhill lip and
    /// feeds the next, on to the drain. A steeper tilt than the badlands keeps
    /// the water moving once it's out of the ponds.
    const MONSOON_PONDS: [f32; 3] = [0.32, 0.55, 0.78]; // map-fraction z of each pond's centre
    const MONSOON_POND_R: f32 = 24.0; // pond radius (cells)

    /// Main valley centre (cells) at row `z`.
    fn monsoon_valley_x(z: f32) -> f32 {
        let mid = (W - 1) as f32 * 0.5;
        mid + 35.0 * (1.6 * PI * z / (D - 1) as f32).sin()
    }

    fn monsoon_height(x: usize, z: usize) -> f32 {
        let (xf, zf) = (x as f32, z as f32);
        let (wmax, dmax) = ((W - 1) as f32, (D - 1) as f32);
        let p = Vec2::new(xf / wmax, zf / dmax);
        let trough = |dist: f32, width: f32| (-(dist / width).powi(2)).exp();

        // How much each valley cuts in here (0 = none, 1 = on its centre line).
        let main = trough((xf - monsoon_valley_x(zf)).abs(), 20.0) * smoothstep(0.05, 0.2, p.y);
        let mut side = 0.0f32;
        for (corner_x, join) in [(0.12 * wmax, 0.45), (0.88 * wmax, 0.62)] {
            // From a back corner, curving in to meet the main valley at `join`.
            let join_z = join * dmax;
            if zf <= join_z {
                let t = zf / join_z;
                let cx = corner_x + (monsoon_valley_x(join_z) - corner_x) * t * t;
                side = side.max(trough((xf - cx).abs(), 14.0) * smoothstep(0.0, 0.15, t));
            }
        }
        // 50 of base keeps the cuts near the drain above 0. The bumps are
        // smoothed out in the valleys so no stray lump turns the water aside.
        let bumps = 40.0 * rough_ground(p) * (1.0 - 0.7 * main.max(side));
        let mut h = 50.0 + 70.0 * (1.0 - p.y) + bumps - 22.0 * main - 16.0 * side;

        // Ponds: bowls sunk into the valley floor.
        for pz in MONSOON_PONDS {
            let c = Vec2::new(monsoon_valley_x(pz * dmax), pz * dmax);
            let r = Vec2::new(xf, zf).distance(c);
            h -= 18.0 * (1.0 - smoothstep(0.5 * MONSOON_POND_R, MONSOON_POND_R, r));
        }

        h.max(0.0) + edge_rim(x, z)
    }

    /// Each Monsoon pond holds water: its centre is lower than every cell on a
    /// ring around it, so rain running in has to fill it before spilling on.
    /// And the land still falls toward the drain overall.
    #[test]
    fn monsoon_ponds_hold_water_and_the_land_drains() {
        let t: Vec<f32> = (0..W * D).map(|i| monsoon_height(i % W, i / W)).collect();
        let dmax = (D - 1) as f32;
        for pz in MONSOON_PONDS {
            let (cx, cz) = (monsoon_valley_x(pz * dmax), pz * dmax);
            let bottom = t[idx(cx.round() as usize, cz.round() as usize)];
            let lip = (0..64)
                .map(|k| {
                    let a = k as f32 / 64.0 * TAU;
                    let (x, z) = (cx + a.cos() * MONSOON_POND_R, cz + a.sin() * MONSOON_POND_R);
                    t[idx(x.round() as usize, z.round() as usize)]
                })
                .fold(f32::MAX, f32::min);
            assert!(lip > bottom + 3.0, "pond at z={pz} should hold water (bottom {bottom}, lowest lip {lip})");
        }
        let row_mean = |z: usize| (0..W).map(|x| t[idx(x, z)]).sum::<f32>() / W as f32;
        assert!(row_mean(D / 8) > row_mean(D - 1 - D / 8) + 30.0, "monsoon should slope down toward the drain");
    }

    /// Regenerate Monsoon:
    ///   cargo test generate_monsoon_level -- --ignored
    /// No spring — `rate: 0` — the storm rains on the whole map (`map_rain`).
    #[test]
    #[ignore]
    fn generate_monsoon_level() {
        let dmax = (D - 1) as f32;
        let at = |z: f32| fx(monsoon_valley_x(z * dmax));
        bake_with(
            "levels/monsoon.yaml",
            "Monsoon",
            &monsoon_height,
            SourceConfig { x: at(0.3), z: 0.3, radius: 5, rate: 0.0, map_rain: 0.6, start: crate::level::DEFAULT_START, ramp: crate::level::DEFAULT_RAMP, lasts: 0.0 },
            vec![
                ObjectConfig { x: at(0.22), z: 0.22, weight: 150.0 },
                ObjectConfig { x: at(0.44), z: 0.44, weight: 300.0 },
                ObjectConfig { x: at(0.67), z: 0.67, weight: 1000.0 },
            ],
            vec![SceneryKind::Trees, SceneryKind::Ruins],
        );
    }

    /// Count "pits": cells lower than all 8 neighbours. Each one is a hollow
    /// water must fill before it can move on.
    fn count_pits(t: &[f32]) -> usize {
        let mut pits = 0;
        for z in 1..D - 1 {
            for x in 1..W - 1 {
                let h = t[idx(x, z)];
                let lowest = (-1i32..=1)
                    .flat_map(|dz| (-1i32..=1).map(move |dx| (dx, dz)))
                    .filter(|&d| d != (0, 0))
                    .all(|(dx, dz)| t[idx((x as i32 + dx) as usize, (z as i32 + dz) as usize)] > h);
                pits += lowest as usize;
            }
        }
        pits
    }

    /// The badlands really are bumpy: plenty of hollows for water to pool in
    /// (the valley's smooth stream bed has none), and still downhill overall
    /// so it reaches the drain eventually.
    #[test]
    fn badlands_is_full_of_hollows() {
        let t: Vec<f32> = (0..W * D).map(|i| badlands_height(i % W, i / W)).collect();
        let valley: Vec<f32> = (0..W * D).map(|i| terrain_height(i % W, i / W)).collect();
        assert_eq!(count_pits(&valley), 0, "the smooth valley should have no hollows");
        let pits = count_pits(&t);
        assert!(pits >= 8, "badlands should be full of hollows, found {pits}");
        let row_mean = |z: usize| (0..W).map(|x| t[idx(x, z)]).sum::<f32>() / W as f32;
        assert!(row_mean(D / 8) > row_mean(D - 1 - D / 8), "badlands should slope down toward the drain");
    }

    /// The built-in valley round-trips through the level template format: the
    /// heights baked to PNG come back (within 16-bit quantisation) on load.
    #[test]
    fn test_builtin_level_round_trip() {
        let dir = std::env::temp_dir().join("bluerush_flood_test");
        let path = dir.join("valley.yaml");
        let level = builtin_level();
        level::write_template(path.to_str().unwrap(), &level, W, D).unwrap();
        let loaded = level::load(path.to_str().unwrap(), W, D).unwrap();
        assert_eq!(loaded.objects.len(), level.objects.len());
        let max_err = level
            .heights
            .iter()
            .zip(&loaded.heights)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_err < 0.01, "max height error after round trip: {max_err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pump_moves_water_without_making_or_losing_any() {
        let mut depth = vec![2.0, 4.0, 0.0, 0.0, 0.0];
        let moved = pump_step(&mut depth, &[0, 1], &[3, 4], 3.0);
        assert!((moved - 3.0).abs() < 1e-5);
        assert!((depth.iter().sum::<f32>() - 6.0).abs() < 1e-5, "total water unchanged");
        assert_eq!(depth[3], depth[4], "the outlet cells share it evenly");
        // Each intake cell gave the same half of what it held.
        assert!((depth[0] - 1.0).abs() < 1e-5 && (depth[1] - 2.0).abs() < 1e-5);
    }

    #[test]
    fn a_pump_cant_take_more_than_the_intake_holds() {
        let mut depth = vec![1.0, 0.5, 0.0];
        let moved = pump_step(&mut depth, &[0, 1], &[2], 100.0);
        assert!((moved - 1.5).abs() < 1e-5);
        assert!(depth[0].abs() < 1e-6 && depth[1].abs() < 1e-6, "drained dry, not negative");
        assert!((depth[2] - 1.5).abs() < 1e-5);
    }

    #[test]
    fn a_dry_pump_moves_nothing() {
        let mut depth = vec![0.0, 0.0, 3.0];
        assert_eq!(pump_step(&mut depth, &[0, 1], &[2], 10.0), 0.0);
        assert_eq!(depth, vec![0.0, 0.0, 3.0]);
    }

    #[test]
    fn pump_patches_are_clipped_to_the_map() {
        assert_eq!(patch_cells(W / 2, D / 2, PUMP_R).len(), ((2 * PUMP_R + 1) as usize).pow(2));
        assert_eq!(patch_cells(0, 0, PUMP_R).len(), ((PUMP_R + 1) as usize).pow(2), "corner keeps only on-map cells");
    }
}

