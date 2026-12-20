//! High-level API shared by the command line, the MCP server and the GUI.
//! Public coordinates are micrometres.

use crate::export::Everything;
use crate::gds::{LayerKey, Library};
use crate::geom::{Rect, Xf};
use crate::scene::Scene;
use crate::devices::extents;
use crate::tech::{parse_layermap, Kind, MapEntry, Part, Tech};
use crate::walk::{walk, Sink};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct OpenOpts {
    /// Built-in stack or JSON file. Detected from the layer numbers when absent.
    pub tech: Option<String>,
    /// Layer map (Virtuoso, Innovus, `.lyp` or plain text) used to build or extend the stack.
    pub layermap: Option<PathBuf>,
    /// Extra `layer/datatype=name` assignments.
    pub map: Vec<String>,
    /// `layer=micrometres` overrides.
    pub thickness: Vec<String>,
    pub cell: Option<String>,
}

pub struct Session {
    pub path: PathBuf,
    /// The file as drawn. The scene works on a derived copy of its hierarchy.
    pub lib: Arc<Library>,
    /// Open cell, as an index into `lib`.
    pub top: usize,
    /// Names from the layer map, if one was loaded.
    pub names: Vec<MapEntry>,
    sizes: Vec<Rect>,
    pub scene: Scene,
    /// Share of polygons whose layer the stack recognises.
    pub recognised: f64,
    pub notes: Vec<String>,
}

impl Session {
    pub fn open(path: impl AsRef<Path>, o: &OpenOpts) -> Result<Session> {
        let lib = Library::open(&path)?;
        Session::from_library(path.as_ref().into(), lib, o)
    }

    pub fn from_library(path: PathBuf, lib: Library, o: &OpenOpts) -> Result<Session> {
        let mut notes = lib.warnings.clone();
        let mut names = Vec::new();
        let mut tech = match (&o.tech, &o.layermap) {
            (Some(t), None) => Tech::load(t)?,
            (t, Some(m)) => {
                let text = std::fs::read_to_string(m).with_context(|| format!("cannot read layer map {}", m.display()))?;
                names = parse_layermap(&text);
                if names.is_empty() {
                    bail!("{} contains no layers; expected lines of `layer purpose stream-layer datatype` or a .lyp file", m.display());
                }
                match t {
                    Some(t) => {
                        let mut t = Tech::load(t)?;
                        // The map replaces the stack's own numbers.
                        t.layers.iter_mut().for_each(|l| l.gds.clear());
                        for e in &names {
                            if let Some(id) = e.target() {
                                // Names without a counterpart in this stack are simply not used.
                                let _ = t.add_mapping(&id, &format!("{}/{}", e.key.0, e.key.1));
                            }
                        }
                        t
                    }
                    None => {
                        let (t, unknown) = Tech::from_map(&names, Some(&lib))?;
                        if !unknown.is_empty() {
                            notes.push(format!("not placed in the stack: {}", unknown.join(", ")));
                        }
                        t
                    }
                }
            }
            (None, None) => match Tech::detect(&lib) {
                Some((t, _)) => t,
                None => {
                    if o.map.is_empty() {
                        notes.push(
                            "no built-in process matches these layer numbers; assign them with a layer map or layer/datatype=name".into(),
                        );
                    }
                    Tech::generic(6, true, true)
                }
            },
        };
        for m in &o.map {
            let (k, n) = m.split_once('=').with_context(|| format!("expected layer/datatype=name, got {m}"))?;
            tech.add_mapping(n.trim(), k.trim())?;
        }
        for t in &o.thickness {
            let (n, v) = t.split_once('=').with_context(|| format!("expected layer=micrometres, got {t}"))?;
            tech.set_thickness(n.trim(), v.trim().parse().with_context(|| format!("bad thickness in {t}"))?)?;
        }
        let top = lib.top(o.cell.as_deref())?;
        Ok(Session::assemble(path, Arc::new(lib), tech, top, names, notes))
    }

    fn assemble(path: PathBuf, lib: Arc<Library>, mut tech: Tech, top: usize, names: Vec<MapEntry>, mut notes: Vec<String>) -> Session {
        tech.layers.retain(|l| !(l.kind == Kind::Marker && l.id.starts_with("gds_")));
        let counts = lib.layer_counts();
        let total: usize = counts.values().sum();
        let known: usize = counts.iter().filter(|(k, _)| tech.lookup(**k).is_some()).map(|(_, n)| n).sum();
        let recognised = if total == 0 { 0.0 } else { known as f64 / total as f64 };
        let dropped = tech.add_markers(&lib, known == 0, &names);
        if dropped > 0 {
            notes.push(format!("{dropped} unrecognised layers are not listed"));
        }
        let scene = Scene::build(&lib, tech, top);
        notes.extend(scene.notes.iter().cloned());
        let sizes = extents(&lib, |_| true);
        Session { path, scene, lib, top, names, sizes, recognised, notes }
    }

    /// Reads the file again after it changed on disk. The process stack is kept with every
    /// change made to it (mapping, thicknesses, colours, visibility), and so is the open
    /// cell while the file still has it; otherwise the largest top cell opens. A file that
    /// stops before ENDLIB is refused, as it is most likely still being written.
    pub fn reload(&self) -> Result<Session> {
        self.reloader().run()
    }

    /// What [`Session::reload`] needs, to run it on another thread.
    pub fn reloader(&self) -> Reload {
        Reload {
            path: self.path.clone(),
            tech: self.scene.tech.clone(),
            names: self.names.clone(),
            cell: self.lib.cells[self.top].name.clone(),
        }
    }

    /// Rebuilds the scene after the layer mapping or the process changed.
    pub fn set_tech(&mut self, tech: Tech) -> Result<()> {
        tech.validate()?;
        *self = Session::assemble(self.path.clone(), self.lib.clone(), tech, self.top, std::mem::take(&mut self.names), vec![]);
        Ok(())
    }

    pub fn set_cell(&mut self, name: &str) -> Result<()> {
        self.top = self.lib.top(Some(name))?;
        self.scene = Scene::build(&self.lib, self.scene.tech.clone(), self.top);
        Ok(())
    }

    /// Replaces all layer assignments. Generic ids that the stack lacks extend it, while
    /// thicknesses and colours of existing layers are kept.
    pub fn remap(&mut self, assign: &[(LayerKey, Option<String>)]) -> Result<()> {
        let old = self.scene.tech.portable();
        let entry = |(k, id): &(LayerKey, Option<String>)| id.as_ref().map(|id| MapEntry { name: id.clone(), purpose: String::new(), key: *k });
        let rows: Vec<MapEntry> = assign.iter().filter_map(entry).collect();
        let mut t = if rows.iter().all(|r| old.index(&r.name).is_some()) {
            old
        } else {
            let mut t = Tech::from_map(&rows, None)?.0;
            for l in &mut t.layers {
                if let Some(i) = old.index(&l.id) {
                    *l = old.layers[i].clone();
                }
            }
            t
        };
        t.layers.iter_mut().for_each(|l| l.gds.clear());
        for r in &rows {
            t.add_mapping(&r.name, &format!("{}/{}", r.key.0, r.key.1))?;
        }
        self.set_tech(t)
    }

    /// Size of the open cell if it were flattened.
    pub fn flat_polys(&self) -> f64 {
        self.lib.flat_counts()[self.top]
    }

    pub fn set_thickness(&mut self, layer: &str, um: f64) -> Result<()> {
        self.scene.tech.set_thickness(layer, um)?;
        self.scene.restack();
        Ok(())
    }

    /// Bit mask for a layer selection. `layers` are shown exclusively, `hide` is removed.
    /// Names may be any alias, or `*` patterns such as `met*`.
    pub fn mask(&self, layers: &[String], hide: &[String], flat: bool) -> Result<u64> {
        let sc = &self.scene;
        let pick = |names: &[String]| -> Result<u64> {
            let mut m = 0;
            for n in names.iter().flat_map(|s| s.split(',')).map(str::trim).filter(|s| !s.is_empty()) {
                let hit: Vec<usize> = match n.strip_suffix('*') {
                    Some(p) => (0..sc.tech.layers.len()).filter(|&i| sc.tech.layers[i].id.starts_with(p)).collect(),
                    None => vec![sc.tech.find(n)?],
                };
                if hit.is_empty() {
                    bail!("no layer matches {n}");
                }
                for (i, s) in sc.solids.iter().enumerate() {
                    let kind = sc.tech.layers[s.layer].kind;
                    // In the silicon, "active" stands for the regions made from that mask.
                    let part_of = |h: &usize| {
                        let (id, kh) = (sc.tech.layers[s.layer].id.as_str(), sc.tech.layers[*h].kind);
                        match sc.tech.layers[*h].id.as_str() {
                            "nimplant" => id == "n_sd" || id == "n_tap",
                            "pimplant" => id == "p_sd" || id == "p_tap",
                            _ => kh == Kind::Active && matches!(kind, Kind::Diffusion | Kind::Channel),
                        }
                    };
                    let on = hit.contains(&s.layer) || (!flat && hit.iter().any(part_of));
                    if on && kind.shown(flat) && (!flat || s.part == Part::Body) {
                        m |= 1 << i;
                    }
                }
            }
            Ok(m)
        };
        let base = if layers.iter().all(|l| l.trim().is_empty()) { sc.visible_mask(flat) } else { pick(layers)? };
        Ok(base & !pick(hide)?)
    }

    /// Converts a region in micrometres, checking that it makes sense.
    pub fn region(&self, r: Option<[f64; 4]>) -> Result<Option<Rect>> {
        let Some([x0, y0, x1, y1]) = r else { return Ok(None) };
        if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) || x0 == x1 || y0 == y1 {
            bail!("the region needs a finite width and height");
        }
        let q = Rect::new(x0, y0, x1, y1).scale(1.0 / self.scene.dbu());
        if !q.touches(&self.scene.extent()) {
            let e = self.scene.extent().scale(self.scene.dbu());
            bail!("the region lies outside the layout, which spans {:.3},{:.3} to {:.3},{:.3} um", e.x0, e.y0, e.x1, e.y1);
        }
        Ok(Some(q))
    }

    /// Machine-readable summary of the file, stack and hierarchy.
    pub fn info(&self) -> Value {
        let sc = &self.scene;
        let lib = &self.lib;
        let e = sc.extent().scale(sc.dbu());
        let flat = lib.flat_counts();
        let stored = lib.stored_polys();
        let placed: Vec<Value> =
            self.layers().into_iter().filter(|l| l["polygons"].as_u64() > Some(0) || l["present"] == true).collect();
        json!({
            "file": self.path.display().to_string(),
            "library": lib.name,
            "dbu_um": lib.dbu_um,
            "tech": sc.tech.name,
            "recognised_fraction": (self.recognised * 1e4).round() / 1e4,
            "top_cell": lib.cells[self.top].name,
            "other_top_cells": lib.tops.iter().filter(|&&t| t != self.top).take(20).map(|&t| lib.cells[t].name.as_str()).collect::<Vec<_>>(),
            "top_cell_count": lib.tops.len(),
            "bbox_um": [e.x0, e.y0, e.x1, e.y1],
            "size_um": [e.w(), e.h()],
            "cells": lib.cells.len(),
            "stored_polygons": stored,
            "flattened_polygons": flat[self.top],
            "layers": placed,
            "notes": self.notes,
        })
    }

    /// The stack from bottom to top with the heights derived from process order.
    pub fn layers(&self) -> Vec<Value> {
        let sc = &self.scene;
        let counts = self.lib.layer_counts();
        let used = sc.top_cell().mask;
        let r = |v: f64| (v * 1e6).round() / 1e6;
        sc.tech
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| {
                let n: usize =
                    l.gds.iter().filter_map(|g| crate::tech::parse_key(g)).filter_map(|k| counts.get(&k)).sum();
                let s = sc.solids.iter().find(|s| s.layer == i).unwrap();
                let mut j = json!({
                    "id": l.id, "name": l.name, "kind": l.kind, "gds": l.gds, "polygons": n,
                    "color": l.color, "visible": l.visible,
                });
                if l.kind.derived() || l.id == "pwell" {
                    j["derived"] = json!(true);
                    j["present"] = json!(sc.solids.iter().enumerate().any(|(k, s)| s.layer == i && used >> k & 1 == 1));
                }
                if !l.kind.flat() {
                    j["thickness_um"] = json!(l.thickness);
                    j["z_um"] = json!([r(s.z0), r(s.z1)]);
                    j["sidewall_deg"] = json!(l.sidewall_deg);
                    j["etch_depth_um"] = json!(l.etch_depth_um);
                    j["slope_from_um"] = json!(r(s.slope_from));
                }
                j
            })
            .collect()
    }

    /// Cell list with sizes and flattened polygon counts, largest first.
    pub fn cells(&self, filter: &str, limit: usize) -> Value {
        let sc = &self.scene;
        let lib = &self.lib;
        let flat = lib.flat_counts();
        let f = filter.to_lowercase();
        let mut v: Vec<usize> =
            (0..lib.cells.len()).filter(|&i| lib.cells[i].name.to_lowercase().contains(&f)).collect();
        v.sort_by(|&a, &b| flat[b].total_cmp(&flat[a]).then_with(|| lib.cells[a].name.cmp(&lib.cells[b].name)));
        let total = v.len();
        v.truncate(limit);
        let k = sc.dbu();
        json!({ "total": total, "cells": v.iter().map(|&i| {
            let (c, b) = (&lib.cells[i], self.sizes[i]);
            json!({"name": c.name, "own_polygons": c.sets.iter().map(|s| s.len()).sum::<usize>(), "flattened_polygons": flat[i],
                   "placements": c.refs.iter().map(|r| r.cols as u64 * r.rows as u64).sum::<u64>(),
                   "size_um": if b.is_empty() { json!(null) } else { json!([b.w() * k, b.h() * k]) }})
        }).collect::<Vec<_>>() })
    }

    /// Polygons touching a region, in micrometres and with their cell of origin.
    pub fn query(&self, region: Rect, mask: u64, limit: usize) -> Value {
        struct Q<'a> {
            sc: &'a Scene,
            r: Rect,
            mask: u64,
            limit: usize,
            total: usize,
            out: Vec<Value>,
        }
        impl Sink for Q<'_> {
            fn chunk(&mut self, c: usize, i: usize, xf: &Xf, _: f64) {
                let sc = self.sc;
                for p in &sc.cells[c].chunks[i].parts {
                    if self.mask >> p.cov.solid & 1 == 0 {
                        continue;
                    }
                    for k in p.start..p.end {
                        let ring = sc.poly(c, k as usize);
                        let b = xf.rect(&Rect::of_points(ring));
                        if !b.touches(&self.r) {
                            continue;
                        }
                        self.total += 1;
                        if self.out.len() >= self.limit {
                            continue;
                        }
                        let s = &sc.solids[p.cov.solid as usize];
                        let u = |v: f64| (v * sc.dbu() * 1e6).round() / 1e6;
                        let pts: Vec<[f64; 2]> = ring
                            .iter()
                            .map(|q| {
                                let (x, y) = xf.apply(q[0] as f64, q[1] as f64);
                                [u(x), u(y)]
                            })
                            .collect();
                        self.out.push(json!({"layer": sc.tech.layers[s.layer].id, "cell": sc.lib.cells[c].name,
                            "z_um": [s.z0, s.z1], "points_um": pts}));
                    }
                }
            }
            fn proxy(&mut self, _: u16, _: &Rect, _: f32) {}
        }
        let mut q = Q { sc: &self.scene, r: region, mask, limit, total: 0, out: vec![] };
        walk(&self.scene, &Everything(Some(region)), mask, 0.0, &mut q);
        json!({"total": q.total, "returned": q.out.len(), "polygons": q.out})
    }
}

/// Parses `x0,y0,x1,y1`.
/// A pending [`Session::reload`].
pub struct Reload {
    path: PathBuf,
    tech: Tech,
    names: Vec<MapEntry>,
    cell: String,
}

impl Reload {
    pub fn run(self) -> Result<Session> {
        let lib = Library::read(&self.path)?;
        if lib.truncated {
            bail!("{} ends before ENDLIB; it may still be being written", self.path.display());
        }
        let mut notes = lib.warnings.clone();
        let top = match lib.top(Some(&self.cell)) {
            Ok(t) => t,
            Err(_) => {
                let t = lib.top(None)?;
                notes.push(format!("the cell {} is gone; showing {}", self.cell, lib.cells[t].name));
                t
            }
        };
        Ok(Session::assemble(self.path, Arc::new(lib), self.tech, top, self.names, notes))
    }
}

pub fn parse_region(s: &str) -> Result<[f64; 4]> {
    let v: Vec<f64> = s
        .split(',')
        .map(|p| p.trim().parse::<f64>())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("expected x0,y0,x1,y1 in micrometres, got {s}"))?;
    v.try_into().map_err(|_| anyhow::anyhow!("expected four numbers x0,y0,x1,y1, got {s}"))
}

pub mod demo {
    //! Synthetic layouts for demos, benchmarks and tests.
    use super::*;
    use crate::gds::{Cell, Ref};

    /// An inverter-like cell with SKY130 layer numbers, 1.38 x 2.72 um.
    fn inverter() -> Cell {
        let mut c = Cell { name: "INV".into(), ..Default::default() };
        let mut r = |l: u16, d: u16, x0, y0, x1, y1| c.add_rect((l, d), x0, y0, x1, y1);
        r(64, 20, -190, 1305, 1570, 2910); // nwell
        r(93, 44, 0, 200, 1380, 1015); // n+
        r(94, 20, 0, 1355, 1380, 2610); // p+
        r(65, 20, 135, 235, 1245, 885); // n diffusion
        r(65, 20, 135, 1485, 1245, 2485); // p diffusion
        r(66, 20, 615, 105, 765, 2615); // gate
        r(66, 20, 345, 1045, 765, 1315); // gate contact tab
        for (x, y) in [(220, 370), (220, 1620), (220, 1960), (990, 370), (990, 1620), (990, 1960), (420, 1095)] {
            r(66, 44, x, y, x + 170, y + 170); // contacts
        }
        r(67, 20, 135, 0, 475, 805); // li source n
        r(67, 20, 135, 1535, 475, 2805);
        r(67, 20, 905, 255, 1245, 2465); // li drain
        r(67, 20, 335, 1015, 675, 1345); // li gate
        for (x, y) in [(220, -85), (220, 2635)] {
            r(67, 44, x, y, x + 170, y + 170);
        }
        r(68, 20, 0, -240, 1380, 240); // rails
        r(68, 20, 0, 2480, 1380, 2960);
        c
    }

    /// `nx` x `ny` inverters in mirrored rows, nested two levels deep, with metal 2 to 5 grids.
    pub fn array(nx: u32, ny: u32) -> Library {
        let inv = inverter();
        let (w, h) = (1380.0, 2720.0);
        let block = 16u32;
        let mut row = Cell { name: "BLOCK".into(), ..Default::default() };
        for m in 0..2 {
            let xf = if m == 0 { Xf::ID } else { Xf::gds(0.0, 2.0 * h, true, 1.0, 0.0) };
            row.refs.push(Ref { cols: block, rows: block / 2, col: [w, 0.0], row: [0.0, 2.0 * h], ..Ref::single(0, xf) });
        }
        let (bw, bh) = (w * block as f64, h * block as f64);
        for k in 0..8 {
            let x = 1200 + k * 2760;
            row.add_rect((69, 20), x, 0, x + 280, bh as i32);
            for j in 0..8 {
                let y = (2.0 * h * j as f64) as i32;
                row.add_rect((68, 44), x + 65, y - 75, x + 215, y + 75);
            }
        }
        for k in 0..4 {
            let y = 2000 + k * 10880;
            row.add_rect((70, 20), 0, y, bw as i32, y + 900);
            for j in 0..8 {
                let x = 1240 + j * 2760;
                row.add_rect((69, 44), x, y + 350, x + 200, y + 550);
            }
        }
        let mut top = Cell { name: "TOP".into(), ..Default::default() };
        let (cx, cy) = (nx.div_ceil(block).max(1), ny.div_ceil(block).max(1));
        top.refs.push(Ref { cols: cx, rows: cy, col: [bw, 0.0], row: [0.0, bh], ..Ref::single(1, Xf::ID) });
        let (tw, th) = ((bw * cx as f64) as i32, (bh * cy as f64) as i32);
        for k in 0..cx as i32 {
            let x = k * bw as i32 + 8000;
            top.add_rect((71, 20), x, 0, x + 1600, th);
            for j in 0..(cy * 4) as i32 {
                let y = 2000 + j * 10880 + 350;
                top.add_rect((70, 44), x + 700, y, x + 900, y + 200);
            }
        }
        for k in 0..cy as i32 {
            let y = k * bh as i32 + 20000;
            top.add_rect((72, 20), 0, y, tw, y + 4000);
            for j in 0..cx as i32 {
                let x = j * bw as i32 + 8400;
                top.add_rect((71, 44), x, y + 1600, x + 800, y + 2400);
            }
        }
        Library::from_cells("DEMO", vec![inv, row, top]).expect("acyclic")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu2d::{render, Opts2d};
    use crate::section::cut;

    fn demo(nx: u32, ny: u32) -> Session {
        Session::from_library("demo.gds".into(), demo::array(nx, ny), &OpenOpts::default()).unwrap()
    }

    #[test]
    fn reload_reads_the_new_file_and_keeps_the_stack() {
        let dir = std::env::temp_dir().join(format!("lithoview-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("demo.gds");
        std::fs::write(&path, crate::gds::write::library(&demo::array(16, 16))).unwrap();
        let mut s = Session::open(&path, &OpenOpts::default()).unwrap();
        s.set_thickness("met1", 1.25).unwrap();
        let m1 = s.scene.tech.index("met1").unwrap();
        s.scene.tech.layers[m1].visible = false;
        s.scene.tech.layers[m1].color = "#123456".into();
        let before = s.flat_polys();

        std::fs::write(&path, crate::gds::write::library(&demo::array(32, 32))).unwrap();
        let r = s.reload().unwrap();
        assert!(r.flat_polys() > before, "the new contents are read");
        let l = &r.scene.tech.layers[r.scene.tech.index("met1").unwrap()];
        assert_eq!((l.thickness, l.visible, l.color.as_str()), (1.25, false, "#123456"));
        assert_eq!(r.lib.cells[r.top].name, s.lib.cells[s.top].name);

        // A file caught half-written fails to load; the caller keeps the old session.
        let full = crate::gds::write::library(&demo::array(32, 32));
        std::fs::write(&path, &full[..full.len() / 2]).unwrap();
        assert!(s.reload().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn detects_and_orders_the_stack() {
        let s = demo(16, 16);
        assert_eq!(s.scene.tech.name, "sky130");
        assert_eq!(s.recognised, 1.0);
        assert!(s.mask(&["M1".into()], &[], true).unwrap().count_ones() == 1);
        assert!(s.mask(&["bogus".into()], &[], true).is_err());
    }

    /// A cut through the gate tab: poly over oxide, and the gate contact stops on poly.
    #[test]
    fn section_resolves_landings() {
        let s = demo(16, 16);
        let m = s.scene.visible_mask(false);
        let c = cut(&s.scene, (0.0, 1180.0), (1380.0, 1180.0), m, None);
        let poly = c.slabs.iter().find(|b| b.layer == "poly").unwrap();
        let con = c.slabs.iter().find(|b| b.layer == "contact").unwrap();
        assert!((poly.t0 - 0.345).abs() < 1e-9 && (poly.t1 - 0.765).abs() < 1e-9, "{poly:?}");
        assert_eq!(con.z0, poly.z1);
        // Source contact at y = 455 lands on active.
        let c = cut(&s.scene, (0.0, 455.0), (1380.0, 455.0), m, None);
        let con = c.slabs.iter().find(|b| b.layer == "contact").unwrap();
        assert_eq!(con.z0, 0.0);
    }

    /// A cut through the transistors shows doped regions and channels, not "active".
    #[test]
    fn section_shows_devices() {
        let s = demo(16, 16);
        let m = s.scene.visible_mask(false);
        let at = |y: f64, x: f64| -> Vec<String> {
            let c = cut(&s.scene, (0.0, y), (1380.0, y), m, None);
            c.slabs.iter().filter(|b| b.t0 < x && b.t1 > x && b.z0 < 0.5 && b.layer != "contact").map(|b| b.layer.clone()).collect()
        };
        assert_eq!(at(700.0, 0.5), ["pwell", "pwell", "n_sd"]);
        assert_eq!(at(700.0, 0.7), ["pwell", "pwell", "n_channel", "gate_oxide", "poly"]);
        assert_eq!(at(1800.0, 0.7), ["nwell", "nwell", "p_channel", "gate_oxide", "poly"]);
        assert_eq!(at(1800.0, 1.2), ["nwell", "nwell", "p_sd"]);
        // Isolation between the transistors: only the well lies below the trench.
        assert_eq!(at(1180.0, 1.2), ["pwell"]);
    }

    /// Device polygons, with cell variants, agree with the masks along any line.
    #[test]
    fn polygons_match_masks() {
        let s = demo(40, 24);
        let e = s.scene.extent();
        let m = s.scene.visible_mask(false);
        let key = |s: crate::section::Section| {
            let mut v: Vec<_> = s.slabs.iter().map(|b| (b.solid, (b.t0 * 1e4).round() as i64, (b.t1 * 1e4).round() as i64)).collect();
            v.sort_unstable();
            v
        };
        for i in 1..60 {
            let t = i as f64 / 60.0;
            let (x, y) = (e.x0 + e.w() * t, e.y0 + e.h() * t);
            for (p, q) in [((e.x0, y), (e.x1, y)), ((x, e.y0), (x, e.y1)), ((x, e.y0), (e.x1 - x, e.y1))] {
                let (a, b) = (cut(&s.scene, p, q, m, None), crate::section::cut_polygons(&s.scene, p, q, m));
                assert_eq!(key(a), key(b), "{p:?} {q:?}");
            }
        }
    }

    #[test]
    fn explode_lifts_groups_in_order() {
        use crate::tech::Lift;
        let mut s = demo(4, 4);
        let flat = s.scene.solids.clone();
        let tech = s.scene.tech.clone();
        let e = s.scene.extent();
        let spread = e.w().max(e.h()) * s.scene.dbu();
        s.scene.explode = 1.0;
        s.scene.restack();
        let order = tech.lifts(&flat);
        assert_eq!(&order[..2], &[Lift::Wells, Lift::Devices], "wells, then transistors, then the back end");
        let mut lift_of_group = std::collections::HashMap::new();
        for (a, b) in flat.iter().zip(&s.scene.solids) {
            let lift = b.z0 - a.z0;
            let id = &tech.layers[a.layer].id;
            if matches!(tech.layers[a.layer].kind, crate::tech::Kind::Contact | crate::tech::Kind::Via) {
                // Connectors stretch: they rise at least as far at the top as at the foot.
                assert!(b.z1 - a.z1 >= lift - 1e-9 && b.z1 > b.z0, "{id} spans the gap");
                continue;
            }
            assert!((b.z1 - a.z1 - lift).abs() < 1e-9 && (b.slope_from - a.slope_from - lift).abs() < 1e-9, "{id} keeps its shape");
            match tech.lift(a.layer) {
                None => assert_eq!(lift, 0.0, "{id} stays"),
                Some(g) => {
                    // Every body of a group rises by the same amount: devices stay whole.
                    let first = *lift_of_group.entry(g).or_insert(lift);
                    assert!((first - lift).abs() < 1e-9, "{id} moves with its group");
                }
            }
        }
        let rise: Vec<f64> = order.iter().map(|g| lift_of_group[g]).collect();
        assert!(rise.windows(2).all(|w| w[1] > w[0]), "each group above the last");
        assert!((rise.last().unwrap() - spread).abs() < 1e-9);
        // Poly and source/drain are one group.
        assert_eq!(tech.lift(tech.index("poly").unwrap()), tech.lift(tech.index("n_sd").unwrap()));
        // A via joins the metals below and above, as they have risen.
        let top = |id: &str| s.scene.solids.iter().filter(|q| tech.layers[q.layer].id == id && q.z1 > q.z0).map(|q| q.z1).fold(f64::MIN, f64::max);
        let bottom = |id: &str| s.scene.solids.iter().filter(|q| tech.layers[q.layer].id == id && q.z1 > q.z0).map(|q| q.z0).fold(f64::MAX, f64::min);
        assert!((bottom("via1") - top("met1")).abs() < 1e-6 && (top("via1") - bottom("met2")).abs() < 1e-6, "via1 spans met1 to met2");
        let planes = s.scene.layer_planes(u64::MAX);
        assert!(planes.iter().all(|p| !matches!(p.lift, Lift::Layer(l) if matches!(tech.layers[l].kind, crate::tech::Kind::Contact | crate::tech::Kind::Via))), "connectors get no plane");
        assert_eq!(planes[0].short, "wells");
        assert_eq!(planes[1].short, "devices");
        s.scene.explode = 0.0;
        s.scene.restack();
        assert!(flat.iter().zip(&s.scene.solids).all(|(a, b)| a.z0 == b.z0 && a.z1 == b.z1));
    }

    #[test]
    fn die_shots_render_in_every_format() {
        use crate::shot::{gif, html, render, Shot, ShotOpts};
        let s = demo(4, 4);
        let shot = Shot::build(&s.scene, 256);
        assert!(shot.w.max(shot.h) >= 250 && shot.w.min(shot.h) >= 8);
        assert!(!shot.layers.is_empty() && shot.layers[0].metal, "top reflector is a metal");
        // Every texel's visible shares add up to at most one.
        for t in shot.vis.chunks(shot.channels) {
            assert!(t.iter().map(|&v| v as u32).sum::<u32>() <= 255 + shot.layers.len() as u32);
        }
        let o = ShotOpts { width: 96, height: 72, aa: 1, ..Default::default() };
        let img = render(&shot, &o);
        // The die fills the middle of the frame and is not black; the corners show backdrop.
        let c = img.px[36 * 96 + 48];
        assert!(c.iter().map(|&v| v as u32).sum::<u32>() > 60, "die is lit: {c:?}");
        let back = render(&shot, &ShotOpts { turn: 180.0, ..o.clone() });
        assert_ne!(img.px, back.px, "the back looks different");
        let g = gif(&shot, &ShotOpts { width: 48, height: 48, ..o.clone() }, 4, 1.0).unwrap();
        assert_eq!(&g[..6], b"GIF89a");
        let page = html(&shot, &s.scene, &o).unwrap();
        assert!(page.contains("data:image/png;base64,") && !page.contains("{{"));
    }

    #[test]
    fn view3d_draws_exploded_planes() {
        use crate::cpu3d::{default_camera, render, Opts3d};
        let mut s = demo(4, 4);
        let shot = |s: &Session| {
            let sc = &s.scene;
            let o = Opts3d {
                width: 320,
                height: 240,
                camera: default_camera(sc, u64::MAX, None, 30.0, 35.0, 1.0, 320.0 / 240.0),
                background: [0, 0, 0],
                mask: u64::MAX,
                min_px: 3.0,
                aa: 1,
                substrate: false,
                translucent: false,
                region: None,
                cut: None,
            };
            render(sc, &o)
        };
        s.scene.explode = 0.6;
        s.scene.restack();
        assert!(s.scene.layer_planes(u64::MAX).len() >= 3);
        let img = shot(&s);
        // The sheets tint the black backdrop with their slate grey; nothing else is grey there.
        let grey = img.px.iter().filter(|p| p[0] > 4 && p[0] < 60 && p[0].abs_diff(p[2]) < 12 && p[1].abs_diff(p[2]) < 12).count();
        assert!(grey > 320 * 240 / 20, "planes drawn ({grey} grey pixels)");
    }

    #[test]
    fn die_has_a_back_side() {
        let mut s = demo(4, 4);
        let all = u64::MAX;
        let lo = s.scene.z_range(all).0;
        assert_eq!(s.scene.tech.die_thickness, crate::tech::die());
        // By default the die is a thin slab: a share of the layout size, under the wells.
        assert!(!s.scene.tech.die_to_scale);
        let e = s.scene.extent();
        let thin = (crate::scene::THIN_DIE * e.w().max(e.h()) * s.scene.dbu()).max(1.0).min(crate::tech::die());
        assert!(thin < crate::tech::die());
        assert!((s.scene.die_bottom(all, 1.0) - (lo - (thin + lo).max(0.0))).abs() < 1e-9);
        s.scene.tech.die_to_scale = true;
        // The bulk below the wells is not exaggerated, so the die is thickness deep plus the
        // exaggerated part above it.
        assert!((s.scene.die_bottom(all, 1.0) + crate::tech::die()).abs() < 1e-9);
        assert!((s.scene.die_bottom(all, 5.0) - (5.0 * lo - (crate::tech::die() + lo))).abs() < 1e-9);
        s.set_thickness("die", 50.0).unwrap();
        assert!((s.scene.die_bottom(all, 1.0) + 50.0).abs() < 1e-9);
        s.set_thickness("Wafer", 725.0).unwrap();
        assert_eq!(s.scene.tech.die_thickness, 725.0);
        // Thinner than the wells: the silicon still reaches below them.
        s.set_thickness("die", 0.1).unwrap();
        assert_eq!(s.scene.die_bottom(all, 3.0), 3.0 * lo);
        assert!(s.set_thickness("die", 0.0).is_err());
        assert!(s.set_thickness("die", 5000.0).is_err());
    }

    #[test]
    fn remapping_extends_the_stack() {
        let mut s = demo(16, 16);
        s.set_thickness("M1", 0.5).unwrap();
        let some = |s: &str| Some(s.to_string());
        s.remap(&[((65, 20), some("active")), ((66, 20), some("poly")), ((68, 20), some("met1")), ((72, 20), some("met7")), ((69, 20), None)]).unwrap();
        let t = &s.scene.tech;
        t.validate().unwrap();
        assert_eq!(t.layers[t.lookup((72, 20)).unwrap()].id, "met7");
        assert_eq!(t.layers[t.index("met1").unwrap()].thickness, 0.5);
        assert_eq!(t.layers[t.lookup((69, 20)).unwrap()].kind, Kind::Marker);
        assert!(s.remap(&[((65, 20), some("n_channel"))]).is_err());
    }

    /// Masks drawn in a parent or a neighbour change only the placements they touch.
    #[test]
    fn variants_follow_context() {
        use crate::gds::{Cell, Ref};
        let mut mos = Cell { name: "MOS".into(), ..Default::default() };
        mos.add_rect((65, 20), 0, 0, 1000, 400);
        let mut top = Cell { name: "TOP".into(), ..Default::default() };
        top.refs.push(Ref { cols: 100, rows: 100, col: [2000.0, 0.0], row: [0.0, 1000.0], ..Ref::single(0, Xf::ID) });
        // One gate crosses column 3, an n-well covers the upper half, n+ is everywhere.
        top.add_rect((66, 20), 6400, -100, 6600, 99_900);
        top.add_rect((64, 20), -500, 49_700, 200_000, 100_000);
        top.add_rect((93, 44), -500, -500, 200_000, 100_000);
        top.add_rect((68, 20), 0, 0, 500, 500);
        let lib = Library::from_cells("T", vec![mos, top]).unwrap();
        let s = Session::from_library("t.gds".into(), lib, &OpenOpts { tech: Some("sky130".into()), ..Default::default() }).unwrap();
        // p-well or n-well, with or without the gate.
        assert_eq!(s.scene.cells.len(), 1 + 4);
        assert!(s.scene.lib.cells.last().unwrap().refs.len() < 400);
        let c = cut(&s.scene, (6000.0, 200.0), (7000.0, 200.0), u64::MAX, None);
        let ids: Vec<_> = c.slabs.iter().map(|b| b.layer.as_str()).collect();
        assert!(ids.contains(&"n_channel") && ids.contains(&"n_sd") && !ids.contains(&"n_tap"), "{ids:?}");
        let c = cut(&s.scene, (6000.0, 99_200.0), (7000.0, 99_200.0), u64::MAX, None);
        assert!(c.slabs.iter().any(|b| b.layer == "n_tap") && c.slabs.iter().any(|b| b.layer == "mos_cap"));
    }

    /// Coverage boxes must match full detail on average, or zooming would change colours.
    #[test]
    fn lod_preserves_coverage() {
        let s = demo(128, 128);
        let o = |min_px| Opts2d {
            width: 200, height: 200, region: None, background: [0; 3],
            mask: s.mask(&["li".into()], &[], true).unwrap(), min_px, decorations: false,
        };
        let sum = |i: crate::image::Image| i.px.iter().map(|p| p[0] as f64).sum::<f64>();
        let (a, b) = (sum(render(&s.scene, &o(0.0))), sum(render(&s.scene, &o(3.0))));
        assert!((a / b - 1.0).abs() < 0.05, "{a} vs {b}");
    }

    /// Work per view must not grow with the number of instances.
    #[test]
    fn traversal_is_bounded() {
        use crate::walk::{Counter, Stats, View2};
        let count = |n| {
            let s = demo(n, n);
            let e = s.scene.extent();
            let v = View2 { rect: e, px_per_dbu: 1000.0 / e.w() };
            let mut c = Counter(&s.scene, Stats::default());
            walk(&s.scene, &v, u64::MAX, 3.0, &mut c);
            c.1.polys + c.1.proxies
        };
        let (small, large) = (count(512), count(8192));
        assert!(large < small * 4, "{small} -> {large}");
        assert!(large < 8_000_000, "{large}");
    }
}
