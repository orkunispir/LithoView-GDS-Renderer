# LithoView

A GDSII viewer that understands the process. It computes transistors, wells and taps from the masks, puts contacts on whatever they land on and metals above, then shows the result as a top view, a cross section along any line, or a 3D scene.

![Top view, 3D view and cross section of a SKY130 UART](docs/gui.png)

Written in Rust. The GUI uses egui and wgpu; the command line needs no GPU or display.

## Build

Needs stable Rust (on Windows also the Visual Studio C++ Build Tools).

```powershell
cargo build --release
```

This gives two programs in `target/release`: `lithoview` (command line and MCP server) and `lithoview-gui`.

## Graphical viewer

```powershell
target\release\lithoview-gui.exe layout.gds
```

Started without a file, it offers two built-in examples to try:

<img src="docs/start-screen.png" alt="Start screen with the two examples" width="480">

| Action | How |
|---|---|
| Try it out | *Examples* (or the buttons on the start screen) opens a built-in layout: a UART controller (digital) or a telescopic-cascode OTA (analog), both SKY130 |
| Move in 3D | Drag to orbit, right-drag or Shift-drag to pan, wheel to zoom to the cursor, double-click to centre, WASD + Q/E to travel |
| Move in the top view | Drag, wheel |
| Jump elsewhere | Click or drag in the overview map, bottom left. White is the top view, blue the 3D view, yellow the section line, which can be dragged there too |
| Cut | *Cut X* or *Cut Y* for a line through the centre, or Shift-drag to draw one at any angle. Drag the line or its ends to move it, in the top view or the overview map; Ctrl turns off snapping to horizontal and vertical |
| Open the 3D view along the cut | *Cut 3D* (X). The side you look into stays |
| Zoom the section | Wheel, drag; double-click resets |
| See through layers | *Translucent* (T). The layer panel then shows an opacity slider per layer |
| See it as a real die | *Realistic* at the top of the 3D pane; see [Die shots](#die-shots) |
| Pull the layers apart | *Explode* slider at the top of the 3D view. The silicon block and isolation stay. The wells rise as one layer, the transistors (poly, gate oxide, channels, source/drain and taps) as one layer above them, so each device stays whole, then the metals one gap per layer, each over a labelled plane. Contacts and vias become faint grey connectors that span from the layer below to the layer above, so the metals lead. 1 spreads them over a height equal to the width of the layout |
| List shapes at a point | Click in the top view. Esc closes the list |
| Change thickness, colour, visibility | Layer panel. Double-click a name to isolate a layer. The *…* button at the end of a row sets the sidewall angle and etch depth; it shows the angle when the walls are not vertical. *Walls > Typical angles* sets all at once: metals 5°, poly 2° and MiM 3° narrower at the top, contacts and vias 3° wider at the top (etched holes), silicon vertical. These are round values inside published ranges, not data for a specific process |
| Use another process | *Process > Load layer map*, or drop the file on the window. *Edit layer assignment* sets layers by hand |
| Follow your edits | The file is read again each time it is saved, for example from KLayout or a place-and-route flow. The view, the cut, the open cell and the layer settings stay. A file that is still being written is left until it is complete; until then the previous version stays on screen. *Auto* turns this off, *Reload* (F5) reads the file by hand |

![Exploded view of the OTA: wells, devices and each metal over a labelled plane](docs/exploded.png)

The 3D view turns around the surface in the middle of the view, and panning keeps the grabbed point under the cursor. The camera stays above the wafer and outside the silicon. Layers close to it fade, down to 12 % opacity, and zooming continues through them to the devices. *3D options* turns this off.

## Command line

Coordinates are micrometres. Any common layer name works: `met1`, `M1`, `MET1`, `OD`, `GatPoly`, `met*`.

```powershell
lithoview info chip.gds
lithoview top chip.gds -o top.png --region 60,60,80,74 --layers met*,via*
lithoview section chip.gds -o cut.svg --line 60,62,80,62
lithoview view3d chip.gds -o view.png --region 60,60,72,70 --cut 60,64,72,64
lithoview view3d chip.gds -o inside.png --translucent --opacity met1=0.1,poly=0.8
lithoview view3d chip.gds -o exploded.png --explode 1.5 -z 3
lithoview export chip.gds -o chip.html
lithoview export chip.gds -o block.glb --region 60,60,72,70
lithoview query chip.gds --region 60,60,61,61 --layers M1
```

- `section` also writes `.json` with exact slabs (layer, start, end, bottom, top).
- `export` writes `.html` (interactive, offline, three.js), `.glb` (best for Blender), `.obj` or `.stl`.
- Large GLB files share one mesh between all placements of a cell. `--instancing merged` gives one object per layer instead.
- Commands that write files print one JSON object. `info`, `cells` and errors do the same with `--json`.
- `lithoview demo` writes a synthetic layout of any size; `lithoview bench` times it.

### The HTML viewer

`lithoview export chip.gds -o chip.html` writes one file that works offline. It has the same mouse controls and overview map as the desktop viewer, plus touch: one finger orbits, two fingers pan and zoom.

The *Map*, *Section* and *Controls* buttons at the top right fold each panel away. On phones the page starts with only the layout, and the controls open as a sheet at the bottom.

For a cut view, press *Along X* or *Along Y* under *Cross section* (X toggles it). Move the cut with the slider, or drag the yellow line or its ends in the overview map. Shift-drag in the map draws a line at any angle. The 2D section appears at the bottom; wheel and drag zoom into it.

![A flip-flop in translucent mode](docs/flipflop-3d.png)

*Translucent layers* (T) works as in the desktop viewer; `--translucent` makes the file start that way.

The page never waits for the layout. Shapes are placed in short slices between frames, starting at the centre of the view. Switching a layer off is immediate; switching it on fills it in from there outwards.

### Die shots

`lithoview shot` renders the whole chip as a real die looks under a camera, instead of layer colours:

![Die shots of the OTA, an SRAM macro and the UART](docs/die-shots.png)

```powershell
lithoview shot chip.gds -o die.png
lithoview shot chip.gds -o die.gif            # turning once
lithoview shot chip.gds -o die.html           # turn it with the mouse
lithoview shot chip.gds -o face.png --tilt 0 --turn 0 --vivid 1
```

<img src="docs/die-shot.gif" alt="The OTA die turning" width="320" align="right">

It looks like an enhanced die shot. It's built on the optics of the stack but tuned to look clean:
- **Colour per area.** Each layer that shows from above has a die-shot hue: pale gold top metal, blue, teal, magenta and olive lower metals, copper-coloured poly and dark green silicon. These hues are blended with the thin-film interference colour of the nitride and oxide above it. The top films get thinner where the metal is dense, because polishing erodes it more, so blocks of different density take on clouds of different colour.
- **Rainbow metal, dark glossy silicon.** Metal is bare and shiny, and its reflection runs through the spectrum as the die turns, in soft bands broken up by the film clouds. Where the metal is dense and regular, it also acts as a grating and throws diffraction rainbows. Silicon and poly stay dark, with only a soft reflection of the lights.
- **Strip lights.** The studio lights are tall, narrow vertical softboxes, so they show as bars in the reflections. The main one is placed so that reflections are strongest with the die facing you straight on.

The die has a scribe border, a seal ring, sawn edges, and a ground back with the arcs of the grinding wheel. It stands level, nearly face-on (tilt -13°, turned 17°) unless `--spin`, `--tilt` and `--turn` say otherwise. `--vivid` sets the colour saturation (default 1.8). `--texture` sets the detail of the material maps (2048 texels on the long side by default).

The die turns slowly by itself, on a speed curve: about 10° per second with the front towards you, speeding up to 150° per second round the back, so most of the time shows the front. The GIF follows the same curve. In the HTML page and the desktop app:
- Drag sideways to turn the die freely; flick it to spin it. When you let go, it eases back to its own slow turn. *Turn* (Space in the page) stops and starts it.
- Drag up and down to tilt it, from lying back to facing down. It slows near either end instead of stopping hard.
- Wheel zooms, double-click returns to the starting view. *Angled*, *Front* and *Back* jump to fixed views.

In the desktop viewer, press *Realistic* at the top of the 3D pane. The material maps (the visible share of each layer, edges, pads, gratings and film colours) are made once in the background; the die is then shaded on the GPU with the same model as the HTML page, at full frame rate. *Export* writes the same PNG, GIF and HTML.

![The desktop viewer in Realistic mode](docs/gui-realistic.png)

## Use from an AI agent

`lithoview mcp` is a Model Context Protocol server on stdin/stdout. For Claude Code:

```powershell
claude mcp add lithoview -- C:\projects\LithoAwareGDSIIRenderer\target\release\lithoview.exe mcp
```

The agent can open a layout, look at it (`view_top`, `view_section`, `view_3d` return images), measure it (`query_region`, or `view_section` with `data: true`), change the stack and opacities (`set_layers`) and write models (`export_model`).

## From masks to devices

Active and implant layers are masks, not material. They say where trenches are etched and which dopant goes in. LithoView combines them the way a foundry's LVS deck does:

| Region | Computed as |
|---|---|
| P-well | Everything outside the n-well |
| Gate, gate oxide | Poly AND active |
| NMOS / PMOS channel | Gate in the p-well / n-well |
| N+ / P+ source and drain | Active outside the gate, N+ in the p-well / P+ in the n-well |
| N-well tap, substrate tap | Active outside the gate, N+ in the n-well / P+ in the p-well |
| Trench isolation | Everything outside active |

Poly blocks the implant, so source and drain end at the gate. The masks themselves can be shown in the top view (*Masks* in the layer panel).

## The process stack

A stack is an ordered list of generic layers with a thickness each. **Heights are never entered; they follow from the order**, so no thickness can put a layer in the wrong place. z = 0 is the silicon surface.

| Layer | Position |
|---|---|
| Deep well | Below the other wells |
| Wells | Below the trench isolation, rising to the junctions inside active |
| Source, drain, taps, channels | Top at z = 0, between the trenches |
| Poly | On the gate oxide over active, otherwise on the isolation |
| Contact | From silicon, or from poly, up to the first conductor |
| Metal *n*, via *n* | Alternating upwards; a via stops on a MiM plate when there is one |

Built in: `sky130`, `gf180mcu`, `ihp-sg13g2` and `generic`. The right one is chosen from the layer numbers. Back-end heights come from the open PDKs. Some well and implant depths are typical values, as each file's description says.

For other processes, use one of these:

- `--layermap file`. Names are translated to generic layers and a stack with typical thicknesses is built from them. Accepted formats:
  - Cadence Virtuoso stream map: `layer purpose stream datatype`, for example `METAL1 drawing 31 0`
  - Virtuoso technology file with a `streamLayers( ... )` section
  - Innovus stream-out map
  - KLayout `.lyp`
  - Plain text: `name layer datatype`
- `--map 68/20=M1` for single layers.
- `lithoview tech sky130 > my.json`, edit, then `--tech my.json`. This is the way to enter real thicknesses.

Layers without a place in the stack are drawn in the top view only.

### Die thickness

By default the silicon is a thin slab under the wells, 4 % of the layout size deep, which keeps 3D views tidy. Turn on *Die to scale* (*3D options* in the viewer, under *Silicon substrate* in exported HTML, `--die-to-scale` on the command line, `"die_to_scale": true` in a stack file) to end it at the back of the die instead: 300 µm below the surface by default, a typical die after back grinding (whole wafers are 725 to 775 µm). Change the thickness with `--thickness die=100` (also `wafer=`), `"die_thickness"` in a stack file, or the field next to the option. Down to just below the wells the silicon follows the Z exaggeration; the bulk underneath is drawn true to size, so a thick die does not dwarf an exaggerated stack. Mesh exports include the die with `--substrate`.

### Colours

The built-in colours are Cadence's stock display colours, with the assignments of the NCSU-style `display.drf` that [OpenRAM](https://raw.githubusercontent.com/VLSIDA/OpenRAM/stable/technology/scn4m_subm/tf/display.drf) ships: red poly, yellow contacts, light blue metal 1, magenta metal 2, navy metal 3, tan metal 4, and vias in the colour of the metal above.

That file describes a four-metal process and gives both wells the same colour. The colours of the p-well, deep n-well, local interconnect, metal 5 and up, channels, taps, gate oxide and MiM plates are our choices from the same palette. Trench isolation is dark gray. If your PDK differs, change them in the layer panel or in a stack file.

*Colours* in the viewer (a menu in the desktop app, a list in exported HTML, where the first entry is the colours the file was written with) or `--palette` on the command line switches all main layers at once. Each palette assigns colours by role (wells, n and p diffusion, poly, each metal level, vias), so it works for every process. Vias take the colour of the metal above unless the palette says otherwise:

| Palette | `--palette` | Notes |
|---|---|---|
| PDK default | `pdk` | The stack's own colours |
| KLayout | `klayout` | From `sky130A.lyp` in the SkyWater open PDK |
| Okabe-Ito | `okabe-ito` | Colour-blind safe ([Okabe & Ito, Color Universal Design](https://jfly.uni-koeln.de/color/)) |
| Tol muted | `tol-muted` | Colour-blind safe ([Paul Tol, Colour Schemes](https://sronpersonalpages.nl/~pault/)) |
| Tol vibrant | `tol-vibrant` | High contrast |
| Metals by height | `viridis` | Metals from violet to yellow bottom to top; useful in exploded views |

## How it stays fast

- **Nothing is flattened.** Each cell is stored and meshed once and drawn with instancing. Arrays stay arrays.
- **Detail follows the view.** Every cell, chunk and placement-tree node knows its area coverage per layer. Anything too small to see is drawn as a shaded box, so cost follows the number of pixels.
- **Device regions keep the hierarchy.** A cell gets a second version only where masks from outside change its result.
- **Motion comes first.** While a heavy view moves, detail drops to hold the frame rate; it returns as soon as the view rests.
- **Thickness is not geometry.** Meshes have unit height, so changing a thickness is immediate.
- **Meshes are made when first seen**, in parallel, with a budget per frame.

Measured on an i7-14700KF and RTX 4070 Ti SUPER. Top and 3D are software renders at 1600 x 1000; the GUI figure is the median frame during scripted panning, zooming and orbiting, with vsync.

| Layout | Polygons stored | If flattened | Open | Full top view | Full 3D view | GUI frame |
|---|---|---|---|---|---|---|
| UART (SKY130) | 32 k | 292 k | 42 ms | 150 ms | 98 ms | 17 ms |
| 2 kB SRAM (SKY130) | 156 k | 6.6 M | 144 ms | 145 ms | 116 ms | 17 ms |
| I/O library (SKY130) | 1.7 M | 1.1 M (top cell) | 340 ms | 215 ms | 260 ms | 17 ms |
| Synthetic array | 1.3 M | 1.5 G | 369 ms | 42 ms | 529 ms | 17 ms |

## Limits

- GDSII only (`.gds`, `.gds.gz`). Convert OASIS with KLayout first.
- Shapes are the drawn mask shapes, extruded with flat tops. A layer may set a sidewall angle in degrees from vertical (0 is vertical; a positive angle insets the top, and the drawn polygon is the bottom face) and an etch depth for a partial etch, which leaves a vertical foot under the sloped step. Spacers, LDD, silicide, lens effects and other topography are not modelled.
- In 3D, a contact or via is matched to poly or a MiM plate only within its own cell. Otherwise it runs down to the default surface, through the poly. Sections resolve this across cells.
- A layer map carries no thicknesses, so heights of other processes are typical values until you set them.
- Bipolar, high-voltage and other special devices are shown with the MOS rules above.
- The HTML viewer holds the whole selected cell; choose a smaller cell with `--cell` to export less.

## Code

| Path | Contents |
|---|---|
| `crates/core` | Parser, stack, hierarchy, traversal, sections, meshes, exporters, software renderers |
| `crates/cli` | Command line and MCP server; both call `ops.rs` |
| `crates/gui` | GUI and GPU renderer |
| `assets/tech` | Process stacks |
| `assets/web` | HTML viewer and bundled three.js (MIT) |

```powershell
cargo test --workspace
```

`tests/compare_klayout.py` compares sections and device regions with KLayout's own booleans. `lithoview-gui file.gds --play "<steps>" --screenshot out.png` drives the GUI with scripted input (steps are described at `Play` in `crates/gui/src/main.rs`).
