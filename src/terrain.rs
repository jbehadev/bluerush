//! The land — ground heights, its mesh, and the ground-cover material.
//!
//! `Terrain` owns the height of every grid cell. It remembers how the level
//! looked when it loaded (`original`), so R can put the land back, and the
//! height range at load, so the sand/grass bands stay put while the ground
//! itself changes shape.
//!
//! `Terrain` can change on any frame, so its change detection does NOT mean "a new level was
//! loaded". Systems that care about that watch `Source`, which only a level switch writes.

use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, PrimitiveTopology};
use bevy::pbr::{ExtendedMaterial, MaterialExtension};
use bevy::prelude::*;
use bevy::render::render_resource::{AsBindGroup, ShaderType};
use bevy::shader::ShaderRef;

use crate::city::{BLOCK, ROAD_HALF};
use crate::flood::{half, idx, linear_vec4, smoothstep, CELL, D, W};

// Ground cover (see src/shaders/terrain.wesl).
pub(crate) const GROUND_SAND_LINE: f32 = 0.18; // fraction of the height range below which ground is sand
const GROUND_ROCK_SLOPE: f32 = 0.6; // normal.y below this (≈ 53° and steeper) is bare rock
const GROUND_GRAIN: f32 = 0.10; // strength of the fine light/dark surface grain
const BARE_SOIL: (f32, f32) = (0.3, 1.5); // ground moved this far (up or down): grass starts to go → all bare soil
const MESH_FRAMES: u32 = 6; // a changing ground is redrawn every this many frames (~10×/sec)

/// The ground: one height per grid cell.
#[derive(Resource)]
pub(crate) struct Terrain {
    /// Ground height right now.
    pub(crate) height: Vec<f32>,
    /// Ground height as the level loaded it.
    pub(crate) original: Vec<f32>,
    /// Lowest and highest `original` height: what the ground colours are scaled to.
    pub(crate) min: f32,
    pub(crate) max: f32,
    pub(crate) paving: Paving,
}

impl Terrain {
    pub(crate) fn new(height: Vec<f32>) -> Self {
        let min = height.iter().copied().fold(f32::INFINITY, f32::min);
        let max = height.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        Terrain { original: height.clone(), height, min, max, paving: Paving::default() }
    }

    /// Put the land back the way the level loaded it.
    pub(crate) fn restore(&mut self) {
        self.height.copy_from_slice(&self.original);
    }

    /// Where height `h` sits in the level's range, 0..1 (picks sand or grass).
    pub(crate) fn fraction(&self, h: f32) -> f32 {
        height_fraction(h, self.min, self.max)
    }
}

/// Handle of the terrain mesh, kept so a level switch can rebuild it in place.
#[derive(Resource)]
pub(crate) struct TerrainMesh(pub(crate) Handle<Mesh>);

/// Handle of the decorative land around the map (see `surround.rs`), rebuilt
/// with the terrain so it always continues the current level's edge.
#[derive(Resource)]
pub(crate) struct SurroundMesh(pub(crate) Handle<Mesh>);

/// The terrain's material: StandardMaterial lighting plus a fragment shader
/// that paints ground cover — sand, grass, rock — by height, slope and noise.
pub(crate) type TerrainMaterial = ExtendedMaterial<StandardMaterial, TerrainExt>;

#[derive(Asset, AsBindGroup, TypePath, Debug, Clone)]
pub(crate) struct TerrainExt {
    #[uniform(100)]
    settings: TerrainSettings,
}

/// GPU-side layout must match `struct TerrainSettings` in terrain.wesl.
#[derive(ShaderType, Debug, Clone)]
pub(crate) struct TerrainSettings {
    wet_sand: Vec4,
    sand: Vec4,
    grass: Vec4,
    dry_grass: Vec4,
    rock: Vec4,
    soil: Vec4,
    /// x = street spacing, y = half a street's width (both world units)
    streets: Vec4,
    /// x = sand line, y = rock slope, z = grain strength, w = unused
    params: Vec4,
}

impl MaterialExtension for TerrainExt {
    fn fragment_shader() -> ShaderRef {
        "embedded://BlueRush/shaders/terrain.wesl".into()
    }
}

/// The ground-cover material, shared by the map and the surround land.
pub(crate) fn ground_material() -> TerrainMaterial {
    TerrainMaterial {
        base: StandardMaterial { perceptual_roughness: 0.95, ..default() },
        extension: TerrainExt {
            settings: TerrainSettings {
                wet_sand: linear_vec4(Color::srgb(0.55, 0.45, 0.32)),
                sand: linear_vec4(Color::srgb(0.80, 0.68, 0.48)),
                grass: linear_vec4(Color::srgb(0.30, 0.46, 0.20)),
                dry_grass: linear_vec4(Color::srgb(0.56, 0.55, 0.30)),
                rock: linear_vec4(Color::srgb(0.47, 0.43, 0.39)),
                streets: Vec4::new(BLOCK as f32 * CELL, ROAD_HALF, 0.0, 0.0),
                soil: linear_vec4(Color::srgb(0.41, 0.30, 0.20)),
                params: Vec4::new(GROUND_SAND_LINE, GROUND_ROCK_SLOPE, GROUND_GRAIN, 0.0),
            },
        },
    }
}

/// Where `h` sits in `min..max`, as 0..1. A flat level (no range) is all 0.
pub(crate) fn height_fraction(h: f32, min: f32, max: f32) -> f32 {
    if max - min < 1e-3 { 0.0 } else { ((h - min) / (max - min)).clamp(0.0, 1.0) }
}

/// Terrain surface normal at grid cell (x, z), from its neighbours' heights.
pub(crate) fn terrain_normal(t: &[f32], x: usize, z: usize) -> Vec3 {
    let hl = t[idx(x.saturating_sub(1), z)];
    let hr = t[idx((x + 1).min(W - 1), z)];
    let hu = t[idx(x, z.saturating_sub(1))];
    let hd = t[idx(x, (z + 1).min(D - 1))];
    Vec3::new(hl - hr, 2.0 * CELL, hu - hd).normalize()
}

/// Terrain height at fractional cell (cx, cz), blended from the four corners
/// around it — so a tree between grid points sits on the ground, not above it.
pub(crate) fn ground_at(t: &[f32], cx: f32, cz: f32) -> f32 {
    let x0 = (cx.floor() as usize).min(W - 2);
    let z0 = (cz.floor() as usize).min(D - 2);
    let (fx, fz) = (cx - x0 as f32, cz - z0 as f32);
    let top = t[idx(x0, z0)] * (1.0 - fx) + t[idx(x0 + 1, z0)] * fx;
    let bottom = t[idx(x0, z0 + 1)] * (1.0 - fx) + t[idx(x0 + 1, z0 + 1)] * fx;
    top * (1.0 - fz) + bottom * fz
}

/// The parts of the ground mesh that depend on its heights: positions, normals and UVs.
fn surface(t: &Terrain) -> (Vec<[f32; 3]>, Vec<[f32; 3]>, Vec<[f32; 2]>) {
    let off = half();
    let mut positions = vec![[0.0f32; 3]; W * D];
    let mut normals = vec![[0.0f32, 1.0, 0.0]; W * D];
    // UV_0 isn't a texture coordinate: x carries the height as 0 (lowest) .. 1
    // (highest) of this level's range, so terrain.wesl can put sand low and
    // grass high on any heightmap. y is how bare erosion has left the ground,
    // as 0 .. -1 (the surround land uses y > 0 for its own purpose).
    let mut uvs = vec![[0.0f32; 2]; W * D];
    for z in 0..D {
        for x in 0..W {
            let i = idx(x, z);
            let h = t.height[i];
            positions[i] = [x as f32 * CELL - off, h, z as f32 * CELL - off];
            normals[i] = terrain_normal(&t.height, x, z).to_array();
            uvs[i] = [t.fraction(h), -smoothstep(BARE_SOIL.0, BARE_SOIL.1, (h - t.original[i]).abs())];
        }
    }
    (positions, normals, uvs)
}

/// A city's streets, for the ground shader to paint; empty without a city. Both
/// lists have one entry per grid cell.
#[derive(Default)]
pub(crate) struct Paving {
    /// Red: a street running down the map is here; green: one running across;
    /// blue: a paved block; alpha: gravel in the riverbed.
    pub(crate) paint: Vec<[f32; 4]>,
    /// Where the cell lies in the street grid (world units). The streets are the
    /// lines where x or y is a multiple of the spacing, however they curve.
    pub(crate) grid: Vec<[f32; 2]>,
}

/// Build the ground mesh (full grid, slope-shaded normals).
pub(crate) fn build_terrain_mesh(t: &Terrain) -> Mesh {
    let mut indices: Vec<u32> = Vec::with_capacity((W - 1) * (D - 1) * 6);
    for z in 0..D - 1 {
        for x in 0..W - 1 {
            let v00 = idx(x, z) as u32;
            let v10 = idx(x + 1, z) as u32;
            let v01 = idx(x, z + 1) as u32;
            let v11 = idx(x + 1, z + 1) as u32;
            indices.extend_from_slice(&[v00, v01, v11, v00, v11, v10]);
        }
    }
    let (positions, normals, uvs) = surface(t);
    let mut mesh = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::default());
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, uvs);
    if !t.paving.paint.is_empty() {
        mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, t.paving.paint.clone());
        mesh.insert_attribute(Mesh::ATTRIBUTE_UV_1, t.paving.grid.clone());
    }
    mesh.insert_indices(Indices::U32(indices));
    mesh
}

/// Redraw the ground after its heights change — at most every MESH_FRAMES
/// frames, since soil moves slowly and the mesh is big. `stale` remembers a
/// change that is still waiting its turn.
pub(crate) fn update_terrain_mesh(
    terrain: Res<Terrain>,
    handle: Res<TerrainMesh>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut stale: Local<bool>,
    mut frames: Local<u32>,
) {
    *stale |= terrain.is_changed();
    *frames += 1;
    if !*stale || *frames < MESH_FRAMES {
        return;
    }
    let Some(mut mesh) = meshes.get_mut(handle.0.id()) else { return };
    let (positions, normals, uvs) = surface(&terrain);
    mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, positions);
    mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, normals);
    mesh.insert_attribute(Mesh::ATTRIBUTE_UV_0, uvs);
    *stale = false;
    *frames = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_puts_the_land_and_its_colours_back() {
        let start: Vec<f32> = (0..W * D).map(|i| (i % 11) as f32).collect();
        let mut t = Terrain::new(start.clone());
        let colour = t.fraction(5.0);
        t.height[7] = -40.0;
        assert_eq!(t.fraction(5.0), colour, "digging must not recolour the rest of the map");
        t.restore();
        assert_eq!(t.height, start);
    }

    #[test]
    fn height_fraction_spans_the_level_range() {
        assert_eq!(height_fraction(10.0, 10.0, 50.0), 0.0);
        assert_eq!(height_fraction(50.0, 10.0, 50.0), 1.0);
        assert_eq!(height_fraction(30.0, 10.0, 50.0), 0.5);
        // A flat level has no range: everything is "lowest" (sand), not NaN.
        assert_eq!(height_fraction(7.0, 7.0, 7.0), 0.0);
    }
}
