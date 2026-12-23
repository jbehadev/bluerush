//! The beach ball — a light, bouncy object that floats on anything.
//!
//! It's a `FloatObject` like the blocks, so placing, erasing and bumping into
//! things work the same way, but it moves by its own rules: it falls and
//! bounces, rolls down dry slopes, rides the current, and never dams the water.

use bevy::mesh::VertexAttributeValues;
use bevy::prelude::*;

use crate::flood::{cell_of, half, idx, FloatObject, Obstacle, Paused, Water, CELL, DT, WET};
use crate::terrain::{ground_at, terrain_normal, Terrain};

pub(crate) const BALL_WEIGHT: f32 = 1.0; // kg; objects this light are beach balls
pub(crate) const BALL_SIZE: f32 = 6.0; // diameter (the lightest block is 9 wide)
const DROP: f32 = 30.0; // a new ball falls from this high, to show off its bounce
const GRAVITY: f32 = 90.0; // world units/sec² (light and floaty: it's full of air)
const BOUNCE: f32 = 0.6; // share of its speed it keeps bouncing off the ground…
const BOUNCE_WATER: f32 = 0.35; // …and off water
const SETTLE_SPEED: f32 = 10.0; // landing slower than this doesn't bounce
const BALL_DRAFT: f32 = 0.8; // how deep it sits in the water
const ROLL_DRAG: f32 = 0.99; // share of its speed left after each frame of rolling
const FLOW_GRIP: f32 = 0.1; // how fast it picks up the current's speed
const MAX_SPEED: f32 = 120.0; // under a cell per frame, so it can't jump through a wall
const STEP_UP: f32 = 2.0; // it rolls over things this high and bounces off anything taller
const SPIN_AFLOAT: f32 = 0.3; // turns this much as fast floating as it would rolling

pub(crate) fn is_ball(weight: f32) -> bool {
    weight <= BALL_WEIGHT
}

#[derive(Component, Default)]
pub(crate) struct Ball {
    fall: f32, // vertical speed, up positive
    turn: Quat,
}

#[derive(Resource)]
struct BallAssets {
    mesh: Handle<Mesh>,
    material: Handle<StandardMaterial>,
}

pub struct BallPlugin;

impl Plugin for BallPlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(Startup, setup_ball).add_systems(
            Update,
            (
                dress_ball,
                move_balls.run_if(resource_exists::<Water>).run_if(|paused: Res<Paused>| !paused.0),
            ),
        );
    }
}

fn setup_ball(mut commands: Commands, mut meshes: ResMut<Assets<Mesh>>, mut materials: ResMut<Assets<StandardMaterial>>) {
    commands.insert_resource(BallAssets {
        mesh: meshes.add(striped_ball()),
        // White, so the stripes' own colours show; smooth like vinyl.
        material: materials.add(StandardMaterial { perceptual_roughness: 0.35, ..default() }),
    });
}

/// A ball of diameter 1 with coloured panels running pole to pole and white caps.
fn striped_ball() -> Mesh {
    const PANELS: usize = 6;
    let colours = [
        Color::srgb(0.90, 0.12, 0.12),
        Color::srgb(0.97, 0.97, 0.95),
        Color::srgb(0.10, 0.35, 0.85),
        Color::srgb(0.98, 0.80, 0.10),
        Color::srgb(0.97, 0.97, 0.95),
        Color::srgb(0.10, 0.65, 0.30),
    ]
    .map(|c| c.to_linear().to_f32_array());
    let mut mesh = Sphere::new(0.5).mesh().uv(PANELS as u32 * 5, 16);
    // Give every triangle its own corners, so each can be one flat colour. (The
    // normals are copied along, so the ball is still lit as a smooth sphere.)
    mesh.duplicate_vertices();
    let Some(VertexAttributeValues::Float32x3(corners)) = mesh.attribute(Mesh::ATTRIBUTE_POSITION) else {
        return mesh;
    };
    let mut paint = Vec::with_capacity(corners.len());
    for tri in corners.chunks_exact(3) {
        let mid = tri.iter().map(|&c| Vec3::from(c)).sum::<Vec3>() / 3.0;
        // Bevy's sphere has its poles on Z.
        let around = (mid.y.atan2(mid.x) / std::f32::consts::TAU).rem_euclid(1.0);
        let cap = mid.z.abs() > 0.485;
        let colour = if cap { colours[1] } else { colours[(around * PANELS as f32) as usize % PANELS] };
        paint.extend([colour; 3]);
    }
    mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, paint);
    mesh
}

/// Drop a new ball above `pos`.
pub(crate) fn spawn_ball(commands: &mut Commands, terrain: &[f32], water: &Water, pos: Vec2) {
    let (x, z) = cell_of(pos);
    let y = terrain[idx(x, z)] + water.depth[idx(x, z)] + DROP;
    commands.spawn((
        FloatObject { pos, vel: Vec2::ZERO, weight: BALL_WEIGHT, y },
        Ball::default(),
        Transform::from_xyz(pos.x, y + BALL_SIZE / 2.0, pos.y).with_scale(Vec3::splat(BALL_SIZE)),
        Visibility::default(),
    ));
}

/// Give new balls their looks.
fn dress_ball(mut commands: Commands, assets: Res<BallAssets>, new: Query<Entity, Added<Ball>>) {
    for ball in &new {
        commands.entity(ball).try_insert((Mesh3d(assets.mesh.clone()), MeshMaterial3d(assets.material.clone())));
    }
}

fn move_balls(
    terrain: Res<Terrain>,
    obstacle: Res<Obstacle>,
    water: Res<Water>,
    mut balls: Query<(&mut FloatObject, &mut Ball, &mut Transform)>,
) {
    for (mut obj, mut ball, mut tf) in &mut balls {
        ball_step(&mut obj, &mut ball, &terrain.height, &obstacle.0, &water);
        tf.rotation = ball.turn; // flood's `sync_objects` places it
    }
}

/// One frame of a ball's life.
fn ball_step(obj: &mut FloatObject, ball: &mut Ball, terrain: &[f32], obstacle: &[f32], water: &Water) {
    // What it rests on at `p`: the ground (or roof), or the water over it.
    let floor = |p: Vec2| {
        let (x, z) = cell_of(p);
        let i = idx(x, z);
        let ground = ground_at(terrain, (p.x + half()) / CELL, (p.y + half()) / CELL) + obstacle[i];
        let afloat = water.depth[i] > WET;
        let lift = if afloat { (water.depth[i] - BALL_DRAFT).max(0.0) } else { 0.0 };
        (ground + lift, afloat, i)
    };
    let (rest, afloat, i) = floor(obj.pos);

    // Up and down: fall, then bounce or settle.
    ball.fall -= GRAVITY * DT;
    obj.y += ball.fall * DT;
    let landed = obj.y <= rest;
    if landed {
        // Eased, so it bobs up with rising water instead of jumping.
        obj.y += (rest - obj.y) * 0.3;
        let keep = if afloat { BOUNCE_WATER } else { BOUNCE };
        ball.fall = if ball.fall < -SETTLE_SPEED { -ball.fall * keep } else { 0.0 };
    }

    // Sideways: the current carries it, or it rolls downhill.
    if landed {
        if afloat {
            obj.vel = obj.vel.lerp(water.current(i), FLOW_GRIP);
        } else {
            let n = terrain_normal(terrain, cell_of(obj.pos).0, cell_of(obj.pos).1);
            obj.vel = (obj.vel + Vec2::new(n.x, n.z) * GRAVITY * DT) * ROLL_DRAG;
        }
    }
    obj.vel = obj.vel.clamp_length_max(MAX_SPEED);

    // Move one axis at a time, bouncing back off anything too tall to roll over.
    let bound = half() - CELL;
    for axis in [Vec2::X, Vec2::Y] {
        let to = obj.pos + obj.vel * axis * DT;
        let blocked = {
            let (x, z) = cell_of(to);
            let j = idx(x, z);
            j != i && obstacle[j] > 0.0 && floor(to).0 > obj.y + STEP_UP
        };
        if blocked {
            obj.vel -= obj.vel * axis * (1.0 + BOUNCE);
        } else {
            obj.pos = to.clamp(Vec2::splat(-bound), Vec2::splat(bound));
        }
    }

    // Turn as a rolling ball would: about the level axis square to its path.
    let axis = Vec3::new(obj.vel.y, 0.0, -obj.vel.x).normalize_or_zero();
    if axis != Vec3::ZERO {
        let grip = if landed && afloat { SPIN_AFLOAT } else { 1.0 };
        let angle = obj.vel.length() * DT / (BALL_SIZE / 2.0) * grip;
        ball.turn = (Quat::from_axis_angle(axis, angle) * ball.turn).normalize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flood::{D, W};

    fn water(depth: f32, flow: Vec2) -> Water {
        Water::uniform(depth, flow)
    }

    fn ball_at(y: f32) -> (FloatObject, Ball) {
        (FloatObject { pos: Vec2::ZERO, vel: Vec2::ZERO, weight: BALL_WEIGHT, y }, Ball::default())
    }

    #[test]
    fn a_dropped_ball_bounces_then_settles() {
        let (land, open, dry) = (vec![10.0; W * D], vec![0.0; W * D], water(0.0, Vec2::ZERO));
        let (mut o, mut b) = ball_at(10.0 + DROP);
        let (mut landed, mut rebound) = (false, 0.0f32);
        for _ in 0..600 {
            ball_step(&mut o, &mut b, &land, &open, &dry);
            landed |= o.y <= 10.5;
            if landed {
                rebound = rebound.max(o.y - 10.0);
            }
        }
        assert!(rebound > 3.0 && rebound < DROP, "bounced {rebound} high");
        assert!((o.y - 10.0).abs() < 0.2, "came to rest at {}", o.y);
    }

    #[test]
    fn it_floats_and_rides_the_current() {
        let (land, open) = (vec![10.0; W * D], vec![0.0; W * D]);
        let river = water(5.0, Vec2::new(0.5, 0.0));
        let (mut o, mut b) = ball_at(10.0); // starts on the bed: it pops up
        for _ in 0..120 {
            ball_step(&mut o, &mut b, &land, &open, &river);
        }
        assert!((o.y - (15.0 - BALL_DRAFT)).abs() < 0.3, "floats at {}", o.y);
        assert!(o.pos.x > 20.0, "drifted only {}", o.pos.x);
    }

    #[test]
    fn it_rolls_downhill_and_bounces_off_a_wall() {
        // Falls toward +z.
        let land: Vec<f32> = (0..W * D).map(|i| (D - i / W) as f32).collect();
        let mut wall = vec![0.0; W * D];
        let (_, row) = cell_of(Vec2::new(0.0, 60.0));
        for x in 0..W {
            wall[idx(x, row)] = 20.0;
        }
        let (mut o, mut b) = ball_at(land[idx(W / 2, D / 2)]);
        let mut furthest = 0.0f32;
        let mut bounced = false;
        for _ in 0..600 {
            ball_step(&mut o, &mut b, &land, &wall, &water(0.0, Vec2::ZERO));
            furthest = furthest.max(o.pos.y);
            bounced |= o.vel.y < 0.0;
        }
        assert!(furthest > 40.0, "rolled only {furthest}");
        assert!(bounced && furthest < 60.0, "went through the wall: {furthest}");
    }

    #[test]
    fn every_stripe_colour_is_on_the_ball() {
        let mesh = striped_ball();
        let Some(VertexAttributeValues::Float32x4(c)) = mesh.attribute(Mesh::ATTRIBUTE_COLOR) else { panic!("unpainted") };
        assert_eq!(c.len(), mesh.count_vertices());
        let distinct: std::collections::HashSet<_> = c.iter().map(|c| c.map(f32::to_bits)).collect();
        assert_eq!(distinct.len(), 5); // red, blue, yellow, green, white
    }
}
