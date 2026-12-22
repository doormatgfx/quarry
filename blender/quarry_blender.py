"""Quarry for Blender.

Two lives in one file:
  * an add-on (File > Import > Quarry scene, and a Quarry tab in the sidebar)
  * a script Quarry runs headless to turn a scene folder into a .blend:
      blender --background --python quarry_blender.py -- <scene folder> <out.blend>
"""

bl_info = {
    "name": "Quarry",
    "author": "Quarry",
    "version": (0, 1, 0),
    "blender": (4, 2, 0),
    "location": "File > Import > Quarry scene; 3D View > Sidebar > Quarry",
    "description": "Import Minecraft scenes cut out with Quarry",
    "category": "Import-Export",
}

import json
import math
import os
import queue
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor

import bpy
import numpy as np

CONTROLS = "Quarry Controls"

# name, default, min, max, help
KNOBS = [
    ("time", 10.0, 0.0, 24.0, "Time of day in hours. Moves the sun and recolours the sky"),
    ("glow", 1.0, 0.0, 10.0, "Brightness of torches, lava and other light blocks"),
    ("autumn", 0.0, 0.0, 1.0, "Turn leaves and grass to autumn colours. Evergreens stay green"),
    ("snow", 0.0, 0.0, 1.0, "Cover everything under open sky with snow"),
    ("wetness", 0.0, 0.0, 1.0, "Rain-soaked surfaces and puddles under open sky"),
    ("water", 0.35, 0.0, 1.0, "From flat game water (0) to clear, refracting water (1)"),
    ("fog", 0.0, 0.0, 1.0, "Mist that hangs low and catches the sunlight"),
    ("clay", 0.0, 0.0, 1.0, "Everything as one matte clay model"),
    ("blueprint", 0.0, 0.0, 1.0, "A drawing in white lines on blue"),
    ("clouds", 0.4, 0.0, 1.0, "How much of the sky the game's flat clouds cover"),
    ("haze", 0.35, 0.0, 1.0, "Air between the camera and the distance: far things fade towards the sky"),
    ("bloom", 0.4, 0.0, 2.0, "Glow around the sun, torches, lava and bright glints, as a lens gives"),
    ("vignette", 0.3, 0.0, 1.0, "Darker corners, which pull the eye to the middle"),
]
FILM = ("haze", "bloom", "vignette")  # knobs of the finished picture, not of the materials
AIR = FILM + ("clouds",)  # none of these reach the block shader

# One-click styles: knob values, and what else the scene needs for them.
LOOKS = {
    "natural": ("Natural", {}),
    "miniature": ("Miniature", {"dof": True}),
    "clay": ("Clay model", {"clay": 1.0}),
    "blueprint": ("Blueprint", {"blueprint": 1.0, "haze": 0.0, "bloom": 0.2, "vignette": 0.0}),
    "dawn": ("Misty dawn", {"time": 7.1, "fog": 0.42, "clouds": 0.25}),
    "rain": ("Rain", {"wetness": 0.9, "fog": 0.3, "weather": "rain", "clouds": 1.0, "bloom": 0.3}),
    "snow": ("Snowfall", {"snow": 1.0, "fog": 0.2, "weather": "snow", "clouds": 1.0, "bloom": 0.3}),
}


def report(p):
    print(f"QUARRY {p:.3f}", flush=True)


# --------------------------------------------------------------- node helpers


class Nodes:
    """Terse node building: every call returns an output socket."""

    def __init__(self, tree):
        self.t = tree
        self.x = -1400

    def add(self, kind, **props):
        n = self.t.nodes.new(kind)
        for k, v in props.items():
            setattr(n, k, v)
        n.location = (self.x, (len(self.t.nodes) % 7) * -170)
        self.x += 45
        return n

    def put(self, socket, value):
        if value is None:
            return
        if isinstance(value, bpy.types.NodeSocket):
            self.t.links.new(value, socket)
        else:
            socket.default_value = value

    def math(self, op, a, b=None, c=None, clamp=False):
        n = self.add("ShaderNodeMath", operation=op, use_clamp=clamp)
        for s, v in zip(n.inputs, (a, b, c)):
            self.put(s, v)
        return n.outputs[0]

    def vmath(self, op, a, b=None, c=None, scale=None, out=0):
        n = self.add("ShaderNodeVectorMath", operation=op)
        for s, v in zip(n.inputs, (a, b, c)):
            self.put(s, v)
        if scale is not None:
            self.put(n.inputs["Scale"], scale)
        return n.outputs[out]

    def mix(self, fac, a, b, blend="MIX"):
        n = self.add("ShaderNodeMix", data_type="RGBA", blend_type=blend)
        ins = {s.identifier: s for s in n.inputs}
        self.put(ins["Factor_Float"], fac)
        self.put(ins["A_Color"], a)
        self.put(ins["B_Color"], b)
        return next(s for s in n.outputs if s.identifier == "Result_Color")

    def lerp(self, fac, a, b):
        n = self.add("ShaderNodeMix", data_type="FLOAT")
        ins = {s.identifier: s for s in n.inputs}
        self.put(ins["Factor_Float"], fac)
        self.put(ins["A_Float"], a)
        self.put(ins["B_Float"], b)
        return next(s for s in n.outputs if s.identifier == "Result_Float")

    def smooth(self, v, lo, hi):
        n = self.add("ShaderNodeMapRange", interpolation_type="SMOOTHSTEP")
        for i, x in enumerate((v, lo, hi, 0.0, 1.0)):
            self.put(n.inputs[i], x)
        return n.outputs[0]

    def split(self, v):
        n = self.add("ShaderNodeSeparateXYZ")
        self.put(n.inputs[0], v)
        return n.outputs

    def join(self, x, y, z):
        n = self.add("ShaderNodeCombineXYZ")
        for s, v in zip(n.inputs, (x, y, z)):
            self.put(s, v)
        return n.outputs[0]

    def noise(self, vec, scale, detail=2.0, rough=0.5):
        n = self.add("ShaderNodeTexNoise")
        self.put(n.inputs["Vector"], vec)
        self.put(n.inputs["Scale"], scale)
        self.put(n.inputs["Detail"], detail)
        self.put(n.inputs["Roughness"], rough)
        return next(o for o in n.outputs if o.type == "VALUE")

    def group(self, tree, **inputs):
        n = self.add("ShaderNodeGroup")
        n.node_tree = tree
        for k, v in inputs.items():
            self.put(n.inputs[k.replace("_", " ")], v)
        return n


def new_group(name, inputs, outputs):
    t = bpy.data.node_groups.new(name, "ShaderNodeTree")
    for (n, kind, default) in inputs:
        s = t.interface.new_socket(n, in_out="INPUT", socket_type=kind)
        if default is not None:
            s.default_value = default
    for (n, kind) in outputs:
        t.interface.new_socket(n, in_out="OUTPUT", socket_type=kind)
    k = Nodes(t)
    gi, go = k.add("NodeGroupInput"), k.add("NodeGroupOutput")
    gi.location, go.location = (-1600, 0), (1800, 0)
    return t, k, gi.outputs, go.inputs


F, C, V, S = "NodeSocketFloat", "NodeSocketColor", "NodeSocketVector", "NodeSocketShader"


def drive(owner, path, expression, ctrl, index=-1, extra=()):
    """Add a driver using only expressions Blender runs without script permission."""
    fc = owner.driver_add(path, index) if index >= 0 else owner.driver_add(path)
    d = fc.driver
    d.type = "SCRIPTED"
    for var in [k[0] for k in KNOBS if k[0] in expression]:
        v = d.variables.new()
        v.name = var
        v.targets[0].id = ctrl
        v.targets[0].data_path = f'["{var}"]'
    d.expression = expression


# ------------------------------------------------------------ shared controls


def ensure_controls(scene):
    ctrl = bpy.data.objects.get(CONTROLS)
    if ctrl is None:
        ctrl = bpy.data.objects.new(CONTROLS, None)
        ctrl.empty_display_type = "SPHERE"
        ctrl.empty_display_size = 1.5
    for name, default, lo, hi, text in KNOBS:  # files from older versions lack the newer ones
        if name not in ctrl:
            ctrl[name] = default
            ctrl.id_properties_ui(name).update(
                min=lo, max=hi, soft_min=lo, soft_max=hi, default=default, description=text
            )
    if ctrl.name not in scene.collection.all_objects:
        scene.collection.objects.link(ctrl)
    return ctrl


def controls_group(scene, ctrl):
    name = CONTROLS
    outs = [(k[0], F) for k in KNOBS if k[0] != "time" and k[0] not in AIR]
    if t := bpy.data.node_groups.get(name):
        have = {s.name for s in t.interface.items_tree}
        outs = [o for o in outs if o[0] not in have]
        for n, kind in outs:
            t.interface.new_socket(n, in_out="OUTPUT", socket_type=kind)
        k = Nodes(t)
        go = next(n for n in t.nodes if n.type == "GROUP_OUTPUT").inputs
    else:
        t, k, _, go = new_group(name, [], outs)
    for knob, *_ in outs:
        n = k.add("ShaderNodeValue", label=knob)
        drive(n.outputs[0], "default_value", knob, ctrl)
        k.put(go[knob], n.outputs[0])
    return t


def clock_group(scene):
    """Game ticks. These are apart from the controls because every mesh that sees a
    value change is made ready again: on each frame, that should only be what moves."""
    name = "Quarry Clock"
    if t := bpy.data.node_groups.get(name):
        return t
    t, k, _, go = new_group(name, [], [("Ticks", F)])
    n = k.add("ShaderNodeValue", label="ticks")
    fps = scene.render.fps / scene.render.fps_base
    n.outputs[0].driver_add("default_value").driver.expression = f"frame * 20 / {fps:g}"
    k.put(go["Ticks"], n.outputs[0])
    return t


def flipbook_group(clock):
    name = "Quarry Flipbook"
    if t := bpy.data.node_groups.get(name):
        return t
    t, k, gi, go = new_group(
        name, [("UV", V, None), ("Frames", F, 1.0), ("Ticks", F, 1.0)], [("UV", V)]
    )
    now = k.group(clock).outputs[0]
    x, y, _ = k.split(gi["UV"])
    down = k.math("FRACT", k.math("SUBTRACT", 1.0, y))
    frame = k.math("FLOOR", k.math("FLOORED_MODULO", k.math("DIVIDE", now, gi["Ticks"]), gi["Frames"]))
    v = k.math("DIVIDE", k.math("ADD", down, frame), gi["Frames"])
    k.put(go["UV"], k.join(x, k.math("SUBTRACT", 1.0, v), 0.0))
    return t


def turns_group(kind):
    """Turns or mirrors the texture block by block, as the game does for grass,
    sand and stone, so that one large face can stand in for many small ones."""
    name = "Quarry Turns " + kind
    if t := bpy.data.node_groups.get(name):
        return t
    t, k, gi, go = new_group(name, [("UV", V, None)], [("UV", V)])
    where = k.add("ShaderNodeTexCoord").outputs
    # The block a point belongs to: half a block in from the face.
    block = k.vmath("FLOOR", k.vmath("SUBTRACT", where["Object"], k.vmath("SCALE", where["Normal"], scale=0.5)))
    dice = k.add("ShaderNodeTexWhiteNoise", noise_dimensions="3D")
    k.put(dice.inputs["Vector"], block)
    a, b, c = (k.math("GREATER_THAN", v, 0.5) for v in k.split(dice.outputs["Color"]))
    swap, flip_u, flip_v = {
        "quarter": (a, b, k.math("ABSOLUTE", k.math("SUBTRACT", a, b))),
        "flips": (None, a, b),
        "mirroru": (None, a, None),
        "mirrorv": (None, None, a),
        "half": (None, a, a),
        "any": (a, b, c),
    }[kind]
    x, y, _ = k.split(gi["UV"])
    x, y = (k.math("SUBTRACT", k.math("FRACT", v), 0.5) for v in (x, y))
    if swap is not None:
        x, y = k.lerp(swap, x, y), k.lerp(swap, y, x)
    if flip_u is not None:
        x = k.math("MULTIPLY", x, k.math("MULTIPLY_ADD", flip_u, -2.0, 1.0))
    if flip_v is not None:
        y = k.math("MULTIPLY", y, k.math("MULTIPLY_ADD", flip_v, -2.0, 1.0))
    k.put(go["UV"], k.join(k.math("ADD", x, 0.5), k.math("ADD", y, 0.5), 0.0))
    return t


def block_group(controls):
    """The one shader every block goes through: tint, seasons, weather, glow."""
    name = "Quarry Block"
    if t := bpy.data.node_groups.get(name):
        return t
    t, k, gi, go = new_group(
        name,
        [
            ("Color", C, (0.8, 0.8, 0.8, 1)),
            ("Overlay", C, (0, 0, 0, 1)),
            ("Overlay Alpha", F, 0.0),
            ("Tint Base", F, 1.0),
            ("Glow", C, (0, 0, 0, 1)),
            ("Glow Level", F, 0.0),
            ("Season", F, 0.0),
            ("Leaf", F, 0.0),
            ("Roughness", F, 0.9),
            ("Metallic", F, 0.0),
            ("Normal", V, None),
        ],
        [("Shader", S)],
    )
    ctl = k.group(controls).outputs
    tint = k.add("ShaderNodeVertexColor", layer_name="Tint")
    sky = tint.outputs["Alpha"]
    geo = k.add("ShaderNodeNewGeometry")
    pos, true_normal = geo.outputs["Position"], geo.outputs["True Normal"]

    white = (1, 1, 1, 1)
    base = k.mix(1.0, gi["Color"], k.mix(gi["Tint Base"], white, tint.outputs["Color"]), "MULTIPLY")
    over = k.mix(1.0, gi["Overlay"], tint.outputs["Color"], "MULTIPLY")
    col = k.mix(gi["Overlay Alpha"], base, over)

    # Autumn: each clump of trees picks its own shade, brightness is kept.
    ramp = k.add("ShaderNodeValToRGB")
    r = ramp.color_ramp
    r.elements[0].position, r.elements[0].color = 0.3, (0.50, 0.045, 0.012, 1)
    r.elements[1].position, r.elements[1].color = 0.7, (0.75, 0.42, 0.03, 1)
    e = r.elements.new(0.5)
    e.color = (0.80, 0.17, 0.012, 1)
    k.put(ramp.inputs[0], k.noise(pos, 0.13, 1.0))
    bw = k.add("ShaderNodeRGBToBW")
    k.put(bw.inputs[0], col)
    fall = k.mix(1.0, ramp.outputs[0], k.join(*[k.math("MULTIPLY", bw.outputs[0], 5.5)] * 3), "MULTIPLY")
    # On layered sides only the tinted overlay is grass.
    grassy = k.math("MAXIMUM", gi["Tint Base"], gi["Overlay Alpha"])
    season = k.math("MULTIPLY", k.math("MULTIPLY", ctl["autumn"], gi["Season"]), grassy)
    col = k.mix(season, col, fall)

    # Weather lands on upward faces under open sky, in steps of one texel.
    texel = k.vmath("SCALE", k.vmath("FLOOR", k.vmath("ADD", k.vmath("SCALE", pos, scale=16.0), (0.01,) * 3)), scale=1 / 16)
    up = k.smooth(k.split(true_normal)[2], 0.35, 0.75)
    exposed = k.math("MULTIPLY", up, sky)
    patch = k.math("ADD", k.math("MULTIPLY", k.noise(texel, 0.55, 3.0), 0.75), k.math("MULTIPLY", k.noise(texel, 5.0, 1.0), 0.25))
    snow = k.math("GREATER_THAN", k.math("MULTIPLY", ctl["snow"], 1.3), k.math("ADD", patch, 0.12))
    snow = k.math("MULTIPLY", snow, exposed)
    snow = k.math("MULTIPLY", snow, k.math("GREATER_THAN", ctl["snow"], 0.001))
    speck = k.noise(texel, 9.0, 0.0)
    flake = k.mix(speck, (0.72, 0.80, 0.90, 1), (0.95, 0.97, 1.0, 1))

    wet = k.math("MULTIPLY", ctl["wetness"], sky)
    puddle = k.math("MULTIPLY", k.math("MULTIPLY", wet, up), k.smooth(k.noise(pos, 0.35, 3.0), 0.46, 0.56))
    col = k.mix(k.math("MULTIPLY", wet, 0.45), col, k.mix(1.0, col, col, "MULTIPLY"))
    rough = k.lerp(k.math("MULTIPLY", wet, 0.65), gi["Roughness"], 0.25)
    rough = k.lerp(puddle, rough, 0.03)
    col = k.mix(snow, col, flake)
    rough = k.lerp(snow, rough, 0.75)

    # Plants are lit mostly from above, or crossed sheets turn black side-on.
    given = k.math("GREATER_THAN", k.vmath("LENGTH", gi["Normal"], out=1), 0.1)
    flat = k.vmath("ADD", geo.outputs["Normal"], k.join(0.0, 0.0, k.math("MULTIPLY", gi["Leaf"], 1.4)))
    flat = k.vmath("SCALE", flat, scale=k.math("SUBTRACT", 1.0, given))
    normal = k.vmath("NORMALIZE", k.vmath("ADD", flat, k.vmath("SCALE", gi["Normal"], scale=given)))

    # Clay: one matte material, so only the shapes speak.
    solid = k.math("SUBTRACT", 1.0, ctl["clay"])
    col = k.mix(ctl["clay"], col, (0.56, 0.52, 0.47, 1))
    rough = k.lerp(ctl["clay"], rough, 0.85)

    b = k.add("ShaderNodeBsdfPrincipled")
    k.put(b.inputs["Base Color"], col)
    k.put(b.inputs["Roughness"], rough)
    k.put(b.inputs["Metallic"], k.math("MULTIPLY", k.math("MULTIPLY", gi["Metallic"], k.math("SUBTRACT", 1.0, snow)), solid))
    k.put(b.inputs["Specular IOR Level"], k.lerp(wet, 0.25, 0.5))
    k.put(b.inputs["Normal"], normal)
    k.put(b.inputs["Emission Color"], gi["Glow"])
    k.put(b.inputs["Emission Strength"], k.math("MULTIPLY", k.math("MULTIPLY", gi["Glow Level"], ctl["glow"]), solid))
    leaf = k.add("ShaderNodeBsdfTranslucent")
    k.put(leaf.inputs["Color"], col)
    k.put(leaf.inputs["Normal"], normal)
    m = k.add("ShaderNodeMixShader")
    k.put(m.inputs[0], k.math("MULTIPLY", gi["Leaf"], 0.4))
    k.put(m.inputs[1], b.outputs[0])
    k.put(m.inputs[2], leaf.outputs[0])
    k.put(go["Shader"], drawn(k, ctl, m.outputs[0], true_normal, 1.0))
    return t


def drawn(k, ctl, shader, normal, lines):
    """Blueprint: flat blue, with a white line wherever one block ends and the next begins."""
    where = k.add("ShaderNodeTexCoord").outputs["Object"]
    off = k.vmath("ABSOLUTE", k.vmath("SUBTRACT", k.vmath("FRACTION", k.vmath("ADD", where, (0.5,) * 3)), (0.5,) * 3))
    line = 0.0
    for gap, lies in zip(k.split(off), k.split(k.vmath("ABSOLUTE", normal))):
        # A face lies in one grid plane; only the other two cross it as lines.
        edge = k.math("MULTIPLY", k.math("LESS_THAN", gap, 0.04), k.math("LESS_THAN", lies, 0.5))
        line = k.math("MAXIMUM", line, edge)
    ink = k.add("ShaderNodeEmission")
    k.put(ink.inputs[0], k.mix(k.math("MULTIPLY", line, lines), (0.012, 0.06, 0.26, 1), (0.72, 0.87, 1.0, 1)))
    k.put(ink.inputs[1], 1.0)
    mix = k.add("ShaderNodeMixShader")
    k.put(mix.inputs[0], ctl["blueprint"])
    k.put(mix.inputs[1], shader)
    k.put(mix.inputs[2], ink.outputs[0])
    return mix.outputs[0]


def water_group(controls, clock):
    name = "Quarry Water"
    if t := bpy.data.node_groups.get(name):
        return t
    t, k, gi, go = new_group(name, [("Color", C, (1, 1, 1, 1)), ("Alpha", F, 0.7)], [("Shader", S), ("EEVEE", S)])
    ctl = k.group(controls).outputs
    tint = k.add("ShaderNodeVertexColor", layer_name="Tint").outputs["Color"]
    geo = k.add("ShaderNodeNewGeometry")
    x, y, z = k.split(geo.outputs["Position"])

    # Game look: the animated texture, see-through.
    flat = k.add("ShaderNodeBsdfPrincipled")
    k.put(flat.inputs["Base Color"], k.mix(1.0, gi["Color"], tint, "MULTIPLY"))
    k.put(flat.inputs["Roughness"], 0.12)
    clear = k.add("ShaderNodeBsdfTransparent")
    game = k.add("ShaderNodeMixShader")
    k.put(game.inputs[0], k.math("ADD", k.math("MULTIPLY", gi["Alpha"], 0.9), 0.08, clamp=True))
    k.put(game.inputs[1], clear.outputs[0])
    k.put(game.inputs[2], flat.outputs[0])

    # Real look: refraction with drifting ripples.
    drift = k.math("MULTIPLY", k.group(clock).outputs[0], 0.012)
    p = k.join(k.math("ADD", x, drift), k.math("ADD", y, k.math("MULTIPLY", drift, 0.6)), k.math("ADD", z, drift))
    bump = k.add("ShaderNodeBump")
    k.put(bump.inputs["Height"], k.noise(p, 1.3, 3.0))
    k.put(bump.inputs["Strength"], 0.10)
    real = k.add("ShaderNodeBsdfPrincipled")
    k.put(real.inputs["Base Color"], k.mix(0.55, tint, (0.85, 0.95, 1.0, 1)))
    k.put(real.inputs["Roughness"], 0.02)
    k.put(real.inputs["IOR"], 1.333)
    k.put(real.inputs["Transmission Weight"], 1.0)
    k.put(real.inputs["Normal"], bump.outputs[0])

    def blend(how):
        mix = k.add("ShaderNodeMixShader")
        k.put(mix.inputs[0], ctl["water"])
        k.put(mix.inputs[1], game.outputs[0])
        k.put(mix.inputs[2], how)
        return mix.outputs[0]

    # EEVEE shows the sky through refraction, not the lake bed, so it gets
    # tinted see-through water with mirror reflections instead.
    tinted = k.add("ShaderNodeBsdfTransparent")
    k.put(tinted.inputs[0], k.mix(0.45, tint, (0.8, 0.95, 1.0, 1)))
    shine = k.add("ShaderNodeBsdfAnisotropic")
    k.put(shine.inputs["Roughness"], 0.03)
    k.put(shine.inputs["Normal"], bump.outputs[0])
    fresnel = k.add("ShaderNodeFresnel")
    k.put(fresnel.inputs["IOR"], 1.333)
    k.put(fresnel.inputs["Normal"], bump.outputs[0])
    thin = k.add("ShaderNodeMixShader")
    k.put(thin.inputs[0], fresnel.outputs[0])
    k.put(thin.inputs[1], tinted.outputs[0])
    k.put(thin.inputs[2], shine.outputs[0])
    clay = k.add("ShaderNodeBsdfDiffuse")
    k.put(clay.inputs[0], (0.56, 0.52, 0.47, 1))

    def styled(sh):
        mix = k.add("ShaderNodeMixShader")
        k.put(mix.inputs[0], ctl["clay"])
        k.put(mix.inputs[1], sh)
        k.put(mix.inputs[2], clay.outputs[0])
        return drawn(k, ctl, mix.outputs[0], geo.outputs["True Normal"], 0.35)

    k.put(go["EEVEE"], styled(blend(thin.outputs[0])))

    # Let sunlight through, or everything under water would be pitch black.
    path = k.add("ShaderNodeLightPath")
    through = k.add("ShaderNodeBsdfTransparent")
    k.put(through.inputs[0], k.mix(0.5, tint, (1, 1, 1, 1)))
    out = k.add("ShaderNodeMixShader")
    k.put(out.inputs[0], path.outputs["Is Shadow Ray"])
    k.put(out.inputs[1], blend(real.outputs[0]))
    k.put(out.inputs[2], through.outputs[0])
    k.put(go["Shader"], styled(out.outputs[0]))
    return t


def shared_groups(scene, ctrl):
    controls, clock = controls_group(scene, ctrl), clock_group(scene)
    return {"flipbook": flipbook_group(clock), "block": block_group(controls), "water": water_group(controls, clock)}


# ------------------------------------------------------------------ materials


class Images:
    def __init__(self, folder):
        self.folder = folder
        self.got = {}

    def get(self, name, data=False):
        if name not in self.got:
            img = bpy.data.images.load(os.path.join(self.folder, "textures", name + ".png"))
            img.name = name
            img.alpha_mode = "CHANNEL_PACKED"
            if data:
                img.colorspace_settings.name = "Non-Color"
            img.pack()
            self.got[name] = img
        return self.got[name]


def build_material(m, images, groups):
    mat = bpy.data.materials.new(m["name"])
    mat["quarry_name"] = m["name"]
    if mat.node_tree is None:
        mat.use_nodes = True
    t = mat.node_tree
    t.nodes.clear()
    k = Nodes(t)
    k.x = -900
    uv = k.add("ShaderNodeUVMap", uv_map="UVMap").outputs[0]
    if m.get("turns", "no") != "no":
        uv = k.group(turns_group(m["turns"]), UV=uv).outputs[0]
    if m["frames"] > 1:
        uv = k.group(groups["flipbook"], UV=uv, Frames=float(m["frames"]), Ticks=float(m["frame_ticks"])).outputs[0]

    def image(name, data=False):
        n = k.add("ShaderNodeTexImage", interpolation="Closest", image=images.get(name, data))
        k.put(n.inputs[0], uv)
        return n.outputs

    color = image(m["color"])
    t.nodes.active = t.nodes[-1]  # what solid view and baking look at
    out = k.add("ShaderNodeOutputMaterial")
    if m["surface"] == "water":
        sh, fast = k.group(groups["water"], Color=color[0], Alpha=color[1]).outputs[:2]
        out.target = "CYCLES"
        other = k.add("ShaderNodeOutputMaterial")
        other.target = "EEVEE"
        k.put(other.inputs["Surface"], fast)
    else:
        rough, metal = m["look"]
        g = k.group(groups["block"], Color=color[0], Roughness=rough, Metallic=metal)
        if m["overlay"]:
            o = image(m["overlay"])
            k.put(g.inputs["Overlay"], o[0])
            k.put(g.inputs["Overlay Alpha"], o[1])
            g.inputs["Tint Base"].default_value = 0.0
        if m["glow"]:
            k.put(g.inputs["Glow"], image(m["glow"])[0])
            g.inputs["Glow Level"].default_value = 3.2 * (m["emit"] / 15) ** 1.6
        g.inputs["Season"].default_value = {"leaf": 1.0, "grass": 0.6}.get(m["plant"], 0.0)
        if m["surface"] == "cutout" and m["plant"] in ("leaf", "evergreen"):
            g.inputs["Leaf"].default_value = 1.0
        if m["specular"]:  # LabPBR: red is smoothness, green above 229 is metal
            r, gr, _ = k.split(image(m["specular"], True)[0])
            k.put(g.inputs["Roughness"], k.math("POWER", k.math("SUBTRACT", 1.0, r), 2.0))
            k.put(g.inputs["Metallic"], k.math("GREATER_THAN", gr, 0.9))
        if m["normal"]:  # LabPBR stores DirectX normals with occlusion in blue
            r, gr, _ = k.split(image(m["normal"], True)[0])
            n = k.add("ShaderNodeNormalMap", uv_map="UVMap")
            k.put(n.inputs["Color"], k.join(r, k.math("SUBTRACT", 1.0, gr), 1.0))
            k.put(g.inputs["Normal"], n.outputs[0])
        sh = g.outputs[0]
        if m["surface"] != "solid":
            mix = k.add("ShaderNodeMixShader")
            k.put(mix.inputs[0], color[1])
            k.put(mix.inputs[1], k.add("ShaderNodeBsdfTransparent").outputs[0])
            k.put(mix.inputs[2], sh)
            sh = mix.outputs[0]
        if m["glow"] and m["emit"] >= 7:
            let_light_out(k, mat, out, sh)
    if m["surface"] != "solid":  # how it throws a shadow, for `steady_shadows`
        lamp = m["emit"] >= 7 and (m["frames"] > 1 or m["surface"] != "cutout")
        mat["quarry_shade"] = "none" if lamp else "holes" if m["surface"] == "cutout" else m["surface"]
        mat["quarry_image"], mat["quarry_frames"] = color[0].node.image.name, m["frames"]
    k.put(out.inputs[0], sh)
    out.location = (k.x + 200, 0)
    return mat


def let_light_out(k, mat, out, shader):
    """A lamp stands inside its block, so faces let light through that comes from behind them.

    Sunlight still meets the far side of the block, which keeps its shadow.
    """
    mat.use_backface_culling_shadow = True
    out.target = "EEVEE"
    other = k.add("ShaderNodeOutputMaterial")
    other.target = "CYCLES"
    # Cycles looks from the lit spot towards the lamp, and so meets the front.
    through = k.math("GREATER_THAN", k.add("ShaderNodeLightPath").outputs["Is Shadow Ray"], k.add("ShaderNodeNewGeometry").outputs["Backfacing"])
    mix = k.add("ShaderNodeMixShader")
    k.put(mix.inputs[0], through)
    k.put(mix.inputs[1], shader)
    k.put(mix.inputs[2], k.add("ShaderNodeBsdfTransparent").outputs[0])
    k.put(other.inputs[0], mix.outputs[0])


# --------------------------------------------------------------------- meshes


def build_mesh(name, mats, co, corner, uv, tint, slot):
    """A mesh of squares. The tint is a colour per square, from 0 to 1, and the slot its place in the materials."""
    nv, nf = len(co) // 3, len(slot)
    me = bpy.data.meshes.new(name)
    me.vertices.add(nv)
    me.loops.add(nf * 4)
    me.polygons.add(nf)

    def put(name, kind, domain, values, items, prop, plain=None):
        """Fill a layer of the mesh in one go, or item by item in a Blender that keeps it to itself."""
        a = me.attributes.get(name) or (None if name[0] == "." else me.attributes.new(name, kind, domain))
        if a and (a.name, a.data_type, a.domain) == (name, kind, domain):
            a.data.foreach_set("vector" if kind == "FLOAT_VECTOR" else "value", values)
        else:
            items.foreach_set(prop, values if plain is None else plain)

    put("position", "FLOAT_VECTOR", "POINT", co, me.vertices, "co")
    put(".corner_vert", "INT", "CORNER", corner, me.loops, "vertex_index")
    me.polygons.foreach_set("loop_start", np.arange(0, nf * 4, 4, dtype=np.int32))
    for m in mats:
        me.materials.append(m)
    put("material_index", "INT", "FACE", slot.astype(np.int32), me.polygons, "material_index")
    layer = me.uv_layers.new(name="UVMap", do_init=False)
    layer.uv.foreach_set("vector", uv)
    attr = me.color_attributes.new("Tint", "BYTE_COLOR", "CORNER")
    attr.data.foreach_set("color_srgb", np.repeat(tint, 4, axis=0).ravel())
    put("sharp_face", "BOOLEAN", "FACE", np.ones(nf, dtype=bool), me.polygons, "use_smooth", np.zeros(nf, dtype=bool))
    me.update(calc_edges=True)
    return me


def build_object(o, blob, mats):
    """An object of the scene folder, and where its corners are, seen from the scene's root."""
    nv, nf, at = o["verts"], o["faces"], o["offset"]

    def take(kind, n):
        nonlocal at
        a = np.frombuffer(blob, dtype=kind, count=n, offset=at)
        at += a.nbytes
        return a

    co = take("<f4", nv * 3)
    corner = take("<i4", nf * 4)
    uv = take("<f4", nf * 8)
    tint = take("u1", nf * 4).reshape(-1, 4)
    slot = take("<u2", nf)

    me = build_mesh(o["name"], [mats[i] for i in o["materials"]], co, corner, uv, tint.astype(np.float32) / 255.0, slot)
    if not o.get("clean"):  # Quarry has not made sure that no two faces are the same
        me.validate()
    ob = bpy.data.objects.new(o["name"], me)
    ob["quarry_part"] = o["name"]
    if "shelf" in o and getattr(ob, "cycles", None):
        # One piece of a large selection. Cycles may leave it out when it is off
        # camera or far away, once culling is ticked under Render > Simplify.
        ob.cycles.use_camera_cull = True
        ob.cycles.use_distance_cull = True
    if "origin" in o:  # a player, creature or decoration: it turns and moves around its feet
        ob.location = o["origin"]
        ob["quarry_kind"] = o.get("kind", "Details")
    co = co.reshape(-1, 3)
    return ob, co + np.array(ob.location, dtype=np.float32) if "origin" in o else co


def build_labels(labels, coll, root, camera):
    """Name tags over players' heads. They face the camera and stay out of renders."""
    mat = bpy.data.materials.get("Name tag")
    if mat is None:
        mat = bpy.data.materials.new("Name tag")
        mat.diffuse_color = (1, 1, 1, 1)
        if mat.node_tree is None:
            mat.use_nodes = True
        t = mat.node_tree
        t.nodes.clear()
        k = Nodes(t)
        glow = k.add("ShaderNodeEmission")
        k.put(glow.inputs[0], (1, 1, 1, 1))
        k.put(glow.inputs[1], 2.0)
        k.put(k.add("ShaderNodeOutputMaterial").inputs[0], glow.outputs[0])
    for l in labels:
        cu = bpy.data.curves.new(l["text"], "FONT")
        cu.body = l["text"]
        cu.size = 0.3
        cu.align_x, cu.align_y = "CENTER", "BOTTOM"
        cu.materials.append(mat)
        ob = bpy.data.objects.new(l["text"], cu)
        ob.location = l["pos"]
        ob.rotation_euler = (math.pi / 2, 0, 0)
        ob.parent = root
        coll.objects.link(ob)
        if camera:
            c = ob.constraints.new("COPY_ROTATION")
            c.target = camera
    coll.hide_render = True


# ------------------------------------------------------------- light and view


def build_lamps(lights, coll, root, ctrl):
    shared = {}
    for l in lights:
        size = round(l.get("size", 0.25), 2)
        key = (tuple(round(c, 2) for c in l["color"]), l["level"], min(l["count"], 64), size)
        data = shared.get(key)
        if data is None:
            data = bpy.data.lights.new("Glow", "POINT")
            data.color = l["color"]
            data.shadow_soft_size = size
            for name, value in (("use_absolute_resolution", True), ("shadow_maximum_resolution", 0.02)):
                if hasattr(data, name):  # finer than this and EEVEE runs out of room for the shadows
                    setattr(data, name, value)
            watts = 225.0 * (l["level"] / 15) ** 2 * key[2] ** 0.5 * root.scale[0] ** 2
            drive(data, "energy", f"{watts:.2f} * glow", ctrl)
            shared[key] = data
        ob = bpy.data.objects.new("Glow", data)
        ob.location = l["pos"]
        ob.parent = root
        coll.objects.link(ob)


HEIGHT = "sin((time - 6) / 12 * pi)"  # of the sun, -1 to 1
# A low sun is weak. A photographer opens up for it, and so does this.
LOW = f"(1 + 0.7 * (1 - smoothstep(0.25, 0.9, {HEIGHT})))"
OVERCAST = "smoothstep(0.7, 1.0, clouds)"  # a closed sky hides the sun


SKY = 0.1  # the physical sky is far brighter than a picture wants


def build_sky(scene, coll, ctrl):
    for name, color, power, flip in (
        ("Sun", (1.0, 0.93, 0.82), f"6.0 * {LOW} * smoothstep(-0.05, 0.22, {HEIGHT}) * (1 - 0.85 * {OVERCAST})", ""),
        ("Moon", (0.55, 0.68, 1.0), f"1.7 * smoothstep(0.0, 0.35, -{HEIGHT})", "-"),
    ):
        d = bpy.data.lights.new(name, "SUN")
        d.color = color
        d.angle = math.radians(1.5)
        ob = bpy.data.objects.new(name, d)
        coll.objects.link(ob)
        ob.location = (0, 0, 60)
        ob.rotation_euler = (0, 0, 0)
        drive(d, "energy", power, ctrl)
        if not flip:  # golden when it is low
            drive(d, "color", f"0.42 + 0.51 * smoothstep(0.0, 0.85, {HEIGHT})", ctrl, 1)
            drive(d, "color", f"0.14 + 0.68 * smoothstep(0.0, 0.85, {HEIGHT})", ctrl, 2)
        drive(ob, "rotation_euler", f"pi / 2 - max({flip}{HEIGHT}, 0.03) * 1.1", ctrl, 0)
        drive(ob, "rotation_euler", "(12 - time) / 12 * pi" if not flip else "(12 - time) / 12 * pi + pi", ctrl, 2)

    world = bpy.data.worlds.new("Quarry Sky")
    if world.node_tree is None:
        world.use_nodes = True
    t = world.node_tree
    t.nodes.clear()
    k = Nodes(t)

    def driven(expr):
        n = k.add("ShaderNodeValue")
        drive(n.outputs[0], "default_value", expr, ctrl)
        return n.outputs[0]

    def air(vector, disc):
        """The real sky for where the sun stands: blue overhead, pale at the horizon, red at dusk."""
        n = k.add("ShaderNodeTexSky")
        for kind in ("MULTIPLE_SCATTERING", "NISHITA"):
            try:
                n.sky_type = kind
                break
            except TypeError:
                pass
        n.sun_disc = disc
        if disc:
            n.sun_size, n.sun_intensity = math.radians(2.4), 0.04
        drive(n, "sun_elevation", f"max({HEIGHT}, -0.15) * 1.1", ctrl)
        drive(n, "sun_rotation", "time / 12 * pi", ctrl)
        k.put(n.inputs[0], vector)
        return n.outputs[0]

    x, y, z = k.split(k.add("ShaderNodeTexCoord").outputs["Generated"])
    over = k.math("GREATER_THAN", z, 0.0)
    seen = k.math("MULTIPLY", k.add("ShaderNodeLightPath").outputs["Is Camera Ray"], over)
    # Below the horizon the sky repeats, dimmer: light bounced off land and sea that is not there.
    mirrored = k.join(x, y, k.math("ABSOLUTE", z))
    ground = k.lerp(k.smooth(z, -0.1, 0.0), 0.3, 1.0)
    below = air(mirrored, False)
    grey = k.add("ShaderNodeRGBToBW")
    k.put(grey.inputs[0], below)
    below = k.mix(k.math("MULTIPLY", k.math("SUBTRACT", 1.0, over), 0.55), below, grey.outputs[0])
    light = k.mix(1.0, below, k.join(ground, ground, ground), "MULTIPLY")
    # Looked at directly it is toned down a little, or the whole horizon burns out to white.
    sky = k.mix(seen, light, k.mix(1.0, air(k.join(x, y, z), True), (0.7, 0.7, 0.7, 1), "MULTIPLY"))

    # The game's clouds: one flat layer of square puffs, drifting slowly.
    level = k.math("MAXIMUM", z, 0.03)
    drift = k.math("ADD", k.math("DIVIDE", x, level), driven("frame / 500"))
    cell = k.vmath("FLOOR", k.vmath("SCALE", k.join(drift, k.math("DIVIDE", y, level), 0.0), scale=8.0))
    puff = k.math("GREATER_THAN", k.noise(cell, 0.21, 1.0, 0.4), driven(f"0.74 - 0.36 * clouds - 0.2 * {OVERCAST}"))
    puff = k.math("MULTIPLY", puff, k.math("MULTIPLY", k.smooth(z, 0.03, 0.2), driven("0.92 * (clouds > 0.001)")))
    lit = f"(0.5 + 11.0 * smoothstep(-0.12, 0.25, {HEIGHT})) * (1 - 0.62 * {OVERCAST})"
    cloud = k.join(
        driven(lit),
        driven(f"{lit} * (0.6 + 0.4 * smoothstep(0.0, 0.6, {HEIGHT}))"),
        driven(f"{lit} * (0.42 + 0.58 * smoothstep(0.0, 0.6, {HEIGHT}))"),
    )
    sky = k.mix(puff, sky, cloud)

    # Night has no light of its own in that sky: a deep blue, and stars for the camera.
    night = driven(f"1 - smoothstep(-0.2, 0.08, {HEIGHT})")
    up = k.math("POWER", k.math("ABSOLUTE", z), 0.5)
    dark = k.mix(up, (0.45, 0.68, 1.65, 1), (0.16, 0.28, 0.85, 1))
    stars = k.add("ShaderNodeTexVoronoi")
    k.put(stars.inputs["Vector"], k.join(x, y, z))
    k.put(stars.inputs["Scale"], 140.0)
    spark = k.math("MULTIPLY", k.smooth(stars.outputs["Distance"], 0.07, 0.0), k.math("POWER", k.split(stars.outputs["Color"])[0], 4.0))
    spark = k.math("MULTIPLY", k.math("MULTIPLY", spark, seen), 60.0)
    dark = k.mix(1.0, dark, k.join(spark, spark, spark), "ADD")
    sky = k.mix(night, sky, dark, "ADD")

    bg = k.add("ShaderNodeBackground")
    paper = driven("blueprint")
    k.put(bg.inputs[0], k.mix(paper, sky, (0.12, 0.6, 2.6, 1)))
    drive(bg.inputs[1], "default_value", f"{SKY} * {LOW}", ctrl)
    k.put(k.add("ShaderNodeOutputWorld").inputs[0], bg.outputs[0])
    scene.world = world


# ---------------------------------------------------------------------- film


def build_film(scene, ctrl):
    """What a lens and the air add to the finished picture: haze, glow and dark corners."""
    layer = scene.view_layers[0]
    layer.use_pass_mist = layer.use_pass_z = True
    t = bpy.data.node_groups.new("Quarry Film", "CompositorNodeTree")
    t.interface.new_socket("Image", in_out="OUTPUT", socket_type=C)
    k = Nodes(t)

    def knob(expr, index=-1, node=None):
        n = node or k.add("ShaderNodeValue")
        drive(n.outputs[0], "default_value", expr, ctrl, index)
        return n.outputs[0]

    shot = k.add("CompositorNodeRLayers")
    shot.scene = scene
    img = shot.outputs["Image"]
    mist, depth = shot.outputs.get("Mist"), shot.outputs.get("Depth")
    if mist is not None and depth is not None:
        air = k.add("CompositorNodeRGB")
        # The colour of the horizon at this hour: pale by day, warm when the sun is low, dark at night.
        for i, (noon, low, dark) in enumerate(((0.62, 0.95, 0.02), (0.74, 0.55, 0.03), (0.92, 0.36, 0.07))):
            knob(
                f"lerp(lerp({low}, {noon}, smoothstep(0.05, 0.45, {HEIGHT})), {dark}, 1 - smoothstep(-0.2, 0.08, {HEIGHT}))",
                i, air,
            )
        land = k.math("LESS_THAN", depth, 1.0e6)  # the sky keeps its own colour
        # Real mist already does this, and its depth is too grainy to paint haze by.
        thin = knob("haze * max(0, 1 - fog * 25)")
        img = k.mix(k.math("MULTIPLY", k.math("MULTIPLY", mist, thin), land), img, air.outputs[0])

    glare = k.add("CompositorNodeGlare")
    for name, value in (
        ("Type", "Bloom"), ("Quality", "High"), ("Threshold", 2.6), ("Smoothness", 0.3),
        ("Clamp", True), ("Maximum", 40.0), ("Saturation", 0.9), ("Size", 0.55),
    ):
        try:
            glare.inputs[name].default_value = value
        except (KeyError, TypeError):
            pass
    k.put(glare.inputs["Image"], img)
    k.put(glare.inputs["Strength"], knob("bloom"))
    img = glare.outputs["Image"]

    where = k.add("CompositorNodeImageCoordinates")
    k.put(where.inputs[0], img)
    reach = k.vmath("LENGTH", k.vmath("SUBTRACT", where.outputs["Normalized"], (0.5, 0.5, 0.0)), out=1)
    shade = k.math("SUBTRACT", 1.0, k.math("MULTIPLY", k.smooth(reach, 0.3, 0.78), k.math("MULTIPLY", knob("vignette"), 0.75)))
    img = k.mix(1.0, img, k.join(shade, shade, shade), "MULTIPLY")

    out = k.add("NodeGroupOutput")
    k.put(out.inputs[0], img)
    scene.compositing_node_group = t
    scene.render.use_compositing = True
    return t


def set_haze(scene, root, box):
    """Haze starts at the near edge of the land and is full well past the far one."""
    cam, world = scene.camera, scene.world
    if cam is None or world is None:
        return
    lo, hi = (np.array(v) * root.scale[0] + np.array(root.location) for v in box)
    mid, reach = (lo + hi) / 2, float(np.hypot(*(hi - lo)[:2])) / 2
    away = float(np.linalg.norm(np.array(cam.matrix_world.translation) - mid))
    m = world.mist_settings
    near = max(0.0, away - reach)  # from far off the land is one thing, and hazes over as one
    m.start, m.depth, m.falloff = near, max(reach * 2.6, near * 6.0, 60.0), "LINEAR"


def corners(o):
    """Where an object's corners are, seen from the scene's root."""
    co = np.empty(len(o.data.vertices) * 3, dtype=np.float32)
    if a := o.data.attributes.get("position"):
        a.data.foreach_get("vector", co)
    return co.reshape(-1, 3) + np.array(o.location, dtype=np.float32)


def box_mesh(name, lo, hi):
    me = bpy.data.meshes.new(name)
    x, y, z = zip(lo, hi)
    verts = [(x[i & 1], y[i >> 1 & 1], z[i >> 2 & 1]) for i in range(8)]
    faces = [(0, 2, 3, 1), (4, 5, 7, 6), (0, 1, 5, 4), (2, 6, 7, 3), (0, 4, 6, 2), (1, 3, 7, 5)]
    me.from_pydata(verts, [], faces)
    return me


def build_mist(coll, root, ctrl, lo, hi):
    """Air that the fog control fills: thick near the ground, thinning upwards."""
    wide = max(hi[0] - lo[0], hi[1] - lo[1])
    pad = wide * 0.35 + 8
    ob = bpy.data.objects.new("Quarry Mist", box_mesh("Quarry Mist", (lo[0] - pad, lo[1] - pad, lo[2] - 2), (hi[0] + pad, hi[1] + pad, hi[2] + 40)))
    mat = bpy.data.materials.new("Quarry Mist")
    if mat.node_tree is None:
        mat.use_nodes = True
    t = mat.node_tree
    t.nodes.clear()
    k = Nodes(t)
    amount = k.add("ShaderNodeValue")
    drive(amount.outputs[0], "default_value", f"fog * {2.6 / max(wide, 16):.5f}", ctrl)
    height = k.split(k.add("ShaderNodeTexCoord").outputs["Generated"])[2]
    low = k.math("ADD", k.math("MULTIPLY", k.math("SUBTRACT", 1.0, k.smooth(height, 0.05, 0.7)), 0.85), 0.15)
    air = k.add("ShaderNodeVolumeScatter")
    k.put(air.inputs["Color"], (0.93, 0.95, 1.0, 1))
    k.put(air.inputs["Density"], k.math("MULTIPLY", amount.outputs[0], low))
    k.put(air.inputs["Anisotropy"], 0.55)
    k.put(k.add("ShaderNodeOutputMaterial").inputs["Volume"], air.outputs[0])
    ob.data.materials.append(mat)
    ob.display_type = "WIRE"
    ob.hide_select = True
    ob.parent = root
    ob["quarry_air"] = "mist"
    for path in ("hide_render", "hide_viewport"):  # no fog, no cost
        drive(ob, path, "fog < 0.001", ctrl)
    coll.objects.link(ob)
    return ob


def weather_group():
    """Drops or flakes that fall through a box, over and over."""
    name = "Quarry Weather"
    if t := bpy.data.node_groups.get(name):
        return t
    t = bpy.data.node_groups.new(name, "GeometryNodeTree")
    t.is_modifier = True
    t.interface.new_socket("Geometry", in_out="INPUT", socket_type="NodeSocketGeometry")
    for n, kind, d in (("Count", "NodeSocketInt", 20000), ("Speed", F, 9.0), ("Length", F, 0.7), ("Width", F, 0.012), ("Sway", F, 0.0)):
        s = t.interface.new_socket(n, in_out="INPUT", socket_type=kind)
        s.default_value = d
    t.interface.new_socket("Material", in_out="INPUT", socket_type="NodeSocketMaterial")
    t.interface.new_socket("Geometry", in_out="OUTPUT", socket_type="NodeSocketGeometry")
    k = Nodes(t)
    gi, go = k.add("NodeGroupInput").outputs, k.add("NodeGroupOutput").inputs
    box = k.add("GeometryNodeBoundBox")
    k.put(box.inputs[0], gi["Geometry"])
    lo, hi = box.outputs["Min"], box.outputs["Max"]

    def random(kind, a, b, seed):
        n = k.add("FunctionNodeRandomValue", data_type=kind)
        ins = [s for s in n.inputs if s.enabled and s.name in ("Min", "Max")]
        k.put(ins[0], a)
        k.put(ins[1], b)
        k.put(n.inputs["Seed"], seed)
        return next(o for o in n.outputs if o.enabled)

    points = k.add("GeometryNodePoints")
    k.put(points.inputs["Count"], gi["Count"])
    k.put(points.inputs["Position"], random("FLOAT_VECTOR", lo, hi, 1))
    x, y, z = k.split(k.add("GeometryNodeInputPosition").outputs[0])
    top, floor = k.split(hi)[2], k.split(lo)[2]
    secs = next(o for o in k.add("GeometryNodeInputSceneTime").outputs if o.name == "Seconds")
    fallen = k.math("ADD", k.math("SUBTRACT", top, z), k.math("MULTIPLY", secs, gi["Speed"]))
    z = k.math("SUBTRACT", top, k.math("FLOORED_MODULO", fallen, k.math("SUBTRACT", top, floor)))
    phase = random("FLOAT", 0.0, 6.283, 2)
    x = k.math("ADD", x, k.math("MULTIPLY", k.math("SINE", k.math("ADD", k.math("MULTIPLY", secs, 0.9), phase)), gi["Sway"]))
    y = k.math("ADD", y, k.math("MULTIPLY", k.math("COSINE", k.math("ADD", k.math("MULTIPLY", secs, 0.7), phase)), gi["Sway"]))
    move = k.add("GeometryNodeSetPosition")
    k.put(move.inputs["Geometry"], points.outputs[0])
    k.put(move.inputs["Position"], k.join(x, y, z))
    drop = k.add("GeometryNodeMeshCylinder")
    k.put(drop.inputs["Vertices"], 4)
    k.put(drop.inputs["Radius"], gi["Width"])
    k.put(drop.inputs["Depth"], gi["Length"])
    many = k.add("GeometryNodeInstanceOnPoints")
    k.put(many.inputs["Points"], move.outputs[0])
    k.put(many.inputs["Instance"], drop.outputs["Mesh"])
    paint = k.add("GeometryNodeSetMaterial")
    k.put(paint.inputs["Geometry"], many.outputs[0])
    k.put(paint.inputs["Material"], gi["Material"])
    k.put(go["Geometry"], paint.outputs[0])
    return t


def weather_material(kind):
    name = f"Quarry {kind.capitalize()}"
    if mat := bpy.data.materials.get(name):
        return mat
    mat = bpy.data.materials.new(name)
    if mat.node_tree is None:
        mat.use_nodes = True
    t = mat.node_tree
    t.nodes.clear()
    k = Nodes(t)
    lit = k.add("ShaderNodeBsdfPrincipled")
    k.put(lit.inputs["Base Color"], (0.95, 0.97, 1.0, 1) if kind == "snow" else (0.72, 0.80, 0.92, 1))
    k.put(lit.inputs["Roughness"], 0.6 if kind == "snow" else 0.1)
    k.put(lit.inputs["Emission Color"], (0.9, 0.94, 1.0, 1))
    k.put(lit.inputs["Emission Strength"], 0.35 if kind == "snow" else 0.15)
    clear = k.add("ShaderNodeBsdfTransparent")
    mix = k.add("ShaderNodeMixShader")
    k.put(mix.inputs[0], 0.95 if kind == "snow" else 0.4)
    k.put(mix.inputs[1], clear.outputs[0])
    k.put(mix.inputs[2], lit.outputs[0])
    k.put(k.add("ShaderNodeOutputMaterial").inputs[0], mix.outputs[0])
    return mat


def build_weather(scene, coll, root, kind, lo, hi):
    old = bpy.data.objects.get("Quarry Weather")
    if old:
        bpy.data.objects.remove(old)
    if kind not in ("rain", "snow"):
        return None
    top = hi[2] + 24
    ob = bpy.data.objects.new("Quarry Weather", box_mesh("Quarry Weather", (lo[0], lo[1], lo[2]), (hi[0], hi[1], top)))
    ob.parent = root
    ob.hide_select = True
    ob["quarry_air"] = kind
    coll.objects.link(ob)
    g = weather_group()
    m = ob.modifiers.new("Weather", "NODES")
    m.node_group = g
    room = float((hi[0] - lo[0]) * (hi[1] - lo[1]) * (top - lo[2]))
    rain = kind == "rain"
    values = {
        "Count": int(min(90000, room * (0.035 if rain else 0.05))),
        "Speed": 11.0 if rain else 1.1,
        "Length": 0.75 if rain else 0.06,
        "Width": 0.014 if rain else 0.05,
        "Sway": 0.0 if rain else 0.35,
        "Material": weather_material(kind),
    }
    ids = {s.name: s.identifier for s in g.interface.items_tree if getattr(s, "in_out", "") == "INPUT"}
    for n, v in values.items():
        set_modifier_input(m, ids[n], v)
    return ob


def land_of(root):
    return [o for o in root.children if o.type == "MESH" and "quarry_air" not in o]


def apply_look(scene, look, time=None, box=None):
    """Switch a Quarry scene to one of the ready-made styles. `box` saves measuring the land."""
    ctrl = bpy.data.objects.get(CONTROLS)
    root = next((o for o in scene.objects if "minecraft_location" in o), None)
    if ctrl is None or root is None or look not in LOOKS:
        return False
    want = LOOKS[look][1]
    for knob in ("fog", "clay", "blueprint", "snow", "wetness"):
        ctrl[knob] = float(want.get(knob, 0.0))
    for name, default, *_ in KNOBS:
        if name in AIR:
            ctrl[name] = float(want.get(name, default))
    lo, hi = box = box or bounds(corners(o) for o in land_of(root))
    set_haze(scene, root, box)
    if "time" in want or time is not None:
        ctrl["time"] = float(want.get("time", time))
    coll = root.users_collection[0]
    if "Quarry Mist" not in bpy.data.objects:
        build_mist(coll, root, ctrl, lo, hi)
    build_weather(scene, coll, root, want.get("weather"), lo, hi)
    # Miniature: a sliver of the scene is sharp, as if it were a model on a table.
    for ob in scene.objects:
        if ob.type != "CAMERA":
            continue
        dof = ob.data.dof
        dof.use_dof = bool(want.get("dof"))
        if dof.use_dof:
            pivot = bpy.data.objects.get("Camera Pivot")
            if dof.focus_object is None and ob.parent == pivot and pivot is not None:
                dof.focus_object = pivot
            reach = dof.focus_distance
            if dof.focus_object is not None:
                reach = (ob.matrix_world.translation - dof.focus_object.matrix_world.translation).length or reach
            dof.aperture_fstop = max(0.002, (ob.data.lens / 1000) ** 2 / (max(reach, 1.0) * 0.0011))
    vs = scene.view_settings
    for name in (("AgX - Punchy", "AgX - High Contrast") if want.get("dof") else ("AgX - Medium High Contrast",)):
        try:
            vs.look = name
            break
        except TypeError:
            pass
    ee = scene.eevee
    far = float((hi - lo).max()) * root.scale[0] * 4 + 200
    for name, value in (("volumetric_end", far), ("use_volumetric_shadows", True), ("volumetric_samples", 96)):
        if hasattr(ee, name):
            setattr(ee, name, value)
    scene["quarry_look"] = look
    for o in (ctrl, root):
        o.update_tag()
    return True


def in_parts(work, clouds, size=1 << 16):
    """Go through lists of points a handful at a time, on several cores: Numpy lets the others run while it counts."""
    parts = (co[i : i + size] for co in clouds for i in range(0, len(co), size))
    with ThreadPoolExecutor(min(8, os.cpu_count() or 1)) as pool:
        return list(pool.map(work, parts))


def bounds(clouds):
    """The lowest and the highest corner of some lists of points."""
    ends = in_parts(lambda co: [(c.min(), c.max()) for c in co.T], clouds)
    ends = np.array(ends or [[(np.inf, -np.inf)] * 3], dtype=float)
    return ends[:, :, 0].min(0), ends[:, :, 1].max(0)


def outline(clouds, lo, hi):
    """A few thousand points that stand for the whole shape, for framing."""
    step = max(float((hi - lo).max()) / 64, 1e-6)
    grid = np.zeros(((hi - lo) / step).astype(int) + 2, dtype=bool)
    cells = grid.reshape(-1)

    def mark(co):
        at = 0
        for c, start, n in zip(co.T, lo, grid.shape):
            at = at * n + np.rint((c.astype(float) - start) / step).astype(int)
        cells[at] = True

    in_parts(mark, clouds)
    return np.argwhere(grid) * step + lo


def build_cameras(scene, coll, clouds, box, root, scale, turntable):
    from mathutils import Vector

    lo, hi = box
    points = outline(clouds, lo, hi) * scale + np.array(root.location)
    mid = Vector((lo + hi) / 2) * scale + root.location
    points -= np.array(mid)
    if turntable:  # it has to fit from every side
        flat, height = np.hypot(points[:, 0], points[:, 1]), points[:, 2]
        points = np.concatenate([
            np.stack([flat * math.cos(a), flat * math.sin(a), height], 1) for a in np.arange(24) * math.pi / 12
        ])
    pivot = bpy.data.objects.new("Camera Pivot", None)
    pivot.location = mid
    pivot.empty_display_size = 1.0
    coll.objects.link(pivot)

    def place(name, direction, kind):
        cam = bpy.data.cameras.new(name)
        ob = bpy.data.objects.new(name, cam)
        coll.objects.link(ob)
        d = Vector(direction).normalized()
        quat = d.to_track_quat("Z", "Y")
        ob.rotation_euler = quat.to_euler()
        ob.parent = pivot
        right, up = quat @ Vector((1, 0, 0)), quat @ Vector((0, 1, 0))
        x, y, z = (points @ np.array(v) for v in (right, up, d))
        aspect = scene.render.resolution_x / scene.render.resolution_y
        span = lambda v, t=0.0: (float((t * z + v).max()), float((t * z - v).max()))
        if kind == "ORTHO":
            cam.type = "ORTHO"
            (r, l), (t, b) = span(x), span(y)
            cam.ortho_scale = max(r + l, (t + b) * aspect) * 1.08
            dist = float(np.abs(points).max()) * 4 + 10
            side, rise = (r - l) / 2, (t - b) / 2
        else:
            cam.lens = 50
            tx = cam.sensor_width / 2 / cam.lens
            ty = tx / aspect
            # The exact spot where the shape just touches the edges of the picture.
            (r, l), (t, b) = span(x, tx), span(y, ty)
            dist = max((r + l) / 2 / tx, (t + b) / 2 / ty) * 1.07
            side, rise = (r - l) / 2, (t - b) / 2
        ob.location = d * dist + right * side + up * rise
        cam.clip_start = max(0.05, dist / 5000)
        cam.clip_end = dist * 4 + 100
        return ob

    cam = place("Camera", (0.75, -1.0, 0.72), "PERSP")
    place("Isometric Camera", (1.0, -1.0, math.sqrt(2) * math.tan(math.radians(35.264))), "ORTHO")
    scene.camera = cam
    if turntable:
        add_turntable(scene, pivot)


def build_shots(scene, coll, shots, root, scale, activate, leg=96):
    """Cameras for the views saved in the preview. Two or more also become a flight between them."""
    from mathutils import Vector

    def spot(p):
        return Vector(p) * scale + root.location

    def lens(name, shot):
        cam = bpy.data.cameras.new(name)
        cam.sensor_fit = "VERTICAL"
        cam.angle_y = shot["fov"]
        reach = (spot(shot["pos"]) - spot(shot["look"])).length
        cam.clip_start = max(0.05, reach / 2000)
        cam.clip_end = max(4000.0 * scale, reach * 20)
        cam.dof.focus_distance = reach
        ob = bpy.data.objects.new(name, cam)
        coll.objects.link(ob)
        return ob

    made = []
    for i, s in enumerate(shots):
        ob = lens(f"Shot {i + 1}", s)
        ob.location = spot(s["pos"])
        ob.rotation_euler = (ob.location - spot(s["look"])).to_track_quat("Z", "Y").to_euler()
        made.append(ob)
    fly = None
    if len(shots) > 1:
        fly = lens("Fly-through", shots[0])
        aim = bpy.data.objects.new("Fly-through Target", None)
        aim.empty_display_size = 0.5
        coll.objects.link(aim)
        for i, s in enumerate(shots):
            for ob, p in ((fly, s["pos"]), (aim, s["look"])):
                ob.location = spot(p)
                ob.keyframe_insert("location", frame=1 + i * leg)
        track = fly.constraints.new("TRACK_TO")
        track.target = aim
        track.track_axis, track.up_axis = "TRACK_NEGATIVE_Z", "UP_Y"
        fly.data.dof.focus_object = aim
        if activate:
            scene.frame_start, scene.frame_end = 1, 1 + (len(shots) - 1) * leg
            scene.frame_set(1)
            scene["quarry_animated"] = True
    if activate and made:
        scene.camera = fly or made[0]
    return made


def add_turntable(scene, pivot, frames=240):
    scene["quarry_animated"] = True
    scene.frame_start, scene.frame_end = 1, frames
    pivot.rotation_mode = "XYZ"
    if pivot.animation_data:
        pivot.driver_remove("rotation_euler", 2)
    fc = pivot.driver_add("rotation_euler", 2)
    fc.driver.expression = f"(frame - 1) / {frames} * 2 * pi"


def buildup_group():
    """Blocks fly in layer by layer and snap into place."""
    name = "Quarry Build-up"
    if t := bpy.data.node_groups.get(name):
        return t
    t = bpy.data.node_groups.new(name, "GeometryNodeTree")
    t.is_modifier = True
    t.interface.new_socket("Geometry", in_out="INPUT", socket_type="NodeSocketGeometry")
    for n, d in (("Start Frame", 1.0), ("Frames per Layer", 2.0), ("Scatter", 14.0), ("Fly Time", 10.0), ("Drop", 5.0), ("Lowest", 0.0)):
        s = t.interface.new_socket(n, in_out="INPUT", socket_type="NodeSocketFloat")
        s.default_value = d
    t.interface.new_socket("Geometry", in_out="OUTPUT", socket_type="NodeSocketGeometry")
    k = Nodes(t)
    gi, go = k.add("NodeGroupInput").outputs, k.add("NodeGroupOutput").inputs
    split = k.add("GeometryNodeSplitEdges")
    k.put(split.inputs[0], gi["Geometry"])

    def per_face(v):
        n = k.add("GeometryNodeFieldOnDomain", data_type="FLOAT_VECTOR", domain="FACE")
        k.put(n.inputs[0], v)
        return n.outputs[0]

    pos = k.add("GeometryNodeInputPosition").outputs[0]
    nor = k.add("GeometryNodeInputNormal").outputs[0]
    inward = k.vmath("SUBTRACT", pos, k.vmath("SCALE", nor, scale=0.02))
    cell = per_face(k.vmath("ADD", k.vmath("FLOOR", inward), (0.5, 0.5, 0.5)))
    wn = k.add("ShaderNodeTexWhiteNoise", noise_dimensions="3D")
    k.put(wn.inputs["Vector"], cell)
    rnd = next(o for o in wn.outputs if o.type == "VALUE")
    frame = next(o for o in k.add("GeometryNodeInputSceneTime").outputs if o.name == "Frame")
    layer = k.math("MULTIPLY", k.math("SUBTRACT", k.split(cell)[2], gi["Lowest"]), gi["Frames per Layer"])
    start = k.math("ADD", k.math("ADD", gi["Start Frame"], layer), k.math("MULTIPLY", rnd, gi["Scatter"]))
    f = k.math("DIVIDE", k.math("SUBTRACT", frame, start), gi["Fly Time"], clamp=True)
    f = k.smooth(f, 0.0, 1.0)
    out = k.vmath("ADD", cell, k.vmath("SCALE", k.vmath("SUBTRACT", pos, cell), scale=f))
    lift = k.math("MULTIPLY", k.math("SUBTRACT", 1.0, f), gi["Drop"])
    sp = k.add("GeometryNodeSetPosition")
    k.put(sp.inputs["Geometry"], split.outputs[0])
    k.put(sp.inputs["Position"], k.vmath("ADD", out, k.join(0.0, 0.0, lift)))
    k.put(go["Geometry"], sp.outputs[0])
    t["quarry_nodes"] = len(t.nodes)  # shows whether anyone added to it
    return t


def add_buildup(scene, objects):
    g = buildup_group()
    lo, hi = bounds(corners(o) for o in objects)
    layers = max(1.0, float(hi[2] - lo[2]))
    per = min(2.0, 190.0 / layers)
    ids = {s.name: s.identifier for s in g.interface.items_tree if getattr(s, "in_out", "") == "INPUT"}
    for o in objects:
        if any(m.type == "NODES" and m.node_group == g for m in o.modifiers):
            continue
        m = o.modifiers.new("Build-up", "NODES")
        m.node_group = g
        for n, v in (("Lowest", float(lo[2])), ("Frames per Layer", per)):
            set_modifier_input(m, ids[n], v)
    scene["quarry_animated"] = True
    scene.frame_start, scene.frame_end = 1, max(scene.frame_end, int(layers * per + 60))
    # Open on the finished build; an empty first frame looks like a failed import.
    scene.frame_set(scene.frame_end)


def set_modifier_input(m, ident, value):
    try:
        m[ident] = value
    except (TypeError, KeyError):
        # Newer versions expose modifier inputs as properties.
        getattr(m.properties.inputs, ident).value = value


# --------------------------------------------------------------------- import


def import_scene(folder, context_scene=None, setup=True):
    return place_scene(folder, context_scene, setup)[0]


def place_scene(folder, context_scene=None, setup=True):
    """Import a scene folder. Gives its objects, and the lowest and highest corner of them all."""
    scene = context_scene or bpy.context.scene
    with open(os.path.join(folder, "scene.json"), encoding="utf-8") as f:
        data = json.load(f)
    if data.get("format") != 1:
        raise ValueError("This scene was written by a newer Quarry; update the add-on.")
    blob = np.memmap(os.path.join(folder, "mesh.bin"), dtype="u1", mode="r")
    scale = data["scale"]

    fresh = CONTROLS not in bpy.data.objects
    if fresh:  # leftovers whose controls were deleted would no longer respond
        for n in ("Quarry Block", "Quarry Water", "Quarry Flipbook", CONTROLS):
            if g := bpy.data.node_groups.get(n):
                g.name = n + " (old)"
    ctrl = ensure_controls(scene)
    if fresh:
        ctrl["time"], ctrl["water"] = float(data["time"]), float(data["water"])
    groups = shared_groups(scene, ctrl)

    images = Images(folder)
    mats = [build_material(m, images, groups) for m in data["materials"]]
    report(0.35)

    coll = bpy.data.collections.new(data["name"])
    scene.collection.children.link(coll)
    root = bpy.data.objects.new(data["name"], None)
    root.empty_display_size = 2.0
    root.scale = (scale,) * 3
    root["minecraft_location"] = data["world_location"]
    if data["use_world_location"]:
        root.location = [v * scale for v in data["world_location"]]
    coll.objects.link(root)
    objects, clouds, shelves = [], [], {}
    for i, o in enumerate(data["objects"]):
        ob, cloud = build_object(o, blob, mats)
        ob.parent = root
        kind = o.get("kind") or o.get("shelf")
        if kind and kind not in shelves:
            shelves[kind] = bpy.data.collections.new(kind)
            coll.children.link(shelves[kind])
        (shelves[kind] if kind else coll).objects.link(ob)
        objects.append(ob)
        clouds.append(cloud)
        report(0.35 + 0.45 * (i + 1) / len(data["objects"]))
    box = bounds(clouds)
    if data["lights"]:
        lamps = bpy.data.collections.new("Lamps")
        coll.children.link(lamps)
        build_lamps(data["lights"], lamps, root, ctrl)
    if setup:
        studio = bpy.data.collections.new("Sky and Cameras")
        scene.collection.children.link(studio)
        build_sky(scene, studio, ctrl)
        build_cameras(scene, studio, clouds, box, root, scale, data["animation"] == "turntable")
        scene_settings(scene)
        if getattr(scene, "compositing_node_group", "") is None:  # never over a compositor of your own
            build_film(scene, ctrl)
    if data.get("cameras"):
        build_shots(scene, studio if setup else coll, data["cameras"], root, scale, setup)
    if fresh:
        bpy.context.view_layer.update()  # cameras must know where they stand
        apply_look(scene, data.get("look", "natural"), box=box)
    if data.get("labels"):
        tags = bpy.data.collections.new("Name tags")
        coll.children.link(tags)
        build_labels(data["labels"], tags, root, scene.camera)
    if data["animation"] == "buildup":  # the land assembles; whoever lives on it just stands there
        add_buildup(scene, [o for o in objects if "quarry_kind" not in o])
    return objects, box


def sync_scene(folder, scene):
    """Swap a Quarry scene's contents for a new selection, in place.

    Cameras, the controls, modifiers and anything changed in the materials stay.
    """
    root = next((o for o in scene.objects if "minecraft_location" in o), None)
    if root is None:
        return import_scene(folder, scene)
    with open(os.path.join(folder, "scene.json"), encoding="utf-8") as f:
        data = json.load(f)
    if data.get("format") != 1:
        raise ValueError("This scene was written by a newer Quarry; update the add-on.")
    blob = np.memmap(os.path.join(folder, "mesh.bin"), dtype="u1", mode="r")
    ctrl = ensure_controls(scene)
    groups = shared_groups(scene, ctrl)
    parts = {o.get("quarry_part", o.name): o for o in land_of(root)}
    known = {}
    for ob in parts.values():
        for m in ob.data.materials:
            if m is not None:
                known.setdefault(m.get("quarry_name", m.name), m)
    images = Images(folder)
    mats = [known.get(m["name"]) or build_material(m, images, groups) for m in data["materials"]]

    coll = root.users_collection[0]
    shelves = {c.name.split(".")[0]: c for c in coll.children}
    stale = dict(parts)
    objects = []
    for o in data["objects"]:
        made, _ = build_object(o, blob, mats)
        old = stale.pop(o["name"], None)
        if old is None:
            made.parent = root
            kind = o.get("kind") or o.get("shelf")
            if kind and kind not in shelves:
                shelves[kind] = bpy.data.collections.new(kind)
                coll.children.link(shelves[kind])
            (shelves[kind] if kind else coll).objects.link(made)
            objects.append(made)
            continue
        gone, old.data = old.data, made.data
        if "origin" in o:
            old.location = made.location
        bpy.data.objects.remove(made)
        if gone.users == 0:
            bpy.data.meshes.remove(gone)
        objects.append(old)
    for ob in stale.values():
        me = ob.data
        bpy.data.objects.remove(ob)
        if me.users == 0:
            bpy.data.meshes.remove(me)

    def emptied(name):
        c = shelves.get(name)
        if c is None:
            c = bpy.data.collections.new(name)
            coll.children.link(c)
        for ob in list(c.objects):
            bpy.data.objects.remove(ob)
        return c

    lamps, tags = emptied("Lamps"), emptied("Name tags")
    build_lamps(data["lights"], lamps, root, ctrl)
    if data.get("labels"):
        build_labels(data["labels"], tags, root, scene.camera)
    root["minecraft_location"] = data["world_location"]
    # The air around it has to fit the new shape.
    lo, hi = box = bounds(corners(o) for o in land_of(root))
    for ob in [o for o in root.children if "quarry_air" in o]:
        kind, home = ob["quarry_air"], ob.users_collection[0]
        me = ob.data
        bpy.data.objects.remove(ob)
        bpy.data.meshes.remove(me)
        if kind == "mist":
            build_mist(home, root, ctrl, lo, hi)
        else:
            build_weather(scene, home, root, kind, lo, hi)
    set_haze(scene, root, box)
    return objects


# ------------------------------------------------------------------ live link

LINK = {"thread": None, "stop": None, "inbox": queue.Queue(), "on": False, "note": "Not connected", "applied": 0}


def link_listen(port, name, stop, inbox):
    """Ask Quarry for news about once a second. Runs beside Blender, never touches it."""
    import urllib.parse
    import urllib.request

    direct = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    url = f"http://127.0.0.1:{port}/api/link/poll?" + urllib.parse.urlencode({"file": name})
    have = None
    while not stop.is_set():
        try:
            with direct.open(url, timeout=3) as r:
                news = json.load(r)
            inbox.put(("on", True))
            if have is None:
                have = news["rev"]  # whatever was sent before we connected is old news
            elif news["rev"] != have and news.get("folder"):
                have = news["rev"]
                inbox.put(("scene", news["folder"]))
        except (OSError, ValueError, KeyError):
            inbox.put(("on", False))
        stop.wait(0.8)


def link_tick():
    """Blender's own thread: apply what the listener heard."""
    if LINK["thread"] is None:
        return None
    changed = False
    while True:
        try:
            what, value = LINK["inbox"].get_nowait()
        except queue.Empty:
            break
        if what == "on":
            note = "Connected to Quarry" if value else "Waiting for Quarry to answer"
            if LINK["on"] != value or (LINK["note"] != note and not LINK["note"].startswith(("Updated", "Could not"))):
                LINK["on"], LINK["note"], changed = value, note, True
            continue
        try:
            sync_scene(value, bpy.context.scene)
            LINK["applied"] += 1
            LINK["note"] = "Updated at " + time.strftime("%H:%M:%S")
            try:
                bpy.ops.ed.undo_push(message="Quarry update")
            except RuntimeError:
                pass
        except Exception as e:  # a broken update must not end the link
            LINK["note"] = f"Could not update: {e}"
        changed = True
    if changed and bpy.context.window_manager:
        for w in bpy.context.window_manager.windows:
            for area in w.screen.areas:
                if area.type == "VIEW_3D":
                    area.tag_redraw()
    return 0.4


def link_start(port=7272):
    link_stop()
    LINK["stop"] = threading.Event()
    LINK["inbox"] = queue.Queue()
    name = os.path.basename(bpy.data.filepath) or "an unsaved file"
    LINK["thread"] = threading.Thread(target=link_listen, args=(port, name, LINK["stop"], LINK["inbox"]), daemon=True)
    LINK["thread"].start()
    LINK["note"] = "Looking for Quarry"
    if not bpy.app.timers.is_registered(link_tick):
        bpy.app.timers.register(link_tick, first_interval=0.4, persistent=True)


def link_stop():
    if LINK["stop"] is not None:
        LINK["stop"].set()
    LINK.update(thread=None, stop=None, on=False, note="Not connected")


def shadow_room(scene):
    """EEVEE leaves shadows out once its room for them is full. A lamp needs up to six of the 2048 places."""
    lamps = sum(o.type == "LIGHT" for o in scene.objects)
    if lamps > 300 and getattr(scene.eevee, "shadow_pool_size", "") == "512":
        scene.eevee.shadow_pool_size = "1024"


def scene_settings(scene):
    for engine in ("BLENDER_EEVEE", "BLENDER_EEVEE_NEXT"):
        try:
            scene.render.engine = engine
            break
        except TypeError:
            pass
    ee = scene.eevee
    for name, value in (("use_raytracing", True), ("use_shadows", True), ("taa_render_samples", 64)):
        if hasattr(ee, name):
            setattr(ee, name, value)
    shadow_room(scene)
    if hasattr(scene, "cycles"):  # leaves stack many see-through layers
        scene.cycles.transparent_max_bounces = 32
        scene.cycles.samples = 256
        scene.cycles.use_denoising = True
        scene.cycles.sample_clamp_indirect = 10.0  # no fireflies from lamps in caves
        scene.cycles.caustics_reflective = scene.cycles.caustics_refractive = False
    vs = scene.view_settings
    try:
        vs.view_transform = "AgX"
        vs.look = "AgX - Medium High Contrast"
    except TypeError:
        pass


def clean_slate():
    for ob in list(bpy.data.objects):
        bpy.data.objects.remove(ob)
    for coll in list(bpy.data.collections):
        bpy.data.collections.remove(coll)
    bpy.ops.outliner.orphans_purge(do_recursive=True)


def prepare_windows(extent):
    """Open on the finished scene, not on a grey void."""
    for screen in bpy.data.screens:
        for area in screen.areas:
            if area.type != "VIEW_3D":
                continue
            sp = area.spaces.active
            sp.clip_end = max(1000.0, extent * 12)
            sp.shading.type = "MATERIAL"
            sp.shading.use_scene_lights = True
            sp.shading.use_scene_world = True
            sp.region_3d.view_perspective = "CAMERA"
            try:  # the lens finishing shows through the camera, not while modelling
                sp.shading.use_compositor = "CAMERA"
            except (AttributeError, TypeError):
                pass


def main(folder, out, early=False):
    clean_slate()
    scene = bpy.context.scene
    # Quarry starts Blender while the scene is still being written, and says
    # when it is there. If nothing comes there will be no scene.
    if early and sys.stdin.readline().strip() != "go":
        return
    report(0.05)
    _, (lo, hi) = place_scene(folder, scene)
    prepare_windows(float((hi - lo).max()))
    ctrl = bpy.data.objects[CONTROLS]
    for o in bpy.data.objects:
        o.select_set(False)
    ctrl.select_set(True)
    bpy.context.view_layer.objects.active = ctrl
    report(0.85)
    bpy.ops.wm.save_as_mainfile(filepath=out, compress=True)
    report(1.0)


# --------------------------------------------------------------------- render


def use_graphics_card(scene):
    """Cycles on the graphics card when there is one it can use."""
    try:
        prefs = bpy.context.preferences.addons["cycles"].preferences
        for kind in ("OPTIX", "CUDA", "HIP", "ONEAPI", "METAL"):
            try:
                prefs.compute_device_type = kind
            except TypeError:
                continue
            prefs.get_devices()
            cards = [d for d in prefs.devices if d.type != "CPU"]
            if cards:
                for d in prefs.devices:
                    d.use = d.type != "CPU"
                scene.cycles.device = "GPU"
                if hasattr(scene.cycles, "denoising_use_gpu"):
                    scene.cycles.denoising_use_gpu = True
                return
    except Exception:
        pass


class Faces:
    """The faces of a mesh as Quarry made it, to deal them out over several objects."""

    KNOWN = {"position", "material_index", "sharp_face", "UVMap", "Tint"}

    def __init__(self, ob):
        """Only takes what is still as Quarry made it, or something of yours could get lost."""
        me = self.mesh = ob.data
        at, nf = {a.name: a.data for a in me.attributes}, len(me.polygons)
        self.usable = (
            "quarry_part" in ob and nf > 0 and me.users == 1 and len(me.loops) == nf * 4 and len(me.materials) > 0
            and all(s.link != "OBJECT" and s.material for s in ob.material_slots)
            and {"position", "sharp_face", "UVMap", "Tint"} <= at.keys() and {n for n in at if n[0] != "."} <= self.KNOWN
        )
        if not self.usable:
            return

        def read(items, prop="value", kind=np.int32, width=1):
            a = np.empty(len(items) * width, dtype=kind)
            items.foreach_get(prop, a)
            return a

        self.slot = read(at["material_index"]) if "material_index" in at else np.zeros(nf, dtype=np.int32)
        self.usable = (
            (np.diff(read(me.polygons, "loop_start")) == 4).all()
            and read(at["sharp_face"], kind=bool).all() and self.slot.max() < len(me.materials)
        )
        if not self.usable:
            return
        self.co = read(at["position"], "vector", np.float32, 3).reshape(-1, 3)
        self.corner = read(at[".corner_vert"]).reshape(-1, 4)
        self.uv = read(me.uv_layers["UVMap"].uv, "vector", np.float32, 2).reshape(nf, 4, 2)
        self.tint = read(at["Tint"], "color_srgb", np.float32, 4).reshape(nf, 4, 4)[:, 0]

    def deal(self, ob, kind):
        """Give the faces of each kind an object. The first one stays where the object was; gives them all by kind."""
        order = np.argsort(kind, kind="stable")
        starts = np.flatnonzero(np.diff(kind[order], prepend=kind[order[0]] - 1))
        renamed, wanted = np.empty(len(self.co), dtype=np.int32), np.zeros(len(self.co), dtype=bool)
        place = np.empty(len(self.mesh.materials), dtype=np.int32)
        made = {}
        for part in np.split(order, starts[1:]):
            c, slots = self.corner[part], self.slot[part]
            used = np.flatnonzero(np.bincount(slots))
            place[used] = np.arange(len(used))
            wanted[c] = True
            mine = np.flatnonzero(wanted)
            wanted[mine] = False
            renamed[mine] = np.arange(len(mine))
            piece = build_mesh(
                self.mesh.name, [self.mesh.materials[i] for i in used], self.co[mine].ravel(), renamed[c].ravel(),
                self.uv[part].ravel(), self.tint[part], place[slots],
            )
            if made:  # the first piece stays in the object, for whatever points at it
                home, ob = ob.users_collection, ob.copy()
                for coll in home:
                    coll.objects.link(ob)
            ob.data = piece
            made[int(kind[part[0]])] = ob
        bpy.data.meshes.remove(self.mesh)
        return made


def lamps_of(scene):
    """The lamps that are on, where they are, and how far they shine as EEVEE reckons it."""
    lamps = [o for o in scene.objects if o.type == "LIGHT" and o.data.type == "POINT" and not o.hide_render]
    where = np.array([o.matrix_world.translation for o in lamps], dtype=float).reshape(-1, 3)
    faintest = 100 * max(scene.eevee.light_threshold, 1e-4)
    return lamps, where, np.array([max(o.data.energy, 0) / faintest for o in lamps]) ** 0.5


def lamps_near(lo, hi, where, reach):
    """How many lamps shine on a box."""
    gap = np.maximum(np.maximum(lo - where, where - hi), 0)
    return int((np.linalg.norm(gap, axis=1) < reach).sum())


def by_face(m):
    """Whether a modifier is Quarry's own build-up, which moves every face by itself and so does the same in pieces."""
    return m.type == "NODES" and m.node_group and m.node_group.get("quarry_nodes") == len(m.node_group.nodes)


def cut_up(scene, size=128):
    """Cut the land into pieces, for a render only; the file keeps whole layers.

    EEVEE draws the shadows of each lamp from all objects its light could touch. Hundreds
    of torches would each go through most of the world. More objects take time as well, so
    this only pays off where a dozen lamps or more are close by.
    """
    from mathutils import Vector

    _, where, reach = lamps_of(scene)
    for ob in list(scene.objects):
        if ob.type != "MESH" or not ob.visible_shadow or len(ob.data.polygons) < 20_000 or not all(map(by_face, ob.modifiers)):
            continue
        box = np.array([ob.matrix_world @ Vector(c) for c in ob.bound_box])
        if lamps_near(box.min(0), box.max(0), where, reach) < 12:
            continue
        f = Faces(ob)
        if f.usable:
            x, y = (np.floor(f.co[f.corner[:, 0], i] / size).astype(np.int64) for i in (0, 1))
            f.deal(ob, x << 32 | y & 0xFFFFFFFF)


# ------------------------------------------------------------ shadows of lamps


def cut_outs(mask):
    """As few rectangles as it easily takes to cover what is not see-through: left, bottom, right and top from 0 to 1."""
    left, (h, w), found = mask.copy(), mask.shape, []
    for y in range(h):
        for x in range(w):
            if left[y, x]:
                x2, y2 = x + 1, y + 1
                while x2 < w and left[y, x2]:
                    x2 += 1
                while y2 < h and left[y2, x:x2].all():
                    y2 += 1
                left[y:y2, x:x2] = False
                found.append((x / w, y / h, x2 / w, y2 / h))
    return np.array(found, dtype=np.float32).reshape(-1, 4)


def coarser(mask):
    """Half the detail, with as much to see through as before."""
    h, w = (n // 2 for n in mask.shape)
    full = mask[: h * 2, : w * 2].reshape(h, 2, w, 2).mean((1, 3)).ravel()
    out = np.zeros(h * w, dtype=bool)
    out[np.argsort(-full, kind="stable")[: round(mask.mean() * h * w)]] = True
    return out.reshape(h, w)


def cut_out(co, uv, shapes):
    """Lay the shapes of a texture onto faces that wear it. Gives the corners of what comes out."""
    lo, hi = uv.min(1), uv.max(1)
    first = np.floor(lo + 1e-4).astype(int)
    many = np.maximum(np.ceil(hi - 1e-4).astype(int) - first, 1)  # a joined face repeats its texture
    n = many.prod(1)
    face = np.repeat(np.arange(len(co)), n)
    k = np.arange(len(face)) - np.repeat(np.cumsum(n) - n, n)
    tile = first[face] + np.stack([k % many[face, 0], k // many[face, 0]], 1)
    a = np.maximum(tile[:, None] + shapes[None, :, :2], lo[face][:, None])
    b = np.minimum(tile[:, None] + shapes[None, :, 2:], hi[face][:, None])
    row, col = np.nonzero((b - a > 1e-4).all(2))
    a, b, face = a[row, col], b[row, col], face[row]
    # From places in the texture back to places in the world.
    e1, e2, d1, d2 = uv[:, 1] - uv[:, 0], uv[:, 3] - uv[:, 0], co[:, 1] - co[:, 0], co[:, 3] - co[:, 0]
    det = e1[:, 0] * e2[:, 1] - e1[:, 1] * e2[:, 0]
    det = np.where(np.abs(det) < 1e-9, np.inf, det)[:, None]
    du, dv = (d1 * e2[:, 1:] - d2 * e1[:, 1:]) / det, (d2 * e1[:, :1] - d1 * e2[:, :1]) / det
    start, du, dv = (co[:, 0] - du * uv[:, 0, :1] - dv * uv[:, 0, 1:])[face], du[face], dv[face]
    return np.stack([start + du * u[:, None] + dv * v[:, None] for u, v in (
        (a[:, 0], a[:, 1]), (b[:, 0], a[:, 1]), (b[:, 0], b[:, 1]), (a[:, 0], b[:, 1]))], 1).astype(np.float32)


def viewpoints(scene, video):
    """Where the camera is during the film, and how many pixels a block takes up one block away from it."""
    cam, r, now, spots = scene.camera, scene.render, scene.frame_current, []
    frames = np.unique(np.linspace(scene.frame_start, scene.frame_end, 24).astype(int)) if video else [now]
    for f in frames:
        if video:
            scene.frame_set(int(f))
        spots.append(cam.matrix_world.copy())
    if video:
        scene.frame_set(now)
    corners = cam.data.view_frame(scene=scene)
    wide = max(abs(corners[0].x - corners[2].x), 1e-6)
    if cam.data.type == "ORTHO":  # as if all of it were equally close
        return spots, r.resolution_x / wide
    return spots, r.resolution_x / wide * abs(corners[0].z)


def veil(scene, m, image):
    """How much light water or stained glass holds back, as its shader has it."""
    dark = float(image[..., 3].mean())
    if m["quarry_shade"] == "water":
        ctrl = bpy.data.objects.get(CONTROLS, {})
        real, clay = float(ctrl.get("water", 0.35)), float(ctrl.get("clay", 0.0))
        dark = (dark * 0.9 + 0.08) * (1 - real) + 0.4 * real
        dark += (1 - dark) * clay
    return min(max(dark, 0.0), 1.0)


def steady_shadows(scene, video, most=1_500_000):
    """Light from hundreds of lamps for the price of a few, in a render with EEVEE.

    As long as anything with holes in its texture throws a shadow, such as leaves, EEVEE
    draws the shadows of the lamps anew for every sample. So shapes cut out of real faces
    throw those shadows instead, unseen by the camera, and drawing them once is enough.
    Gives whether it could.
    """
    lamps, where, _ = lamps_of(scene)
    if len(lamps) < 12 or scene.camera is None:
        return False
    meshes = [o for o in scene.objects if o.type == "MESH" and "quarry_part" in o and not o.hide_render]
    shade = lambda m: m.get("quarry_shade", "") if m else ""
    pick = [o for o in meshes if any(map(shade, o.data.materials))]
    spots, sharp = viewpoints(scene, video)
    eyes = np.array([m.translation for m in spots], dtype=float)
    # Not for files from before materials told how they throw shadows, nor for a
    # build-up, where every face moves, nor for whole countries of leaves.
    steady = bool(pick) and not any(o.modifiers for o in meshes) and sum(len(o.data.polygons) for o in pick if o.name.startswith("Vegetation")) < 8_000_000
    # There is room for the shadows of some 600 lamps. The rest are the ones
    # furthest away, where the light on the ground is a dot or two.
    away, bare = np.min([np.linalg.norm(where - e, axis=1) for e in eyes], axis=0), {}
    for i in np.argsort(away, kind="stable")[600 if steady else 300 :]:
        d = lamps[i].data
        if d not in bare:
            bare[d] = d.copy()
            bare[d].use_shadow = False
        lamps[i].data = bare[d]
    if not steady:
        return False

    pool = []  # material, corners and texture places of faces, and how far away they are
    for ob in pick:
        mats, f = ob.data.materials, Faces(ob)
        if not f.usable:
            continue
        thin = np.array([bool(shade(m)) for m in mats])[f.slot]
        world = np.array(ob.matrix_world, dtype=np.float32)
        co = (f.co @ world[:3, :3].T + world[:3, 3])[f.corner]
        near = np.linalg.norm(np.maximum(np.maximum(co.min((0, 1)) - eyes, eyes - co.max((0, 1))), 0), axis=1).min()
        size = 32 if near < 512 else 128  # detail follows the distance to such a cube
        for i in np.unique(f.slot[thin]):
            if shade(mats[i]) == "none":
                continue
            mine = np.flatnonzero(f.slot == i)
            cell = np.floor(co[mine].mean(1) / size).astype(np.int64)
            _, first, cell = np.unique((cell + 2**20) @ (1 << 42, 1 << 21, 1), return_index=True, return_inverse=True)
            for n, part in enumerate(np.split(mine[np.argsort(cell, kind="stable")], np.cumsum(np.bincount(cell))[:-1])):
                lo = np.floor(co[mine[first[n]]].mean(0) / size) * size
                gap = np.maximum(np.maximum(lo - eyes, eyes - lo - size), 0)
                pool.append((mats[i], co[part], f.uv[part], max(float(np.linalg.norm(gap, axis=1).min()), 1.0)))
        made = f.deal(ob, thin.astype(np.int64)) if not thin.all() else {1: ob}
        if 1 in made:
            made[1].visible_shadow = False

    # Shapes no finer than a pixel, and coarser still if that is too many.
    ladder = {}
    for m in {p[0] for p in pool}:
        img = bpy.data.images[m["quarry_image"]]
        w, h = img.size
        px = np.empty(w * h * img.channels, dtype=np.float32)
        img.pixels.foreach_get(px)
        px = px.reshape(h, w, -1)[h - h // m.get("quarry_frames", 1) :]  # the first frame is at the top
        if m["quarry_shade"] != "holes":
            dark = veil(scene, m, px)
            rows = lambda n: np.array([(0, i / n, 1, (i + dark) / n) for i in range(n)], dtype=np.float32)
            ladder[m], whole = [(n, rows(n), 1) for n in (32, 16, 8, 4, 2)], rows(1)
        else:
            mask, ladder[m] = px[..., 3] > 0.5, []
            side = mask.mean() ** 0.5 / 2
            whole = np.array([(0.5 - side, 0.5 - side, 0.5 + side, 0.5 + side)], dtype=np.float32)
            while min(mask.shape) > 1:
                if max(mask.shape) <= 64:
                    ladder[m].append((max(mask.shape), cut_outs(mask), 1))
                mask = coarser(mask)
        # Where a block is less than a pixel, one shape stands for several blocks.
        ladder[m] += [(1 / n, whole, n * n) for n in (1, 2, 4, 8)]

    def shapes(m, far, slack):
        finest = sharp / (1.0 if scene.camera.data.type == "ORTHO" else far) / slack
        return next((step[1:] for step in ladder[m] if step[0] <= finest), ladder[m][-1][1:])

    def cost(m, far, slack):
        cut, stands_for = shapes(m, far, slack)
        return len(cut) / stands_for

    area = [float(np.ptp(uv, axis=1).prod(1).clip(0.05).sum()) for _, _, uv, _ in pool]
    slack = 1.0
    while slack < 1000 and sum(cost(m, far, slack) * a for (m, _, _, far), a in zip(pool, area)) > most:
        slack *= 1.5
    cells, stand = {}, {}
    for m, co, uv, far in pool:
        c = tuple(np.floor(co[0].mean(0) / 64).astype(int))
        cut, stands_for = shapes(m, far, slack)
        cut = cut_out(co, uv, cut)[stands_for // 2 :: stands_for]
        if stands_for > 1:
            mid = cut.mean(1, keepdims=True)
            cut = mid + (cut - mid) * stands_for**0.5
        cells.setdefault((c, m.use_backface_culling_shadow), []).append(cut)
    for (_, lets_out), parts in cells.items():
        co = np.concatenate(parts)
        n = len(co)
        if not n:
            continue
        if lets_out not in stand:
            stand[lets_out] = bpy.data.materials.new("Quarry shadows")
            stand[lets_out].use_backface_culling_shadow = lets_out
        ob = bpy.data.objects.new("Shadows", build_mesh(
            "Shadows", [stand[lets_out]], co.ravel(), np.arange(n * 4, dtype=np.int32), np.zeros(n * 8, dtype=np.float32),
            np.ones((n, 4), dtype=np.float32), np.zeros(n, dtype=np.int32),
        ))
        ob.visible_camera = False
        scene.collection.objects.link(ob)
    return True


def shoot(scene, **how):
    """Renders. Cleaning up the grain takes room on the graphics card; without it, the processor does that."""
    try:
        bpy.ops.render.render(**how)
    except RuntimeError:
        if scene.render.engine != "CYCLES" or not getattr(scene.cycles, "denoising_use_gpu", False):
            raise
        scene.cycles.denoising_use_gpu = False
        bpy.ops.render.render(**how)


def render(out, opts):
    """A picture or a film of the file that is open, without Blender's window."""
    scene = bpy.context.scene
    r = scene.render
    height = int(opts.get("height") or 1080) // 2 * 2
    r.resolution_x, r.resolution_y, r.resolution_percentage = height * 16 // 9 // 2 * 2, height, 100
    cam = bpy.data.objects.get(opts.get("camera") or "")
    if cam and cam.type == "CAMERA":
        scene.camera = cam
    video = bool(opts.get("video"))
    if opts.get("engine") == "cycles":
        r.engine = "CYCLES"
        scene.cycles.samples = 48 if video else 192
        r.use_persistent_data = video  # only what moved is sent to the card again
        use_graphics_card(scene)
    else:
        if video and hasattr(scene.eevee, "taa_render_samples"):
            scene.eevee.taa_render_samples = min(scene.eevee.taa_render_samples, 16)
        shadow_room(scene)
        if not steady_shadows(scene, video) or video:  # for one picture, cutting takes longer than it saves
            cut_up(scene)
    r.use_file_extension = False
    r.filepath = out
    report(0.02)
    if not video:
        if hasattr(r.image_settings, "media_type"):
            r.image_settings.media_type = "IMAGE"
        r.image_settings.file_format = "PNG"
        shoot(scene, write_still=True)
    else:
        if not scene.get("quarry_animated"):  # nothing moves yet: walk around it once
            pivot = bpy.data.objects.get("Camera Pivot")
            if pivot is None:
                raise RuntimeError("Nothing in this file moves, so there is no film to make")
            scene.camera = bpy.data.objects.get("Camera") or scene.camera
            add_turntable(scene, pivot, 192)
        if hasattr(r.image_settings, "media_type"):
            r.image_settings.media_type = "VIDEO"
        r.image_settings.file_format = "FFMPEG"
        r.ffmpeg.format, r.ffmpeg.codec = "MPEG4", "H264"
        r.ffmpeg.constant_rate_factor = "HIGH"
        r.ffmpeg.audio_codec = "NONE"
        r.fps = 24
        total = scene.frame_end - scene.frame_start + 1

        def tick(sc, *_):
            report(0.02 + 0.97 * (sc.frame_current - sc.frame_start + 1) / total)

        bpy.app.handlers.render_post.append(tick)
        shoot(scene, animation=True)
    report(1.0)


# --------------------------------------------------------------------- add-on


class QUARRY_OT_import(bpy.types.Operator):
    """Import a scene folder exported by Quarry"""

    bl_idname = "import_scene.quarry"
    bl_label = "Import Quarry scene"
    bl_options = {"UNDO"}

    filepath: bpy.props.StringProperty(subtype="FILE_PATH")
    filter_glob: bpy.props.StringProperty(default="scene.json", options={"HIDDEN"})
    setup: bpy.props.BoolProperty(
        name="Add sky, sun and cameras",
        description="Replace the scene's world and active camera with ones that fit the import",
        default=False,
    )

    def invoke(self, context, event):
        context.window_manager.fileselect_add(self)
        return {"RUNNING_MODAL"}

    def execute(self, context):
        folder = self.filepath if os.path.isdir(self.filepath) else os.path.dirname(self.filepath)
        if not os.path.exists(os.path.join(folder, "scene.json")):
            self.report({"ERROR"}, "Pick the scene.json inside a Quarry scene folder")
            return {"CANCELLED"}
        try:
            objects = import_scene(folder, context.scene, self.setup)
        except (ValueError, OSError) as e:
            self.report({"ERROR"}, str(e))
            return {"CANCELLED"}
        self.report({"INFO"}, f"Imported {sum(len(o.data.polygons) for o in objects):,} faces")
        return {"FINISHED"}


class QUARRY_OT_turntable(bpy.types.Operator):
    """Spin the Quarry cameras around the scene once every 240 frames"""

    bl_idname = "quarry.turntable"
    bl_label = "Turntable"
    bl_options = {"UNDO"}

    @classmethod
    def poll(cls, context):
        return "Camera Pivot" in bpy.data.objects

    def execute(self, context):
        add_turntable(context.scene, bpy.data.objects["Camera Pivot"])
        return {"FINISHED"}


class QUARRY_OT_buildup(bpy.types.Operator):
    """Make the selected objects assemble themselves block by block"""

    bl_idname = "quarry.buildup"
    bl_label = "Build-up"
    bl_options = {"UNDO"}

    @classmethod
    def poll(cls, context):
        return any(o.type == "MESH" for o in context.selected_objects)

    def execute(self, context):
        add_buildup(context.scene, [o for o in context.selected_objects if o.type == "MESH"])
        return {"FINISHED"}


class QUARRY_OT_look(bpy.types.Operator):
    """Switch the Quarry scene to a ready-made style"""

    bl_idname = "quarry.look"
    bl_label = "Look"
    bl_options = {"UNDO"}

    look: bpy.props.EnumProperty(items=[(k, v[0], "") for k, v in LOOKS.items()])

    @classmethod
    def poll(cls, context):
        return CONTROLS in bpy.data.objects

    def execute(self, context):
        if not apply_look(context.scene, self.look):
            self.report({"ERROR"}, "There is no Quarry scene in this file")
            return {"CANCELLED"}
        return {"FINISHED"}


class QUARRY_OT_link(bpy.types.Operator):
    """Follow Quarry: whatever is sent from its map replaces the scene here, in place"""

    bl_idname = "quarry.link"
    bl_label = "Connect to Quarry"

    def execute(self, context):
        if LINK["thread"] is None:
            link_start(context.window_manager.quarry_port)
        else:
            link_stop()
        return {"FINISHED"}


class QUARRY_PT_panel(bpy.types.Panel):
    bl_label = "Quarry"
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "Quarry"

    def draw(self, context):
        col = self.layout.column()
        ctrl = bpy.data.objects.get(CONTROLS)
        if ctrl:
            col.operator_menu_enum(QUARRY_OT_look.bl_idname, "look", text=LOOKS.get(context.scene.get("quarry_look", "natural"), LOOKS["natural"])[0])
            for name, *_ in KNOBS:
                if name in ctrl:
                    col.prop(ctrl, f'["{name}"]', text=name.capitalize(), slider=True)
        else:
            col.label(text="No Quarry scene in this file")
        col.separator()
        col.operator(QUARRY_OT_import.bl_idname, icon="IMPORT")
        row = col.row(align=True)
        row.operator(QUARRY_OT_turntable.bl_idname)
        row.operator(QUARRY_OT_buildup.bl_idname)
        box = self.layout.box()
        box.label(text="Live link")
        on = LINK["thread"] is not None
        box.operator(QUARRY_OT_link.bl_idname, text="Disconnect" if on else "Connect to Quarry", depress=on)
        if on:
            box.label(text=LINK["note"], icon="CHECKMARK" if LINK["on"] else "TIME")
        else:
            box.prop(context.window_manager, "quarry_port")


CLASSES = (QUARRY_OT_import, QUARRY_OT_turntable, QUARRY_OT_buildup, QUARRY_OT_look, QUARRY_OT_link, QUARRY_PT_panel)


def menu(self, context):
    self.layout.operator(QUARRY_OT_import.bl_idname, text="Quarry scene (scene.json)")


def register():
    for c in CLASSES:
        bpy.utils.register_class(c)
    bpy.types.WindowManager.quarry_port = bpy.props.IntProperty(
        name="Port", description="Where Quarry is running; it says so when it starts", default=7272, min=1, max=65535
    )
    bpy.types.TOPBAR_MT_file_import.append(menu)


def unregister():
    link_stop()
    bpy.types.TOPBAR_MT_file_import.remove(menu)
    del bpy.types.WindowManager.quarry_port
    for c in reversed(CLASSES):
        bpy.utils.unregister_class(c)


if __name__ == "__main__":
    if "--" in sys.argv:
        rest = sys.argv[sys.argv.index("--") + 1 :]
        if rest[0] == "--render":
            render(rest[1], json.loads(rest[2]))
        else:
            main(*rest[:2], early="--early" in rest)
    else:
        register()
