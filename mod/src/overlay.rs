//! The overlay: ghost blocks, the verifier's boxes, the highlights and the frames (placements, the
//! area selection, a save's missing chunks), drawn through the mod API alone.
//!
//! - `tick` (once a client tick) keeps what is shown up to date, one 16x16x16 section at a time:
//!   copies of the blocks' own models for the ghosts, merged faces for the coloured boxes.
//! - `block_changed` and `chunk_changed` (client hooks) say which sections the world changed.
//! - `draw` (`submit_custom_geometry`) hands them to the game, nearest first, as far as the view's
//!   budget goes: 16,384 model copies and 4,096 plain faces, shared with every other mod.
//!
//! Model copies are always tested against the world's depth, so what has to show through terrain
//! (the highlights, "see through blocks") is drawn as plain coloured faces.

use crate::merge::{self, Rect};
use crate::runtime::{self, Grab, Resolved};
use crate::settings::Mode;
use crate::world::{StateId, StateIds, World};
use horizonmatica_core::verify::Status;
use mod_api::{
    ClientHost, HostBlockStates, Identifier, InstanceError, LightCoords, ModelInstance, ModelRef, Overlay, WorldDepth, WorldDrawContext,
    WorldLine, WorldQuad,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A white cube, stretched and tinted for every box and merged face.
pub const BOX: &str = "horizonmatica_plus:block/box";

/// The wanted sections are worked out again this often while the player stays in one section.
const CHOOSE_EVERY: u64 = 20;
/// Time the overlay may take per tick to build sections, and the highlights.
const MESH_BUDGET: Duration = Duration::from_millis(4);
const MARKS_BUDGET: Duration = Duration::from_millis(2);
/// Most highlight faces kept (merged ones), the nearest.
const MAX_MARKS: usize = 50_000;
/// Most chunk frames a save shows.
const SAVE_FRAMES: usize = 256;
/// What the overlay leaves of the view's shared budgets to other mods.
const COPIES_LEFT: u32 = 4096;
const QUADS_LEFT: u32 = 512;
const LINES_LEFT: u32 = 256;

const WATER: u32 = 0x3F_76E4;
const LAVA: u32 = 0xFF_6A00;
/// Blocks without a map colour.
const NO_COLOR: u32 = 0x8F_7748;

type Section = [i32; 3];

/// The six faces in the order of `hidden_faces`' bits: down, up, north, south, west, east.
pub const SIDES: [[i32; 3]; 6] = [[0, -1, 0], [0, 1, 0], [0, 0, -1], [0, 0, 1], [-1, 0, 0], [1, 0, 0]];

/// How a state's ghost is drawn.
struct Look {
    /// Its own model; without one (chests, signs, fluids: the game draws those another way) its
    /// outline's boxes in its map colour.
    model: Option<ModelRef>,
    boxes: Vec<[f32; 6]>,
    rgb: u32,
}

/// What a built section draws.
#[derive(Default)]
struct Built {
    copies: Vec<(ModelRef, Vec<ModelInstance>)>,
    faces: usize,
}

type MeshKey = (u64, horizonmatica_core::LayerMode, Mode, bool, bool, bool, bool, u32, bool);
type MarksKey = (bool, bool, bool, Option<String>);

#[derive(Default)]
struct Mesh {
    /// What every section shows (placements, layers, display settings): another one builds all of
    /// them again.
    key: Option<MeshKey>,
    visible: bool,
    /// The sections in range, nearest first, and where the player was when they were chosen.
    wanted: Vec<Section>,
    around: Option<(Section, i32)>,
    tick: u64,
    built: HashMap<Section, Built>,
    /// Sections whose blocks changed since they were built.
    dirty: HashSet<Section>,
    /// Some wanted section may not be built, or is dirty.
    pending: bool,
    todo: usize,
    faces: usize,
    copies: usize,
    marks_key: Option<MarksKey>,
    marks_wanted: Vec<Section>,
    marks: HashMap<Section, Vec<Rect>>,
    marks_dirty: HashSet<Section>,
    marks_pending: bool,
    marks_count: usize,
    lines: Vec<WorldLine>,
    corners: Vec<WorldQuad>,
    // Looked up once per resource load.
    looks: HashMap<StateId, Arc<Look>>,
    solid: HashMap<StateId, bool>,
    ids: Option<Option<StateIds>>,
    white: Option<ModelRef>,
}

static MESH: Mutex<Option<Mesh>> = Mutex::new(None);

fn lock() -> MutexGuard<'static, Option<Mesh>> {
    MESH.lock().unwrap_or_else(|e| e.into_inner())
}

fn mesh<R>(f: impl FnOnce(&mut Mesh) -> R) -> R {
    f(lock().get_or_insert_with(Mesh::default))
}

impl Mesh {
    /// Drops what is shown; the looks stay (they belong to the resources, not the world).
    fn reset(&mut self) {
        *self = Mesh {
            looks: std::mem::take(&mut self.looks),
            solid: std::mem::take(&mut self.solid),
            ids: self.ids.take(),
            white: self.white.take(),
            ..Mesh::default()
        };
    }

    fn forget(&mut self, k: Section) {
        if let Some(b) = self.built.remove(&k) {
            self.faces -= b.faces;
            self.copies -= b.copies.iter().map(|(_, c)| c.len()).sum::<usize>();
        }
    }
}

/// Drops everything the overlay shows (it is built again on the next tick).
pub fn clear() {
    mesh(Mesh::reset);
}

/// The game baked its models again: the old ones can't be drawn any more.
pub fn models_changed() {
    *lock() = None;
}

/// The overlay's size: faces, sections built, sections still to build, bytes held.
pub fn stats() -> (usize, usize, usize, usize) {
    mesh(|m| (m.faces, m.built.len(), m.todo, m.copies * size_of::<ModelInstance>()))
}

/// A block of the shown world changed: its section is built again, and those whose faces it hides.
pub fn block_changed(p: [i32; 3]) {
    let mut m = lock();
    let Some(m) = m.as_mut().filter(|m| m.key.is_some()) else { return };
    let k = p.map(|v| v >> 4);
    m.marks_dirty.insert(k);
    m.marks_pending = true;
    m.dirty.insert(k);
    for side in SIDES {
        let n = [0, 1, 2].map(|i| (p[i] + side[i]) >> 4);
        if n != k {
            m.dirty.insert(n);
        }
    }
    m.pending = true;
}

/// A chunk came (again) or went.
pub fn chunk_changed(chunk: [i32; 2]) {
    let mut m = lock();
    let Some(m) = m.as_mut().filter(|m| m.key.is_some()) else { return };
    let here = |k: &&Section| k[0] == chunk[0] && k[2] == chunk[1];
    m.dirty.extend(m.built.keys().filter(here).copied());
    m.marks_dirty.extend(m.marks.keys().filter(here).copied());
    m.pending = true;
    m.marks_pending = true;
}

/// Once per client tick.
pub fn tick(w: &World<'_>) {
    let active = w.in_world() && runtime::with(|s| s.settings_ready());
    let shown = active
        && runtime::with(|s| {
            s.settings.render && (s.slots.iter().any(|x| x.shown) || s.area.iter().any(Option::is_some) || s.save.is_some())
        });
    if !shown {
        // Switched off it takes no time and no memory; switched on it is built again.
        if mesh(|m| m.key.is_some()) {
            clear();
        }
        return;
    }
    rebuild(w);
    marks_step(w);
    frames_step(w);
}

// ---------------------------------------------------------------- building

fn boxes_of(lo: [i32; 3], hi: [i32; 3], me: [i32; 3], reach: i32, out: &mut HashSet<Section>) {
    let a = [0, 1, 2].map(|i| lo[i].max(me[i].saturating_sub(reach)) >> 4);
    let b = [0, 1, 2].map(|i| hi[i].min(me[i].saturating_add(reach)) >> 4);
    for sy in a[1]..=b[1] {
        for sz in a[2]..=b[2] {
            for sx in a[0]..=b[0] {
                out.insert([sx, sy, sz]);
            }
        }
    }
}

fn nearest_first(set: HashSet<Section>, me: [i32; 3]) -> Vec<Section> {
    let mut v: Vec<Section> = set.into_iter().collect();
    v.sort_by_cached_key(|k| {
        let d = [0, 1, 2].map(|i| i64::from(k[i]) * 16 + 8 - i64::from(me[i]));
        (d[0] * d[0] + d[1] * d[1] + d[2] * d[2], *k)
    });
    v
}

/// Keeps the ghosts and boxes up to date: a section is built again only when a block in it changed
/// or what it shows did, nearest first, and only as many per tick as fit in `MESH_BUDGET`.
fn rebuild(w: &World<'_>) {
    let Some(me) = w.feet() else { return };
    let start = Instant::now();
    let (key, boxes, radius, limit) = runtime::with(|s| {
        let st = &s.settings;
        let key: MeshKey = (s.rev, s.layer, st.mode, st.show_extra, st.show_wrong, st.strict, st.power, st.alpha.to_bits(), st.hide_fluids);
        let boxes: Vec<_> = s.slots.iter().filter(|x| x.shown).map(|x| x.placement.bounds()).collect();
        (key, boxes, runtime::render_radius(w, st), if st.max_faces == 0 { usize::MAX } else { st.max_faces })
    });
    let around = (me.map(|v| v >> 4), radius);
    let work = mesh(|m| {
        if m.key != Some(key) {
            m.reset();
            m.key = Some(key);
        }
        m.visible = true;
        m.tick += 1;
        if m.around != Some(around) || m.tick % CHOOSE_EVERY == 0 {
            m.around = Some(around);
            let mut set = HashSet::new();
            for (lo, hi) in &boxes {
                boxes_of(*lo, *hi, me, radius, &mut set);
            }
            let gone: Vec<Section> = m.built.keys().filter(|k| !set.contains(*k)).copied().collect();
            for k in gone {
                m.forget(k);
            }
            m.dirty.retain(|k| set.contains(k));
            m.wanted = nearest_first(set, me);
            m.pending = true;
        }
        if !m.pending {
            return Vec::new();
        }
        let todo: Vec<Section> = m.wanted.iter().filter(|k| m.dirty.contains(*k) || !m.built.contains_key(*k)).copied().collect();
        m.todo = todo.len();
        m.pending = !todo.is_empty();
        todo
    });
    for (i, &k) in work.iter().enumerate() {
        if mesh(|m| m.faces >= limit && !m.built.contains_key(&k)) {
            runtime::with(|s| s.printer_note = crate::tr!("overlay.full", crate::settings::faces_text(limit)));
            // Until something changes there is no more room.
            mesh(|m| m.pending = false);
            break;
        }
        let built = build_section(w, k);
        mesh(|m| {
            m.forget(k);
            m.dirty.remove(&k);
            m.faces += built.faces;
            m.copies += built.copies.iter().map(|(_, c)| c.len()).sum::<usize>();
            m.built.insert(k, built);
            m.todo = work.len() - i - 1;
        });
        if start.elapsed() > MESH_BUDGET {
            break;
        }
    }
}

/// Whether `state` is a full opaque cube, cached.
fn solid(w: &World<'_>, state: StateId) -> bool {
    if let Some(c) = mesh(|m| m.solid.get(&state).copied()) {
        return c;
    }
    let c = w.host.block_states().is_solid_render(state) == Some(true);
    mesh(|m| m.solid.insert(state, c));
    c
}

fn white(w: &World<'_>) -> Option<ModelRef> {
    if let Some(m) = mesh(|m| m.white) {
        return Some(m);
    }
    let model = w.host.render_assets().model(&Identifier::parse(BOX).ok()?).ok()?;
    mesh(|m| m.white = Some(model));
    Some(model)
}

fn look(w: &World<'_>, state: StateId, fluid: u8) -> Arc<Look> {
    if let Some(l) = mesh(|m| m.looks.get(&state).cloned()) {
        return l;
    }
    let look = Arc::new(make_look(w, state, fluid));
    mesh(|m| m.looks.insert(state, look.clone()));
    look
}

fn make_look(w: &World<'_>, state: StateId, fluid: u8) -> Look {
    if fluid != 0 {
        return Look { model: None, boxes: vec![[0.0, 0.0, 0.0, 1.0, 0.875, 1.0]], rgb: if fluid == 1 { WATER } else { LAVA } };
    }
    let blocks = w.host.block_states();
    // Blocks the game draws as entities (chests, signs, banners...) have a model with no faces.
    let empty = blocks.has_block_entity(state) == Some(true)
        && matches!(w.host.block_sprites(&[state]).as_slice(), [Some(s)] if s.sides.iter().all(Vec::is_empty));
    let mut ids = mesh(|m| m.ids.take());
    let id = ids.get_or_insert_with(|| StateIds::read(w.host)).as_ref().and_then(|ids| ids.of(state));
    mesh(|m| m.ids = ids);
    let model = id.filter(|_| !empty).and_then(|id| w.host.render_assets().block_state_model(id).ok());
    let color = blocks.map_color(state).filter(|&c| c != 0);
    let rgb = color.and_then(|c| w.host.map_palette().get(usize::from(c)).copied()).unwrap_or(NO_COLOR) & 0xFF_FFFF;
    let mut boxes: Vec<[f32; 6]> = w.host.state_outline(state).unwrap_or_default().iter().map(|b| b.map(|v| v as f32)).collect();
    if boxes.is_empty() {
        boxes.push([0.2, 0.2, 0.2, 0.8, 0.8, 0.8]);
    }
    Look { model, boxes, rgb }
}

/// The white cube from `lo` to `hi` (from the block `base` on) in `argb`, without the faces `hidden`.
fn boxed(base: [i32; 3], lo: [f32; 3], hi: [f32; 3], argb: u32, hidden: u8) -> ModelInstance {
    let s = [0, 1, 2].map(|i| (hi[i] - lo[i]).max(0.005));
    let transform = [s[0], 0.0, 0.0, lo[0], 0.0, s[1], 0.0, lo[1], 0.0, 0.0, s[2], lo[2]];
    ModelInstance::new(base.map(f64::from), transform, u32::MAX, LightCoords::FULL_BRIGHT, Overlay::NONE).with_color(argb).with_hidden_faces(hidden)
}

/// One merged face, `off` blocks out from the blocks it covers.
fn face(base: [i32; 3], r: &Rect, off: f32) -> ModelInstance {
    let mut lo = [0, 1, 2].map(|i| (r.lo[i] - base[i]) as f32);
    let mut hi = [0, 1, 2].map(|i| (r.hi[i] - base[i]) as f32);
    for i in 0..3 {
        match SIDES[r.side][i] {
            1 => hi[i] += off,
            -1 => lo[i] -= off,
            _ => {}
        }
    }
    boxed(base, lo, hi, r.argb, !(1 << r.side) & 0x3F)
}

/// What a cell shows, as far as it hides a neighbour's face.
const UNKNOWN: u8 = 255;
const NOTHING: u8 = 0;
/// A full cube, a ghost's or the world's.
const CUBE: u8 = 1;
// 2 and 3: a ghost's water and lava.

/// The overlay of section `k`: ghosts of missing blocks (without the faces between two cubes),
/// boxes for the rest.
fn build_section(w: &World<'_>, k: Section) -> Built {
    let mut models: HashMap<ModelRef, Vec<ModelInstance>> = HashMap::new();
    let mut boxes: Vec<ModelInstance> = Vec::new();
    let base = k.map(|v| v * 16);
    let mut overlay = vec![None::<u32>; 4096];
    runtime::with(|s| {
        let Some((lo, hi)) = s.shown_bounds() else { return };
        let alpha = (s.settings.alpha.clamp(0.05, 1.0) * 255.0) as u32;
        let (mode, show_extra, show_wrong, hide_fluids) = (s.settings.mode, s.settings.show_extra, s.settings.show_wrong, s.settings.hide_fluids);
        let layer = s.layer;
        let a = [0, 1, 2].map(|i| base[i].max(lo[i]));
        let b = [0, 1, 2].map(|i| (base[i] + 15).min(hi[i]));
        let cell = |p: [i32; 3]| {
            let l = [0, 1, 2].map(|i| (p[i] - base[i] + 1) as usize);
            (l[1] * 18 + l[2]) * 18 + l[0]
        };
        let mut shows = vec![UNKNOWN; 18 * 18 * 18];
        let class = |status: Status, res: &Resolved| -> u8 {
            match res.id {
                Some(id) if mode == Mode::Ghost && status == Status::Missing => {
                    if solid(w, id) {
                        CUBE
                    } else if res.fluid != 0 && !hide_fluids {
                        1 + res.fluid
                    } else {
                        NOTHING
                    }
                }
                _ => NOTHING,
            }
        };
        let mut ghosts: Vec<([i32; 3], Resolved, u8)> = Vec::new();
        for y in a[1]..=b[1] {
            if !layer.contains(y) {
                continue;
            }
            for z in a[2]..=b[2] {
                for x in a[0]..=b[0] {
                    let p = [x, y, z];
                    let Some((status, _, res)) = runtime::quick_status(w, s, p) else { continue };
                    if hide_fluids && res.fluid != 0 {
                        continue;
                    }
                    let argb = match status {
                        Status::Missing if mode == Mode::Ghost && res.id.is_some() => {
                            let own = class(status, &res);
                            shows[cell(p)] = own;
                            ghosts.push((p, res, own));
                            continue;
                        }
                        Status::Missing => {
                            let at = [0, 1, 2].map(|i| (p[i] - base[i]) as f32);
                            boxes.push(boxed(base, at.map(|v| v + 0.2), at.map(|v| v + 0.8), status.overlay_argb() | 0x6000_0000, 0));
                            continue;
                        }
                        Status::Extra if show_extra => status.overlay_argb(),
                        Status::WrongBlock | Status::WrongState if show_wrong => status.overlay_argb(),
                        _ => continue,
                    };
                    overlay[merge::cell([0, 1, 2].map(|i| (p[i] - base[i]) as usize))] = Some(argb);
                }
            }
        }
        for (p, res, own) in ghosts {
            let Some(id) = res.id else { continue };
            let mut hidden = 0u8;
            for (bit, side) in SIDES.iter().enumerate() {
                let n = [0, 1, 2].map(|i| p[i] + side[i]);
                let c = cell(n);
                if shows[c] == UNKNOWN {
                    let ghost = if layer.contains(n[1]) {
                        runtime::quick_status(w, s, n).map_or(NOTHING, |(st, _, res)| class(st, &res))
                    } else {
                        NOTHING
                    };
                    shows[c] = if ghost == NOTHING && w.block(n).is_some_and(|b| solid(w, b)) { CUBE } else { ghost };
                }
                if shows[c] == CUBE || (own > CUBE && shows[c] == own) {
                    hidden |= 1 << bit;
                }
            }
            // Walled in on every side: nothing of a cube (or a fluid) shows.
            if own != NOTHING && hidden == 0x3F {
                continue;
            }
            let look = look(w, id, res.fluid);
            match look.model {
                // Opaque, they take the game's fast path, which keeps every face.
                Some(model) => models.entry(model).or_default().push(
                    ModelInstance::at(p.map(f64::from), u32::MAX)
                        .with_color(alpha << 24 | 0xFF_FFFF)
                        .with_hidden_faces(if alpha == 255 { 0 } else { hidden }),
                ),
                None => {
                    let at = [0, 1, 2].map(|i| (p[i] - base[i]) as f32);
                    for b in &look.boxes {
                        let from = [0, 1, 2].map(|i| at[i] + b[i]);
                        let mut to = [0, 1, 2].map(|i| at[i] + b[i + 3]);
                        if res.fluid != 0 && hidden & 2 != 0 {
                            to[1] = at[1] + 1.0;
                        }
                        boxes.push(boxed(base, from, to, alpha << 24 | look.rgb, if own > CUBE { hidden } else { 0 }));
                    }
                }
            }
        }
    });
    boxes.extend(merge::rects(base, &overlay).iter().map(|r| face(base, r, 0.004)));
    let mut copies: Vec<_> = models.into_iter().collect();
    if let Some(white) = white(w).filter(|_| !boxes.is_empty()) {
        copies.push((white, boxes));
    }
    let faces = copies.iter().flat_map(|(_, c)| c).map(|c| 6 - (c.hidden_faces & 0x3F).count_ones() as usize).sum();
    Built { copies, faces }
}

// ---------------------------------------------------------------- highlights

/// Keeps the highlights up to date for the shown placements, however far they reach (the render
/// radius and the face limit don't count here), nearest first.
fn marks_step(w: &World<'_>) {
    let Some(me) = w.feet() else { return };
    let start = Instant::now();
    let (key, boxes, radius) = runtime::with(|s| {
        let st = &s.settings;
        let key: MarksKey = (st.highlight_missing, st.highlight_wrong, st.through, s.highlight_item.clone());
        let boxes: Vec<_> = s.slots.iter().filter(|x| x.shown).map(|x| x.placement.bounds()).collect();
        // "See through blocks" alone goes as far as the ghosts do.
        let far = if st.highlight_missing || st.highlight_wrong { i32::MAX / 2 } else { runtime::render_radius(w, st) };
        (key, boxes, far)
    });
    let on = key.0 || key.1 || key.2;
    let work = mesh(|m| {
        let changed = m.marks_key.as_ref() != Some(&key);
        if changed {
            m.marks_key = Some(key);
            m.marks.clear();
            m.marks_dirty.clear();
            m.marks_count = 0;
        }
        if !on {
            m.marks_dirty.clear();
            return Vec::new();
        }
        if changed || m.tick % CHOOSE_EVERY == 0 {
            let mut set = HashSet::new();
            for (lo, hi) in &boxes {
                boxes_of(*lo, *hi, me, radius, &mut set);
            }
            m.marks.retain(|k, _| set.contains(k));
            m.marks_count = m.marks.values().map(Vec::len).sum();
            m.marks_dirty.retain(|k| set.contains(k));
            m.marks_wanted = nearest_first(set, me);
            m.marks_pending = true;
        }
        if !m.marks_pending {
            return Vec::new();
        }
        let todo: Vec<Section> = m.marks_wanted.iter().filter(|k| m.marks_dirty.contains(*k) || !m.marks.contains_key(*k)).copied().collect();
        m.marks_pending = !todo.is_empty();
        todo
    });
    for k in work {
        // The nearest come first, so what doesn't fit is farther than all that is there.
        if mesh(|m| m.marks_count >= MAX_MARKS && !m.marks.contains_key(&k)) {
            mesh(|m| m.marks_pending = false);
            break;
        }
        let rects = build_marks(w, k);
        mesh(|m| {
            m.marks_dirty.remove(&k);
            m.marks_count += rects.len();
            m.marks_count -= m.marks.insert(k, rects).map_or(0, |old| old.len());
        });
        if start.elapsed() > MARKS_BUDGET {
            break;
        }
    }
}

/// The highlights of section `k`, seen through everything. Missing and wrong go by the item wanted
/// there, as the material list counts.
fn build_marks(w: &World<'_>, k: Section) -> Vec<Rect> {
    let base = k.map(|v| v * 16);
    let mut cells = vec![None::<u32>; 4096];
    runtime::with(|s| {
        let Some((lo, hi)) = s.shown_bounds() else { return };
        let st = &s.settings;
        let (missing, wrong, through, hide_fluids) = (st.highlight_missing, st.highlight_wrong, st.through, st.hide_fluids);
        let (show_extra, show_wrong) = (st.show_extra, st.show_wrong);
        let only = s.highlight_item.clone();
        let layer = s.layer;
        let a = [0, 1, 2].map(|i| base[i].max(lo[i]));
        let b = [0, 1, 2].map(|i| (base[i] + 15).min(hi[i]));
        for y in a[1]..=b[1] {
            if !layer.contains(y) {
                continue;
            }
            for z in a[2]..=b[2] {
                for x in a[0]..=b[0] {
                    let p = [x, y, z];
                    let Some((status, at, res)) = runtime::quick_status(w, s, p) else { continue };
                    let (marked, argb) = match status {
                        Status::Missing if missing || through => (missing, 0x33B3E6u32),
                        Status::WrongBlock if wrong || (through && show_wrong) => (wrong, 0xFF3333),
                        Status::WrongState if wrong || (through && show_wrong) => (wrong, 0xFF9010),
                        Status::Extra if through && show_extra => (false, 0xFF4CE6),
                        _ => continue,
                    };
                    if hide_fluids && res.fluid != 0 {
                        continue;
                    }
                    let mut marked = marked;
                    if marked && let Some(only) = &only {
                        let wanted = s.state_of(at).clone();
                        marked = runtime::item_for(w, s, &wanted).as_ref() == Some(only);
                    }
                    if !marked && !through {
                        continue;
                    }
                    let alpha = if marked { 0x8000_0000 } else { 0x4000_0000 };
                    cells[merge::cell([0, 1, 2].map(|i| (p[i] - base[i]) as usize))] = Some(alpha | argb);
                }
            }
        }
    });
    merge::rects(base, &cells)
}

// ---------------------------------------------------------------- frames

/// The frames: around the placements (the selected one bright, cyan or orange when locked, the
/// other shown ones faint), the area selection (corner 1 red, corner 2 blue, as Litematica marks
/// them; yellow edges when the tool has the whole box picked) and the chunks a save waits for.
fn frames_step(w: &World<'_>) {
    let tool = runtime::tool_held(w);
    let mut lines = Vec::new();
    let mut corners = Vec::new();
    runtime::with(|s| {
        let depth = if s.settings.through { WorldDepth::ThroughWalls } else { WorldDepth::Tested };
        if s.settings.placement_boxes {
            for (i, x) in s.slots.iter().enumerate().filter(|(i, x)| x.shown || *i == s.selected) {
                let (lo, hi) = x.placement.bounds();
                let (argb, width) = match (i == s.selected, x.locked) {
                    (true, false) => (0xE055_FFFF, 3.0),
                    (true, true) => (0xE0FF_AA00, 3.0),
                    (false, _) => (0x70C0_C0C0, 2.0),
                };
                frame(&mut lines, lo, hi, argb, width, depth);
            }
        }
        let grab = tool.then_some(s.grab);
        for (i, (corner, argb)) in [(s.area[0], 0x80FF_3030u32), (s.area[1], 0x8030_60FF)].into_iter().enumerate() {
            if let Some(c) = corner {
                let (argb, out) = if grab == Some(Grab::Corner(i)) { (argb | 0xD000_0000, 0.04) } else { (argb, 0.01) };
                let (lo, hi) = (c.map(|v| f64::from(v) - out), c.map(|v| f64::from(v) + 1.0 + out));
                corners.extend((0..6).map(|side| WorldQuad::new(side_corners(lo, hi, side), argb, depth)));
            }
        }
        if let [Some(a), Some(b)] = s.area {
            let edge = if grab == Some(Grab::Box) { 0xE0FF_FF55 } else { 0xE0FF_FFFF };
            frame(&mut lines, [0, 1, 2].map(|i| a[i].min(b[i])), [0, 1, 2].map(|i| a[i].max(b[i])), edge, 2.5, depth);
        }
        if let Some(job) = &s.save {
            for (cx, cz) in job.unloaded.iter().take(SAVE_FRAMES).copied() {
                let a = [(cx * 16).max(job.lo[0]), job.lo[1], (cz * 16).max(job.lo[2])];
                let b = [(cx * 16 + 15).min(job.hi[0]), job.hi[1], (cz * 16 + 15).min(job.hi[2])];
                frame(&mut lines, a, b, 0xE0FF_8800, 3.0, depth);
            }
        }
    });
    mesh(|m| {
        m.lines = lines;
        m.corners = corners;
    });
}

/// The twelve edges of the box of blocks from `lo` to `hi`.
fn frame(out: &mut Vec<WorldLine>, lo: [i32; 3], hi: [i32; 3], argb: u32, width: f32, depth: WorldDepth) {
    // A hair out, so the edges don't lie in the blocks' own faces.
    let ends = [lo.map(|v| f64::from(v) - 0.005), hi.map(|v| f64::from(v) + 1.005)];
    for axis in 0..3 {
        let (u, v) = ((axis + 1) % 3, (axis + 2) % 3);
        for (a, b) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
            let point = |end: usize| {
                let mut p = [0.0; 3];
                (p[axis], p[u], p[v]) = (ends[end][axis], ends[a][u], ends[b][v]);
                p
            };
            out.push(WorldLine::new(point(0), point(1), argb, width, depth));
        }
    }
}

/// The corners of side `side` (`SIDES`) of a box, counter-clockwise seen from outside.
fn side_corners(lo: [f64; 3], hi: [f64; 3], side: usize) -> [[f64; 3]; 4] {
    let ([x0, y0, z0], [x1, y1, z1]) = (lo, hi);
    match side {
        0 => [[x0, y0, z1], [x0, y0, z0], [x1, y0, z0], [x1, y0, z1]],
        1 => [[x0, y1, z0], [x0, y1, z1], [x1, y1, z1], [x1, y1, z0]],
        2 => [[x1, y1, z0], [x1, y0, z0], [x0, y0, z0], [x0, y1, z0]],
        3 => [[x0, y1, z1], [x0, y0, z1], [x1, y0, z1], [x1, y1, z1]],
        4 => [[x0, y1, z0], [x0, y0, z0], [x0, y0, z1], [x0, y1, z1]],
        _ => [[x1, y1, z1], [x1, y0, z1], [x1, y0, z0], [x1, y1, z0]],
    }
}

// ---------------------------------------------------------------- drawing

/// Every frame, for each view: what is built, nearest first, until the view's budget is spent.
pub fn draw(_host: &dyn ClientHost, camera: [f64; 3], draw: &mut dyn WorldDrawContext) {
    let m = lock();
    let Some(m) = m.as_ref().filter(|m| m.visible) else { return };
    let limit = draw.usage().instances_capacity.saturating_sub(COPIES_LEFT);
    'sections: for (model, copies) in m.wanted.iter().filter_map(|k| m.built.get(k)).flat_map(|b| &b.copies) {
        for copies in copies.chunks(4096) {
            if draw.usage().instances_used >= limit {
                break 'sections;
            }
            if let Err(InstanceError::CapacityExceeded) = draw.draw_model_instances(*model, copies) {
                break 'sections;
            }
        }
    }
    let usage = draw.usage();
    let mut quads = m.corners.clone();
    let room = (usage.quad_capacity.saturating_sub(usage.quads + QUADS_LEFT)) as usize;
    'marks: for r in m.marks_wanted.iter().filter_map(|k| m.marks.get(k)).flatten() {
        // Only the faces turned to the camera, so a block's far side doesn't darken it.
        let axis = SIDES[r.side].iter().position(|&v| v != 0).unwrap_or(1);
        let front = if SIDES[r.side][axis] > 0 { camera[axis] > f64::from(r.hi[axis]) } else { camera[axis] < f64::from(r.lo[axis]) };
        if !front {
            continue;
        }
        if quads.len() >= room {
            break 'marks;
        }
        quads.push(WorldQuad::new(side_corners(r.lo.map(f64::from), r.hi.map(f64::from), r.side), r.argb, WorldDepth::ThroughWalls));
    }
    quads.truncate(room);
    if !quads.is_empty() {
        let _ = draw.quads(&quads);
    }
    let room = (usage.line_capacity.saturating_sub(usage.lines + LINES_LEFT)) as usize;
    // Whole boxes only: twelve lines each.
    let lines = &m.lines[..m.lines.len().min(room / 12 * 12)];
    if !lines.is_empty() {
        let _ = draw.lines(lines);
    }
}
