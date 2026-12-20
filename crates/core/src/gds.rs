//! GDSII stream reader. Structures are located with one sequential scan and then
//! decoded in parallel. The result keeps the file's hierarchy.

use crate::geom::{Pt, Xf};
use anyhow::{anyhow, bail, Context, Result};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

pub type LayerKey = (u16, u16);

/// All polygons of one cell on one GDS layer/datatype, stored contiguously.
#[derive(Clone, Debug, Default)]
pub struct PolySet {
    pub key: LayerKey,
    pub pts: Vec<Pt>,
    /// End offset in `pts` of each polygon.
    pub ends: Vec<u32>,
}

impl PolySet {
    #[inline]
    pub fn poly(&self, i: usize) -> &[Pt] {
        let s = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        &self.pts[s..self.ends[i] as usize]
    }
    pub fn len(&self) -> usize {
        self.ends.len()
    }
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }
    pub fn push(&mut self, p: &[Pt]) {
        self.pts.extend_from_slice(p);
        self.ends.push(self.pts.len() as u32);
    }
}

/// A placement (SREF) or a regular array of placements (AREF).
#[derive(Clone, Debug)]
pub struct Ref {
    pub cell: u32,
    pub xf: Xf,
    pub cols: u32,
    pub rows: u32,
    pub col: [f64; 2],
    pub row: [f64; 2],
}

impl Ref {
    pub fn single(cell: u32, xf: Xf) -> Ref {
        Ref { cell, xf, cols: 1, rows: 1, col: [0.0; 2], row: [0.0; 2] }
    }
}

#[derive(Clone, Debug)]
pub struct Label {
    pub key: LayerKey,
    pub at: Pt,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Cell {
    pub name: String,
    /// Shared, so that variants of a cell do not copy its drawn shapes.
    pub sets: Vec<Arc<PolySet>>,
    pub refs: Vec<Ref>,
    pub labels: Vec<Label>,
}

impl Cell {
    /// Adds a polygon, creating the layer's set when needed.
    pub fn add(&mut self, key: LayerKey, p: &[Pt]) {
        match self.sets.iter_mut().find(|s| s.key == key) {
            Some(s) => Arc::make_mut(s).push(p),
            None => {
                let mut s = PolySet { key, ..Default::default() };
                s.push(p);
                self.sets.push(Arc::new(s));
            }
        }
    }
    pub fn add_rect(&mut self, key: LayerKey, x0: i32, y0: i32, x1: i32, y1: i32) {
        self.add(key, &[[x0, y0], [x1, y0], [x1, y1], [x0, y1]]);
    }
}

#[derive(Clone, Debug, Default)]
pub struct Library {
    pub name: String,
    /// Size of one database unit in micrometres.
    pub dbu_um: f64,
    pub cells: Vec<Cell>,
    pub by_name: HashMap<String, usize>,
    /// Children always come before their parents.
    pub order: Vec<usize>,
    pub tops: Vec<usize>,
    pub warnings: Vec<String>,
    /// The file stops before ENDLIB: it was cut off, or is still being written.
    pub truncated: bool,
}

struct RawRef {
    name: String,
    r: Ref,
}

const BGNSTR: u8 = 0x05;
const ENDSTR: u8 = 0x07;

struct Records<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for Records<'a> {
    type Item = (usize, u8, &'a [u8]);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let d = self.d;
        let p = self.pos;
        if p + 4 > d.len() {
            return None;
        }
        let len = u16::from_be_bytes([d[p], d[p + 1]]) as usize;
        if len < 4 || p + len > d.len() {
            return None; // zero padding after ENDLIB, or a truncated file
        }
        self.pos = p + len;
        Some((p, d[p + 2], &d[p + 4..p + len]))
    }
}

fn i16s(b: &[u8], i: usize) -> i16 {
    b.get(i * 2..i * 2 + 2).map_or(0, |s| i16::from_be_bytes([s[0], s[1]]))
}
fn i32s(b: &[u8], i: usize) -> i32 {
    b.get(i * 4..i * 4 + 4).map_or(0, |s| i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}
/// IBM excess-64 base-16 real.
fn real8(b: &[u8], i: usize) -> f64 {
    let Some(s) = b.get(i * 8..i * 8 + 8) else { return 0.0 };
    let v = u64::from_be_bytes(s.try_into().unwrap());
    let mant = (v & 0x00ff_ffff_ffff_ffff) as f64 / (1u64 << 56) as f64;
    let e = ((v >> 56) & 0x7f) as i32 - 64;
    let m = mant * 16f64.powi(e);
    if v >> 63 == 1 {
        -m
    } else {
        m
    }
}
fn string(b: &[u8]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    b[..n].iter().map(|&c| c as char).collect::<String>().trim_end().to_string()
}

#[derive(Default)]
struct Elem {
    kind: u8,
    layer: u16,
    dt: u16,
    xy: Vec<Pt>,
    width: i32,
    pathtype: i16,
    bgn: i32,
    end: i32,
    sname: String,
    text: String,
    mirror: bool,
    mag: f64,
    angle: f64,
    cols: i16,
    rows: i16,
}

impl Library {
    pub fn open(path: impl AsRef<Path>) -> Result<Library> {
        let path = path.as_ref();
        let f = std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        if f.metadata()?.len() == 0 {
            bail!("{} is empty", path.display());
        }
        // SAFETY: the map is read-only and dropped before returning. Another process
        // truncating the file during the parse is the usual mmap caveat.
        let map = unsafe { memmap2::Mmap::map(&f)? };
        Library::decode(path, &map)
    }

    /// Like [`Library::open`], but copies the file into memory first. Use it when another
    /// program may be writing the file, as a mapped file that shrinks during the parse can
    /// end the process.
    pub fn read(path: impl AsRef<Path>) -> Result<Library> {
        let path = path.as_ref();
        let data = std::fs::read(path).with_context(|| format!("cannot open {}", path.display()))?;
        if data.is_empty() {
            bail!("{} is empty", path.display());
        }
        Library::decode(path, &data)
    }

    /// Parses a file's bytes, gzipped or not.
    fn decode(path: &Path, data: &[u8]) -> Result<Library> {
        if data.starts_with(&[0x1f, 0x8b]) {
            let mut v = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::MultiGzDecoder::new(data), &mut v)?;
            return Library::parse(&v);
        }
        Library::parse(data).with_context(|| format!("cannot read {}", path.display()))
    }

    pub fn parse(data: &[u8]) -> Result<Library> {
        if data.starts_with(b"%SEMI-OASIS") {
            bail!("this is an OASIS file; convert it to GDSII first (for example with KLayout)");
        }
        if data.len() < 6 || data[2] != 0x00 || data[3] != 0x02 {
            bail!("not a GDSII stream file (missing HEADER record)");
        }
        let mut lib = Library { dbu_um: 1e-3, ..Default::default() };
        let mut spans = Vec::new();
        let (mut start, mut ended) = (None, false);
        for (pos, ty, b) in (Records { d: data, pos: 0 }) {
            match ty {
                0x02 => lib.name = string(b),
                0x03 => {
                    let m = real8(b, 1);
                    if m > 0.0 {
                        // Round away base-16 noise so that 1 nm is exactly 0.001 um.
                        lib.dbu_um = format!("{:.9e}", m * 1e6).parse().unwrap();
                    }
                }
                BGNSTR => start = Some(pos),
                ENDSTR => {
                    if let Some(s) = start.take() {
                        spans.push((s, pos));
                    }
                }
                0x04 => {
                    ended = true;
                    break;
                }
                _ => {}
            }
        }
        if !ended {
            lib.truncated = true;
            lib.warnings.push("file ends before ENDLIB; it may be truncated".into());
        }
        let parsed: Vec<(Cell, Vec<RawRef>, usize)> =
            spans.par_iter().map(|&(a, b)| parse_cell(&data[a..b])).collect();
        let mut raws = Vec::with_capacity(parsed.len());
        for (cell, refs, bad) in parsed {
            if bad > 0 {
                lib.warnings.push(format!("cell {}: skipped {bad} malformed or degenerate elements", cell.name));
            }
            if lib.by_name.contains_key(&cell.name) {
                lib.warnings.push(format!("duplicate cell {} ignored", cell.name));
                continue;
            }
            lib.by_name.insert(cell.name.clone(), lib.cells.len());
            lib.cells.push(cell);
            raws.push(refs);
        }
        let mut missing = BTreeMap::<String, usize>::new();
        for (i, refs) in raws.into_iter().enumerate() {
            for RawRef { name, mut r } in refs {
                match lib.by_name.get(&name) {
                    Some(&c) => {
                        r.cell = c as u32;
                        lib.cells[i].refs.push(r);
                    }
                    None => *missing.entry(name).or_default() += 1,
                }
            }
        }
        for (n, k) in missing {
            lib.warnings.push(format!("{k} reference(s) to undefined cell {n}"));
        }
        lib.finish()?;
        Ok(lib)
    }

    /// Builds a library from cells (synthetic layouts and tests).
    pub fn from_cells(name: &str, cells: Vec<Cell>) -> Result<Library> {
        let by_name = cells.iter().enumerate().map(|(i, c)| (c.name.clone(), i)).collect();
        let mut l = Library { name: name.into(), dbu_um: 1e-3, cells, by_name, ..Default::default() };
        l.finish()?;
        Ok(l)
    }

    /// Computes the topological order and the top cells. Fails on recursive hierarchies.
    fn finish(&mut self) -> Result<()> {
        let n = self.cells.len();
        let mut state = vec![0u8; n];
        let mut used = vec![false; n];
        self.order.clear();
        for root in 0..n {
            if state[root] != 0 {
                continue;
            }
            let mut stack = vec![(root, 0usize)];
            state[root] = 1;
            while let Some((c, i)) = stack.pop() {
                if let Some(r) = self.cells[c].refs.get(i) {
                    stack.push((c, i + 1));
                    let k = r.cell as usize;
                    used[k] = true;
                    match state[k] {
                        0 => {
                            state[k] = 1;
                            stack.push((k, 0));
                        }
                        1 => bail!("recursive hierarchy: {} contains itself", self.cells[k].name),
                        _ => {}
                    }
                } else {
                    state[c] = 2;
                    self.order.push(c);
                }
            }
        }
        self.tops = (0..n).filter(|&i| !used[i]).collect();
        Ok(())
    }

    /// Picks a top cell: by name, or the top cell with the most content.
    pub fn top(&self, name: Option<&str>) -> Result<usize> {
        if let Some(n) = name {
            return self.by_name.get(n).copied().ok_or_else(|| {
                let l = n.to_lowercase();
                let hits: Vec<_> = self
                    .cells
                    .iter()
                    .filter(|c| c.name.to_lowercase().contains(&l))
                    .take(8)
                    .map(|c| c.name.as_str())
                    .collect();
                anyhow!("no cell named {n}; similar names: {hits:?}")
            });
        }
        let counts = self.flat_counts();
        self.tops
            .iter()
            .copied()
            .max_by(|&a, &b| counts[a].total_cmp(&counts[b]))
            .ok_or_else(|| anyhow!("the file has no cells"))
    }

    /// Number of polygons each cell would have if it were flattened.
    pub fn flat_counts(&self) -> Vec<f64> {
        let mut n = vec![0.0; self.cells.len()];
        for &c in &self.order {
            let cell = &self.cells[c];
            n[c] = cell.sets.iter().map(|s| s.len() as f64).sum::<f64>()
                + cell.refs.iter().map(|r| n[r.cell as usize] * r.cols as f64 * r.rows as f64).sum::<f64>();
        }
        n
    }

    pub fn stored_polys(&self) -> usize {
        self.cells.iter().flat_map(|c| &c.sets).map(|s| s.len()).sum()
    }

    /// Stored polygon count per GDS layer.
    pub fn layer_counts(&self) -> BTreeMap<LayerKey, usize> {
        let mut m = BTreeMap::new();
        for s in self.cells.iter().flat_map(|c| &c.sets) {
            *m.entry(s.key).or_default() += s.len();
        }
        m
    }
}

fn parse_cell(d: &[u8]) -> (Cell, Vec<RawRef>, usize) {
    let mut cell = Cell::default();
    let mut idx: HashMap<LayerKey, usize> = HashMap::new();
    let mut refs = Vec::new();
    let mut bad = 0;
    let mut e = Elem::default();
    let mut tmp = Vec::new();
    for (_, ty, b) in (Records { d, pos: 0 }) {
        match ty {
            0x06 => cell.name = string(b),
            0x08..=0x0c | 0x15 | 0x2d => {
                let mut xy = std::mem::take(&mut e.xy);
                xy.clear();
                e = Elem { kind: ty, mag: 1.0, xy, ..Default::default() };
            }
            0x0d => e.layer = i16s(b, 0) as u16,
            0x0e | 0x16 | 0x2a | 0x2e => e.dt = i16s(b, 0) as u16,
            0x0f => e.width = i32s(b, 0),
            0x10 => e.xy.extend(b.chunks_exact(8).map(|c| [i32s(c, 0), i32s(c, 1)])),
            0x12 => e.sname = string(b),
            0x13 => {
                e.cols = i16s(b, 0);
                e.rows = i16s(b, 1);
            }
            0x19 => e.text = string(b),
            0x1a => e.mirror = b.first().is_some_and(|v| v & 0x80 != 0),
            0x1b => e.mag = real8(b, 0),
            0x1c => e.angle = real8(b, 0),
            0x21 => e.pathtype = i16s(b, 0),
            0x30 => e.bgn = i32s(b, 0),
            0x31 => e.end = i32s(b, 0),
            0x11 => {
                let key = (e.layer, e.dt);
                tmp.clear();
                let ok = match e.kind {
                    0x08 | 0x2d => {
                        clean(&e.xy, &mut tmp);
                        tmp.len() >= 3
                    }
                    0x09 => {
                        path_polygon(&e, &mut tmp);
                        tmp.len() >= 3 || e.width == 0
                    }
                    0x0a | 0x0b => match make_ref(&e) {
                        Some(r) => {
                            refs.push(RawRef { name: std::mem::take(&mut e.sname), r });
                            true
                        }
                        None => false,
                    },
                    0x0c => {
                        if let Some(&at) = e.xy.first() {
                            cell.labels.push(Label { key, at, text: std::mem::take(&mut e.text) });
                        }
                        true
                    }
                    _ => true,
                };
                if !ok {
                    bad += 1;
                } else if tmp.len() >= 3 {
                    let i = *idx.entry(key).or_insert_with(|| {
                        cell.sets.push(Arc::new(PolySet { key, ..Default::default() }));
                        cell.sets.len() - 1
                    });
                    Arc::make_mut(&mut cell.sets[i]).push(&tmp);
                }
                e.kind = 0;
            }
            _ => {}
        }
    }
    for s in cell.sets.iter_mut().map(Arc::make_mut) {
        s.pts.shrink_to_fit();
        s.ends.shrink_to_fit();
    }
    (cell, refs, bad)
}

fn make_ref(e: &Elem) -> Option<Ref> {
    let p = *e.xy.first()?;
    let mag = if e.mag > 0.0 { e.mag } else { 1.0 };
    let mut r = Ref::single(0, Xf::gds(p[0] as f64, p[1] as f64, e.mirror, mag, e.angle));
    if e.kind == 0x0b {
        if e.xy.len() < 3 || e.cols < 1 || e.rows < 1 {
            return None;
        }
        r.cols = e.cols as u32;
        r.rows = e.rows as u32;
        for k in 0..2 {
            r.col[k] = (e.xy[1][k] as f64 - p[k] as f64) / r.cols as f64;
            r.row[k] = (e.xy[2][k] as f64 - p[k] as f64) / r.rows as f64;
        }
    }
    Some(r)
}

/// Drops the closing point, repeated points and collinear midpoints.
fn clean(src: &[Pt], out: &mut Vec<Pt>) {
    out.clear();
    for &p in src {
        if out.last() != Some(&p) {
            out.push(p);
        }
    }
    while out.len() > 1 && out.first() == out.last() {
        out.pop();
    }
    // A midpoint is removed only when it lies strictly between its neighbours, so
    // keyhole cuts (which double back on themselves) survive.
    let n = out.len();
    if n < 4 {
        return;
    }
    let keep: Vec<bool> = (0..n)
        .map(|i| {
            let (a, b, c) = (out[(i + n - 1) % n], out[i], out[(i + 1) % n]);
            let (ux, uy) = (b[0] as i128 - a[0] as i128, b[1] as i128 - a[1] as i128);
            let (vx, vy) = (c[0] as i128 - b[0] as i128, c[1] as i128 - b[1] as i128);
            !(ux * vy - uy * vx == 0 && ux * vx + uy * vy > 0)
        })
        .collect();
    let mut it = keep.iter();
    out.retain(|_| *it.next().unwrap());
}

/// Converts a PATH to its outline, honouring width, end style and mitred joins.
fn path_polygon(e: &Elem, out: &mut Vec<Pt>) {
    out.clear();
    // A negative width means "absolute, not scaled by magnification"; use its size.
    let hw = (e.width as f64).abs() / 2.0;
    if hw <= 0.0 {
        return;
    }
    let mut p: Vec<[f64; 2]> = Vec::with_capacity(e.xy.len());
    for q in &e.xy {
        let q = [q[0] as f64, q[1] as f64];
        if p.last() != Some(&q) {
            p.push(q);
        }
    }
    if p.is_empty() {
        return;
    }
    if p.len() == 1 {
        if e.pathtype == 0 {
            return;
        }
        p.push([p[0][0] + 1e-6, p[0][1]]);
    }
    let dir = |a: [f64; 2], b: [f64; 2]| {
        let (x, y) = (b[0] - a[0], b[1] - a[1]);
        let l = x.hypot(y);
        [x / l, y / l]
    };
    let n = p.len();
    let d0 = dir(p[0], p[1]);
    let d1 = dir(p[n - 2], p[n - 1]);
    let (b, f) = match e.pathtype {
        2 => (hw, hw),
        4 => (e.bgn as f64, e.end as f64),
        _ => (0.0, 0.0),
    };
    p[0] = [p[0][0] - d0[0] * b, p[0][1] - d0[1] * b];
    p[n - 1] = [p[n - 1][0] + d1[0] * f, p[n - 1][1] + d1[1] * f];
    let (mut left, mut right) = (Vec::with_capacity(2 * n + 16), Vec::with_capacity(n + 4));
    for i in 0..n {
        if i == 0 || i == n - 1 {
            let d = if i == 0 { d0 } else { d1 };
            left.push([p[i][0] - d[1] * hw, p[i][1] + d[0] * hw]);
            right.push([p[i][0] + d[1] * hw, p[i][1] - d[0] * hw]);
            continue;
        }
        let (u, v) = (dir(p[i - 1], p[i]), dir(p[i], p[i + 1]));
        let cos = u[0] * v[0] + u[1] * v[1];
        let (nu, nv) = ([-u[1], u[0]], [-v[1], v[0]]);
        if cos > -0.7 {
            let k = hw / (1.0 + cos);
            let m = [(nu[0] + nv[0]) * k, (nu[1] + nv[1]) * k];
            left.push([p[i][0] + m[0], p[i][1] + m[1]]);
            right.push([p[i][0] - m[0], p[i][1] - m[1]]);
        } else {
            for q in [nu, nv] {
                left.push([p[i][0] + q[0] * hw, p[i][1] + q[1] * hw]);
                right.push([p[i][0] - q[0] * hw, p[i][1] - q[1] * hw]);
            }
        }
    }
    let mut ring = left;
    if e.pathtype == 1 {
        arc(&mut ring, p[n - 1], d1, hw);
    }
    ring.extend(right.into_iter().rev());
    if e.pathtype == 1 {
        arc(&mut ring, p[0], [-d0[0], -d0[1]], hw);
    }
    let pts: Vec<Pt> = ring.iter().map(|q| [q[0].round() as i32, q[1].round() as i32]).collect();
    clean(&pts, out);
}

/// Adds the inner points of a half circle that runs from the left of `d` to its right.
fn arc(ring: &mut Vec<[f64; 2]>, c: [f64; 2], d: [f64; 2], r: f64) {
    for k in 1..8 {
        let (s, co) = (std::f64::consts::PI * k as f64 / 8.0).sin_cos();
        ring.push([c[0] + r * (d[0] * s - d[1] * co), c[1] + r * (d[1] * s + d[0] * co)]);
    }
}

/// Minimal GDSII writer, used for synthetic layouts and tests.
pub mod write {
    use super::*;

    fn rec(o: &mut Vec<u8>, ty: u8, dt: u8, data: &[u8]) {
        o.extend(((data.len() + 4) as u16).to_be_bytes());
        o.extend([ty, dt]);
        o.extend(data);
    }
    fn s(v: &str) -> Vec<u8> {
        let mut b = v.as_bytes().to_vec();
        if b.len() % 2 == 1 {
            b.push(0);
        }
        b
    }
    fn i2(v: &[i16]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_be_bytes()).collect()
    }
    fn xy(v: &[Pt]) -> Vec<u8> {
        v.iter().flatten().flat_map(|x| x.to_be_bytes()).collect()
    }
    pub fn real(v: f64) -> [u8; 8] {
        if v == 0.0 {
            return [0; 8];
        }
        let (mut m, mut e) = (v.abs(), 64i32);
        while m >= 1.0 {
            m /= 16.0;
            e += 1;
        }
        while m < 1.0 / 16.0 {
            m *= 16.0;
            e -= 1;
        }
        let mut b = ((m * (1u64 << 56) as f64) as u64 | (e as u64) << 56).to_be_bytes();
        if v < 0.0 {
            b[0] |= 0x80;
        }
        b
    }

    pub fn library(lib: &Library) -> Vec<u8> {
        let mut o = Vec::new();
        rec(&mut o, 0x00, 2, &i2(&[600]));
        rec(&mut o, 0x01, 2, &i2(&[0; 12]));
        rec(&mut o, 0x02, 6, &s(&lib.name));
        let u = lib.dbu_um;
        rec(&mut o, 0x03, 5, &[real(u), real(u * 1e-6)].concat());
        for c in &lib.cells {
            rec(&mut o, 0x05, 2, &i2(&[0; 12]));
            rec(&mut o, 0x06, 6, &s(&c.name));
            for set in &c.sets {
                for i in 0..set.len() {
                    let mut p = set.poly(i).to_vec();
                    p.push(p[0]);
                    rec(&mut o, 0x08, 0, &[]);
                    rec(&mut o, 0x0d, 2, &i2(&[set.key.0 as i16]));
                    rec(&mut o, 0x0e, 2, &i2(&[set.key.1 as i16]));
                    rec(&mut o, 0x10, 3, &xy(&p));
                    rec(&mut o, 0x11, 0, &[]);
                }
            }
            for r in &c.refs {
                let arr = r.cols * r.rows > 1;
                rec(&mut o, if arr { 0x0b } else { 0x0a }, 0, &[]);
                rec(&mut o, 0x12, 6, &s(&lib.cells[r.cell as usize].name));
                let x = &r.xf;
                rec(&mut o, 0x1a, 1, &[if x.det() < 0.0 { 0x80 } else { 0 }, 0]);
                rec(&mut o, 0x1b, 5, &real(x.a.hypot(x.c)));
                rec(&mut o, 0x1c, 5, &real(x.c.atan2(x.a).to_degrees().rem_euclid(360.0)));
                let p = [x.tx as i32, x.ty as i32];
                if arr {
                    rec(&mut o, 0x13, 2, &i2(&[r.cols as i16, r.rows as i16]));
                    let q = |v: [f64; 2], n: u32| [p[0] + (v[0] * n as f64) as i32, p[1] + (v[1] * n as f64) as i32];
                    rec(&mut o, 0x10, 3, &xy(&[p, q(r.col, r.cols), q(r.row, r.rows)]));
                } else {
                    rec(&mut o, 0x10, 3, &xy(&[p]));
                }
                rec(&mut o, 0x11, 0, &[]);
            }
            rec(&mut o, 0x07, 0, &[]);
        }
        rec(&mut o, 0x04, 0, &[]);
        o
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::{signed_area2, Rect};

    #[test]
    fn real_round_trip() {
        for v in [1e-3, 1e-9, 1.0, 90.0, 0.5, 270.0, -2.25] {
            assert!((real8(&write::real(v), 0) - v).abs() <= v.abs() * 1e-14, "{v}");
        }
    }

    fn path(width: i32, pathtype: i16, xy: &[Pt]) -> Vec<Pt> {
        let mut out = vec![];
        path_polygon(&Elem { width, pathtype, xy: xy.to_vec(), ..Default::default() }, &mut out);
        out
    }

    #[test]
    fn path_outlines() {
        let l = [[0, 0], [100, 0], [100, 100]];
        assert_eq!(signed_area2(&path(20, 0, &l)).abs() / 2.0, 4000.0); // mitred L
        assert_eq!(signed_area2(&path(20, 2, &l)).abs() / 2.0, 4400.0); // plus two half-width ends
        assert_eq!(Rect::of_points(&path(20, 2, &[[0, 0], [100, 0]])), Rect::new(-10.0, -10.0, 110.0, 10.0));
        let round = signed_area2(&path(200, 1, &[[0, 0], [1000, 0]])).abs() / 2.0;
        assert!((round - (200000.0 + 31415.9)).abs() < 1000.0, "{round}");
    }

    #[test]
    fn writer_round_trip() {
        let mut a = Cell { name: "A".into(), ..Default::default() };
        a.add_rect((68, 20), 0, 0, 100, 50);
        let mut t = Cell { name: "T".into(), ..Default::default() };
        t.refs.push(Ref::single(0, Xf::gds(1000.0, 0.0, true, 1.0, 90.0)));
        t.refs.push(Ref { cols: 3, rows: 2, col: [200.0, 0.0], row: [0.0, 100.0], ..Ref::single(0, Xf::ID) });
        let l = Library::parse(&write::library(&Library::from_cells("L", vec![a, t]).unwrap())).unwrap();
        assert_eq!(l.dbu_um, 1e-3);
        assert_eq!(l.cells[l.top(None).unwrap()].name, "T");
        assert_eq!(l.flat_counts()[1], 7.0);
        assert_eq!(l.cells[1].refs[0].xf, Xf::gds(1000.0, 0.0, true, 1.0, 90.0));
        assert_eq!(l.cells[1].refs[1].row, [0.0, 100.0]);
        assert!(l.warnings.is_empty());
    }

    #[test]
    fn recursion_is_rejected() {
        let c = Cell { name: "A".into(), refs: vec![Ref::single(0, Xf::ID)], ..Default::default() };
        assert!(Library::from_cells("L", vec![c]).is_err());
    }

    #[test]
    fn rejects_garbage() {
        assert!(Library::parse(b"hello world").is_err());
        assert!(Library::parse(&[]).is_err());
    }
}
