# Levels — edit the terrain in an image editor, not in code

A level is a pair of files in `levels/`:

| File | What it is |
|------|------------|
| `<name>.yaml` | Level metadata: which heightmap to use, how tall it is, where the water source sits, and any starting objects. |
| `<name>.png` | A **grayscale heightmap**. Black = lowest ground, white = highest. This *is* the terrain — the game lifts it into 3D at load. |

`config.yaml` picks which level the game plays:

```yaml
level: levels/valley.yaml
```

If that file doesn't exist, the game writes an editable template there on
first run (generated from the built-in valley terrain), so you always have a
working starting point to modify.

## Editing the terrain

Open the level's `.png` in any image editor (Preview, GIMP, Photoshop,
Aseprite, …) and paint:

- **Darker = lower.** Paint a dark line and water will find and follow it.
- **Lighter = higher.** Paint bright borders to wall water in.
- The image can be **any size** — it is smoothly resampled onto the game's
  300×300 simulation grid at load (`MAP_SCALE` × 150). A 300×300 image is 1 pixel per cell;
  bigger images just give you more comfortable brushwork.
- 8-bit or 16-bit grayscale both work (the shipped templates are 16-bit for
  smooth slopes; 8-bit gives 256 height steps, which is usually fine).
- Color images also load — they're converted to luminance — but authoring in
  grayscale is much easier to reason about.

Things to keep in mind when sculpting:

- **The front edge of the map (bottom row of the image) is the drain** —
  water that reaches it runs off. Give your terrain a downhill path toward it
  if you want a flowing stream; wall it off with a bright row if you want the
  map to fill up like a basin.
- The image's top row is the **back** of the map (where the camera initially
  looks toward); left/right in the image are left/right in the world.
- Soft gradients (use a blur or soft brush) make natural slopes; hard edges
  make cliffs. Water pours off a cliff as a waterfall — the water surface
  stretches from the lip down to the ground below (see the Waterfall level).

## The yaml

```yaml
name: Valley
heightmap: valley.png   # PNG path, relative to this yaml file
height_scale: 160.0     # world height of a pure-white pixel (black = 0)
water: valley-water.png # optional: water already there at the start (black = dry)
water_scale: 12.0       # …and its depth at a pure-white pixel
source:                 # where water enters the map
  x: 0.59               # 0.0 = left edge … 1.0 = right edge
  z: 0.03               # 0.0 = back edge … 1.0 = front edge (the drain)
  radius: 5             # source patch radius in cells at 150×150 (× MAP_SCALE in-game)
  rate: 110.0           # water depth added per second (0 = no stream from the cloud)
  start: 0.25           # optional: the storm's strength when the level loads, 0..1 (default 0.25)
  ramp: 45.0            # optional: seconds until it reaches full strength (default 45)
  lasts: 115.0          # optional: seconds until the storm passes and eases back to `start` (default: never)
  map_rain: 0.6         # optional: depth/sec rained on EVERY cell of the map (default 0 = off)
objects:                # starting blocks (optional)
  - { x: 0.71, z: 0.50, weight: 4000.0 }   # heavy — dams the stream
  - { x: 0.31, z: 0.34, weight: 150.0 }    # light — washes away
scenery: [trees, city]  # scenery sets (optional — default [trees], [] = bare land)
erosion: 0.15           # optional: how easily water wears the ground away (0 = never, 1 = loose soil)
```

**Scenery sets** dress the land automatically from the terrain shape — you
don't place them by hand:

| Set | Where it goes |
|-----|---------------|
| `trees` | Groves on the grassland (above the sand line, gentle slopes); pines take over higher up. |
| `city` | One grid town on the flattest, lowest dry ground — a floodplain town. Skipped if the level has no room for at least a handful of buildings. |
| `ruins` | Up to four broken foundations with columns and rubble, spread over gentle hills. |

The same terrain always gives the same layout. The **SCENERY** buttons in the
toolbar toggle each set live. For now scenery is decoration — water flows
through it.

**A planned city.** For more than a small town, add a `city:` section and the
`city` set builds this instead:

```yaml
city:                     # positions are fractions of the map, like everything else
  x: [0.20, 0.80]         # left and right edges of the ground it may cover
  z: [0.54, 0.90]         # back and front edges
  downtown: [0.58, 0.70]  # x, z of the towers; flats around them, houses further out
  bridges: [0.62, 0.78]   # rows (z) where a street may cross the river
  cars: 36                # optional: how many cars drive around (default 36)
```

Streets follow the river's bends, and the town's edge is ragged: `x` and `z` are
the most it may cover, not a box it fills. A street is only built where the
ground is gentle enough and it can be reached from downtown, and a few are left
out on purpose. Ground that lies between banks and joins up
with the source is drawn as a gravel riverbed.

Each `bridges` row gets a bridge. Its piers stand in the river and block some of
the flow. The deck hangs clear until the water rises to it; then the current
wears it out, and a section also falls if a pier under it is swept away.

Cars drive the streets and bridges, and turn round at deep water, a fallen bridge
or a block or wall in the road. Water about 1.3 deep lifts them, and from then on
they go where it takes them.
Streets are painted on the land, so they wash away with it.

**A goal.** Add this and the level can be won or lost:

```yaml
goal:
  save: 0.85   # share of the buildings that must still stand...
  time: 195.0  # ...this many seconds in
```

A panel shows the time left and what has survived. Falling below the share loses
at once. Turning the storm off (WAVE) or toggling scenery makes it practice until
you press R. It counts buildings, so the level needs the `city` set.

**Erosion.** Fast, shallow water digs up the ground, carries the soil along and
drops it where it slows down; banks cut too steep slump. `erosion` sets how soft
the ground is. The default (0.15) is firm: a big flood scars the land but the
level keeps its shape. At 1 a dam of earth washes out within a minute of water
going over it (see the Earth Dam level). Cliffs you paint (steeper than about
53°) are rock and never wear, ground under walls, blocks and buildings is
shielded — but the water digs hard right beside them, and whatever loses the
soil around its foot collapses. R puts the land back. Dirt the player pours is always loose,
whatever the level's `erosion`.

Water that is digging runs brown, and clears again downstream — so mud shows you
where the ground is going.

**Starting water.** `water` is a second grayscale PNG, painted like the heightmap,
that says how deep the water stands when the level starts (and after R). Leave
it out for dry land. If you change the land under it the water simply finds its
new level when you play. River City's was made by letting its river run for four
minutes.

**Map-wide rain.** Set `map_rain` and the storm rains on the whole map, not
just the cloud's patch: rain runs off the hills, gathers in the valleys and
fills the hollows. The cloud becomes a see-through layer high over the map
(it fades out if you fly the camera above it) and raindrops fall everywhere.
Set `rate: 0` as well for rain only — the source's `x`/`z` then do nothing.
Every cell is wet, so the water sim does more work than on a stream level.

All positions are **fractions of the map (0.0–1.0)**, so a level is
independent of both the image size and the simulation grid resolution.
Weights use the same scale as the in-game buttons (200–5000 kg); an object's
size, height, and damming power all follow from its weight.

## Shipped levels

Switch in-game with the **LEVEL** dropdown at the top of the toolbar (it
lists every `.yaml` in the levels directory), or set the startup level with
`level:` in `config.yaml`. Switching resets the water and restores the
level's starting objects:

| Level | File | What happens |
|-------|------|--------------|
| Valley | `levels/valley.yaml` | The original meandering stream bed (the default). A light / medium / heavy block trio sits in the channel. |
| Winding River | `levels/winding-river.yaml` | Four tight S-bends with steep banks — the current whips around the corners. A 3000 kg block grounds at a bend and forces the river over its banks. |
| River Delta | `levels/river-delta.yaml` | A steep upper valley splits into three distributaries fanning across a flat marshy mouth. A 2500 kg block sits right on the split — erase or move it to redirect which branches run. |
| Highland Lake | `levels/highland-lake.yaml` | The source fills a deep basin behind a ridge; the only exit is a narrow spill notch. Watch the lake rise to the sill and pour down the runout — a 2000 kg block starts as a plug in the notch. |
| Waterfall | `levels/waterfall.yaml` | A river crosses a high plateau and pours off a ~60-unit cliff into a plunge pool, then winds down a lower valley. Light blocks ride the river over the edge; a 2500 kg block dams the lower river. |
| Cascades | `levels/cascades.yaml` | Four terraces, each ~25 units lower. The stream zig-zags across the map, dropping off a notch at alternating ends of each step into a small pool. A 2000 kg block sits on the third step. |
| Badlands | `levels/badlands.yaml` | No channel at all — lumpy, domain-warped noise terrain full of hollows and saddles. The spring sits on the highest hill at the back; the water fills each hollow until it finds the lowest lip, then spills on. You can't tell where it'll go until it gets there. |
| Monsoon | `levels/monsoon.yaml` | No spring — rain falls on the whole map (`map_rain`). Hillsides shed into two side valleys that join a winding main valley; three ponds down it fill, spill over their lips and feed the next, on to the drain. Three blocks sit in the main valley for the runoff to carry. |
| Town in Peril | `levels/town-in-peril.yaml` | A puzzle. A town sits in a low pocket on a shelf, and the gully from the spring runs straight into it — left alone, the town floods in about a minute and a half. Partway down, a side gully splits off to the drain behind a low saddle: dam the main gully just below the fork (a heavy block or two) and the water turns aside. |
| River City | `levels/river-city.yaml` | A city on both banks of a river. The river is already running when you start. A storm breaks far upstream, and after about a minute the river begins to climb its banks; at around a minute and a half it spills into the streets. Save 85% of the buildings until the storm has passed, 3:15 in. Left alone, the city is lost at about 2:20. |

## Making a new level

1. Copy `levels/valley.yaml` + `levels/valley.png` to a new name, or just
   point `config.yaml` at a path that doesn't exist yet and run the game once
   to get a fresh template.
2. Paint the PNG, tweak the yaml.
3. Set `level:` in `config.yaml` to your new yaml and run. Errors (missing or
   unreadable files) are printed to the console and the game falls back to
   the built-in valley.

## Regenerating the shipped levels

The committed level files are baked from generator functions in
`src/flood.rs` (`terrain_height` for the valley; the `generate_extra_levels` and
`generate_cliff_levels`, `generate_rough_levels` and `generate_monsoon_level` tests for the rest; River City's is in `src/city.rs`). To re-bake after changing them:

```sh
cargo test generate_valley_level -- --ignored
cargo test generate_extra_levels -- --ignored
cargo test generate_cliff_levels -- --ignored
cargo test generate_rough_levels -- --ignored
cargo test generate_monsoon_level -- --ignored
cargo test generate_river_city_level -- --ignored   # ~20 s: it lets the river settle
```

Hand-edits to the PNGs survive until you re-run these — the generators are
seeds, the files on disk are the source of truth at runtime.
