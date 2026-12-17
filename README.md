# Quarry

Pick a piece of a Minecraft world on a map and get a finished Blender file: textured, lit, with a sky and cameras.

![A village exported with Quarry and rendered in Cycles](docs/village.png)

## Start

Needs a recent Rust (made with 1.96), Blender (tested with 5.2), and a Minecraft version that has been started at least once. Block models and textures come from your own game files; nothing is downloaded.

```
git clone https://github.com/doormatgfx/quarry
cd quarry
cargo build --release
target/release/quarry
```

Your browser opens with the map. Worlds from the official launcher, Prism, MultiMC, PolyMC, Modrinth and CurseForge are found by themselves, and anything else can be opened by path: a world folder, a server folder, or a `.zip` of either. Zips are read in place, without unpacking. Worlds opened by path stay in the list.

1. Draw a rectangle, circle or lasso, or click a structure marker to select exactly that structure.
2. Drag the two lines in the side view to set the bottom and top.
3. Press **3D preview** to check it, then **Export**, then **Open in Blender**.

Quarry only reads worlds. Close a world in the game first if you want the latest changes included.

## Map

- **Surface**, **Height** and **Biomes** views. Zoom in far enough and every block shows its real texture.
- **Cut away above** slices the world at a height, which shows caves, mines and the Nether.
- **G** searches every structure in the world, or jumps to coordinates.
- Keys: `R` rectangle, `C` circle, `L` lasso, `H` move, `+` `-` zoom, `Esc` clear.

### Server worlds

The separate `world_nether` and `world_the_end` folders of Bukkit, Spigot and Paper servers show up as dimensions of the same world. Players are marked where they logged out, by name if the server recorded it, and can be searched with **G**. If a zip holds several worlds the largest is opened; add the folder to the path for another one, as in `/path/backup.zip/creative`.

The first time a large world is opened, the map is drawn in the background. You can use it meanwhile.

## What ends up in Blender

- Grass, leaves and water in their biome colours, and the same random block rotations as in the game.
- Animated water, lava, fire and portals. Torches, lava and other light blocks glow and get lamps.
- One object per layer (terrain, plants, water, glass, lights, builds), or split by block type or chunk.
- A perspective camera framed on the selection, and an isometric one.
- Optional animations: a turntable, or the selection building itself block by block.
- Resource packs, including LabPBR normal and specular maps.

Select the **Quarry Controls** object and open its custom properties to change the whole scene at once. All of them can be animated.

| Control | Does |
| --- | --- |
| `time` | Time of day, 0 to 24. Moves sun and moon and changes the sky |
| `glow` | Brightness of light blocks |
| `autumn` | Turns leaves and grass to autumn colours |
| `snow` | Covers whatever is open to the sky |
| `wetness` | Rain-soaked surfaces with puddles |
| `water` | From the game's flat water to clear, refracting water |

The file opens set to EEVEE. Cycles gives the better picture, above all for water.

## Other programs

Tick **GLB** to also get a `.glb` for Unity, Godot, Unreal or the web. It has textures, biome colours and glow, but not the controls, lamps or animations.

If Quarry cannot run Blender itself, export a **scene folder**, install the add-on (`quarry addon` writes the zip) and use *File > Import > Quarry scene*.

## Command line

```
quarry worlds
quarry export "My World" --from=100,50,-200 --to=260,120,-40 --time 17 --glb
quarry export "My World" --from=0,-40,0 --to=120,20,120 --without terrain,water --hide "*_ore"
```

`quarry export --help` lists everything. A path to a world or zip works in place of the name.

## Limits

- Worlds saved before Minecraft 1.13 are not supported. Open them once in a newer version.
- Mobs, item frames, paintings and armour stands are left out. So are banner patterns, the text on signs, dragon heads and copper golem statues.
- Mod blocks with ordinary block models work. Mod blocks drawn by code do not, and are listed after an export.
- Sides where the selection cuts through the ground are closed, and caves deep inside are skipped to save faces. Both can be turned off.

Map tiles are cached in your user cache folder under `quarry`, which can be deleted at any time.

## Licence

[MIT](LICENSE). Quarry is not affiliated with Mojang or Microsoft, and contains none of the game's files.
