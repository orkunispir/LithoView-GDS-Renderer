//! `lithoview-gui`: interactive top view, cross section and 3D view of a GDSII layout.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod gpu;
mod shotgpu;

use eframe::egui::{self, Align2, Color32, FontId, Pos2, Sense, Stroke, Vec2};
use eframe::egui_wgpu;
use glam::DVec3;
use gpu::{Frame3, Gpu, Pane};
use litho_core::cpu2d::{self, Opts2d};
use litho_core::cpu3d::{self, Opts3d};
use litho_core::export::{write_model, Instancing, ModelOpts};
use litho_core::gds::LayerKey;
use litho_core::geom::Rect;
use litho_core::html;
use litho_core::image::{length_label, nice};
use litho_core::pick::{Look, Mover};
use litho_core::section::{self, Section, SectionOpts, OXIDE, SILICON, STI};
use litho_core::session::{OpenOpts, Session};
use litho_core::tech::Kind;
use litho_core::walk::{Camera, View2};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const BG: [u8; 3] = [20, 23, 28];
const CUT: Color32 = Color32::from_rgb(255, 214, 64);
const VIEW3: Color32 = Color32::from_rgb(96, 170, 255);

fn main() -> eframe::Result {
    let mut file = None;
    let mut shot = None;
    let mut demo_view = None;
    let mut play = None;
    let mut layermap = None;
    let mut translucent = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            // Automation: open the file, save a picture of the window and exit.
            "--screenshot" => shot = args.next().map(PathBuf::from),
            // Automation: start with this region (x0,y0,x1,y1 in um) and a cut through its middle.
            "--region" => demo_view = args.next().and_then(|s| litho_core::session::parse_region(&s).ok()),
            // Automation: scripted pointer input, see `Play`.
            "--play" => play = args.next().map(|s| Play::parse(&s)),
            "--translucent" => translucent = true,
            "--layermap" => layermap = args.next().map(PathBuf::from),
            _ => file = Some(PathBuf::from(a)),
        }
    }
    let mut opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1480.0, 920.0]).with_min_inner_size([760.0, 480.0]).with_drag_and_drop(true),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    if let egui_wgpu::WgpuSetup::CreateNew(s) = &mut opts.wgpu_options.wgpu_setup {
        s.power_preference = egui_wgpu::wgpu::PowerPreference::HighPerformance;
        let base = s.device_descriptor.clone();
        s.device_descriptor = std::sync::Arc::new(move |a| {
            let mut d = base(a);
            d.required_features |= a.features() & egui_wgpu::wgpu::Features::DEPTH32FLOAT_STENCIL8;
            d.required_limits.max_buffer_size = a.limits().max_buffer_size.min(2 << 30);
            d
        });
    }
    eframe::run_native(
        "LithoView",
        opts,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            let rs = cc.wgpu_render_state.as_ref().ok_or("this program needs a GPU that supports wgpu")?;
            let gpu = Gpu::new(rs);
            let (p2, p3) = (gpu.pane(rs), gpu.pane(rs));
            let mut app = App {
                gpu,
                p2,
                p3,
                doc: None,
                job: None,
                status: "Open a GDSII file, or drop one here".into(),
                error: None,
                layout: Layout::All,
                shot,
                frames: 0,
                start: demo_view,
                translucent,
                cell_filter: String::new(),
                play,
                map: None,
                masks_open: false,
                auto_reload: true,
            };
            if let Some(f) = file {
                app.load(f, OpenOpts { layermap, ..Default::default() }, &cc.egui_ctx);
            }
            Ok(Box::new(app))
        }),
    )
}

/// Layouts built into the app for trying it out: title, what it is, its kind, file name,
/// contents.
const EXAMPLES: [(&str, &str, &str, &str, &[u8]); 2] = [
    ("UART controller", "Standard cells, placed and routed · SKY130", "Digital", "uart_top.gds", include_bytes!("../../../assets/examples/uart_top.gds")),
    ("Telescopic-cascode OTA", "Fully differential amplifier · SKY130", "Analog", "tele_ota.gds", include_bytes!("../../../assets/examples/tele_ota.gds")),
];

/// One example on the start screen, as a card; true when clicked.
fn example_card(ui: &mut egui::Ui, title: &str, what: &str, kind: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(400.0, 62.0), Sense::click());
    let hover = resp.hovered();
    let p = ui.painter_at(rect.expand(1.0));
    p.rect(
        rect,
        8.0,
        if hover { Color32::from_rgb(40, 44, 54) } else { Color32::from_rgb(28, 31, 38) },
        Stroke::new(1.0, if hover { Color32::from_rgb(90, 130, 190) } else { Color32::from_rgb(52, 57, 68) }),
        egui::StrokeKind::Inside,
    );
    let left = rect.left() + 18.0;
    p.text(Pos2::new(left, rect.top() + 12.0), Align2::LEFT_TOP, title, FontId::proportional(15.5), Color32::from_gray(238));
    p.text(Pos2::new(left, rect.bottom() - 12.0), Align2::LEFT_BOTTOM, what, FontId::proportional(12.5), Color32::from_gray(150));
    // The kind as a small tag on the right.
    let g = p.layout_no_wrap(kind.into(), FontId::proportional(11.5), Color32::from_rgb(170, 200, 240));
    let tag = Align2::RIGHT_CENTER.anchor_size(Pos2::new(rect.right() - 16.0, rect.center().y), g.size() + Vec2::new(16.0, 6.0));
    p.rect_filled(tag, 9.0, Color32::from_rgb(34, 52, 78));
    p.galley(tag.center() - g.size() / 2.0, g, Color32::WHITE);
    if hover {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

#[derive(Clone, Copy, PartialEq)]
enum Layout {
    All,
    Top,
    Cut,
    Three,
}
#[derive(Clone, Copy)]
enum Grab {
    New,
    Start,
    End,
    Whole,
}

enum Done {
    /// A layout, and the state of its file when reading began; `None` for the examples.
    Opened(Box<anyhow::Result<Session>>, Option<Stamp>),
    Reloaded(Box<anyhow::Result<Session>>),
    Message(anyhow::Result<String>),
}

/// Size and last change of a file, to notice when it is saved again.
type Stamp = Option<(u64, SystemTime)>;

fn stamp(p: &Path) -> Stamp {
    let m = std::fs::metadata(p).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// How often the open file is looked at.
const WATCH_EVERY: Duration = Duration::from_millis(400);

/// Looks at the open file from a background thread and wakes the interface once it has
/// changed and then stayed the same for one look, so that a file being written is read
/// after the writer has finished. Stops when dropped.
struct Watch {
    rx: Receiver<()>,
    stop: Arc<AtomicBool>,
}

impl Watch {
    fn new(path: PathBuf, seen: Stamp, ctx: egui::Context) -> Watch {
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let quit = stop.clone();
        std::thread::spawn(move || {
            let (mut seen, mut last) = (seen, seen);
            while !quit.load(Ordering::Relaxed) {
                std::thread::sleep(WATCH_EVERY);
                let now = stamp(&path);
                // A missing file is between a delete and a new write; wait for it.
                if now.is_some() && now == last && now != seen {
                    seen = now;
                    if tx.send(()).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
                last = now;
            }
        });
        Watch { rx, stop }
    }
    /// Has the file changed since the last call?
    fn changed(&self) -> bool {
        self.rx.try_iter().count() > 0
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The realistic view tilts from lying back to facing down, never right over, degrees,
/// slowing smoothly over `REAL_SOFT` degrees before either end.
const REAL_TILT: [f64; 2] = [-85.0, 60.0];
const REAL_SOFT: f64 = 25.0;

/// Tilt `t` by `d` degrees, slowed near the ends of [`REAL_TILT`].
fn tilt_by(t: f64, d: f64) -> f64 {
    let room = if d < 0.0 { t - REAL_TILT[0] } else { REAL_TILT[1] - t };
    t + d * (room.max(0.0) / REAL_SOFT).min(1.0)
}

/// Realistic die shot mode of the 3D pane: material maps and the current pose.
struct Real {
    shot: std::sync::Arc<litho_core::shot::Shot>,
    lut: std::sync::Arc<litho_core::shot::Lut>,
    /// Pose, degrees: the die turns freely about the vertical (`turn`) and tilts within
    /// `REAL_TILT`.
    spin: f64,
    tilt: f64,
    turn: f64,
    /// Turning speed while dragged, and after a flick the speed above the idle curve,
    /// degrees per second.
    vel: f64,
    extra: f64,
    zoom: f64,
    vivid: f64,
    turning: bool,
    /// The die's material maps ready to upload, then on the GPU.
    maps: Option<shotgpu::Prepared>,
    gpu: Option<shotgpu::ShotGpu>,
}

impl Real {
    fn new(sc: &litho_core::scene::Scene) -> Real {
        let shot = litho_core::shot::Shot::build(sc, 2048);
        let lut = litho_core::shot::Lut::new(&shot);
        let maps = shotgpu::prepare(&shot, &lut);
        let o = litho_core::shot::ShotOpts::default();
        Real {
            shot: shot.into(),
            lut: lut.into(),
            spin: o.spin,
            tilt: o.tilt,
            turn: o.turn,
            // Turning slowly from the start, at the idle speed curve.
            vel: 0.0,
            extra: 0.0,
            zoom: 1.0,
            vivid: o.vivid,
            turning: true,
            maps: Some(maps),
            gpu: None,
        }
    }
    fn pose(&mut self, spin: f64, tilt: f64, turn: f64) {
        (self.spin, self.tilt, self.turn, self.vel, self.extra) = (spin, tilt, turn, 0.0, 0.0);
    }
    /// Idle turning speed here: slow facing front, fast round the back; 0 with Turn off.
    fn idle(&self) -> f64 {
        if self.turning {
            litho_core::shot::idle_speed(self.turn - litho_core::shot::ShotOpts::default().turn)
        } else {
            0.0
        }
    }
    fn rot(&self) -> glam::DMat3 {
        let o = litho_core::shot::ShotOpts { spin: self.spin, tilt: self.tilt, turn: self.turn, ..Default::default() };
        litho_core::shot::rotation(&o)
    }
}

struct Doc {
    /// Realistic die shot in the 3D pane.
    realistic: bool,
    real: Option<Real>,
    /// The material maps being made in the background.
    real_job: Option<std::sync::mpsc::Receiver<Real>>,
    /// Colour palette in use, by its short name, and the stack's own colours to go back to.
    palette: &'static str,
    pdk_colors: Vec<String>,
    s: Session,
    /// Top view: centre in dbu and scale in pixels per dbu.
    center: (f64, f64),
    scale: f64,
    cam: Camera,
    cut: [(f64, f64); 2],
    grab: Option<Grab>,
    /// Same for the cut line in the overview map.
    mini_grab: Option<Grab>,
    cut3d: bool,
    substrate: bool,
    show_unmapped: bool,
    /// Visible part of the section, in um along the cut.
    window: (f64, f64),
    /// Height shown in the middle of the section once it is zoomed in, in um.
    zmid: f64,
    section: Section,
    section_key: String,
    section3: Section,
    section3_key: String,
    picked: Vec<String>,
    fitted: bool,
    fitted3: bool,
    /// Size of the open cell if it were flattened.
    flat: f64,
    /// Point of the model that the current drag in the 3D view holds on to.
    held: Option<glam::DVec3>,
    /// Cut plane of the last 3D frame, with the kept side on its left.
    plane: Option<[(f64, f64); 2]>,
    /// The 3D view was sent to another place since the last frame.
    jumped: bool,
    /// Fading of close layers, and whether the isolation is shown.
    look: Look,
    /// Opacity of the isolation in the translucent mode.
    trench: f32,
    mini: Option<(String, egui::TextureHandle)>,
    /// Size of the top view in points.
    pane: (f64, f64),
    /// Watches the file on disk; `None` for the built-in examples.
    watch: Option<Watch>,
    /// The file changed on disk and has not been read again yet.
    stale: bool,
}

/// Editable layer assignment.
struct MapEditor {
    rows: Vec<(LayerKey, String, usize, Option<String>)>,
    choices: Vec<(String, String)>,
    filter: String,
}

impl MapEditor {
    fn new(s: &Session) -> MapEditor {
        let t = &s.scene.tech;
        let rows = s
            .lib
            .layer_counts()
            .into_iter()
            .map(|(k, n)| {
                let name = s.names.iter().find(|e| e.key == k).map(|e| e.label()).unwrap_or_default();
                let id = t.lookup(k).map(|i| &t.layers[i]).filter(|l| l.kind != Kind::Marker).map(|l| l.id.clone());
                (k, name, n, id)
            })
            .collect();
        let mut choices: Vec<(String, String)> = t.layers.iter().filter(|l| l.kind != Kind::Marker && !l.kind.derived()).map(|l| (l.id.clone(), l.name.clone())).collect();
        let more = litho_core::Tech::generic(12, true, true);
        for l in more.layers.iter().filter(|l| !l.kind.derived()) {
            if !choices.iter().any(|c| c.0 == l.id) {
                choices.push((l.id.clone(), l.name.clone()));
            }
        }
        MapEditor { rows, choices, filter: String::new() }
    }
}

struct App {
    gpu: Gpu,
    p2: Pane,
    p3: Pane,
    doc: Option<Doc>,
    job: Option<Receiver<Done>>,
    status: String,
    error: Option<String>,
    layout: Layout,
    shot: Option<PathBuf>,
    frames: usize,
    start: Option<[f64; 4]>,
    /// First document opens in translucent mode.
    translucent: bool,
    cell_filter: String,
    play: Option<Play>,
    map: Option<MapEditor>,
    masks_open: bool,
    /// Read the open file again whenever it changes on disk.
    auto_reload: bool,
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

impl Doc {
    fn new(s: Session) -> Doc {
        let e = s.scene.extent();
        let y = e.center().1;
        let empty = Section {
            from: [0.0; 2],
            to: [0.0; 2],
            length: 0.0,
            slabs: vec![],
        };
        let cam = cpu3d::default_camera(&s.scene, s.scene.visible_mask(false), None, 30.0, 35.0, 1.0, 1.4);
        Doc {
            realistic: false,
            real: None,
            real_job: None,
            palette: "pdk",
            pdk_colors: s.scene.tech.layers.iter().map(|l| l.color.clone()).collect(),
            center: e.center(),
            scale: 1.0,
            cam,
            cut: [(e.x0, y), (e.x1, y)],
            grab: None,
            mini_grab: None,
            cut3d: false,
            substrate: true,
            show_unmapped: false,
            window: (0.0, e.w() * s.scene.dbu()),
            zmid: 0.5,
            section: empty.clone(),
            section_key: String::new(),
            section3: empty,
            section3_key: String::new(),
            picked: vec![],
            fitted: false,
            fitted3: false,
            flat: s.flat_polys(),
            held: None,
            plane: None,
            jumped: false,
            look: Look { fade: true, trench: true },
            trench: 0.35,
            mini: None,
            pane: (600.0, 400.0),
            watch: None,
            stale: false,
            s,
        }
    }
    fn length(&self) -> f64 {
        let [a, b] = self.cut;
        (b.0 - a.0).hypot(b.1 - a.1) * self.s.scene.dbu()
    }
    fn set_cut(&mut self, a: (f64, f64), b: (f64, f64)) {
        self.cut = [a, b];
        self.window = (0.0, self.length().max(1e-6));
    }
    fn reset_view(&mut self) {
        let z = self.cam.z_scale;
        let e = self.s.scene.extent();
        self.fitted = false;
        self.fitted3 = false;
        self.cam = cpu3d::default_camera(&self.s.scene, self.s.scene.visible_mask(false), None, 30.0, 35.0, z, 1.4);
        let y = e.center().1;
        self.set_cut((e.x0, y), (e.x1, y));
    }
    /// Area shown in the top view, limited to the layout.
    fn reach(&self) -> Rect {
        let (hw, hh) = (360.0 / self.scale, 240.0 / self.scale);
        let (x, y) = self.center;
        Rect::new(x - hw, y - hh, x + hw, y + hh).intersect(&self.s.scene.extent())
    }
    /// Centres the top view and the 3D view on a point (dbu).
    fn go_to(&mut self, x: f64, y: f64) {
        (self.plane, self.jumped) = (None, true);
        self.center = (x, y);
        let k = self.s.scene.dbu();
        (self.cam.target.x, self.cam.target.y) = (x * k, y * k);
    }
    /// Everything that changes a section apart from its position.
    fn style_key(&self) -> String {
        let sc = &self.s.scene;
        let z: f64 = sc.solids.iter().enumerate().map(|(i, s)| (s.z1 * 1.7 + s.z0) * (i + 1) as f64).sum();
        format!("{} {:x} {z}", sc.top, sc.visible_mask(false))
    }
}

impl App {
    /// Opens one of the built-in [`EXAMPLES`].
    fn load_example(&mut self, i: usize, ctx: &egui::Context) {
        let (title, _, _, name, data) = EXAMPLES[i];
        self.status = format!("Opening the example {title} ...");
        self.run(ctx, move || Done::Opened(Box::new(litho_core::gds::Library::parse(data).and_then(|lib| Session::from_library(name.into(), lib, &OpenOpts::default()))), None));
    }
    fn load(&mut self, path: PathBuf, o: OpenOpts, ctx: &egui::Context) {
        self.status = format!("Opening {} ...", path.display());
        self.run(ctx, move || {
            // Taken first: a change during the read is then noticed and read again.
            let seen = stamp(&path);
            Done::Opened(Box::new(Session::open(path, &o)), Some(seen))
        });
    }
    /// Reads the open file again, keeping the view, the process stack and its settings.
    fn reload(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.doc else { return };
        if d.watch.is_none() || self.job.is_some() {
            return;
        }
        d.stale = false;
        self.status = format!("Reloading {} ...", file_name(&d.s.path));
        let r = d.s.reloader();
        self.run(ctx, move || Done::Reloaded(Box::new(r.run())));
    }
    /// Runs slow work in the background and wakes the interface when it finishes.
    fn run(&mut self, ctx: &egui::Context, f: impl FnOnce() -> Done + Send + 'static) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let r = f();
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        self.job = Some(rx);
    }
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.job else { return };
        let done = match rx.try_recv() {
            Ok(d) => d,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => Done::Message(Err(anyhow::anyhow!("the background task stopped unexpectedly"))),
        };
        self.job = None;
        match done {
            Done::Opened(r, seen) => match *r {
                Ok(s) => {
                    self.status = s.notes.join("; ");
                    self.gpu.reset(&s.scene);
                    self.p2.invalidate();
                    self.p3.invalidate();
                    let mut d = Doc::new(s);
                    d.s.scene.tech.translucent |= std::mem::take(&mut self.translucent);
                    if let Some(r) = self.start.take() {
                        let k = d.s.scene.dbu();
                        let q = Rect::new(r[0], r[1], r[2], r[3]).scale(1.0 / k);
                        let y = q.center().1;
                        d.center = q.center();
                        d.scale = 420.0 / q.w().max(q.h());
                        d.fitted = true;
                        d.fitted3 = true;
                        d.set_cut((q.x0, y), (q.x1, y));
                        d.cut3d = true;
                        d.cam = Camera::fit(&q.scale(k), (-0.5, 3.0), 20.0, 30.0, 1.0, 1.4);
                    }
                    // Without a matching process, the first step is to say what the layers are.
                    self.map = (d.s.recognised < 0.3).then(|| MapEditor::new(&d.s));
                    d.watch = seen.map(|seen| Watch::new(d.s.path.clone(), seen, ctx.clone()));
                    self.doc = Some(d);
                }
                Err(e) => self.error = Some(format!("{e:#}")),
            },
            Done::Reloaded(r) => match (*r, &mut self.doc) {
                (Ok(s), Some(d)) => {
                    // Only a different cell moves the view; edits to the same one keep it.
                    let moved = s.lib.cells[s.top].name != d.s.lib.cells[d.s.top].name;
                    let mut msg = vec![format!("Reloaded {}", file_name(&s.path))];
                    msg.extend(s.notes.iter().cloned());
                    self.status = msg.join("; ");
                    d.s = s;
                    d.flat = d.s.flat_polys();
                    d.picked.clear();
                    (d.real, d.real_job) = (None, None);
                    if moved {
                        d.reset_view();
                    }
                    self.refresh();
                }
                // The old version stays; the next save is read again.
                (Err(e), Some(_)) => self.status = format!("Could not reload, showing the previous version: {e:#}"),
                _ => {}
            },
            Done::Message(Ok(m)) => self.status = m,
            Done::Message(Err(e)) => self.error = Some(format!("{e:#}")),
        }
    }

    fn export(&mut self, ext: &'static str, ctx: &egui::Context) {
        let Some(d) = &self.doc else { return };
        let sc = &d.s.scene;
        let name = format!("{}.{ext}", sc.lib.cells[sc.top].name);
        let Some(path) = rfd::FileDialog::new().set_file_name(name).add_filter(ext, &[ext]).save_file() else {
            return;
        };
        // The scene shares the parsed file, so this copy is cheap compared with the export.
        let (sc, cam, substrate) = (sc.clone(), d.cam, d.substrate);
        self.status = format!("Writing {} ...", path.display());
        self.run(ctx, move || {
            let go = || -> anyhow::Result<String> {
                let mask = sc.visible_mask(false);
                match ext {
                    "html" => {
                        let b = html::build(&sc, &sc.lib.cells[sc.top].name, cam.z_scale)?;
                        std::fs::write(&path, b)?;
                    }
                    _ => {
                        let o = ModelOpts {
                            mask,
                            region: None,
                            z_scale: cam.z_scale,
                            substrate,
                            instancing: Instancing::Auto,
                            max_triangles: 20_000_000,
                        };
                        let i = write_model(&sc, &path, &o)?;
                        return Ok(format!("Wrote {} ({} objects, {} triangles)", path.display(), i.objects, i.triangles));
                    }
                }
                Ok(format!("Wrote {}", path.display()))
            };
            Done::Message(go())
        });
    }

    /// Realistic die shot as a PNG (in the pose shown, if the 3D pane is in that mode), a
    /// turning GIF or an interactive page.
    fn export_shot(&mut self, ext: &'static str, ctx: &egui::Context) {
        use litho_core::shot::{gif, html, render_rot, Lut, Shot, ShotOpts};
        let Some(d) = &self.doc else { return };
        let sc = &d.s.scene;
        let name = format!("{}_die.{ext}", sc.lib.cells[sc.top].name);
        let Some(path) = rfd::FileDialog::new().set_file_name(name).add_filter(ext, &[ext]).save_file() else {
            return;
        };
        let sc = sc.clone();
        let pose = d.real.as_ref().map(|r| (r.shot.clone(), r.lut.clone(), r.rot(), r.zoom, r.vivid));
        self.status = format!("Writing {} ...", path.display());
        self.run(ctx, move || {
            let go = || -> anyhow::Result<String> {
                let (shot, lut) = match &pose {
                    Some((s, l, ..)) => (s.clone(), l.clone()),
                    None => {
                        let s = Shot::build(&sc, 2048);
                        let l = Lut::new(&s);
                        (s.into(), l.into())
                    }
                };
                let mut o = ShotOpts { aa: 3, ..Default::default() };
                if let Some((.., zoom, vivid)) = pose {
                    (o.zoom, o.vivid) = (zoom, vivid);
                }
                let bytes = match ext {
                    "png" => {
                        o.width = 2400;
                        o.height = 1800;
                        let rot = pose.as_ref().map_or_else(|| litho_core::shot::rotation(&o), |p| p.2);
                        render_rot(&shot, &lut, &o, rot).png()?
                    }
                    "gif" => {
                        (o.width, o.height, o.aa, o.spin, o.tilt) = (560, 560, 2, 0.0, -12.0);
                        gif(&shot, &o, 48, 4.0)?
                    }
                    _ => html(&shot, &sc, &o)?.into_bytes(),
                };
                std::fs::write(&path, bytes)?;
                Ok(format!("Wrote {}", path.display()))
            };
            Done::Message(go())
        });
    }

    fn export_image(&mut self, what: Layout, ctx: &egui::Context) {
        let Some(d) = &self.doc else { return };
        let name = match what {
            Layout::Top => "top.png",
            Layout::Cut => "section.png",
            _ => "view3d.png",
        };
        let mut dlg = rfd::FileDialog::new().set_file_name(name).add_filter("PNG image", &["png"]);
        if what == Layout::Cut {
            dlg = dlg.add_filter("SVG drawing", &["svg"]);
        }
        let Some(path) = dlg.save_file() else { return };
        let sc = d.s.scene.clone();
        let (cam, cut, window, substrate, cut3d, center, scale) = (d.cam, d.cut, d.window, d.substrate, d.cut3d, d.center, d.scale);
        self.status = format!("Writing {} ...", path.display());
        self.run(ctx, move || {
            let go = || -> anyhow::Result<String> {
                let (w, h) = (2400usize, 1600usize);
                match what {
                    Layout::Top => {
                        // Same window as on screen, at print resolution.
                        let (hw, hh) = (360.0 / scale, 240.0 / scale);
                        let region = Rect::new(center.0 - hw, center.1 - hh, center.0 + hw, center.1 + hh);
                        let o = Opts2d {
                            width: w,
                            height: h,
                            region: Some(region),
                            background: BG,
                            mask: sc.visible_mask(true),
                            min_px: 2.0,
                            decorations: true,
                        };
                        std::fs::write(&path, cpu2d::render(&sc, &o).png()?)?;
                    }
                    Layout::Cut => {
                        let mask = sc.visible_mask(false);
                        let (a, b) = sub_line(cut, window, sc.dbu());
                        let s = section::cut(&sc, a, b, mask, None);
                        let o = SectionOpts {
                            width: 1800,
                            height: 800,
                            background: [250, 250, 248],
                            z_scale: None,
                            decorations: true,
                            z: sc.z_range(mask),
                        };
                        if path.extension().is_some_and(|e| e == "svg") {
                            std::fs::write(&path, section::render_svg(&sc, &s, &o))?;
                        } else {
                            std::fs::write(&path, section::render(&sc, &s, &o).png()?)?;
                        }
                    }
                    _ => {
                        let o = Opts3d {
                            width: w,
                            height: h,
                            camera: cam,
                            background: BG,
                            mask: sc.visible_mask(false),
                            min_px: 2.0,
                            aa: 2,
                            translucent: sc.tech.translucent,
                            substrate,
                            region: None,
                            cut: cut3d.then_some(cut),
                        };
                        std::fs::write(&path, cpu3d::render(&sc, &o).png()?)?;
                    }
                }
                Ok(format!("Wrote {}", path.display()))
            };
            Done::Message(go())
        });
    }

    fn menu(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let has = self.doc.is_some();
        ui.horizontal_wrapped(|ui| {
            if ui.button("Open…").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("GDSII layout", &["gds", "gds2", "gdsii", "gz"]).pick_file() {
                    self.load(p, OpenOpts::default(), &ctx);
                }
            }
            ui.menu_button("Examples", |ui| {
                for (i, (title, what, ..)) in EXAMPLES.iter().enumerate() {
                    if ui.button(*title).on_hover_text(*what).clicked() {
                        ui.close();
                        self.load_example(i, &ctx);
                    }
                }
            });
            let watched = self.doc.as_ref().is_some_and(|d| d.watch.is_some());
            ui.add_enabled_ui(watched, |ui| {
                if ui.button("Reload").on_hover_text("Read the file again, keeping the view and the layer settings (F5)").clicked() {
                    self.reload(&ctx);
                }
                ui.checkbox(&mut self.auto_reload, "Auto").on_hover_text("Reload whenever the file is saved, for example from KLayout or a place-and-route flow");
            });
            ui.add_enabled_ui(has, |ui| {
                ui.menu_button("Export", |ui| {
                    for (t, e) in [("Interactive HTML…", "html"), ("GLB model (Blender)…", "glb"), ("OBJ model…", "obj"), ("STL model…", "stl")] {
                        if ui.button(t).clicked() {
                            ui.close();
                            self.export(e, &ctx);
                        }
                    }
                    ui.separator();
                    for (t, e) in [("Die shot image…", "png"), ("Die shot turning GIF…", "gif"), ("Die shot interactive HTML…", "html")] {
                        if ui.button(t).clicked() {
                            ui.close();
                            self.export_shot(e, &ctx);
                        }
                    }
                    ui.separator();
                    for (t, w) in [("Top view image…", Layout::Top), ("Section image…", Layout::Cut), ("3D image…", Layout::Three)] {
                        if ui.button(t).clicked() {
                            ui.close();
                            self.export_image(w, &ctx);
                        }
                    }
                });
                ui.menu_button("Process", |ui| self.process_menu(ui, &ctx));
                ui.menu_button("Colours", |ui| self.palette_menu(ui));
                self.cell_menu(ui);
            });
            ui.separator();
            for (l, t) in [(Layout::All, "All views"), (Layout::Top, "Top"), (Layout::Cut, "Section"), (Layout::Three, "3D")] {
                ui.selectable_value(&mut self.layout, l, t);
            }
            if let Some(d) = &mut self.doc {
                ui.separator();
                if ui.button("Fit").on_hover_text("Show the whole cell (F)").clicked() {
                    d.reset_view();
                }
                let (c, r) = (d.center, d.reach());
                if ui.button("Cut X").on_hover_text("Cut horizontally through the centre of the top view").clicked() {
                    d.set_cut((r.x0, c.1), (r.x1, c.1));
                }
                if ui.button("Cut Y").on_hover_text("Cut vertically through the centre of the top view").clicked() {
                    d.set_cut((c.0, r.y0), (c.0, r.y1));
                }
                ui.checkbox(&mut d.cut3d, "Cut 3D").on_hover_text("Open the 3D view along the section line (X)");
                ui.checkbox(&mut d.s.scene.tech.translucent, "Translucent")
                    .on_hover_text("See through the layers (T). Set the opacity of each one in the layer panel.");
                ui.menu_button("3D options", |ui| {
                    ui.checkbox(&mut d.look.fade, "Fade layers near the camera").on_hover_text("They become translucent, so that you can zoom in past them");
                    ui.checkbox(&mut d.substrate, "Silicon substrate");
                    ui.add_enabled_ui(d.substrate, |ui| {
                        ui.checkbox(&mut d.s.scene.tech.die_to_scale, "Die to scale")
                            .on_hover_text("Draw the silicon as thick as the die. Off, it is a thin slab under the wells.");
                        ui.add_enabled_ui(d.s.scene.tech.die_to_scale, |ui| {
                            ui.horizontal(|ui| {
                                let dv = egui::DragValue::new(&mut d.s.scene.tech.die_thickness).range(0.1..=2000.0).speed(1.0).max_decimals(1).suffix(" µm");
                                ui.add(dv).on_hover_text("Silicon from the surface to the back of the die. Below the wells it is drawn true to size, whatever the Z exaggeration.");
                                ui.label("Die thickness");
                            });
                        });
                    });
                });
                ui.add(egui::Slider::new(&mut d.cam.z_scale, 1.0..=50.0).logarithmic(true).text("Z").custom_formatter(|v, _| format!("×{v:.1}")));
            }
        });
    }

    /// Colour palettes for the main layers. "PDK default" restores the stack's own colours.
    fn palette_menu(&mut self, ui: &mut egui::Ui) {
        let Some(d) = &mut self.doc else { return };
        for (slug, title) in litho_core::palette::PALETTES {
            if ui.selectable_label(d.palette == slug, title).clicked() {
                let t = &mut d.s.scene.tech;
                // After a layer map or another stack, the layers are different ones.
                if d.pdk_colors.len() != t.layers.len() {
                    d.pdk_colors = t.layers.iter().map(|l| l.color.clone()).collect();
                }
                for (l, c) in t.layers.iter_mut().zip(&d.pdk_colors) {
                    l.color = c.clone();
                }
                if let Err(e) = litho_core::palette::apply(t, slug) {
                    self.error = Some(format!("{e:#}"));
                }
                d.palette = slug;
                ui.close();
            }
        }
        ui.separator();
        ui.label(egui::RichText::new("Okabe-Ito and Tol muted stay distinct for\ncolour-blind readers. Colours set in the\nlayer panel are replaced.").small().weak());
    }

    fn process_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(d) = &self.doc else { return };
        let path = d.s.path.clone();
        let mut load = None;
        for n in ["sky130", "gf180mcu", "ihp-sg13g2"] {
            if ui.selectable_label(d.s.scene.tech.name == n, n).clicked() {
                load = Some(OpenOpts { tech: Some(n.into()), ..Default::default() });
            }
        }
        ui.separator();
        if ui.button("Load stack…").clicked() {
            if let Some(p) = rfd::FileDialog::new().add_filter("Process stack", &["json"]).pick_file() {
                load = Some(OpenOpts {
                    tech: Some(p.display().to_string()),
                    ..Default::default()
                });
            }
        }
        if ui.button("Load layer map (Virtuoso, .lyp)…").on_hover_text("Rows of: layer name, purpose, stream number, datatype").clicked() {
            let dlg = rfd::FileDialog::new().add_filter("All files", &["*"]).add_filter("Layer map", &["layermap", "map", "tf", "lyp", "txt"]);
            if let Some(p) = dlg.pick_file() {
                load = Some(OpenOpts { layermap: Some(p), ..Default::default() });
            }
        }
        if ui.button("Edit layer assignment…").clicked() {
            ui.close();
            self.map = Some(MapEditor::new(&d.s));
        }
        if ui.button("Save stack…").clicked() {
            ui.close();
            if let Some(p) = rfd::FileDialog::new().set_file_name("stack.json").add_filter("Process stack", &["json"]).save_file() {
                let t = d.s.scene.tech.portable();
                match serde_json::to_string_pretty(&t).map_err(anyhow::Error::from).and_then(|s| Ok(std::fs::write(&p, s)?)) {
                    Ok(()) => self.status = format!("Wrote {}", p.display()),
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
        }
        if let Some(o) = load {
            ui.close();
            self.load(path, o, ctx);
        }
    }

    fn cell_menu(&mut self, ui: &mut egui::Ui) {
        let Some(d) = &mut self.doc else { return };
        let name = d.s.lib.cells[d.s.top].name.clone();
        let mut pick = None;
        let filter = &mut self.cell_filter;
        egui::ComboBox::from_id_salt("cell")
            .selected_text(name)
            .width(240.0)
            .height(420.0)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show_ui(ui, |ui| {
                ui.add(egui::TextEdit::singleline(filter).hint_text("Filter cells"));
                let c = d.s.cells(filter, 200);
                for x in c["cells"].as_array().into_iter().flatten() {
                    let n = x["name"].as_str().unwrap_or("");
                    if ui.selectable_label(false, n).clicked() {
                        pick = Some(n.to_string());
                    }
                }
                if c["total"].as_u64() > Some(200) {
                    ui.weak("Type to narrow the list");
                }
            });
        if let Some(n) = pick {
            egui::Popup::close_all(ui.ctx());
            if d.s.set_cell(&n).is_ok() {
                d.flat = d.s.flat_polys();
                d.reset_view();
                self.refresh();
            }
        }
    }

    /// Drops everything that was computed from the previous scene.
    fn refresh(&mut self) {
        let Some(d) = &mut self.doc else { return };
        self.gpu.reset(&d.s.scene);
        self.p2.invalidate();
        self.p3.invalidate();
        d.section_key.clear();
        d.section3_key.clear();
        d.plane = None;
        d.mini = None;
    }

    /// Overview of the whole cell with the areas shown in the other views.
    fn minimap(&mut self, ui: &mut egui::Ui) {
        let Some(d) = &mut self.doc else { return };
        let e = d.s.scene.extent();
        let room = Vec2::new(ui.available_width(), 210.0);
        let k = (room.x as f64 / e.w().max(1.0)).min(room.y as f64 / e.h().max(1.0));
        let size = Vec2::new((e.w() * k) as f32, (e.h() * k) as f32).max(Vec2::splat(12.0));
        let (area, resp) = ui.allocate_exact_size(Vec2::new(room.x, size.y), Sense::click_and_drag());
        let rect = egui::Rect::from_center_size(area.center(), size);
        let ppp = ui.ctx().pixels_per_point();
        let (w, h) = (((size.x * ppp) as usize).max(16), ((size.y * ppp) as usize).max(16));
        let mask = d.s.scene.visible_mask(true);
        let colors: Vec<&str> = d.s.scene.tech.layers.iter().map(|l| l.color.as_str()).collect();
        let key = format!("{w} {h} {mask:x} {} {}", d.s.top, colors.concat());
        if d.mini.as_ref().is_none_or(|m| m.0 != key) {
            let o = Opts2d {
                width: w,
                height: h,
                region: Some(e),
                background: [12, 14, 18],
                mask,
                min_px: 2.0,
                decorations: false,
            };
            let img = cpu2d::render(&d.s.scene, &o);
            let img = egui::ColorImage::from_rgb([w, h], img.px.as_flattened());
            d.mini = Some((key, ui.ctx().load_texture("minimap", img, egui::TextureOptions::LINEAR)));
        }
        let paint = ui.painter_at(area);
        paint.image(d.mini.as_ref().unwrap().1.id(), rect, egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        let at = |x: f64, y: f64| Pos2::new(rect.left() + ((x - e.x0) * k) as f32, rect.bottom() - ((y - e.y0) * k) as f32);
        // The cut line can be moved here too: drag it or its ends, or Shift-drag a new one.
        // Anything else moves the views to the pointer.
        let world = |p: Pos2| (e.x0 + (p.x - rect.left()) as f64 / k, e.y0 + (rect.bottom() - p.y) as f64 / k);
        let shift = ui.input(|i| i.modifiers.shift);
        let (ca, cb) = (at(d.cut[0].0, d.cut[0].1), at(d.cut[1].0, d.cut[1].1));
        if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
                d.mini_grab = match grab_at(p, ca, cb) {
                    Grab::New if !shift => None,
                    Grab::New => {
                        let w = world(p);
                        d.set_cut(w, w);
                        Some(Grab::New)
                    }
                    g => Some(g),
                };
            }
        }
        match (d.mini_grab, resp.interact_pointer_pos()) {
            (Some(g), Some(p)) if resp.dragged() => {
                let v = resp.drag_delta();
                let snap = !ui.input(|i| i.modifiers.command);
                drag_cut(d, g, world(rect.clamp(p)), (v.x as f64 / k, -v.y as f64 / k), snap);
            }
            (None, Some(p)) if resp.clicked() || resp.dragged() => {
                let w = world(rect.clamp(p));
                d.go_to(w.0, w.1);
            }
            _ => {}
        }
        if resp.drag_stopped() {
            d.mini_grab = None;
        }
        if let (Some(p), None) = (resp.hover_pos(), d.mini_grab) {
            ui.ctx().set_cursor_icon(match grab_at(p, ca, cb) {
                Grab::Whole => egui::CursorIcon::Grab,
                Grab::Start | Grab::End => egui::CursorIcon::Move,
                Grab::New => egui::CursorIcon::Crosshair,
            });
        }
        let [a, b] = d.cut;
        paint.line_segment([at(a.0, a.1), at(b.0, b.1)], Stroke::new(1.0, CUT));
        // Area seen by the 3D camera on the silicon surface.
        let (r, u, f) = d.cam.basis();
        let (eye, t, dbu) = (d.cam.eye(), (d.cam.fov_y.to_radians() * 0.5).tan(), d.s.scene.dbu());
        let corner = |x: f64, y: f64| {
            let v = f + r * (x * t * 1.4) + u * (y * t);
            let far = d.cam.distance * 4.0;
            let s = if v.z < -1e-6 { (-eye.z / v.z).min(far) } else { far };
            let p = eye + v * s;
            at(p.x / dbu, p.y / dbu)
        };
        if self.layout != Layout::Top {
            let mut q: Vec<Pos2> = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)].map(|(x, y)| corner(x, y)).to_vec();
            q.push(q[0]);
            paint.add(egui::Shape::line(q, Stroke::new(1.5, VIEW3)));
            paint.circle_filled(at(d.cam.target.x / dbu, d.cam.target.y / dbu), 3.0, VIEW3);
        }
        if self.layout != Layout::Three {
            let (hw, hh) = (d.pane.0 / d.scale / 2.0, d.pane.1 / d.scale / 2.0);
            let (x, y) = d.center;
            let r = egui::Rect::from_two_pos(at(x - hw, y - hh), at(x + hw, y + hh));
            // Keep the marker visible when the view covers less than a few pixels.
            let r = egui::Rect::from_center_size(r.center(), r.size().max(Vec2::splat(6.0)));
            paint.rect_stroke(r, 0.0, Stroke::new(1.5, Color32::WHITE), egui::StrokeKind::Outside);
        }
        ui.horizontal(|ui| {
            for (c, t) in [(Color32::WHITE, "Top view"), (VIEW3, "3D view"), (CUT, "Section")] {
                let (r, _) = ui.allocate_exact_size(Vec2::new(10.0, 10.0), Sense::hover());
                ui.painter().rect_filled(r.shrink2(Vec2::new(0.0, 3.5)), 0.0, c);
                ui.label(egui::RichText::new(t).small());
            }
        });
    }

    /// Table of all GDS layers in the file and the generic layers they stand for.
    fn map_window(&mut self, ctx: &egui::Context) {
        let (Some(m), Some(d)) = (&mut self.map, &mut self.doc) else {
            return;
        };
        let (mut open, mut apply, mut load) = (true, false, false);
        egui::Window::new("Layer assignment").open(&mut open).default_size([560.0, 520.0]).show(ctx, |ui| {
            ui.label("Tell LithoView which mask each GDS layer is. Device regions, the p-well and all heights follow from that.");
            ui.horizontal(|ui| {
                if ui.button("Load layer map…").on_hover_text("Cadence Virtuoso stream map or technology file, Innovus map, or KLayout .lyp").clicked() {
                    load = true;
                }
                ui.add(egui::TextEdit::singleline(&mut m.filter).hint_text("Filter").desired_width(140.0));
                ui.weak(format!("{} of {} layers assigned", m.rows.iter().filter(|r| r.3.is_some()).count(), m.rows.len()));
            });
            ui.separator();
            let h = (ui.available_height() - 40.0).max(120.0);
            egui::ScrollArea::vertical().max_height(h).auto_shrink([false, false]).show(ui, |ui| {
                egui::Grid::new("map").num_columns(4).striped(true).spacing([18.0, 4.0]).show(ui, |ui| {
                    for t in ["GDS", "Name", "Shapes", "Generic layer"] {
                        ui.strong(t);
                    }
                    ui.end_row();
                    let f = m.filter.to_lowercase();
                    for (k, name, n, id) in &mut m.rows {
                        if !format!("{}/{} {name} {}", k.0, k.1, id.as_deref().unwrap_or("")).to_lowercase().contains(&f) {
                            continue;
                        }
                        ui.monospace(format!("{}/{}", k.0, k.1));
                        ui.label(name.as_str());
                        ui.label(count(*n as f64));
                        let now = id.as_ref().and_then(|i| m.choices.iter().find(|c| c.0 == *i)).map_or("Not in the stack", |c| &c.1);
                        egui::ComboBox::from_id_salt(*k).width(210.0).height(360.0).selected_text(now).show_ui(ui, |ui| {
                            ui.selectable_value(id, None, "Not in the stack");
                            for (i, n) in &m.choices {
                                ui.selectable_value(id, Some(i.clone()), n);
                            }
                        });
                        ui.end_row();
                    }
                });
            });
            ui.separator();
            if ui.button("Apply").clicked() {
                apply = true;
            }
        });
        if load {
            self.ask_map(ctx);
        } else if apply {
            let rows: Vec<_> = m.rows.iter().map(|r| (r.0, r.3.clone())).collect();
            match d.s.remap(&rows) {
                Ok(()) => {
                    self.map = None;
                    self.status = format!("{:.0}% of the shapes are in the stack", d.s.recognised * 100.0);
                    self.refresh();
                }
                Err(e) => self.error = Some(format!("{e:#}")),
            }
        } else if !open {
            self.map = None;
        }
    }
    fn ask_map(&mut self, ctx: &egui::Context) {
        let dlg = rfd::FileDialog::new().add_filter("All files", &["*"]).add_filter("Layer map", &["layermap", "map", "tf", "lyp", "txt"]);
        if let (Some(p), Some(d)) = (dlg.pick_file(), &self.doc) {
            let gds = d.s.path.clone();
            self.load(gds, OpenOpts { layermap: Some(p), ..Default::default() }, ctx);
        }
    }

    fn layers(&mut self, ui: &mut egui::Ui) {
        let Some(d) = &mut self.doc else { return };
        ui.horizontal(|ui| {
            ui.strong(format!("Layers ({})", d.s.scene.tech.name));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("None").clicked() {
                    d.s.scene.tech.layers.iter_mut().for_each(|l| l.visible = false);
                }
                if ui.small_button("All").clicked() {
                    d.s.scene.tech.layers.iter_mut().filter(|l| !l.kind.flat()).for_each(|l| l.visible = true);
                }
                ui.menu_button("Walls", |ui| {
                    if ui
                        .button("Typical angles")
                        .on_hover_text("Metals 5°, poly 2°, MiM 3° narrower at the top; contacts and vias 3° wider at the top. Silicon stays vertical.")
                        .clicked()
                    {
                        d.s.scene.tech.typical_sidewalls();
                        d.s.scene.restack();
                        ui.close();
                    }
                    if ui.button("All vertical").clicked() {
                        d.s.scene.tech.vertical_sidewalls();
                        d.s.scene.restack();
                        ui.close();
                    }
                    ui.label(egui::RichText::new("Set single layers with the … button\nat the end of their row.").small().weak());
                })
                .response
                .on_hover_text("Sidewall angles of all layers");
            });
        });
        ui.separator();
        let used = d.s.scene.top_cell().mask;
        let mut present = vec![false; d.s.scene.tech.layers.len()];
        for (i, s) in d.s.scene.solids.iter().enumerate() {
            present[s.layer] |= used >> i & 1 == 1;
        }
        let ids: Vec<(String, String)> = d.s.scene.tech.layers.iter().filter(|l| l.kind != Kind::Marker && !l.kind.derived()).map(|l| (l.id.clone(), l.name.clone())).collect();
        let mut assign: Option<(String, String)> = None;
        let mut restack = None;
        let mut solo = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let n = d.s.scene.tech.layers.len();
            let show = d.show_unmapped;
            // Bodies from top to bottom, then the masks they were computed from.
            let order: Vec<usize> = (0..n)
                .rev()
                .filter(|&i| !d.s.scene.tech.layers[i].kind.flat())
                .chain((0..n).rev().filter(|&i| matches!(d.s.scene.tech.layers[i].kind, Kind::Active | Kind::Implant)))
                .collect();
            let mut section = "";
            let glass = d.s.scene.tech.translucent;
            if glass {
                ui.weak("Opacity in the 3D view");
            }
            for i in order {
                let l = &mut d.s.scene.tech.layers[i];
                if !present[i] {
                    continue;
                }
                let s = match l.kind {
                    Kind::Poly | Kind::GateOxide => "Gates",
                    Kind::Diffusion | Kind::Channel => "Device regions",
                    Kind::Well | Kind::DeepWell => "Wells",
                    Kind::Active | Kind::Implant => "Masks (top view only)",
                    _ => "Interconnect",
                };
                if s != section {
                    section = s;
                    ui.add_space(4.0);
                    if l.kind.flat() {
                        let t = if self.masks_open { "–" } else { "+" };
                        if ui.selectable_label(false, egui::RichText::new(format!("{t} {s}")).weak()).clicked() {
                            self.masks_open = !self.masks_open;
                        }
                    } else {
                        ui.weak(s);
                    }
                    if s == "Wells" {
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut d.look.trench, "");
                            let (r, _) = ui.allocate_exact_size(Vec2::new(22.0, 18.0), Sense::hover());
                            ui.painter().rect_filled(r, 4.0, rgb(STI));
                            ui.label("Trench isolation").on_hover_text("Oxide that fills the trenches around active silicon");
                            if glass {
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| percent(ui, &mut d.trench));
                            }
                        });
                    }
                }
                if l.kind.flat() && !self.masks_open {
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.checkbox(&mut l.visible, "");
                    let mut c = litho_core::tech::parse_color(&l.color).unwrap_or([128; 3]);
                    ui.spacing_mut().interact_size.x = 22.0;
                    if ui.color_edit_button_srgb(&mut c).changed() {
                        l.color = format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !l.kind.flat() && sidewall_menu(ui, l) {
                            restack = Some(i);
                        }
                        if glass && !l.kind.flat() {
                            percent(ui, l.glass.get_or_insert(l.kind.glass()));
                        } else if l.kind != Kind::Implant {
                            let dv = egui::DragValue::new(&mut l.thickness).range(0.001..=100.0).speed(0.005).max_decimals(4).suffix(" µm");
                            let tip = match l.kind {
                                Kind::Active => "Depth of the trench isolation around active silicon",
                                Kind::Diffusion => "Junction depth, shared by all doped regions",
                                Kind::Channel => "Depth of the inversion layer, shared by all channels",
                                Kind::Well | Kind::DeepWell => "Depth below the silicon surface",
                                _ => "Thickness. Heights of all layers above follow automatically.",
                            };
                            if ui.add_sized([74.0, 18.0], dv).on_hover_text(tip).changed() {
                                restack = Some(i);
                            }
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let t = egui::Label::new(&l.name).truncate().sense(Sense::click());
                            let from = if l.kind.derived() || l.gds.is_empty() {
                                "computed from the masks".into()
                            } else {
                                format!("GDS {}", l.gds.join(", "))
                            };
                            let tip = format!("{} ({from}). Double-click to show only this layer.", l.id);
                            if ui.add(t).on_hover_text(tip).double_clicked() {
                                solo = Some(i);
                            }
                        });
                    });
                });
            }
            let k = d.s.scene.tech.layers.iter().enumerate().filter(|(i, l)| present[*i] && l.kind == Kind::Marker).count();
            if k > 0 {
                ui.separator();
                ui.checkbox(&mut d.show_unmapped, format!("{k} layers outside the stack"))
                    .on_hover_text("Drawn in the top view only. Assign one to a generic layer to place it in the stack.");
                for i in (0..n).filter(|_| show) {
                    let l = &mut d.s.scene.tech.layers[i];
                    if !present[i] || l.kind != Kind::Marker {
                        continue;
                    }
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut l.visible, &l.name);
                        ui.menu_button("Assign", |ui| {
                            egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                                for (id, name) in &ids {
                                    if ui.button(name).clicked() {
                                        assign = Some((l.gds[0].clone(), id.clone()));
                                        ui.close();
                                    }
                                }
                            });
                        });
                    });
                }
            }
        });
        if let Some(i) = solo {
            for (j, l) in d.s.scene.tech.layers.iter_mut().enumerate() {
                l.visible = i == j;
            }
        }
        if let Some(i) = restack {
            d.s.scene.tech.share_depth(i);
            d.s.scene.restack();
        }
        if let Some((gds, id)) = assign {
            let mut t = d.s.scene.tech.clone();
            match t.add_mapping(&id, &gds).and_then(|_| d.s.set_tech(t)) {
                Ok(()) => self.refresh(),
                Err(e) => self.error = Some(format!("{e:#}")),
            }
        }
    }

    fn top_view(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let (Some(d), Some(rs)) = (&mut self.doc, frame.wgpu_render_state()) else {
            return;
        };
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        if rect.width() < 8.0 || rect.height() < 8.0 {
            return;
        }
        let ppp = ui.ctx().pixels_per_point() as f64;
        let dbu = d.s.scene.dbu();
        d.pane = (rect.width() as f64, rect.height() as f64);
        if !d.fitted {
            let e = d.s.scene.extent();
            d.center = e.center();
            d.scale = (rect.width() as f64 / e.w().max(1.0)).min(rect.height() as f64 / e.h().max(1.0)) * 0.92;
            d.fitted = true;
        }
        let mid = rect.center();
        let to_world = |p: Pos2, c: (f64, f64), s: f64| (c.0 + (p.x - mid.x) as f64 / s, c.1 - (p.y - mid.y) as f64 / s);
        // Zoom keeps the point under the cursor fixed.
        if let Some(p) = resp.hover_pos() {
            let z = ui.input(|i| i.smooth_scroll_delta().y as f64 * 0.004 + (i.zoom_delta() as f64).ln());
            if z != 0.0 {
                let w = to_world(p, d.center, d.scale);
                let e = d.s.scene.extent();
                let least = (rect.width() as f64 / e.w().max(1.0)).min(rect.height() as f64 / e.h().max(1.0)) * 0.2;
                d.scale = (d.scale * z.exp()).min(100.0).max(least.min(d.scale));
                let v = to_world(p, d.center, d.scale);
                d.center = (d.center.0 + w.0 - v.0, d.center.1 + w.1 - v.1);
            }
        }
        let e = d.s.scene.extent();
        d.center = (d.center.0.clamp(e.x0, e.x1), d.center.1.clamp(e.y0, e.y1));
        let (center, scale) = (d.center, d.scale);
        let to_screen = |w: (f64, f64)| mid + Vec2::new(((w.0 - center.0) * scale) as f32, (-(w.1 - center.1) * scale) as f32);

        // One mode: the cut line and its ends can always be dragged, Shift-drag draws a new
        // line, any other drag pans and a click lists the shapes under the pointer.
        let shift = ui.input(|i| i.modifiers.shift);
        let (ca, cb) = (to_screen(d.cut[0]), to_screen(d.cut[1]));
        if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
                d.grab = match grab_at(p, ca, cb) {
                    Grab::New if !shift => None,
                    Grab::New => {
                        let w = to_world(p, center, scale);
                        d.set_cut(w, w);
                        Some(Grab::New)
                    }
                    g => Some(g),
                };
            }
        }
        if resp.dragged() {
            let delta = resp.drag_delta();
            let snap = !ui.input(|i| i.modifiers.command);
            match (d.grab, resp.interact_pointer_pos()) {
                (Some(g), Some(p)) => drag_cut(d, g, to_world(p, center, scale), (delta.x as f64 / scale, -delta.y as f64 / scale), snap),
                _ => {
                    let c = (center.0 - delta.x as f64 / scale, center.1 + delta.y as f64 / scale);
                    d.center = (c.0.clamp(e.x0, e.x1), c.1.clamp(e.y0, e.y1));
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                }
            }
        }
        if let (Some(p), None) = (resp.hover_pos(), d.grab) {
            ui.ctx().set_cursor_icon(match grab_at(p, ca, cb) {
                Grab::Whole => egui::CursorIcon::Grab,
                Grab::Start | Grab::End => egui::CursorIcon::Move,
                Grab::New if shift => egui::CursorIcon::Crosshair,
                Grab::New => egui::CursorIcon::Default,
            });
        }
        if resp.drag_stopped() {
            d.grab = None;
        }
        if resp.clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let w = to_world(p, center, scale);
                let q = d.s.query(Rect::new(w.0, w.1, w.0, w.1), d.s.scene.visible_mask(true), 100);
                d.picked = q["polygons"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|p| format!("{} in {}", p["layer"].as_str().unwrap_or(""), p["cell"].as_str().unwrap_or("")))
                    .collect();
                d.picked.dedup();
                d.picked.insert(0, format!("At {:.3}, {:.3} µm", w.0 * dbu, w.1 * dbu));
            }
        }

        let size = ((rect.width() as f64 * ppp) as u32, (rect.height() as f64 * ppp) as u32);
        let (hw, hh) = (rect.width() as f64 / d.scale / 2.0, rect.height() as f64 / d.scale / 2.0);
        let view = View2 {
            rect: Rect::new(d.center.0 - hw, d.center.1 - hh, d.center.0 + hw, d.center.1 + hh),
            px_per_dbu: d.scale * ppp,
        };
        let sc = &d.s.scene;
        let id = self.gpu.draw2(rs, &mut self.p2, sc, &view, sc.visible_mask(true), size, BG);
        let paint = ui.painter_at(rect);
        paint.image(id, rect, egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);

        let (center, scale) = (d.center, d.scale);
        let to_screen = |w: (f64, f64)| mid + Vec2::new(((w.0 - center.0) * scale) as f32, (-(w.1 - center.1) * scale) as f32);
        let (a, b) = (to_screen(d.cut[0]), to_screen(d.cut[1]));
        paint.line_segment([a, b], Stroke::new(3.5, Color32::from_black_alpha(160)));
        paint.line_segment([a, b], Stroke::new(1.5, CUT));
        for (p, t) in [(a, "A"), (b, "B")] {
            paint.circle(p, 5.0, Color32::from_rgb(30, 34, 41), Stroke::new(1.5, Color32::WHITE));
            paint.text(p + Vec2::new(0.0, -8.0), Align2::CENTER_BOTTOM, t, FontId::proportional(13.0), Color32::WHITE);
        }
        scale_bar(&paint, rect, 14.0, scale / dbu);
        if let Some(p) = resp.hover_pos() {
            let w = to_world(p, center, scale);
            tag(&paint, rect.right_bottom() - Vec2::new(8.0, 8.0), Align2::RIGHT_BOTTOM, &format!("{:.3}, {:.3} µm", w.0 * dbu, w.1 * dbu));
        }
        if !d.picked.is_empty() {
            tag(&paint, rect.left_top() + Vec2::new(8.0, 28.0), Align2::LEFT_TOP, &format!("{}\nEsc to close", d.picked.join("\n")));
        } else if resp.hovered() && d.grab.is_none() {
            tag(
                &paint,
                rect.left_bottom() + Vec2::new(8.0, -8.0),
                Align2::LEFT_BOTTOM,
                "Drag to pan · drag the yellow line or its ends to move the cut · Shift-drag for a new cut · click to list shapes",
            );
        }
        tag(&paint, rect.left_top() + Vec2::new(8.0, 6.0), Align2::LEFT_TOP, "Top");
    }

    fn section_view(&mut self, ui: &mut egui::Ui) {
        let Some(d) = &mut self.doc else { return };
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        if rect.width() < 8.0 || rect.height() < 8.0 {
            return;
        }
        let paint = ui.painter_at(rect);
        let len = d.length();
        let dbu = d.s.scene.dbu();
        let w = rect.width() as f64;
        let span = d.window.1 - d.window.0;
        // The uncut line always shows the whole stack. Zooming in first removes the vertical
        // exaggeration and then magnifies both directions equally.
        let full = d.s.scene.z_range(d.s.scene.visible_mask(false));
        let full = (full.0, full.1 + (full.1 - full.0) * 0.05);
        let heights = |span: f64, mid: f64| {
            let all = full.1 - full.0;
            let h = (rect.height() as f64 * span / w).max(all * span / len.max(1e-9)).min(all);
            // Not `clamp`: rounding can put the lower bound just above the upper one.
            let m = mid.min(full.1 - h / 2.0).max(full.0 + h / 2.0);
            (m - h / 2.0, m + h / 2.0)
        };
        if resp.dragged() {
            let (a, b) = heights(span, d.zmid);
            d.zmid = (a + b) / 2.0 + resp.drag_delta().y as f64 / rect.height() as f64 * (b - a);
            let m = -resp.drag_delta().x as f64 / w * span;
            let m = m.clamp(-d.window.0.max(0.0), (len - d.window.1).max(0.0));
            d.window = (d.window.0 + m, d.window.1 + m);
        }
        if let Some(p) = resp.hover_pos() {
            let z = ui.input(|i| i.smooth_scroll_delta().y as f64 * 0.004 + (i.zoom_delta() as f64).ln());
            if z != 0.0 {
                let f = (p.x - rect.left()) as f64 / w;
                let at = d.window.0 + f * span;
                let s = (span * (-z).exp()).clamp(0.01, len.max(0.011));
                let a = (at - f * s).clamp(0.0, (len - s).max(0.0));
                // Keep the height under the cursor in place as well.
                let g = (rect.bottom() - p.y) as f64 / rect.height() as f64;
                let (z0, z1) = heights(span, d.zmid);
                let h = heights(s, 0.0);
                d.zmid = z0 + g * (z1 - z0) + (0.5 - g) * (h.1 - h.0);
                d.window = (a, a + s);
            }
        }
        if resp.double_clicked() {
            d.window = (0.0, len.max(1e-6));
        }
        let (a, b) = sub_line(d.cut, d.window, dbu);
        let mask = d.s.scene.visible_mask(false);
        let ppp = ui.ctx().pixels_per_point() as f64;
        let key = format!("{} {a:?} {b:?} {w}", d.style_key());
        if key != d.section_key && len > 0.0 {
            let px = w * ppp / ((b.0 - a.0).hypot(b.1 - a.1)).max(1e-9);
            d.section = section::cut(&d.s.scene, a, b, mask, Some(px));
            d.section_key = key;
        }
        let sc = &d.s.scene;
        let (lo, hi) = heights(d.window.1 - d.window.0, d.zmid);
        let s = &d.section;
        let x = |t: f64| rect.left() + (t / s.length.max(1e-9) * w) as f32;
        let y = |z: f64| rect.bottom() - ((z - lo) / (hi - lo) * rect.height() as f64) as f32;
        let fill = |t0, t1, z0, z1, c: Color32| {
            paint.rect_filled(egui::Rect::from_min_max(Pos2::new(x(t0), y(z1)), Pos2::new(x(t1).max(x(t0) + 0.5), y(z0))), 0.0, c);
        };
        let trap = |b: &litho_core::section::Slab, c: Color32| {
            paint.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(x(b.t0), y(b.z0)),
                    Pos2::new(x(b.t1).max(x(b.t0) + 0.5), y(b.z0)),
                    Pos2::new(x(b.t1_top).max(x(b.t0_top) + 0.5), y(b.z1)),
                    Pos2::new(x(b.t0_top), y(b.z1)),
                ],
                c,
                egui::Stroke::NONE,
            ));
        };
        paint.rect_filled(rect, 0.0, rgb(litho_core::image::mix(BG, OXIDE, 0.22)));
        fill(0.0, s.length, lo, 0.0f64.min(hi), rgb(STI));
        fill(0.0, s.length, lo, (-sc.tech.sti()).min(hi), rgb(litho_core::image::mix(BG, SILICON, 0.6)));
        for b in &s.slabs {
            trap(b, rgb(sc.rgb3(sc.solids[b.solid].layer)));
        }
        // Height ticks
        let step = nice((hi - lo) / 5.0);
        let mut z = (lo / step).ceil() * step;
        while z < hi {
            paint.line_segment([Pos2::new(rect.left(), y(z)), Pos2::new(rect.left() + 6.0, y(z))], Stroke::new(1.0, Color32::WHITE));
            paint.text(
                Pos2::new(rect.left() + 9.0, y(z)),
                Align2::LEFT_CENTER,
                format!("{:.2}", if z.abs() < step * 0.01 { 0.0 } else { z }),
                FontId::proportional(11.0),
                Color32::from_gray(225),
            );
            z += step;
        }
        scale_bar(&paint, rect, 48.0, w / s.length.max(1e-9));
        let exag = (rect.height() as f64 / (hi - lo)) / (w / s.length.max(1e-9));
        tag(&paint, rect.left_top() + Vec2::new(44.0, 6.0), Align2::LEFT_TOP, &format!("Section A–B, vertical ×{exag:.2}"));
        if let Some(p) = resp.hover_pos() {
            let t = (p.x - rect.left()) as f64 / w * s.length;
            let z = lo + (rect.bottom() - p.y) as f64 / rect.height() as f64 * (hi - lo);
            let name = s.name_at(&sc.tech, t, z);
            tag(&paint, rect.right_top() + Vec2::new(-8.0, 6.0), Align2::RIGHT_TOP, &format!("{name}   x {:.3}  z {z:.3} µm", d.window.0 + t));
        }
    }

    fn view3(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let (Some(d), Some(rs)) = (&mut self.doc, frame.wgpu_render_state()) else {
            return;
        };
        let (rect, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        if rect.width() < 8.0 || rect.height() < 8.0 {
            return;
        }
        if d.realistic {
            // The GPU pane is not drawn; the die shot is pending while its maps are made.
            real_view(d, ui, rect, &resp, rs);
            self.p3.pending = d.real.is_none();
            return;
        }
        let dbu = d.s.scene.dbu();
        if !d.fitted3 {
            let c = d.cam;
            let aspect = (rect.width() / rect.height()) as f64;
            d.cam = cpu3d::default_camera(&d.s.scene, d.s.scene.visible_mask(false), None, c.azimuth, c.elevation, c.z_scale, aspect);
            d.fitted3 = true;
        }
        let mask = d.s.scene.visible_mask(false);
        {
            let m = Mover {
                sc: &d.s.scene,
                mask,
                size: (rect.width() as f64, rect.height() as f64),
                cut: d.plane.map(|p| (p, &d.section3)),
                look: d.look,
            };
            let at = |p: Pos2| ((p.x - rect.center().x) as f64, (p.y - rect.center().y) as f64);
            let cam = &mut d.cam;
            let shift = ui.input(|i| i.modifiers.shift);
            if resp.drag_started() {
                // Orbit around what is in the middle of the view; pan what is under the cursor.
                m.settle(cam);
                d.held = ui.input(|i| i.pointer.press_origin()).map(|p| m.anchor(cam, at(p)));
            }
            let delta = resp.drag_delta();
            if resp.dragged_by(egui::PointerButton::Primary) && !shift {
                m.orbit(cam, delta.x as f64, delta.y as f64);
            } else if resp.dragged() {
                let p = d.held.unwrap_or(cam.target);
                m.pan(cam, p, delta.x as f64, delta.y as f64);
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            }
            if let Some(p) = resp.hover_pos() {
                let z = ui.input(|i| i.smooth_scroll_delta().y as f64 * 0.004 + (i.zoom_delta() as f64).ln());
                if z != 0.0 {
                    m.zoom(cam, at(p), (-z).exp());
                }
            }
            if resp.hovered() && !ui.ctx().egui_wants_keyboard_input() {
                // WASD or arrows move over the wafer, E and Q move closer and away.
                let dt = ui.input(|i| i.stable_dt.min(0.05)) as f64;
                let key = |k: [egui::Key; 2]| ui.input(|i| i.modifiers.is_none() && (i.key_down(k[0]) || i.key_down(k[1])));
                use egui::Key::*;
                let speed = rect.height() as f64 * 0.9 * dt;
                for (k, x, y) in [([W, ArrowUp], 0.0, speed), ([S, ArrowDown], 0.0, -speed), ([D, ArrowRight], -speed, 0.0), ([A, ArrowLeft], speed, 0.0)] {
                    if key(k) {
                        let t = cam.target;
                        m.pan(cam, t, x, y);
                        ui.ctx().request_repaint();
                    }
                }
                for (k, s) in [([E, PageUp], -1.5), ([Q, PageDown], 1.5)] {
                    if key(k) {
                        m.zoom(cam, (0.0, 0.0), (s * dt).exp());
                        ui.ctx().request_repaint();
                    }
                }
            }
            if resp.double_clicked() {
                if let Some(p) = resp.interact_pointer_pos() {
                    cam.target = m.anchor(cam, at(p));
                    m.limit(cam);
                }
            }
            m.limit(cam);
        }
        if resp.drag_stopped() {
            d.held = None;
        }
        let per_px = 2.0 * d.cam.distance * (d.cam.fov_y.to_radians() * 0.5).tan() / rect.height() as f64;

        let cut = (d.cut3d && d.length() > 0.0).then(|| {
            // Extend the line across the layout and cut away the viewer's side.
            let e = d.s.scene.extent();
            let [a, b] = d.cut;
            let l = (b.0 - a.0).hypot(b.1 - a.1);
            let (ux, uy) = ((b.0 - a.0) / l, (b.1 - a.1) / l);
            let reach = e.w() + e.h() + (a.0 - e.center().0).hypot(a.1 - e.center().1);
            let (p, q) = ((a.0 - ux * reach, a.1 - uy * reach), (a.0 + ux * reach, a.1 + uy * reach));
            // Keep the side the camera looks into, and keep the orbit centre on that side so
            // that there is always something in view. After a jump, its side is kept.
            let f = d.cam.azimuth.to_radians();
            let into = f.sin() * uy + f.cos() * ux;
            let t = (d.cam.target.x - a.0 * dbu) * -uy + (d.cam.target.y - a.1 * dbu) * ux;
            let near = d.cam.distance * 0.25;
            let mut side = match d.plane {
                Some([a, b]) => ((b.0 - a.0) * ux + (b.1 - a.1) * uy).signum(),
                None if d.jumped && t.abs() > near => t.signum(),
                None => into.signum(),
            };
            if !d.jumped && into * side < -0.05 && t * side < near {
                side = -side;
            }
            d.jumped = false;
            if t * side < 0.0 {
                d.cam.target.x += uy * t;
                d.cam.target.y -= ux * t;
            }
            if side > 0.0 {
                [p, q]
            } else {
                [q, p]
            }
        });
        if let Some([a, b]) = cut {
            let px = d.s.scene.dbu() / per_px;
            // Re-cut when the zoom level changes noticeably, not on every frame.
            let key = format!("{} {a:?} {b:?} {}", d.style_key(), (px.log2() * 1.5).round());
            if key != d.section3_key {
                d.section3 = section::cut(&d.s.scene, a, b, mask, Some(px * 2.0));
                d.section3_key = key;
            }
        }
        d.plane = cut;
        let ppp = ui.ctx().pixels_per_point();
        let size = ((rect.width() * ppp) as u32, (rect.height() * ppp) as u32);
        let f = Frame3 {
            camera: d.cam,
            substrate: d.substrate,
            look: d.look,
            trench: if d.s.scene.tech.translucent { d.trench } else { 0.9 },
            cut: cut.map(|c| (c, &d.section3)),
        };
        let id = self.gpu.draw3(rs, &mut self.p3, &d.s.scene, &f, mask, size, BG);
        let paint = ui.painter_at(rect);
        paint.image(id, rect, egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
        tag(&paint, rect.left_top() + Vec2::new(8.0, 6.0), Align2::LEFT_TOP, "3D");
        layer_planes(d, &paint, rect, mask);
        // The orbit centre is always the surface in the middle of the view.
        if resp.dragged() {
            let c = rect.center();
            for v in [Vec2::new(7.0, 0.0), Vec2::new(0.0, 7.0)] {
                paint.line_segment([c - v, c + v], Stroke::new(1.5, Color32::WHITE));
            }
        }
        if resp.hovered() {
            tag(
                &paint,
                rect.left_bottom() + Vec2::new(8.0, -8.0),
                Align2::LEFT_BOTTOM,
                "Drag to orbit, right-drag or Shift-drag to pan, wheel to zoom, double-click to centre",
            );
        }
        // Exploded view, top left next to the pane title.
        let r = egui::Rect::from_min_size(rect.left_top() + Vec2::new(36.0, 4.0), Vec2::new(300.0, 24.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(r).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
            if ui.button("Realistic").on_hover_text("Die shot: the whole chip with thin-film colours and diffraction, as under a camera").clicked() {
                d.realistic = true;
            }
            ui.spacing_mut().slider_width = 90.0;
            let explode = egui::Slider::new(&mut d.s.scene.explode, 0.0..=1.5).text("Explode").custom_formatter(|v, _| if v == 0.0 { "off".into() } else { format!("{v:.2}") });
            if ui.add(explode).on_hover_text("Pull the layers above the silicon apart. 1 spreads them over a height equal to the width of the layout.").changed() {
                d.s.scene.restack();
            }
        });
        let r = egui::Rect::from_min_size(rect.right_top() + Vec2::new(-232.0, 4.0), Vec2::new(228.0, 24.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(r).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
            for (t, az, el) in [("Side", 90.0, 10.0), ("Front", 0.0, 10.0), ("Top", 0.0, 89.9), ("Iso", 30.0, 35.0)] {
                if ui.small_button(t).clicked() {
                    (d.cam.azimuth, d.cam.elevation) = (az, el);
                }
            }
            if ui.small_button("Go to top view").on_hover_text("Look at the area shown in the top view").clicked() {
                let (hw, hh) = (300.0 / d.scale, 200.0 / d.scale);
                let q = Rect::new(d.center.0 - hw, d.center.1 - hh, d.center.0 + hw, d.center.1 + hh).scale(dbu);
                let z = d.s.scene.z_range(mask);
                d.cam = Camera::fit(&q, (-sti(d), z.1), d.cam.azimuth, d.cam.elevation, d.cam.z_scale, (rect.width() / rect.height()) as f64);
            }
        });
    }
}

/// The 3D pane as a realistic die shot. Drag turns the die about the screen axes, the
/// wheel zooms; the image is rendered on the CPU, coarsely while it moves.
fn real_view(d: &mut Doc, ui: &mut egui::Ui, rect: egui::Rect, resp: &egui::Response, rs: &egui_wgpu::RenderState) {
    use litho_core::shot::ShotOpts;
    if d.real.is_none() {
        // Made once, in the background, so the window stays responsive.
        if let Some(rx) = &d.real_job {
            if let Ok(r) = rx.try_recv() {
                d.real = Some(r);
                d.real_job = None;
            }
        } else {
            let (tx, rx) = std::sync::mpsc::channel();
            let (sc, ctx) = (d.s.scene.clone(), ui.ctx().clone());
            std::thread::spawn(move || {
                let _ = tx.send(Real::new(&sc));
                ctx.request_repaint();
            });
            d.real_job = Some(rx);
        }
        if d.real.is_none() {
            let paint = ui.painter_at(rect);
            paint.rect_filled(rect, 0.0, Color32::from_rgb(12, 13, 18));
            paint.text(rect.center(), Align2::CENTER_CENTER, "Preparing the die shot…", FontId::proportional(15.0), Color32::from_gray(200));
            return;
        }
    }
    let r = d.real.as_mut().unwrap();
    let mut moving = false;
    let dt = ui.input(|i| i.stable_dt.clamp(1e-3, 0.05)) as f64;
    // Sideways turns the die about the vertical, up and down tilts it; let go while
    // moving and it keeps spinning, then eases back to the idle speed: slow with the front
    // towards the viewer, fast round the back.
    if resp.drag_started() {
        r.vel = 0.0;
    }
    if resp.dragged() {
        let v = resp.drag_delta();
        r.turn += v.x as f64 * 0.45;
        for _ in 0..4 {
            r.tilt = tilt_by(r.tilt, v.y as f64 * 0.3 / 4.0);
        }
        r.vel = r.vel * 0.6 + v.x as f64 * 0.45 / dt * 0.4;
        moving = true;
    } else if r.turning || r.extra != 0.0 {
        // The idle curve (or a stop with Turn off), plus what is left of a flick.
        r.extra *= (-dt * litho_core::shot::SPIN_RETURN).exp();
        if r.extra.abs() < 0.5 {
            r.extra = 0.0;
        }
        r.turn += (r.idle() + r.extra) * dt;
        moving = true;
        ui.ctx().request_repaint();
    }
    if resp.drag_stopped() {
        // Held still before letting go: no spin.
        if resp.drag_delta().length() < 0.5 && r.vel.abs() < 30.0 {
            r.vel = 0.0;
        }
        r.extra = r.vel.clamp(-1500.0, 1500.0) - r.idle();
    }
    if resp.hovered() {
        let s = ui.input(|i| i.smooth_scroll_delta.y);
        if s != 0.0 {
            r.zoom = (r.zoom * (s as f64 * 0.003).exp()).clamp(0.3, 20.0);
            moving = true;
        }
    }
    if resp.double_clicked() {
        let o = ShotOpts::default();
        r.pose(o.spin, o.tilt, o.turn);
        r.zoom = 1.0;
    }
    if moving {
        ui.ctx().request_repaint();
    }
    // Shaded on the GPU from material maps made once, at the pane's full resolution.
    let ppp = ui.ctx().pixels_per_point();
    let size = ((rect.width() * ppp) as u32, (rect.height() * ppp) as u32);
    let rot = r.rot();
    if r.gpu.is_none() {
        if let Some(m) = r.maps.take() {
            r.gpu = Some(shotgpu::ShotGpu::new(rs, &r.shot, &m));
        }
    }
    let Some(g) = r.gpu.as_mut() else { return };
    let id = g.draw(rs, size, &shotgpu::View { rot, zoom: r.zoom, vivid: r.vivid, bg: ShotOpts::default().background });
    let paint = ui.painter_at(rect);
    paint.image(id, rect, egui::Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
    tag(&paint, rect.left_top() + Vec2::new(8.0, 6.0), Align2::LEFT_TOP, "3D");
    if resp.hovered() {
        tag(&paint, rect.left_bottom() + Vec2::new(8.0, -8.0), Align2::LEFT_BOTTOM, "Drag to turn the die, wheel to zoom, double-click to reset");
    }
    let bar = egui::Rect::from_min_size(rect.left_top() + Vec2::new(36.0, 4.0), Vec2::new(rect.width() - 40.0, 24.0));
    ui.scope_builder(egui::UiBuilder::new().max_rect(bar).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
        if ui.button("Model").on_hover_text("Back to the layer model").clicked() {
            d.realistic = false;
            return;
        }
        let r = d.real.as_mut().unwrap();
        for (t, spin, tilt, turn) in [("Angled", 0.0, -13.0, -17.0), ("Front", 0.0, 0.0, 0.0), ("Back", 0.0, 0.0, 180.0)] {
            if ui.small_button(t).clicked() {
                r.pose(spin, tilt, turn);
                r.turning = false;
            }
        }
        ui.toggle_value(&mut r.turning, "Turn").on_hover_text("Turn the die about the vertical");
        ui.spacing_mut().slider_width = 80.0;
        ui.add(egui::Slider::new(&mut r.vivid, 1.0..=3.0).text("Colour")).on_hover_text("Saturation of the film colours: 1 is physical");
    });
}

/// Opacity of one layer.
fn percent(ui: &mut egui::Ui, v: &mut f32) {
    let mut p = *v * 100.0;
    ui.spacing_mut().slider_width = 60.0;
    if ui.add(egui::Slider::new(&mut p, 5.0..=100.0).fixed_decimals(0).suffix(" %")).changed() {
        *v = p / 100.0;
    }
}

fn sti(d: &Doc) -> f64 {
    d.s.scene.tech.sti()
}

/// Part of the cut line between two distances (um) from its start.
fn sub_line(cut: [(f64, f64); 2], w: (f64, f64), dbu: f64) -> ((f64, f64), (f64, f64)) {
    let [a, b] = cut;
    let l = (b.0 - a.0).hypot(b.1 - a.1) * dbu;
    let at = |t: f64| (a.0 + (b.0 - a.0) * t / l.max(1e-12), a.1 + (b.1 - a.1) * t / l.max(1e-12));
    (at(w.0), at(w.1.min(l)))
}

fn seg_dist(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let d = b - a;
    let t = ((p - a).dot(d) / d.length_sq().max(1e-6)).clamp(0.0, 1.0);
    p.distance(a + d * t)
}

fn tag(p: &egui::Painter, at: Pos2, align: Align2, text: &str) {
    let g = p.layout_no_wrap(text.into(), FontId::proportional(12.5), Color32::from_gray(235));
    let r = align.anchor_size(at, g.size()).expand2(Vec2::new(6.0, 3.0));
    p.rect_filled(r, 4.0, Color32::from_rgba_unmultiplied(20, 23, 28, 215));
    p.galley(r.min + Vec2::new(6.0, 3.0), g, Color32::WHITE);
}

fn scale_bar(p: &egui::Painter, r: egui::Rect, left: f32, px_per_um: f64) {
    let um = nice(r.width() as f64 * 0.2 / px_per_um);
    let w = (um * px_per_um) as f32;
    let a = r.left_bottom() + Vec2::new(left, -14.0);
    let s = Stroke::new(2.0, Color32::WHITE);
    p.line_segment([a, a + Vec2::new(w, 0.0)], s);
    p.line_segment([a + Vec2::new(0.0, -5.0), a], s);
    p.line_segment([a + Vec2::new(w, -5.0), a + Vec2::new(w, 0.0)], s);
    p.text(a + Vec2::new(6.0, -4.0), Align2::LEFT_BOTTOM, length_label(um), FontId::proportional(12.0), Color32::WHITE);
}

/// Scripted input for tests: steps separated by `;`, one per frame. `move x y`, `down`,
/// `up`, `rdown`, `rup`, `shift`, `unshift`, `scroll dy`, `wait n`. Positions are window points.
struct Play {
    steps: std::collections::VecDeque<String>,
    at: Pos2,
    shift: bool,
    times: Vec<f32>,
    last: std::time::Instant,
}

impl Play {
    fn parse(s: &str) -> Play {
        let mut steps = std::collections::VecDeque::new();
        for t in s.split(';').map(str::trim).filter(|t| !t.is_empty()) {
            match t.strip_prefix("wait ").and_then(|n| n.parse::<usize>().ok()) {
                Some(n) => steps.extend(std::iter::repeat_n("idle".to_string(), n)),
                None => steps.push_back(t.to_string()),
            }
        }
        Play {
            steps,
            at: Pos2::ZERO,
            shift: false,
            times: vec![],
            last: std::time::Instant::now(),
        }
    }
    fn next(&mut self, input: &mut egui::RawInput) {
        let Some(s) = self.steps.pop_front() else {
            return;
        };
        self.times.push(self.last.elapsed().as_secs_f32() * 1000.0);
        self.last = std::time::Instant::now();
        let w: Vec<&str> = s.split_whitespace().collect();
        let num = |i: usize| w.get(i).and_then(|v| v.parse::<f32>().ok()).unwrap_or(0.0);
        match w[0] {
            "shift" => self.shift = true,
            "unshift" => self.shift = false,
            _ => {}
        }
        let modifiers = egui::Modifiers { shift: self.shift, ..Default::default() };
        // The real pointer would fight with the script.
        input
            .events
            .retain(|e| !matches!(e, egui::Event::PointerMoved(_) | egui::Event::PointerGone | egui::Event::PointerButton { .. } | egui::Event::ModifiersChanged(_)));
        input.events.push(egui::Event::ModifiersChanged(modifiers));
        match w[0] {
            "move" => {
                self.at = Pos2::new(num(1), num(2));
                input.events.push(egui::Event::PointerMoved(self.at));
            }
            "down" | "up" | "rdown" | "rup" => input.events.push(egui::Event::PointerButton {
                pos: self.at,
                button: if w[0].starts_with('r') { egui::PointerButton::Secondary } else { egui::PointerButton::Primary },
                pressed: w[0].ends_with("down"),
                modifiers,
            }),
            "scroll" => input.events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, num(1)),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers,
            }),
            _ => {}
        }
        if self.steps.is_empty() {
            let mut t = self.times.split_off(1.min(self.times.len()));
            t.sort_by(f32::total_cmp);
            if let (Some(m), Some(x)) = (t.get(t.len() / 2), t.last()) {
                println!("{{\"frames\":{},\"median_ms\":{m:.2},\"max_ms\":{x:.2}}}", t.len());
            }
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        // Scripts wait while a file is loading, and also run on the start screen.
        if self.doc.is_some() || self.job.is_none() {
            if let Some(p) = &mut self.play {
                p.next(input);
                ctx.request_repaint();
            }
        }
    }
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        if let Some(d) = &mut self.doc {
            d.stale |= d.watch.as_ref().is_some_and(|w| w.changed());
        }
        if self.auto_reload && self.doc.as_ref().is_some_and(|d| d.stale) {
            self.reload(&ctx);
        }
        if let Some(p) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf())) {
            let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            match (&self.doc, ext.as_str()) {
                (Some(d), "json") => {
                    let o = OpenOpts {
                        tech: Some(p.display().to_string()),
                        ..Default::default()
                    };
                    self.load(d.s.path.clone(), o, &ctx);
                }
                (Some(d), e) if !["gds", "gds2", "gdsii", "gz"].contains(&e) => {
                    let o = OpenOpts { layermap: Some(p), ..Default::default() };
                    self.load(d.s.path.clone(), o, &ctx);
                }
                _ => self.load(p, OpenOpts::default(), &ctx),
            }
        }
        self.shortcuts(&ctx);
        self.map_window(&ctx);
        egui::Panel::top("menu").show(ui, |ui| self.menu(ui));
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.job.is_some() {
                    ui.spinner();
                }
                if let Some(d) = &self.doc {
                    ui.label(format!(
                        "{}   {} polygons stored, {} flattened   drawing {} triangles",
                        file_name(&d.s.path),
                        count(d.s.lib.stored_polys() as f64),
                        count(d.flat),
                        count((self.p2.tris + self.p3.tris) as f64)
                    ));
                    ui.separator();
                }
                if !self.auto_reload && self.doc.as_ref().is_some_and(|d| d.stale) {
                    ui.colored_label(CUT, "The file has changed on disk.");
                    if ui.small_button("Reload").clicked() {
                        self.reload(&ctx);
                    }
                    ui.separator();
                }
                ui.add(egui::Label::new(&self.status).truncate());
            });
        });
        if self.doc.is_some() {
            egui::Panel::left("layers").default_size(300.0).show(ui, |ui| {
                egui::Panel::bottom("minimap").resizable(false).show(ui, |ui| {
                    ui.add_space(4.0);
                    self.minimap(ui);
                });
                self.layers(ui);
            });
        }
        egui::CentralPanel::no_frame().show(ui, |ui| {
            if self.doc.is_none() {
                let ctx = ui.ctx().clone();
                let busy = self.job.is_some();
                ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() * 0.5 - if busy { 12.0 } else { 110.0 }).max(0.0));
                    ui.label(egui::RichText::new(&self.status).size(18.0).color(Color32::from_gray(220)));
                    if !busy {
                        ui.add_space(34.0);
                        ui.label(egui::RichText::new("OR TRY OUT AN EXAMPLE").size(11.5).color(Color32::from_gray(120)));
                        ui.add_space(10.0);
                        for (i, (title, what, kind, ..)) in EXAMPLES.iter().enumerate() {
                            if example_card(ui, title, what, kind) {
                                self.load_example(i, &ctx);
                            }
                            ui.add_space(10.0);
                        }
                    }
                });
                return;
            }
            match self.layout {
                Layout::Top => self.top_view(ui, frame),
                Layout::Cut => self.section_view(ui),
                Layout::Three => self.view3(ui, frame),
                Layout::All => {
                    let h = ui.available_height();
                    egui::Panel::bottom("section")
                        .resizable(true)
                        .default_size(h * 0.32)
                        .size_range(80.0..=h * 0.7)
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| self.section_view(ui));
                    let w = ui.available_width();
                    egui::Panel::left("top")
                        .resizable(true)
                        .default_size(w * 0.46)
                        .size_range(120.0..=w * 0.8)
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| self.top_view(ui, frame));
                    egui::CentralPanel::no_frame().show(ui, |ui| self.view3(ui, frame));
                }
            }
        });
        if let Some(e) = self.error.clone() {
            egui::Window::new("Something went wrong").collapsible(false).resizable(false).anchor(Align2::CENTER_CENTER, [0.0, 0.0]).show(&ctx, |ui| {
                ui.set_max_width(460.0);
                ui.label(e);
                if ui.button("Close").clicked() {
                    self.error = None;
                }
            });
        }
        if self.p2.pending || self.p3.pending {
            ctx.request_repaint();
        }
        self.screenshot(&ctx);
    }
}

impl App {
    fn shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        use egui::Key;
        let hit = |k| ctx.input(|i| i.key_pressed(k) && i.modifiers.is_none());
        if let Some(d) = &mut self.doc {
            if hit(Key::Escape) {
                d.picked.clear();
            }
            if hit(Key::F) {
                d.reset_view();
            }
            if hit(Key::T) {
                d.s.scene.tech.translucent = !d.s.scene.tech.translucent;
            }
            if hit(Key::X) {
                d.cut3d = !d.cut3d;
            }
        }
        if hit(Key::F5) {
            self.reload(ctx);
        }
    }
    fn screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.shot.clone() else {
            return;
        };
        ctx.request_repaint();
        let idle = self.play.as_ref().is_none_or(|p| p.steps.is_empty());
        let ready = self.doc.is_some() || self.job.is_none();
        if (idle && ready && !self.p2.pending && !self.p3.pending) || self.error.is_some() {
            self.frames += 1;
            if self.frames == 20 {
                let c = ctx.clone();
                let save = egui::ScreenshotCallback::new(move |img| {
                    let mut out = litho_core::image::Image::new(img.resolution()[0], img.resolution()[1], [0; 3]);
                    for (o, p) in out.px.iter_mut().zip(img.pixels()) {
                        *o = [p.r(), p.g(), p.b()];
                    }
                    if let Err(e) = out.png().and_then(|b| Ok(std::fs::write(&path, b)?)) {
                        eprintln!("cannot save screenshot: {e:#}");
                    }
                    c.send_viewport_cmd(egui::ViewportCommand::Close);
                });
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(save));
            }
        }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(String::new, |n| n.to_string_lossy().into())
}
fn count(n: f64) -> String {
    match n {
        n if n >= 1e9 => format!("{:.1} G", n / 1e9),
        n if n >= 1e6 => format!("{:.1} M", n / 1e6),
        n if n >= 1e4 => format!("{:.0} k", n / 1e3),
        _ => format!("{n}"),
    }
}

/// Exploded view: outlines of the layer planes and their names, on top of the 3D image.
fn layer_planes(d: &Doc, paint: &egui::Painter, rect: egui::Rect, mask: u64) {
    {
        let planes = d.s.scene.layer_planes(mask);
        if planes.is_empty() {
            return;
        }
        let cam = d.cam;
        let (r, u, f) = cam.basis();
        let eye = cam.eye();
        let focal = rect.height() as f64 * 0.5 / (cam.fov_y.to_radians() * 0.5).tan();
        let near = cam.distance * 1e-3;
        let to_screen = |p: DVec3| {
            let v = p - eye;
            let z = v.dot(f);
            (z > near).then(|| rect.center() + Vec2::new((v.dot(r) / z * focal) as f32, (-v.dot(u) / z * focal) as f32))
        };
        let e = d.s.scene.extent().scale(d.s.scene.dbu());
        let m = gpu::PLANE_MARGIN * e.w().max(e.h());
        let [pr, pg, pb] = gpu::PLANE;
        let line = Stroke::new(1.0, Color32::from_rgba_unmultiplied(pr, pg, pb, 70));
        let text = Color32::from_rgba_unmultiplied(220, 225, 235, 200);
        let font = egui::FontId::proportional(12.0);
        // Outlines, and each plane's right corner on screen.
        let mut corners = vec![];
        for (k, z) in planes.iter().map(|p| p.z).enumerate().rev() {
            let z = z * cam.z_scale;
            let pts: Vec<Pos2> = [(e.x0 - m, e.y0 - m), (e.x1 + m, e.y0 - m), (e.x1 + m, e.y1 + m), (e.x0 - m, e.y1 + m)]
                .iter()
                .filter_map(|&(x, y)| to_screen(DVec3::new(x, y, z)))
                .collect();
            if pts.len() < 4 {
                continue;
            }
            let mut ring = pts.clone();
            ring.push(pts[0]);
            paint.add(egui::Shape::line(ring, line));
            corners.push((k, pts.iter().copied().max_by(|a, b| a.x.total_cmp(&b.x)).unwrap()));
        }
        if corners.is_empty() {
            return;
        }
        // Names in one column right of the planes, joined to the corners by leader lines,
        // so that they never sit on the layout. Short names when the full ones do not fit.
        let width = |short: bool| {
            corners.iter().map(|(k, _)| paint.layout_no_wrap(if short { planes[*k].short.clone() } else { planes[*k].name.clone() }, font.clone(), text).size().x).fold(0.0, f32::max)
        };
        let mut col = corners.iter().map(|c| c.1.x).fold(f32::MIN, f32::max) + 16.0;
        let short = col + width(false) > rect.right() - 6.0;
        if short {
            col = col.min(rect.right() - 6.0 - width(true));
        }
        // Top layer first, so that where names would collide the upper one wins.
        let mut taken: Vec<f32> = vec![];
        for (k, c) in corners {
            if !rect.y_range().contains(c.y) || taken.iter().any(|y| (y - c.y).abs() < 15.0) {
                continue;
            }
            taken.push(c.y);
            let name = if short { planes[k].short.clone() } else { planes[k].name.clone() };
            let g = paint.layout_no_wrap(name, font.clone(), text);
            if col - 4.0 > c.x + 2.0 {
                paint.line_segment([c + Vec2::new(2.0, 0.0), Pos2::new(col - 4.0, c.y)], line);
            }
            let at = Pos2::new(col, c.y - g.size().y / 2.0);
            // A backdrop keeps the name readable where the planes reach the edge of the pane.
            paint.rect_filled(egui::Rect::from_min_size(at, g.size()).expand2(Vec2::new(3.0, 1.0)), 3.0, Color32::from_black_alpha(150));
            paint.galley(at, g, text);
        }
    }
}

/// Sidewall angle and etch depth of one layer, behind a small menu so that the layer list
/// stays one line per layer. The button shows the angle when it is not vertical.
/// Returns whether anything changed.
fn sidewall_menu(ui: &mut egui::Ui, l: &mut litho_core::tech::Layer) -> bool {
    let mut changed = false;
    let label = if l.sidewall_deg != 0.0 || l.etch_depth_um.is_some() { format!("{:.0}°", l.sidewall_deg) } else { "…".into() };
    let b = egui::Button::new(egui::RichText::new(label).small()).min_size(Vec2::new(26.0, 18.0));
    egui::containers::menu::MenuButton::from_button(b).ui(ui, |ui| {
        ui.label(egui::RichText::new(&l.name).strong());
        egui::Grid::new("sidewall").num_columns(2).show(ui, |ui| {
            ui.label("Sidewall angle");
            let sw = egui::DragValue::new(&mut l.sidewall_deg).range(-79.9..=79.9).speed(0.1).max_decimals(2).suffix("°");
            changed |= ui
                .add(sw)
                .on_hover_text("From vertical. 0 is vertical. A positive angle insets the top; the drawn polygon is the bottom face.")
                .changed();
            ui.end_row();
            ui.label("Etch depth");
            let mut depth = l.etch_depth_um.unwrap_or(l.thickness);
            let dv = egui::DragValue::new(&mut depth).range(0.001..=l.thickness.max(0.001)).speed(0.001).max_decimals(4).suffix(" µm");
            if ui
                .add(dv)
                .on_hover_text("Depth of the sloped step from the top. The rest of the thickness stays a vertical foot. Full thickness slopes the whole body.")
                .changed()
            {
                l.etch_depth_um = if depth < l.thickness - 1e-6 { Some(depth) } else { None };
                changed = true;
            }
            ui.end_row();
        });
        if ui.button("Vertical walls").clicked() {
            l.sidewall_deg = 0.0;
            l.etch_depth_um = None;
            changed = true;
        }
    })
    .0
    .on_hover_text("Sidewall angle and etch depth");
    changed
}

/// What a press at `p` takes hold of, given the cut line's ends on screen.
fn grab_at(p: Pos2, a: Pos2, b: Pos2) -> Grab {
    if p.distance(a) < 12.0 {
        Grab::Start
    } else if p.distance(b) < 12.0 {
        Grab::End
    } else if seg_dist(p, a, b) < 7.0 {
        Grab::Whole
    } else {
        Grab::New
    }
}

/// Moves the cut line: the whole line by `delta`, or one end to `w`. A new line moves its
/// end. Ends snap to horizontal or vertical when close, if `snap`.
fn drag_cut(d: &mut Doc, g: Grab, mut w: (f64, f64), delta: (f64, f64), snap: bool) {
    if let Grab::Whole = g {
        d.cut = d.cut.map(|p| (p.0 + delta.0, p.1 + delta.1));
        return;
    }
    let fixed = if matches!(g, Grab::Start) { d.cut[1] } else { d.cut[0] };
    if snap {
        let (dx, dy) = ((w.0 - fixed.0).abs(), (w.1 - fixed.1).abs());
        if dy < dx * 0.04 {
            w.1 = fixed.1;
        } else if dx < dy * 0.04 {
            w.0 = fixed.0;
        }
    }
    if matches!(g, Grab::Start) {
        d.set_cut(w, fixed);
    } else {
        d.set_cut(fixed, w);
    }
}
