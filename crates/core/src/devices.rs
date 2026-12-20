//! From masks to devices.
//!
//! The active, implant and well layers of a layout are *masks*. None of them is a body
//! of its own: what ends up in the silicon is the result of the process steps.
//!
//! | Region          | Masks                              | Why                                        |
//! |-----------------|------------------------------------|--------------------------------------------|
//! | P-well          | NOT nwell                          | complement of the n-well mask              |
//! | Gate oxide      | poly AND active                    | grown on bare silicon, STI lies elsewhere  |
//! | NMOS channel    | poly AND active AND n+, NOT nwell  | the gate blocks the implant                |
//! | PMOS channel    | poly AND active AND p+ AND nwell   |                                            |
//! | N+ source/drain | active AND n+, NOT poly, NOT nwell | self-aligned to the gate                   |
//! | P+ source/drain | active AND p+ AND nwell, NOT poly  |                                            |
//! | N-well tap      | active AND n+ AND nwell, NOT poly  | same type as the well, so an ohmic contact |
//! | Substrate tap   | active AND p+, NOT poly, NOT nwell |                                            |
//!
//! These masks often sit in different cells, so a region depends on where a cell is
//! placed. [`derive`] keeps the hierarchy: it works out which foreign shapes change the
//! result inside a placement and creates one *variant* of the cell per distinct outcome.

use crate::gds::{Cell, LayerKey, Library, PolySet, Ref};
use crate::geom::{point_in_poly, signed_area2, Pt, Rect, Xf};
use crate::region::{relate, Bvh, Region, Relation};
use crate::scene::array_rect;
use crate::tech::{Kind, Tech};
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;

/// GDS layer number that carries derived shapes; the datatype is the [`Code`].
pub const DERIVED: u16 = 65535;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Code {
    NSd,
    NTap,
    PSd,
    PTap,
    BareInP,
    BareInN,
    NChannel,
    PChannel,
    CapInP,
    CapInN,
    /// A contact that lands on poly instead of active.
    PolyContact,
    /// The p-well background of the whole layout.
    PWell,
}
use Code::*;
pub const CODES: [Code; 12] =
    [NSd, NTap, PSd, PTap, BareInP, BareInN, NChannel, PChannel, CapInP, CapInN, PolyContact, PWell];
impl Code {
    pub fn key(self) -> LayerKey {
        (DERIVED, self as u16)
    }
}

/// What active silicon without any implant shape is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Doping {
    N,
    P,
    /// P+ inside n-wells and n+ outside, as in plain transistors.
    Well,
    None,
}

impl Doping {
    /// Many processes draw only one implant mask and define the other as its complement.
    pub fn of(tech: &Tech, has_n: bool, has_p: bool) -> Doping {
        match (tech.bare_active.as_deref(), has_n, has_p) {
            (Some("n"), ..) => Doping::N,
            (Some("p"), ..) => Doping::P,
            (Some(_), ..) | (_, true, true) => Doping::None,
            (_, true, false) => Doping::P,
            (_, false, true) => Doping::N,
            _ => Doping::Well,
        }
    }
}

/// Classifies active silicon.
pub fn classify(gate: bool, nwell: bool, n: bool, p: bool, default: Doping) -> Code {
    let n = match (n, p, default) {
        (true, ..) | (_, false, Doping::N) => Some(true),
        (_, true, _) | (.., Doping::P) => Some(false),
        (.., Doping::Well) => Some(!nwell),
        (.., Doping::None) => None,
    };
    match (gate, nwell, n) {
        (false, false, Some(true)) => NSd,
        (false, true, Some(true)) => NTap,
        (false, true, Some(false)) => PSd,
        (false, false, Some(false)) => PTap,
        (false, false, None) => BareInP,
        (false, true, None) => BareInN,
        (true, false, Some(true)) => NChannel,
        (true, true, Some(false)) => PChannel,
        (true, false, _) => CapInP,
        (true, true, _) => CapInN,
    }
}

// Masks that decide, then shapes whose nature is decided.
const POLY: usize = 0;
const NIMP: usize = 1;
const PIMP: usize = 2;
const NWELL: usize = 3;
const ACTIVE: usize = 4;
const CONTACT: usize = 5;
const MASKS: usize = 4;

type Polys = [Vec<Vec<Pt>>; MASKS];
/// Column and row ranges of an array: `c0, c1, r0, r1`.
type Block = (u32, u32, u32, u32);

/// Cells with at most this many active and contact shapes get an exact test of whether
/// a foreign shape matters to them.
const SMALL: f64 = 400.0;
/// Limits that keep pathological layouts responsive.
const MAX_SPLITS: usize = 4_000_000;
const MAX_VARIANT_SHAPES: f64 = 2e7;
/// Up to this many mask shapes, n-wells are cut out of the p-well exactly.
const MAX_WELLS: f64 = 100_000.0;

struct Info {
    /// Deciding masks drawn in this cell: (mask, set, index).
    polys: Vec<(u8, u16, u32)>,
    tree: Bvh,
    /// Own active and contact shapes.
    active: Vec<(u16, u32)>,
    contacts: Vec<(u16, u32)>,
    insts: Bvh,
    /// Extent of each mask, and of active plus contacts, in the whole subtree.
    mask: [Rect; MASKS],
    recv: Rect,
    /// Flattened counts of decided and deciding shapes.
    n_recv: f64,
    n_mask: f64,
    /// Where a foreign shape of each mask would change something. `None` for big cells.
    open: Option<[Region; MASKS]>,
    open_box: [Rect; MASKS],
}

/// Shapes from outside a cell that matter inside it, in a canonical order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
struct Context(Polys);
impl Context {
    fn is_empty(&self) -> bool {
        self.0.iter().all(|v| v.is_empty())
    }
}

/// A shape or placement next to the placement being examined.
#[derive(Clone)]
enum Near {
    Poly(usize, Arc<Vec<Pt>>),
    Inst(usize),
}

struct Derive<'a> {
    lib: &'a Library,
    info: Vec<Info>,
    splits: AtomicUsize,
}

/// Transforms a polygon and makes it counter-clockwise.
fn moved(p: &[Pt], xf: &Xf) -> Vec<Pt> {
    let mut v: Vec<Pt> = p
        .iter()
        .map(|q| {
            let (x, y) = xf.apply(q[0] as f64, q[1] as f64);
            [x.round() as i32, y.round() as i32]
        })
        .collect();
    if signed_area2(&v) < 0.0 {
        v.reverse();
    }
    v
}

fn halves((c0, c1, r0, r1): Block) -> [Block; 2] {
    if c1 - c0 >= r1 - r0 {
        let m = (c0 + c1) / 2;
        [(c0, m, r0, r1), (m, c1, r0, r1)]
    } else {
        let m = (r0 + r1) / 2;
        [(c0, c1, r0, m), (c0, c1, m, r1)]
    }
}
/// Extent of a block of array elements whose child extent is `b`. Empty stays empty.
fn block_rect(r: &Ref, b: &Rect, k: Block) -> Rect {
    if b.is_empty() {
        return *b;
    }
    array_rect(&r.xf.rect(b), r.col, r.row, (k.0, k.1), (k.2, k.3))
}
fn whole(r: &Ref) -> Block {
    (0, r.cols, 0, r.rows)
}
fn element(r: &Ref, i: i64, j: i64) -> Xf {
    let (i, j) = (i as f64, j as f64);
    r.xf.shifted(r.col[0] * i + r.row[0] * j, r.col[1] * i + r.row[1] * j)
}
/// Visits the array elements whose child extent `b` overlaps `q` in the parent.
fn elements(r: &Ref, b: &Rect, q: &Rect, k: Block, f: &mut dyn FnMut(u32, u32)) {
    if !block_rect(r, b, k).overlaps(q) {
        return;
    }
    if k.1 - k.0 == 1 && k.3 - k.2 == 1 {
        return f(k.0, k.2);
    }
    for h in halves(k) {
        elements(r, b, q, h, f);
    }
}

/// Orders contours so that equal regions compare equal.
fn canonical(mut v: Vec<Vec<Pt>>) -> Vec<Vec<Pt>> {
    for p in &mut v {
        let k = (0..p.len()).min_by_key(|&i| p[i]).unwrap_or(0);
        p.rotate_left(k);
    }
    v.sort_unstable();
    v.dedup();
    v
}

impl Derive<'_> {
    fn poly(&self, c: usize, set: u16, i: u32) -> &[Pt] {
        self.lib.cells[c].sets[set as usize].poly(i as usize)
    }

    /// Collects mask shapes of a cell's subtree that overlap `q`, transformed by `xf`.
    /// `want` is a bit set of masks.
    fn gather(&self, c: usize, xf: &Xf, q: &Rect, want: usize, out: &mut Polys) {
        let t = &self.info[c];
        let local = xf.inv().rect(q);
        let hit = (0..MASKS).filter(|&l| want >> l & 1 == 1 && t.mask[l].overlaps(&local)).fold(0, |m, l| m | 1 << l);
        if hit == 0 {
            return;
        }
        t.tree.query(&local, |k, b| {
            let (l, s, i) = t.polys[k as usize];
            if hit >> l & 1 == 1 && b.overlaps(&local) {
                out[l as usize].push(moved(self.poly(c, s, i), xf));
            }
        });
        t.insts.query(&local, |k, _| self.gather_ref(&self.lib.cells[c].refs[k as usize], xf, q, hit, out));
    }
    fn gather_ref(&self, r: &Ref, xf: &Xf, q: &Rect, want: usize, out: &mut Polys) {
        let ch = r.cell as usize;
        let all = self.info[ch].mask.iter().fold(Rect::EMPTY, |a, b| a.union(b));
        elements(r, &all, &xf.inv().rect(q), whole(r), &mut |i, j| {
            self.gather(ch, &xf.mul(&element(r, i as i64, j as i64)), q, want, out)
        });
    }

    /// All active and contact shapes of a small subtree.
    fn receivers(&self, c: usize, xf: &Xf, out: &mut [Vec<Vec<Pt>>; 2]) {
        for (k, v) in [&self.info[c].active, &self.info[c].contacts].into_iter().enumerate() {
            out[k].extend(v.iter().map(|&(s, i)| moved(self.poly(c, s, i), xf)));
        }
        for r in self.lib.cells[c].refs.iter().filter(|r| self.info[r.cell as usize].n_recv > 0.0) {
            for i in 0..r.cols {
                for j in 0..r.rows {
                    self.receivers(r.cell as usize, &xf.mul(&element(r, i as i64, j as i64)), out);
                }
            }
        }
    }

    /// Finds where a small cell depends on its surroundings.
    fn open(&self, c: usize) -> Option<[Region; MASKS]> {
        let t = &self.info[c];
        if t.n_recv > SMALL || t.n_mask > 50.0 * SMALL {
            return None;
        }
        let mut recv = [vec![], vec![]];
        self.receivers(c, &Xf::ID, &mut recv);
        let active = Region::union(recv[0].iter().map(|p| &p[..]));
        let both = Region::union(recv.iter().flatten().map(|p| &p[..]));
        let mut own = Polys::default();
        self.gather(c, &Xf::ID, &t.recv, 15, &mut own);
        Some([POLY, NIMP, PIMP, NWELL].map(|l| if l == POLY { &both } else { &active }.split(&own[l]).1))
    }

    /// Keeps the part of foreign shapes that changes something inside `c`.
    fn reduce(&self, c: usize, near: Polys) -> Context {
        let t = &self.info[c];
        let mut out = Polys::default();
        for (l, v) in near.into_iter().enumerate() {
            let v: Vec<Vec<Pt>> = v.into_iter().filter(|p| Rect::of_points(p).overlaps(&t.open_box[l])).collect();
            if v.is_empty() {
                continue;
            }
            out[l] = match &t.open {
                Some(o) => {
                    let boxes = o[l].boxes();
                    let hit = v.iter().map(|p| Rect::of_points(p)).any(|b| boxes.iter().any(|r| r.overlaps(&b)));
                    if hit { canonical(o[l].split(&v).0.rings()) } else { vec![] }
                }
                None => {
                    let r = t.recv;
                    let frame = [[r.x0, r.y0], [r.x1, r.y0], [r.x1, r.y1], [r.x0, r.y1]].map(|p| p.map(|v| v as i32));
                    let clip = |p: Vec<Pt>| {
                        let b = Rect::of_points(&p);
                        if b.x0 >= r.x0 && b.y0 >= r.y0 && b.x1 <= r.x1 && b.y1 <= r.y1 {
                            vec![p]
                        } else {
                            Region::union([&frame[..]]).split(&[p]).0.simple()
                        }
                    };
                    canonical(v.into_iter().flat_map(clip).collect())
                }
            };
        }
        Context(out)
    }

    /// Masks of placement `q` whose extent overlaps the per-mask zones, as a bit set.
    fn hits(&self, q: &Ref, zones: &[Rect; MASKS]) -> usize {
        let m = &self.info[q.cell as usize].mask;
        (0..MASKS).filter(|&l| block_rect(q, &m[l], whole(q)).overlaps(&zones[l])).fold(0, |a, l| a | 1 << l)
    }

    /// Works out the context of every element of placement `k` in cell `c`.
    fn place(&self, c: usize, k: usize, ctx: &Context) -> Vec<(Block, Context)> {
        let refs = &self.lib.cells[c].refs;
        let r = &refs[k];
        let child = &self.info[r.cell as usize];
        if child.open_box.iter().all(|b| b.is_empty()) {
            return vec![(whole(r), Context::default())];
        }
        let t = &self.info[c];
        let zones = child.open_box.map(|b| block_rect(r, &b, whole(r)));
        let reach = zones.iter().fold(Rect::EMPTY, |a, b| a.union(b));
        let mut near: Vec<Near> = Vec::new();
        t.tree.query(&reach, |i, b| {
            let (l, s, i) = t.polys[i as usize];
            if b.overlaps(&zones[l as usize]) {
                near.push(Near::Poly(l as usize, Arc::new(moved(self.poly(c, s, i), &Xf::ID))));
            }
        });
        for (l, v) in ctx.0.iter().enumerate() {
            near.extend(v.iter().filter(|p| Rect::of_points(p).overlaps(&zones[l])).map(|p| Near::Poly(l, Arc::new(p.clone()))));
        }
        // Arrays with the same pitch see each other in the same way at every element.
        let mut peers = vec![k];
        let single = r.cols == 1 && r.rows == 1;
        t.insts.query(&reach, |i, _| {
            let i = i as usize;
            if i != k && self.hits(&refs[i], &zones) != 0 {
                let q = &refs[i];
                if !single && (q.cols, q.rows, q.col, q.row) == (r.cols, r.rows, r.col, r.row) {
                    peers.push(i);
                } else {
                    near.push(Near::Inst(i));
                }
            }
        });
        let mut steps: Vec<(i64, i64, Polys)> = Vec::new();
        if !single {
            let inv = r.xf.inv();
            let (mc, mr) = (3.min(r.cols as i64 - 1), 3.min(r.rows as i64 - 1));
            for p in peers {
                for (i, j) in (-mc..=mc).flat_map(|i| (-mr..=mr).map(move |j| (i, j))) {
                    if p == k && i == 0 && j == 0 {
                        continue;
                    }
                    let mut v = Polys::default();
                    let xf = inv.mul(&element(&refs[p], i, j));
                    for l in 0..MASKS {
                        self.gather(refs[p].cell as usize, &xf, &child.open_box[l], 1 << l, &mut v);
                    }
                    if v.iter().any(|v| !v.is_empty()) && !self.reduce(r.cell as usize, v.clone()).is_empty() {
                        steps.push((i, j, v));
                    }
                }
            }
        }
        let far = steps.iter().fold((0, 0), |a, s| (a.0.max(s.0.unsigned_abs() as u32), a.1.max(s.1.unsigned_abs() as u32)));
        // Elements near an edge of the array miss some neighbours.
        let cuts = |n: u32, r: u32| -> Vec<(u32, u32)> {
            if n <= 2 * r {
                return (0..n).map(|i| (i, i + 1)).collect();
            }
            (0..r).map(|i| (i, i + 1)).chain([(r, n - r)]).chain((n - r..n).map(|i| (i, i + 1))).collect()
        };
        let mut out = Vec::new();
        for &(c0, c1) in &cuts(r.cols, far.0) {
            for &(r0, r1) in &cuts(r.rows, far.1) {
                out.extend(self.refine(c, k, (c0, c1, r0, r1), &near, &steps));
            }
        }
        out
    }

    /// Splits an array block until all its elements have the same surroundings.
    fn refine(&self, c: usize, k: usize, block: Block, near: &[Near], steps: &[(i64, i64, Polys)]) -> Vec<(Block, Context)> {
        let refs = &self.lib.cells[c].refs;
        let r = &refs[k];
        let child = &self.info[r.cell as usize];
        let one = (block.1 - block.0) * (block.3 - block.2) == 1;
        let zones = child.open_box.map(|b| block_rect(r, &b, block));
        let mut mixed = false;
        let mut kept: Vec<Near> = Vec::new();
        let mut test = |l: usize, p: &Arc<Vec<Pt>>, kept: &mut Vec<Near>| match relate(p, &zones[l]) {
            Relation::Outside => {}
            how => {
                mixed |= how == Relation::Crosses;
                kept.push(Near::Poly(l, p.clone()));
            }
        };
        let mut big = false;
        for n in near {
            match n {
                Near::Poly(l, p) => test(*l, p, &mut kept),
                Near::Inst(i) => {
                    let q = &refs[*i];
                    let hit = self.hits(q, &zones);
                    if hit == 0 {
                        continue;
                    }
                    if one || self.info[q.cell as usize].n_mask * q.cols as f64 * q.rows as f64 <= 512.0 {
                        let mut v = Polys::default();
                        for l in (0..MASKS).filter(|l| hit >> l & 1 == 1) {
                            self.gather_ref(q, &Xf::ID, &zones[l], 1 << l, &mut v);
                        }
                        for (l, v) in v.into_iter().enumerate() {
                            v.into_iter().for_each(|p| test(l, &Arc::new(p), &mut kept));
                        }
                    } else {
                        big = true;
                        kept.push(Near::Inst(*i));
                    }
                }
            }
        }
        if one || !(mixed || big) || self.splits.fetch_add(1, Relaxed) > MAX_SPLITS {
            let inv = element(r, block.0 as i64, block.2 as i64).inv();
            let mut v = Polys::default();
            for n in &kept {
                if let Near::Poly(l, p) = n {
                    v[*l].push(moved(p, &inv));
                }
            }
            for (i, j, p) in steps {
                let (x, y) = (block.0 as i64 + i, block.2 as i64 + j);
                if x >= 0 && y >= 0 && x < r.cols as i64 && y < r.rows as i64 {
                    (0..MASKS).for_each(|l| v[l].extend(p[l].iter().cloned()));
                }
            }
            return vec![(block, self.reduce(r.cell as usize, v))];
        }
        let [mut a, b] = halves(block).map(|h| self.refine(c, k, h, &kept, steps));
        if a.len() == 1 && b.len() == 1 && a[0].1 == b[0].1 {
            a[0].0 = block;
            return a;
        }
        a.extend(b);
        a
    }

    /// Own active shapes of a cell, grouped into touching clusters.
    fn clusters(&self, c: usize) -> Vec<Vec<u32>> {
        let boxes: Vec<Rect> = self.info[c].active.iter().map(|&(s, i)| Rect::of_points(self.poly(c, s, i))).collect();
        let tree = Bvh::new(boxes.iter().enumerate().map(|(i, b)| (*b, i as u32)));
        let mut seen = vec![false; boxes.len()];
        let mut out: Vec<Vec<u32>> = Vec::new();
        for i in 0..boxes.len() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            let mut v = vec![i as u32];
            let mut k = 0;
            while k < v.len() {
                let b = boxes[v[k] as usize];
                tree.query(&b, |j, _| {
                    if !std::mem::replace(&mut seen[j as usize], true) {
                        v.push(j);
                    }
                });
                k += 1;
            }
            out.push(v);
        }
        out
    }

    /// Splits one cluster of active silicon into device regions.
    fn regions(&self, c: usize, cluster: &[u32], ctx: &Context, default: Doping) -> Vec<(Code, Vec<Vec<Pt>>)> {
        let own = |&i: &u32| {
            let (s, k) = self.info[c].active[i as usize];
            moved(self.poly(c, s, k), &Xf::ID)
        };
        let polys: Vec<Vec<Pt>> = cluster.iter().map(own).collect();
        let active = Region::union(polys.iter().map(|p| &p[..]));
        let mut m = Polys::default();
        for b in active.cover() {
            self.gather(c, &Xf::ID, &b, 15, &mut m);
            for l in 0..MASKS {
                m[l].extend(ctx.0[l].iter().filter(|p| Rect::of_points(p).overlaps(&b)).cloned());
            }
        }
        for v in &mut m {
            v.sort_unstable();
            v.dedup();
        }
        let mut out: Vec<(Code, Vec<Vec<Pt>>)> = Vec::new();
        let (gate, rest) = active.split(&m[POLY]);
        for (region, gate) in [(gate, true), (rest, false)] {
            let (inside, outside) = region.split(&m[NWELL]);
            for (region, well) in [(inside, true), (outside, false)] {
                let (n, other) = region.split(&m[NIMP]);
                let (p, bare) = other.split(&m[PIMP]);
                for (region, n, p) in [(n, true, false), (p, false, true), (bare, false, false)] {
                    if !region.is_empty() {
                        out.push((classify(gate, well, n, p, default), region.simple()));
                    }
                }
            }
        }
        out
    }

    /// The shapes of one variant of a cell.
    fn shapes(&self, c: usize, clusters: &[Vec<u32>], ctx: &Context, default: Doping) -> Vec<Arc<PolySet>> {
        let cell = &self.lib.cells[c];
        let t = &self.info[c];
        let made: Vec<_> = clusters.par_iter().with_min_len(16).map(|v| self.regions(c, v, ctx, default)).collect();
        let mut derived: Vec<PolySet> = CODES.iter().map(|c| PolySet { key: c.key(), ..Default::default() }).collect();
        for (code, v) in made.into_iter().flatten() {
            v.iter().for_each(|p| derived[code as usize].push(p));
        }
        let mut sets: Vec<Arc<PolySet>> = cell.sets.clone();
        // Contacts stop on poly wherever poly lies below their centre.
        if !t.contacts.is_empty() && (!t.mask[POLY].is_empty() || !ctx.0[POLY].is_empty()) {
            let test = |&(s, i): &(u16, u32)| {
                let (x, y) = Rect::of_points(self.poly(c, s, i)).center();
                let (x, y) = (x + 1e-3, y + 1e-3);
                let mut v = Polys::default();
                self.gather(c, &Xf::ID, &Rect { x0: x - 0.2, y0: y - 0.2, x1: x + 0.2, y1: y + 0.2 }, 1 << POLY, &mut v);
                v[POLY].iter().chain(&ctx.0[POLY]).any(|p| point_in_poly(p, x, y))
            };
            let on: Vec<bool> = t.contacts.par_iter().with_min_len(64).map(test).collect();
            if on.contains(&true) {
                let mut rest: HashMap<u16, PolySet> = HashMap::new();
                for (&(s, i), on) in t.contacts.iter().zip(on) {
                    let keep = rest.entry(s).or_insert_with(|| PolySet { key: cell.sets[s as usize].key, ..Default::default() });
                    let to = if on { &mut derived[PolyContact as usize] } else { keep };
                    to.push(self.poly(c, s, i));
                }
                for (s, v) in rest {
                    sets[s as usize] = Arc::new(v);
                }
            }
        }
        sets.extend(derived.into_iter().filter(|s| !s.is_empty()).map(Arc::new));
        sets
    }
}

/// Rewrites the hierarchy below `top` with device regions on layer [`DERIVED`].
/// The second value lists anything the user should know.
pub fn derive(lib: &Library, tech: &Tech, top: usize) -> (Library, Vec<String>) {
    let role = |k: LayerKey| -> Option<usize> {
        let l = &tech.layers[tech.lookup(k)?];
        match (l.kind, l.id.as_str()) {
            (Kind::Poly, _) => Some(POLY),
            (Kind::Implant, "nimplant") => Some(NIMP),
            (Kind::Implant, "pimplant") => Some(PIMP),
            (Kind::Well, "nwell") => Some(NWELL),
            (Kind::Active, _) => Some(ACTIVE),
            (Kind::Contact, _) => Some(CONTACT),
            _ => None,
        }
    };
    let roles: HashMap<LayerKey, usize> = lib.layer_counts().keys().filter_map(|k| role(*k).map(|r| (*k, r))).collect();
    let cells_n = lib.cells.len();
    let mut reach = vec![false; cells_n];
    reach[top] = true;
    for &c in lib.order.iter().rev() {
        if reach[c] {
            lib.cells[c].refs.iter().for_each(|r| reach[r.cell as usize] = true);
        }
    }
    let has = |r: usize| (0..cells_n).any(|c| reach[c] && lib.cells[c].sets.iter().any(|s| roles.get(&s.key) == Some(&r)));
    let default = Doping::of(tech, has(NIMP), has(PIMP));
    let up: Vec<usize> = lib.order.iter().copied().filter(|&c| reach[c]).collect();

    let info: Vec<Info> = (0..cells_n)
        .into_par_iter()
        .map(|c| {
            let mut t = Info {
                polys: vec![],
                tree: Bvh::default(),
                active: vec![],
                contacts: vec![],
                insts: Bvh::default(),
                mask: [Rect::EMPTY; MASKS],
                recv: Rect::EMPTY,
                n_recv: 0.0,
                n_mask: 0.0,
                open: None,
                open_box: [Rect::EMPTY; MASKS],
            };
            let mut boxes = Vec::new();
            for (si, s) in lib.cells[c].sets.iter().enumerate().filter(|_| reach[c]) {
                let Some(&r) = roles.get(&s.key) else { continue };
                for i in 0..s.len() as u32 {
                    let b = Rect::of_points(s.poly(i as usize));
                    if r < MASKS {
                        t.mask[r] = t.mask[r].union(&b);
                        boxes.push((b, t.polys.len() as u32));
                        t.polys.push((r as u8, si as u16, i));
                    } else {
                        t.recv = t.recv.union(&b);
                        let list = if r == ACTIVE { &mut t.active } else { &mut t.contacts };
                        list.push((si as u16, i));
                    }
                }
            }
            t.tree = Bvh::new(boxes);
            t.n_mask = t.polys.len() as f64;
            t.n_recv = (t.active.len() + t.contacts.len()) as f64;
            t
        })
        .collect();
    let mut d = Derive { lib, info, splits: AtomicUsize::new(0) };
    for &c in &up {
        let mut boxes = Vec::new();
        let t = &d.info[c];
        let (mut mask, mut recv, mut n_recv, mut n_mask) = (t.mask, t.recv, t.n_recv, t.n_mask);
        for (k, r) in lib.cells[c].refs.iter().enumerate() {
            let ch = &d.info[r.cell as usize];
            let m = ch.mask.map(|b| block_rect(r, &b, whole(r)));
            (0..MASKS).for_each(|l| mask[l] = mask[l].union(&m[l]));
            recv = recv.union(&block_rect(r, &ch.recv, whole(r)));
            let n = r.cols as f64 * r.rows as f64;
            n_recv += n * ch.n_recv;
            n_mask += n * ch.n_mask;
            boxes.push((m.iter().fold(Rect::EMPTY, |a, b| a.union(b)), k as u32));
        }
        let t = &mut d.info[c];
        (t.mask, t.recv, t.n_recv, t.n_mask) = (mask, recv, n_recv, n_mask);
        t.insts = Bvh::new(boxes);
    }
    let open: Vec<_> = (0..cells_n).into_par_iter().map(|c| if reach[c] && c != top { d.open(c) } else { None }).collect();
    for (t, o) in d.info.iter_mut().zip(open) {
        t.open_box = match &o {
            Some(o) => [0, 1, 2, 3].map(|l| o[l].bbox()),
            None => [t.recv; MASKS],
        };
        t.open = o;
    }

    // Parents first, so that every context of a cell is known before the cell is visited.
    let mut variants: Vec<Vec<Context>> = vec![vec![]; cells_n];
    let mut index: Vec<HashMap<Context, u32>> = vec![HashMap::new(); cells_n];
    variants[top].push(Context::default());
    // Per cell and variant: placements with the child's original cell and variant number.
    let mut refs: Vec<Vec<Vec<(Ref, u32)>>> = vec![vec![]; cells_n];
    let mut budget = MAX_VARIANT_SHAPES;
    let mut dropped = false;
    for &c in up.iter().rev() {
        let cell = &lib.cells[c];
        let none = Context::default();
        let base: Vec<_> = (0..cell.refs.len()).into_par_iter().with_min_len(32).map(|k| d.place(c, k, &none)).collect();
        for v in &std::mem::take(&mut variants[c]) {
            let near: Vec<(usize, Rect)> =
                v.0.iter().enumerate().flat_map(|(l, p)| p.iter().map(move |p| (l, Rect::of_points(p)))).collect();
            let tree = Bvh::new(near.iter().enumerate().map(|(i, b)| (b.1, i as u32)));
            // Only placements touched by the context can differ from the plain cell.
            let changed: Vec<Option<Vec<(Block, Context)>>> = (0..cell.refs.len())
                .into_par_iter()
                .with_min_len(64)
                .map(|k| {
                    let r = &cell.refs[k];
                    let hit = !near.is_empty()
                        && d.info[r.cell as usize].open_box.iter().enumerate().any(|(l, b)| {
                            let z = block_rect(r, b, whole(r));
                            let mut h = false;
                            tree.query(&z, |i, b| h |= near[i as usize].0 == l && b.overlaps(&z));
                            h
                        });
                    hit.then(|| d.place(c, k, v))
                })
                .collect();
            let mut list = Vec::with_capacity(cell.refs.len());
            for (k, r) in cell.refs.iter().enumerate() {
                let ch = r.cell as usize;
                for (b, x) in changed[k].as_ref().unwrap_or(&base[k]) {
                    let id = index[ch].get(x).copied().unwrap_or_else(|| {
                        let t = &d.info[ch];
                        budget -= (t.active.len() + t.contacts.len() + lib.cells[ch].refs.len() + 8) as f64;
                        let x = if budget < 0.0 { Context::default() } else { x.clone() };
                        dropped |= budget < 0.0;
                        *index[ch].entry(x).or_insert_with_key(|x| {
                            variants[ch].push(x.clone());
                            variants[ch].len() as u32 - 1
                        })
                    });
                    let (cols, rows) = (b.1 - b.0, b.3 - b.2);
                    let one = cols * rows == 1;
                    let (col, row) = if one { ([0.0; 2], [0.0; 2]) } else { (r.col, r.row) };
                    list.push((Ref { cell: r.cell, xf: element(r, b.0 as i64, b.2 as i64), cols, rows, col, row }, id));
                }
            }
            refs[c].push(list);
        }
        // `variants[c]` was taken above, so keep the contexts for the shape pass.
        let mut own: Vec<(Context, u32)> = index[c].drain().collect();
        own.sort_by_key(|x| x.1);
        variants[c] = if c == top { vec![Context::default()] } else { own.into_iter().map(|x| x.0).collect() };
    }

    let mut first = vec![0u32; cells_n];
    let mut todo: Vec<(usize, usize)> = Vec::new();
    for &c in &up {
        first[c] = todo.len() as u32;
        todo.extend((0..variants[c].len()).map(|v| (c, v)));
    }
    let clusters: Vec<Vec<Vec<u32>>> =
        (0..cells_n).into_par_iter().map(|c| if reach[c] { d.clusters(c) } else { vec![] }).collect();
    let mut cells: Vec<Cell> = todo
        .par_iter()
        .map(|&(c, v)| Cell {
            name: lib.cells[c].name.clone(),
            sets: d.shapes(c, &clusters[c], &variants[c][v], default),
            refs: refs[c][v].iter().map(|(r, id)| Ref { cell: first[r.cell as usize] + id, ..r.clone() }).collect(),
            labels: vec![],
        })
        .collect();

    let top_new = first[top] as usize;
    // The p-well is everything the n-well mask leaves open.
    if d.info[top].n_recv + d.info[top].n_mask > 0.0 {
        let b = extents(lib, |k| tech.lookup(k).is_some_and(|l| tech.layers[l].kind != Kind::Marker))[top];
        let (x0, y0, x1, y1) = (b.x0 as i32, b.y0 as i32, b.x1 as i32, b.y1 as i32);
        let mut s = PolySet { key: PWell.key(), ..Default::default() };
        let frame = [[x0, y0], [x1, y0], [x1, y1], [x0, y1]];
        let mut wells = Polys::default();
        if d.info[top].n_mask <= MAX_WELLS {
            d.gather(top, &Xf::ID, &b, 1 << NWELL, &mut wells);
            Region::union([&frame[..]]).split(&wells[NWELL]).1.simple().iter().for_each(|p| s.push(p));
        } else {
            // In large layouts the wells simply cover this background.
            s.push(&frame);
        }
        cells[top_new].sets.push(Arc::new(s));
    }
    let mut notes = Vec::new();
    if dropped || d.splits.load(Relaxed) > MAX_SPLITS {
        notes.push("device masks overlap across too many different cells; regions near some cell borders are approximate".into());
    }
    let mut by_name = HashMap::new();
    for (i, c) in cells.iter().enumerate() {
        by_name.entry(c.name.clone()).or_insert(i);
    }
    let order = (0..cells.len()).collect();
    let (name, dbu_um) = (lib.name.clone(), lib.dbu_um);
    (Library { name, dbu_um, cells, by_name, order, tops: vec![top_new], warnings: vec![], truncated: false }, notes)
}

/// Extent of the accepted layers in every cell.
pub fn extents(lib: &Library, accept: impl Fn(LayerKey) -> bool) -> Vec<Rect> {
    let mut v = vec![Rect::EMPTY; lib.cells.len()];
    for &c in &lib.order {
        let own = lib.cells[c].sets.iter().filter(|s| accept(s.key)).fold(Rect::EMPTY, |b, s| b.union(&Rect::of_points(&s.pts)));
        v[c] = lib.cells[c].refs.iter().fold(own, |b, r| b.union(&block_rect(r, &v[r.cell as usize], whole(r))));
    }
    v
}
