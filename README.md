# Quarry

Pick a piece of a Minecraft world on a map and get a finished Blender file: textured, lit, with a sky and cameras.

![A village exported with Quarry and rendered in Cycles](docs/village.png)

## Start

Needs a recent Rust (made with 1.96), Blender (tested with 5.2), and a Minecraft version that has been started at least once. Block models and textures come from your own game files. Nothing is downloaded, unless you ask for players' own skins.

```
git clone https://github.com/doormatgfx/quarry
cd quarry
cargo build --release
target/release/quarry
```

Your browser opens with the map. Worlds from the official launcher, Prism, MultiMC, PolyMC, Modrinth and CurseForge are found by themselves, and anything else can be opened by path: a world folder, a server folder, or a `.zip` of either. Zips are read in place, without unpacking. Worlds opened by path stay in the list.

1. Draw a rectangle, circle or lasso, or click a structure marker to select exactly that structure.
2. Drag the two lines in the side view to set the bottom and top.
3. Press **3D preview** to check it, then **Export**, then **Open in Blender**, or render a picture straight from the page.

Quarry only reads worlds. Close a world in the game first if you want the latest changes included.

## Map

- **Surface**, **Height**, **Biomes** and **Activity** views. Zoom in far enough and every block shows its real texture.
- **Activity** colours every chunk by the time players have spent in it, from minutes to hundreds of hours. The busiest places get a marker; click one to select that base.
- **Cut away above** slices the world at a height, which shows caves, mines and the Nether. The heights suggested for a selection follow it.
- **G** searches every structure in the world, or jumps to coordinates.
- **Icons** hides every marker at once, for a clean map.
- Keys: `R` rectangle, `C` circle, `L` lasso, `H` move, `F` far-off spots, `I` icons, `+` `-` zoom, `Esc` clear.

### Far-off spots

Walking or flying leaves a trail of visited chunks. A place that players visited with untouched land all around it was reached some other way, usually a teleport. **F** lists those places with a picture of each, sorted by how many chests are there, how long players stayed, or how far out it is. Click one, or leaf through with the arrow keys, and the map goes there and selects it, deep enough to include chests below the ground.

Chests, barrels and shulker boxes are counted unless they still hold the untouched loot of a structure, so a base shows up even when it is underground or was only visited for a minute. Turn off **Only places cut off from the rest** to add far bases that a trail does lead to.

The first time, the whole world has to be read, which took half a minute for a server world of 6,700 region files. After that the list opens at once.

### Server worlds

The separate `world_nether` and `world_the_end` folders of Bukkit, Spigot and Paper servers show up as dimensions of the same world. Players are marked where they logged out, by name if the server recorded it, and can be searched with **G**. If a zip holds several worlds the largest is opened; add the folder to the path for another one, as in `/path/backup.zip/creative`.

The first time a large world is opened, the map is drawn in the background. You can use it meanwhile.

## People and creatures

Three layers bring the world to life. Each can be switched off under **Keep**.

- **Players** stand where they logged out, in their armour, with a name tag. They wear the default skin unless you tick **Download players' own skins**, which fetches them from Mojang. That is the only time Quarry goes online, and it needs `curl`.
- **Creatures**: farm animals, pets, horses, villagers, golems and most monsters, with their colours, coats, sizes and armour.
- **Details**: armour stands in their pose, item frames with what is in them, paintings, boats and minecarts, the text on signs, and banners with their patterns.

Anything Quarry has no model for is listed after the export.

## Shots

In the 3D preview, fly with `WASD` and `Q` `E`, and press `C` or **Save this view**. The bright frame shows what the picture will hold.

- One saved view becomes the camera the Blender file opens through.
- Several become a camera that flies through them in order. **Play** shows the flight in the preview first.
- After an export, **Render picture** and **Render film** give a `.png` or an `.mp4` next to the `.blend`, without opening Blender. Without saved views the film is a turn around the selection.

## Looks

One click under **Look** restyles the whole scene. In Blender the same menu is in the Quarry tab of the sidebar, so a look can be changed after the fact.

| Look | Gives |
| --- | --- |
| Natural | As in the game, with real light |
| Miniature | Tilt-shift: a sliver is sharp and the rest blurs, like a model on a table |
| Clay model | One matte material, so only the shapes speak |
| Blueprint | White lines on blue, one line per block edge |
| Misty dawn | Low sun through mist that hangs in the valleys |
| Rain | Falling rain, wet ground and puddles |
| Snowfall | Falling flakes and a white blanket on everything under open sky |

Rain and snow fall when the animation plays.

## Live link

Keep Blender open next to the map and send selections straight into it.

1. Install the add-on once: `quarry addon` writes the zip, or download it from the page.
2. In Blender, open the sidebar (`N`), go to the **Quarry** tab and press **Connect**.
3. On the map, press **Send to Blender**, or tick **Follow the selection** and every change arrives by itself.

The new selection replaces the old one in place. Cameras, changes to materials, the controls and the look stay as you left them. The link only talks to Quarry on your own computer.

## What ends up in Blender

- Grass, leaves and water in their biome colours, and the same random block rotations as in the game.
- Animated water, lava, fire and portals.
- Light from every torch, lantern, campfire, glowstone and other light block, each with its own lamp in the flame, its own colour and the reach it has in the game. Glowing blocks that touch share a lamp, and so does a pool of lava. It shows best at night: set the hour to 21 or so. Past 2,000 lamps, the ones closest together are joined.
- One object per layer (terrain, plants, water, glass, lights, builds), or split by block type or chunk.
- A real sky for the hour: blue at noon, gold and red when the sun is low, stars and a moon at night, with the game's flat clouds drifting across. The file opens in late afternoon light, which gives long shadows.
- The finishing a lens gives: haze over the distance, a glow around the sun, torches and lava, and darker corners. It is a compositor setup called **Quarry Film**, shown when you look through the camera.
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
| `fog` | Mist that catches the light |
| `clay` | Fades every material to plain clay |
| `blueprint` | Fades the scene to a line drawing |
| `clouds` | How much of the sky is covered. At 1 the sky closes and the sun goes soft |
| `haze` | How much the distance fades towards the sky |
| `bloom` | Glow around the sun, lights and glints |
| `vignette` | How dark the corners are |

The file opens set to EEVEE. Cycles gives the better picture, above all for water. At night among hundreds of lamps, EEVEE is much slower when you render from Blender yourself than with Quarry's **Render picture**, which prepares the shadows of leaves and plants first.

## Large selections

A selection can be up to 16,384 blocks a side. Anything wider than 768 blocks is worked through in pieces of 512 blocks, one region file at a time, and written straight to disk, so Quarry itself stays around 1 GB of memory however much you select. In Blender each layer then arrives as one object per piece (`Terrain x-3 z1`), gathered in a collection per layer.

Faces are kept to what the picture needs:

- Neighbouring faces that are exactly alike are joined: the same texture, turned the same way, with the same tint. So are level water, and things stacked on each other such as kelp stalks and walls of glass panes. The render is the same, pixel for pixel. `--separate` keeps every block face on its own.
- **Merge flat areas into large faces** goes one step further for grass, dirt, sand, stone and the like, which the game turns or mirrors at random block by block. The Blender material makes those turns instead, so whole flat areas become one face. It looks the same, though a given block may be turned another way than in the game. It is switched on by itself for selections that are worked in pieces. A GLB has no such material, so there a merged surface repeats its texture unturned.

Measured on a Minecraft 1.16 server world, on an 8-core machine with 32 GB of memory and a 12 GB graphics card. A picture is timed from starting Blender to the finished file, with the memory it takes:

| Selection | Blocks | Faces | Export to .blend | .blend | A 1080p picture |
| --- | --- | --- | --- | --- | --- |
| 1024 × 1024 | 68 million | 2.3 million (6.0 million unjoined) | 3 s | 95 MB | EEVEE: 16 s, 2 GB. Cycles: 31 s, 3 GB |
| 2048 × 2048 | 272 million | 9.6 million | 7 s | 407 MB | EEVEE: 23 s, 5 GB. Cycles: 36 s, 7 GB |
| 4096 × 4096 | 1.1 billion | 37.5 million | 29 s | 1.5 GB | EEVEE: 2 min, 18 GB |

From there on Blender is the limit, not Quarry. Opening a file takes about 200 MB per million faces, a Cycles render about 750 MB per million, so the 4096 × 4096 piece renders with EEVEE but not with Cycles on 32 GB. For a close shot inside a huge scene, tick **Render > Simplify > Culling > Camera Cull** in Blender: the pieces are marked for it, and Cycles then loads only those near the view. Pieces off camera no longer cast shadows into the picture, which is why it is off to begin with.

The 3D preview and GLB export still hold everything in memory at once; the preview stops at about 1.6 million columns (1,260 × 1,260 blocks).

## Other programs

Switch on **For other programs** to also get a `.glb` for Unity, Godot, Unreal or the web. It has textures, biome colours and glow, but not the controls, lamps or animations.

If Quarry cannot run Blender itself, export a **scene folder**, install the add-on (`quarry addon` writes the zip) and use *File > Import > Quarry scene*.

## Command line

```
quarry worlds
quarry export "My World" --from=100,50,-200 --to=260,120,-40 --time 17 --glb
quarry export "My World" --from=0,-40,0 --to=120,20,120 --without terrain,water --hide "*_ore"
quarry export "My World" --from=100,50,-200 --to=260,120,-40 --look dawn --skins
```

`quarry export --help` lists everything. A path to a world or zip works in place of the name.

## Limits

- Worlds saved before Minecraft 1.13 are not supported. Open them once in a newer version.
- Not every creature has a model yet: bats, bees, turtles, fish, dolphins, foxes, pandas and the newer mobs are left out and listed after the export. Rabbits and magma cubes are only drawn with textures from before the 2025 redraw. Creatures stand in a neutral pose.
- Things indoors and underground (item frames, armour stands, villagers in houses) follow the same rule as blocks: with **Hide caves nobody can see** ticked, they are left out.
- Sign text uses the game's own font for plain Latin letters; other alphabets and hanging signs are skipped. Dragon heads and copper golem statues are left out.
- A film is rendered frame by frame and takes minutes: at 1080p, a piece of 1536 × 1024 blocks needs about 3 seconds a frame with EEVEE and 7 with Cycles. Lower the size or keep to **Quick (EEVEE)** for a draft.
- Mod blocks with ordinary block models work. Mod blocks drawn by code do not, and are listed after an export.
- Sides where the selection cuts through the ground are closed, and caves deep inside are skipped to save faces. Both can be turned off.
- Along the edge of a selection, treetops whose trunk is outside it are removed. Further in, leaves and logs that hang in the air are kept as they are.

Map tiles are cached in your user cache folder under `quarry`, which can be deleted at any time.

## Licence

[MIT](LICENSE). Quarry is not affiliated with Mojang or Microsoft, and contains none of the game's files. The page uses the Red Hat Text and Red Hat Display typefaces, © The Red Hat Project Authors, under the [SIL Open Font License 1.1](web/fonts/OFL.txt).
