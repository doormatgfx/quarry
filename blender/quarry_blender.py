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
import sys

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
]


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
        for name, default, lo, hi, text in KNOBS:
            ctrl[name] = default
            ctrl.id_properties_ui(name).update(
                min=lo, max=hi, soft_min=lo, soft_max=hi, default=default, description=text
            )
    if ctrl.name not in scene.collection.all_objects:
        scene.collection.objects.link(ctrl)
    return ctrl


def controls_group(scene, ctrl):
    name = CONTROLS
    if t := bpy.data.node_groups.get(name):
        return t
    outs = [(k[0], F) for k in KNOBS if k[0] != "time"] + [("ticks", F)]
    t, k, _, go = new_group(name, [], outs)
    for knob, *_ in outs:
        n = k.add("ShaderNodeValue", label=knob)
        if knob == "ticks":
            fps = scene.render.fps / scene.render.fps_base
            fc = n.outputs[0].driver_add("default_value")
            fc.driver.expression = f"frame * 20 / {fps:g}"
        else:
            drive(n.outputs[0], "default_value", knob, ctrl)
        k.put(go[knob], n.outputs[0])
    return t


def flipbook_group(controls):
    name = "Quarry Flipbook"
    if t := bpy.data.node_groups.get(name):
        return t
    t, k, gi, go = new_group(
        name, [("UV", V, None), ("Frames", F, 1.0), ("Ticks", F, 1.0)], [("UV", V)]
    )
    now = k.group(controls).outputs["ticks"]
    x, y, _ = k.split(gi["UV"])
    down = k.math("FRACT", k.math("SUBTRACT", 1.0, y))
    frame = k.math("FLOOR", k.math("FLOORED_MODULO", k.math("DIVIDE", now, gi["Ticks"]), gi["Frames"]))
    v = k.math("DIVIDE", k.math("ADD", down, frame), gi["Frames"])
    k.put(go["UV"], k.join(x, k.math("SUBTRACT", 1.0, v), 0.0))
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

    b = k.add("ShaderNodeBsdfPrincipled")
    k.put(b.inputs["Base Color"], col)
    k.put(b.inputs["Roughness"], rough)
    k.put(b.inputs["Metallic"], k.math("MULTIPLY", gi["Metallic"], k.math("SUBTRACT", 1.0, snow)))
    k.put(b.inputs["Specular IOR Level"], k.lerp(wet, 0.25, 0.5))
    k.put(b.inputs["Normal"], normal)
    k.put(b.inputs["Emission Color"], gi["Glow"])
    k.put(b.inputs["Emission Strength"], k.math("MULTIPLY", gi["Glow Level"], ctl["glow"]))
    leaf = k.add("ShaderNodeBsdfTranslucent")
    k.put(leaf.inputs["Color"], col)
    k.put(leaf.inputs["Normal"], normal)
    m = k.add("ShaderNodeMixShader")
    k.put(m.inputs[0], k.math("MULTIPLY", gi["Leaf"], 0.4))
    k.put(m.inputs[1], b.outputs[0])
    k.put(m.inputs[2], leaf.outputs[0])
    k.put(go["Shader"], m.outputs[0])
    return t


def water_group(controls):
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
    drift = k.math("MULTIPLY", ctl["ticks"], 0.012)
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
    k.put(go["EEVEE"], blend(thin.outputs[0]))

    # Let sunlight through, or everything under water would be pitch black.
    path = k.add("ShaderNodeLightPath")
    through = k.add("ShaderNodeBsdfTransparent")
    k.put(through.inputs[0], k.mix(0.5, tint, (1, 1, 1, 1)))
    out = k.add("ShaderNodeMixShader")
    k.put(out.inputs[0], path.outputs["Is Shadow Ray"])
    k.put(out.inputs[1], blend(real.outputs[0]))
    k.put(out.inputs[2], through.outputs[0])
    k.put(go["Shader"], out.outputs[0])
    return t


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
    if mat.node_tree is None:
        mat.use_nodes = True
    t = mat.node_tree
    t.nodes.clear()
    k = Nodes(t)
    k.x = -900
    uv = k.add("ShaderNodeUVMap", uv_map="UVMap").outputs[0]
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
    k.put(out.inputs[0], sh)
    out.location = (k.x + 200, 0)
    return mat


# --------------------------------------------------------------------- meshes


def build_object(o, blob, mats):
    nv, nf, at = o["verts"], o["faces"], o["offset"]

    def take(kind, n):
        nonlocal at
        a = np.frombuffer(blob, dtype=kind, count=n, offset=at)
        at += a.nbytes
        return a

    co = take("<f4", nv * 3)
    corner = take("<u4", nf * 4)
    uv = take("<f4", nf * 8)
    tint = take("u1", nf * 4).reshape(-1, 4)
    slot = take("<u2", nf)

    me = bpy.data.meshes.new(o["name"])
    me.vertices.add(nv)
    me.vertices.foreach_set("co", co)
    me.loops.add(nf * 4)
    me.loops.foreach_set("vertex_index", corner.astype(np.int32))
    me.polygons.add(nf)
    me.polygons.foreach_set("loop_start", np.arange(0, nf * 4, 4, dtype=np.int32))
    for i in o["materials"]:
        me.materials.append(mats[i])
    me.polygons.foreach_set("material_index", slot.astype(np.int32))
    layer = me.uv_layers.new(name="UVMap", do_init=False)
    layer.uv.foreach_set("vector", uv)
    attr = me.color_attributes.new("Tint", "BYTE_COLOR", "CORNER")
    rgba = np.repeat(tint.astype(np.float32) / 255.0, 4, axis=0)
    attr.data.foreach_set("color_srgb", rgba.ravel())
    me.polygons.foreach_set("use_smooth", np.zeros(nf, dtype=bool))
    me.update(calc_edges=True)
    me.validate()
    return bpy.data.objects.new(o["name"], me)


# ------------------------------------------------------------- light and view


def build_lamps(lights, coll, root, ctrl):
    shared = {}
    for l in lights:
        key = (tuple(round(c, 2) for c in l["color"]), l["level"], min(l["count"], 16))
        data = shared.get(key)
        if data is None:
            data = bpy.data.lights.new("Glow", "POINT")
            data.color = l["color"]
            data.shadow_soft_size = 0.25
            watts = 130.0 * (l["level"] / 15) ** 2 * key[2] ** 0.5
            drive(data, "energy", f"{watts:.2f} * glow", ctrl)
            shared[key] = data
        ob = bpy.data.objects.new("Glow", data)
        ob.location = l["pos"]
        ob.parent = root
        coll.objects.link(ob)


HEIGHT = "sin((time - 6) / 12 * pi)"  # of the sun, -1 to 1


def build_sky(scene, coll, ctrl):
    for name, color, power, flip in (
        ("Sun", (1.0, 0.93, 0.82), f"5.0 * smoothstep(-0.12, 0.2, {HEIGHT})", ""),
        ("Moon", (0.55, 0.68, 1.0), f"1.7 * smoothstep(0.0, 0.35, -{HEIGHT})", "-"),
    ):
        d = bpy.data.lights.new(name, "SUN")
        d.color = color
        d.angle = math.radians(1.2)
        ob = bpy.data.objects.new(name, d)
        coll.objects.link(ob)
        ob.location = (0, 0, 60)
        ob.rotation_euler = (0, 0, 0)
        drive(d, "energy", power, ctrl)
        if not flip:  # golden when it is low
            drive(d, "color", f"0.5 + 0.43 * smoothstep(0.0, 0.5, {HEIGHT})", ctrl, 1)
            drive(d, "color", f"0.2 + 0.62 * smoothstep(0.0, 0.5, {HEIGHT})", ctrl, 2)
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

    day = driven(f"smoothstep(-0.12, 0.3, {HEIGHT})")
    dusk = driven(f"max(0, 1 - abs({HEIGHT} - 0.04) * 4)")
    z = k.split(k.add("ShaderNodeTexCoord").outputs["Generated"])[2]
    up = k.math("POWER", k.math("MAXIMUM", z, 0.0), 0.5)
    top = k.mix(day, (0.016, 0.028, 0.085, 1), (0.13, 0.32, 0.82, 1))
    low = k.mix(day, (0.045, 0.068, 0.165, 1), (0.58, 0.74, 0.95, 1))
    top = k.mix(k.math("MULTIPLY", dusk, 0.8), top, (0.17, 0.19, 0.42, 1))
    low = k.mix(k.math("MULTIPLY", dusk, 0.85), low, (0.95, 0.36, 0.12, 1))
    bg = k.add("ShaderNodeBackground")
    k.put(bg.inputs[0], k.mix(up, low, top))
    k.put(bg.inputs[1], 1.0)
    k.put(k.add("ShaderNodeOutputWorld").inputs[0], bg.outputs[0])
    scene.world = world


def bounds(objects):
    lo, hi = np.full(3, np.inf), np.full(3, -np.inf)
    for o in objects:
        co = np.empty(len(o.data.vertices) * 3, dtype=np.float32)
        o.data.vertices.foreach_get("co", co)
        co = co.reshape(-1, 3)
        lo, hi = np.minimum(lo, co.min(0)), np.maximum(hi, co.max(0))
    return lo, hi


def outline(objects, lo, hi):
    """A few thousand points that stand for the whole shape, for framing."""
    step = max(float((hi - lo).max()) / 64, 1e-6)
    grid = np.zeros(((hi - lo) / step).astype(int) + 2, dtype=bool)
    for o in objects:
        co = np.empty(len(o.data.vertices) * 3, dtype=np.float32)
        o.data.vertices.foreach_get("co", co)
        i = np.rint((co.reshape(-1, 3) - lo) / step).astype(int)
        grid[i[:, 0], i[:, 1], i[:, 2]] = True
    return np.argwhere(grid) * step + lo


def build_cameras(scene, coll, objects, root, scale, turntable):
    from mathutils import Vector

    lo, hi = bounds(objects)
    points = outline(objects, lo, hi) * scale + np.array(root.location)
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


def add_turntable(scene, pivot, frames=240):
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
    return t


def add_buildup(scene, objects):
    g = buildup_group()
    lo, hi = bounds(objects)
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
    controls = controls_group(scene, ctrl)
    groups = {"flipbook": flipbook_group(controls), "block": block_group(controls), "water": water_group(controls)}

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
    objects = []
    for i, o in enumerate(data["objects"]):
        ob = build_object(o, blob, mats)
        ob.parent = root
        coll.objects.link(ob)
        objects.append(ob)
        report(0.35 + 0.45 * (i + 1) / len(data["objects"]))
    if data["lights"]:
        lamps = bpy.data.collections.new("Lamps")
        coll.children.link(lamps)
        build_lamps(data["lights"], lamps, root, ctrl)
    if setup:
        studio = bpy.data.collections.new("Sky and Cameras")
        scene.collection.children.link(studio)
        build_sky(scene, studio, ctrl)
        build_cameras(scene, studio, objects, root, scale, data["animation"] == "turntable")
        scene_settings(scene)
    if data["animation"] == "buildup":
        add_buildup(scene, objects)
    return objects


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
    if hasattr(scene, "cycles"):  # leaves stack many see-through layers
        scene.cycles.transparent_max_bounces = 32
        scene.cycles.samples = 256
        scene.cycles.use_denoising = True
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


def main(folder, out):
    clean_slate()
    scene = bpy.context.scene
    report(0.05)
    objects = import_scene(folder, scene)
    lo, hi = bounds(objects)
    prepare_windows(float((hi - lo).max()))
    ctrl = bpy.data.objects[CONTROLS]
    for o in bpy.data.objects:
        o.select_set(False)
    ctrl.select_set(True)
    bpy.context.view_layer.objects.active = ctrl
    report(0.85)
    bpy.ops.wm.save_as_mainfile(filepath=out, compress=True)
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


class QUARRY_PT_panel(bpy.types.Panel):
    bl_label = "Quarry"
    bl_space_type = "VIEW_3D"
    bl_region_type = "UI"
    bl_category = "Quarry"

    def draw(self, context):
        col = self.layout.column()
        ctrl = bpy.data.objects.get(CONTROLS)
        if ctrl:
            for name, *_ in KNOBS:
                col.prop(ctrl, f'["{name}"]', text=name.capitalize(), slider=True)
        else:
            col.label(text="No Quarry scene in this file")
        col.separator()
        col.operator(QUARRY_OT_import.bl_idname, icon="IMPORT")
        row = col.row(align=True)
        row.operator(QUARRY_OT_turntable.bl_idname)
        row.operator(QUARRY_OT_buildup.bl_idname)


CLASSES = (QUARRY_OT_import, QUARRY_OT_turntable, QUARRY_OT_buildup, QUARRY_PT_panel)


def menu(self, context):
    self.layout.operator(QUARRY_OT_import.bl_idname, text="Quarry scene (scene.json)")


def register():
    for c in CLASSES:
        bpy.utils.register_class(c)
    bpy.types.TOPBAR_MT_file_import.append(menu)


def unregister():
    bpy.types.TOPBAR_MT_file_import.remove(menu)
    for c in reversed(CLASSES):
        bpy.utils.unregister_class(c)


if __name__ == "__main__":
    if "--" in sys.argv:
        main(*sys.argv[sys.argv.index("--") + 1 :][:2])
    else:
        register()
