//! Disk usage view: what is taking up space on a volume.
//!
//! The left side lists the current folder's contents, largest first; the right
//! side is a treemap in which every rectangle's area is proportional to the
//! space it uses, nested folder inside folder.
//!
//! All the numbers come from a [`SpaceIndex`] snapshot, which the engine
//! derives from the file index (sizes are read from the NTFS MFT at indexing
//! time, so there is no directory walk here at all).

use crate::app::{format_number, format_size, GlintApp};
use crossbeam_channel::{bounded, Receiver};
use eframe::egui::{self, Color32, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use glint_core::{FlatEngine, SearchEngine, SizeMetric, SpaceIndex, VolumeId};
use std::sync::Arc;

/// Tiles smaller than this many square points are merged into "other".
const MIN_TILE_AREA: f32 = 20.0;
/// Folders narrower/shorter than this are drawn as one block.
const MIN_SPLIT_SIDE: f32 = 9.0;
const HEADER_HEIGHT: f32 = 15.0;
const NO_NODE: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TileKind {
    /// A folder that is subdivided; its children are drawn on top of it.
    Frame,
    File,
    /// A folder too small to subdivide.
    Folder,
    /// Everything too small to show individually.
    Other,
}

#[derive(Clone, Copy)]
struct Tile {
    rect: Rect,
    node: u32,
    /// For frames: the folder whose contents are laid out inside. Differs
    /// from `node` when a chain of only-child folders (`a\b\c`) is shown as one.
    inner: u32,
    kind: TileKind,
    depth: u8,
    /// Frame has a name strip across its top.
    header: bool,
}

impl Tile {
    fn leaf(rect: Rect, node: u32, kind: TileKind, depth: u8) -> Self {
        Tile { rect, node, inner: node, kind, depth, header: false }
    }
}

/// Smallest header worth drawing: one name character, an ellipsis and a size.
const MIN_HEADER_CHARS: usize = 12;

/// Does a folder of this size get a name strip? As in WizTree, every level
/// can have one; it must be wide enough for a shortened name plus the size,
/// and leave at least two strips' worth of height for the contents.
fn header_fits(rect: Rect, char_width: f32) -> bool {
    rect.width() - 8.0 >= char_width * MIN_HEADER_CHARS as f32 && rect.height() >= HEADER_HEIGHT * 3.0 + 2.0
}

/// Build a header such as `atto\ (28.9 GB)` that fits in `max_chars`.
///
/// The size is always kept; the name gives way. A chain of folders is first
/// reduced to its ends (`atto\…\deps\`), then cut short with an ellipsis.
fn fit_header(names: &[String], size: &str, max_chars: usize) -> Option<String> {
    let size = format!(" ({size})");
    let room = max_chars.checked_sub(size.chars().count())?;
    let join = |parts: &[&str]| parts.iter().map(|n| format!("{n}\\")).collect::<String>();
    let all: Vec<&str> = names.iter().map(String::as_str).collect();

    let mut name = join(&all);
    if name.chars().count() > room && all.len() > 2 {
        name = join(&[all[0], "…", all[all.len() - 1]]);
    }
    if name.chars().count() > room {
        if room < 2 {
            return None;
        }
        name = name.chars().take(room - 1).collect::<String>() + "…";
    }
    Some(name + &size)
}

/// State of the disk usage view.
#[derive(Default)]
pub struct SpaceState {
    /// Volume being shown (defaults to the first indexed volume).
    pub volume: Option<VolumeId>,
    pub metric: SizeMetric,
    index: Option<Arc<SpaceIndex>>,
    /// Folder being shown; `None` is the volume root.
    cwd: Option<u32>,
    selected: Option<u32>,
    pending: Option<Receiver<Option<Arc<SpaceIndex>>>>,
    /// Folder to navigate to once the snapshot is ready.
    goto: Option<String>,
    tiles: Vec<Tile>,
    tiles_key: Option<(u64, Option<u32>, [i32; 4])>,
    /// Entry the treemap's context menu was opened on. The menu must keep
    /// referring to it while open, whatever the pointer is over by then.
    menu_node: Option<u32>,
    /// Whether that menu was showing on the last frame.
    menu_open: bool,
}

impl SpaceState {
    /// Navigate to `path` (as soon as the data is available).
    pub fn open_path(&mut self, path: &str) {
        self.goto = Some(path.to_string());
    }

    fn set_cwd(&mut self, dir: Option<u32>) {
        self.cwd = dir;
        self.selected = None;
        self.menu_node = None;
        self.tiles_key = None;
    }

    /// Make sure a snapshot matching the engine's current contents exists or
    /// is being built. Building happens on a worker thread.
    fn refresh(&mut self, engine: &Arc<FlatEngine>, ctx: &egui::Context) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(fresh) => {
                    self.pending = None;
                    // Node ids are per-snapshot: carry the location over by path.
                    let here = self
                        .goto
                        .take()
                        .or_else(|| self.index.as_ref().zip(self.cwd).map(|(i, d)| i.path(d)));
                    self.index = fresh;
                    let dir = here.and_then(|p| self.index.as_ref()?.find_dir(&p)).flatten();
                    self.set_cwd(dir);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => return,
                Err(_) => self.pending = None,
            }
        }

        let volumes = engine.volume_states();
        if !volumes.iter().any(|v| Some(&v.info.id) == self.volume.as_ref()) {
            self.volume = volumes.first().map(|v| v.info.id.clone());
        }
        let Some(volume) = self.volume.clone() else {
            self.index = None;
            return;
        };

        let current = self.index.as_ref().is_some_and(|i| {
            i.generation == engine.generation() && i.metric == self.metric && i.volume.id == volume
        });
        if current {
            if let Some(path) = self.goto.take() {
                let dir = self.index.as_ref().and_then(|i| i.find_dir(&path)).flatten();
                self.set_cwd(dir);
            }
            return;
        }

        let (tx, rx) = bounded(1);
        let (engine, metric, ctx) = (Arc::clone(engine), self.metric, ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(engine.space_index(&volume, metric));
            ctx.request_repaint();
        });
        self.pending = Some(rx);
    }
}

// ---------------------------------------------------------------------------
// Treemap layout
// ---------------------------------------------------------------------------

/// Squarified treemap (Bruls, Huizing, van Wijk): place `items`, given as
/// `(id, area)` in descending order, into `rect`, keeping tiles close to square.
fn squarify(items: &[(u32, f32)], mut rect: Rect, out: &mut Vec<(u32, Rect)>) {
    let mut i = 0;
    while i < items.len() {
        let (w, h) = (rect.width(), rect.height());
        if w <= 0.0 || h <= 0.0 {
            break;
        }
        let short = w.min(h);

        // Grow the row while doing so improves its worst aspect ratio.
        let (mut sum, mut min, mut max, mut best) = (0.0f32, f32::MAX, 0.0f32, f32::MAX);
        let mut j = i;
        while j < items.len() {
            let a = items[j].1.max(1e-6);
            let (s, mn, mx) = (sum + a, min.min(a), max.max(a));
            let worst = (short * short * mx / (s * s)).max(s * s / (short * short * mn));
            if j > i && worst > best {
                break;
            }
            (sum, min, max, best) = (s, mn, mx, worst);
            j += 1;
        }

        // Lay the row out along the short side of the remaining rectangle.
        let thick = (sum / short).min(w.max(h));
        let mut off = 0.0;
        for &(id, a) in &items[i..j] {
            let len = a.max(1e-6) / thick;
            let r = if w >= h {
                Rect::from_min_size(Pos2::new(rect.min.x, rect.min.y + off), Vec2::new(thick, len))
            } else {
                Rect::from_min_size(Pos2::new(rect.min.x + off, rect.min.y), Vec2::new(len, thick))
            };
            out.push((id, r.intersect(rect)));
            off += len;
        }
        if w >= h {
            rect.min.x += thick;
        } else {
            rect.min.y += thick;
        }
        i = j;
    }
}

fn place(idx: &SpaceIndex, entries: &[u32], total: u64, rect: Rect, depth: u8, char_width: f32, out: &mut Vec<Tile>) {
    if total == 0 || rect.width() < 1.0 || rect.height() < 1.0 {
        return;
    }
    let scale = rect.area() / total as f32;

    // Entries are sorted largest-first, so everything after the first tile
    // that is too small is too small as well.
    let mut items: Vec<(u32, f32)> = Vec::new();
    let mut shown = 0u64;
    for &e in entries {
        let area = idx.total(e) as f32 * scale;
        if area < MIN_TILE_AREA {
            break;
        }
        items.push((e, area));
        shown += idx.total(e);
    }
    let rest = total.saturating_sub(shown) as f32 * scale;
    if rest >= 1.0 {
        items.push((NO_NODE, rest));
    }

    let mut placed = Vec::with_capacity(items.len());
    squarify(&items, rect, &mut placed);

    for (node, r) in placed {
        if node == NO_NODE {
            out.push(Tile::leaf(r, node, TileKind::Other, depth));
        } else if !idx.is_dir(node) {
            out.push(Tile::leaf(r, node, TileKind::File, depth));
        } else {
            // A folder that is essentially just one subfolder adds nothing by
            // itself: show the chain (`apps\gui\target\`) as one frame with one
            // header instead of a stack of headers eating into the picture.
            // "Essentially" means everything else in the folder would take
            // less room than the header line that merging saves.
            let header = header_fits(r, char_width);
            let strip = if header { r.width() * HEADER_HEIGHT } else { MIN_TILE_AREA };
            let mut content = node;
            for _ in 0..64 {
                let Some(&first) = idx.children(content).first() else { break };
                let total = idx.total(content);
                let rest = total.saturating_sub(idx.total(first));
                if !idx.is_dir(first) || total == 0 || rest as f32 / total as f32 * r.area() >= strip {
                    break;
                }
                content = first;
            }

            let mut inner = r.shrink(1.0);
            if header {
                inner.min.y += HEADER_HEIGHT;
            }
            // Only subdivide if at least the largest child would be visible;
            // otherwise the folder is one solid block.
            let largest = idx.children(content).first().map_or(0, |&c| idx.total(c));
            let visible = idx.total(content) > 0
                && largest as f32 / idx.total(content) as f32 * inner.area() >= MIN_TILE_AREA;
            if r.width() < MIN_SPLIT_SIDE || r.height() < MIN_SPLIT_SIDE || depth >= 40 || !visible {
                out.push(Tile::leaf(r, node, TileKind::Folder, depth));
            } else {
                out.push(Tile { rect: r, node, inner: content, kind: TileKind::Frame, depth, header });
                place(idx, idx.children(content), idx.total(content), inner, depth + 1, char_width, out);
            }
        }
    }
}

/// A stable colour per file extension.
fn extension_color(ext: &str) -> Color32 {
    if ext.is_empty() {
        return Color32::from_gray(120);
    }
    // FNV-1a, spread over the hue circle.
    let mut h: u32 = 0x811C_9DC5;
    for b in ext.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    let hue = (h % 360) as f32 / 360.0;
    let sat = 0.45 + ((h >> 9) % 30) as f32 / 100.0;
    let val = 0.62 + ((h >> 15) % 22) as f32 / 100.0;
    egui::ecolor::Hsva::new(hue, sat, val, 1.0).into()
}

fn truncate_to_width(painter: &egui::Painter, text: &str, font: &egui::FontId, width: f32) -> String {
    // Cheap estimate; exact shaping per tile per frame is not worth it.
    let per_char = painter.ctx().fonts(|f| f.glyph_width(font, 'n')).max(1.0);
    let max = (width / per_char) as usize;
    if text.chars().count() <= max {
        text.to_string()
    } else if max <= 1 {
        String::new()
    } else {
        let mut s: String = text.chars().take(max - 1).collect();
        s.push('…');
        s
    }
}

// ---------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------

/// What the user asked for this frame.
enum Action {
    Enter(u32),
    Up,
    Goto(Option<u32>),
    Select(u32),
    Open(u32),
    Reveal(u32),
    Copy(u32),
}

fn reveal_in_explorer(path: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(format!("/select,{}", path)).spawn();
    }
    #[cfg(not(windows))]
    {
        let parent = std::path::Path::new(path).parent().map(|p| p.to_path_buf());
        let _ = open::that(parent.unwrap_or_else(|| path.into()));
    }
}

/// The disk usage view (fills the central area).
pub fn panel(ctx: &egui::Context, app: &mut GlintApp) {
    app.space.refresh(&app.index, ctx);

    egui::CentralPanel::default().show(ctx, |ui| {
        let Some(idx) = app.space.index.clone() else {
            ui.centered_and_justified(|ui| {
                if app.space_syncing() {
                    ui.label(RichText::new("Getting a snapshot from the Glint service...").size(18.0).color(Color32::GRAY));
                } else if app.space.pending.is_some() {
                    ui.label(RichText::new("Adding up folder sizes...").size(18.0).color(Color32::GRAY));
                } else {
                    ui.label(
                        RichText::new("No index yet. Use File > Build Index to scan a drive.")
                            .size(18.0)
                            .color(Color32::GRAY),
                    );
                }
            });
            return;
        };

        let mut action: Option<Action> = None;
        header(ui, app, &idx, &mut action);
        ui.separator();

        if !idx.has_sizes() {
            no_sizes_message(ui, app);
            return;
        }

        // Keyboard: Backspace / Alt+Up goes to the parent folder.
        if !ctx.wants_keyboard_input()
            && ui.input(|i| {
                i.key_pressed(egui::Key::Backspace) || (i.modifiers.alt && i.key_pressed(egui::Key::ArrowUp))
            })
        {
            action = Some(Action::Up);
        }

        let full = ui.available_rect_before_wrap();
        let list_width = (full.width() * 0.36).clamp(260.0, 520.0);
        let list_rect = Rect::from_min_size(full.min, Vec2::new(list_width, full.height()));
        let map_rect = Rect::from_min_max(Pos2::new(list_rect.max.x + 6.0, full.min.y), full.max);

        let mut list_ui = ui.new_child(egui::UiBuilder::new().max_rect(list_rect));
        list(&mut list_ui, &app.space, &idx, &mut action);

        let mut map_ui = ui.new_child(egui::UiBuilder::new().max_rect(map_rect));
        treemap(&mut map_ui, &mut app.space, &idx, &mut action);
        ui.allocate_rect(full, Sense::hover());

        match action {
            Some(Action::Enter(node)) if idx.is_dir(node) => app.space.set_cwd(Some(node)),
            Some(Action::Enter(node)) | Some(Action::Open(node)) => {
                let _ = open::that(idx.path(node));
            }
            Some(Action::Up) => {
                if let Some(cwd) = app.space.cwd {
                    app.space.set_cwd(idx.parent(cwd));
                    app.space.selected = Some(cwd);
                }
            }
            Some(Action::Goto(dir)) => app.space.set_cwd(dir),
            Some(Action::Select(node)) => {
                app.space.selected = Some(node);
                app.status_message = format!(
                    "{}  -  {}{}",
                    idx.path(node),
                    format_size(idx.total(node)),
                    if idx.is_dir(node) {
                        format!(" in {} files", format_number(idx.files(node) as usize))
                    } else {
                        String::new()
                    }
                );
            }
            Some(Action::Reveal(node)) => reveal_in_explorer(&idx.path(node)),
            Some(Action::Copy(node)) => {
                let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(idx.path(node))).is_ok();
                app.status_message =
                    if ok { "Path copied to clipboard".into() } else { "Failed to copy path".into() };
            }
            None => {}
        }
    });
}

fn no_sizes_message(ui: &mut egui::Ui, app: &mut GlintApp) {
    ui.add_space(40.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new("No file sizes in the index yet").size(18.0));
        ui.add_space(8.0);
        ui.label("Glint reads file sizes directly from the NTFS Master File Table,");
        ui.label("which Windows only allows for programs running as Administrator.");
        ui.add_space(8.0);
        if crate::service::is_elevated() {
            ui.label("Rebuild the index to collect them (it takes a few seconds).");
        } else {
            ui.label("Restart Glint as Administrator, then rebuild the index.");
        }
        ui.add_space(12.0);
        if ui.button("Build Index...").clicked() {
            app.show_index_builder = true;
        }
    });
}

fn header(ui: &mut egui::Ui, app: &mut GlintApp, idx: &SpaceIndex, action: &mut Option<Action>) {
    ui.horizontal(|ui| {
        // Volume picker (only when there is a choice).
        let volumes = app.index.volume_states();
        if volumes.len() > 1 {
            egui::ComboBox::from_id_salt("space_volume")
                .selected_text(idx.mount())
                .show_ui(ui, |ui| {
                    for v in &volumes {
                        let label = match &v.info.label {
                            Some(l) => format!("{} ({})", v.info.mount_point, l),
                            None => v.info.mount_point.clone(),
                        };
                        if ui
                            .selectable_label(Some(&v.info.id) == app.space.volume.as_ref(), label)
                            .clicked()
                        {
                            app.space.volume = Some(v.info.id.clone());
                            app.space.set_cwd(None);
                        }
                    }
                });
        }

        if app.remote.is_some()
            && ui
                .add_enabled(!app.space_syncing(), egui::Button::new("⟳"))
                .on_hover_text("Refresh from the Glint service (F5)")
                .clicked()
        {
            app.space_loaded = false;
        }

        if ui
            .add_enabled(app.space.cwd.is_some(), egui::Button::new("⬆ Up"))
            .on_hover_text("Parent folder (Backspace)")
            .clicked()
        {
            *action = Some(Action::Up);
        }

        // Breadcrumb: every ancestor is a link.
        let mut chain = Vec::new();
        let mut cur = app.space.cwd;
        while let Some(d) = cur {
            chain.push(d);
            cur = idx.parent(d);
        }
        if ui.link(RichText::new(idx.mount()).strong()).clicked() {
            *action = Some(Action::Goto(None));
        }
        for &d in chain.iter().rev() {
            ui.label(RichText::new("›").weak());
            if ui.link(idx.name(d)).clicked() {
                *action = Some(Action::Goto(Some(d)));
            }
        }

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut metric = app.space.metric;
            egui::ComboBox::from_id_salt("space_metric")
                .selected_text(match metric {
                    SizeMetric::Allocated => "Size on disk",
                    SizeMetric::Logical => "File size",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut metric, SizeMetric::Allocated, "Size on disk")
                        .on_hover_text("Space actually allocated (compressed, sparse and cloud-only files count for what they occupy)");
                    ui.selectable_value(&mut metric, SizeMetric::Logical, "File size")
                        .on_hover_text("Logical length of each file");
                });
            app.space.metric = metric;

            // Say as much as fits next to the breadcrumb, never on top of it.
            let here = idx.total_of(app.space.cwd);
            let brief = format_size(here);
            let mut full = format!(
                "{} in {} files",
                brief,
                format_number(app.space.cwd.map_or(idx.file_count, |d| idx.files(d) as u64) as usize)
            );
            if let (Some(total), Some(free)) = (idx.volume.total_bytes, idx.volume.free_bytes) {
                full.push_str(&format!("   •   {} free of {}", format_size(free), format_size(total)));
            }
            let font = egui::TextStyle::Body.resolve(ui.style());
            let width = |text: &str| {
                ui.fonts(|f| f.layout_no_wrap(text.to_string(), font.clone(), Color32::GRAY).size().x) + 12.0
            };
            let room = ui.available_width();
            if width(&full) <= room {
                ui.label(RichText::new(full).color(Color32::GRAY));
            } else if width(&brief) <= room {
                ui.label(RichText::new(brief).color(Color32::GRAY)).on_hover_text(full);
            }
            if app.space.pending.is_some() || app.space_syncing() {
                ui.add(egui::Spinner::new());
            }
        });
    });
}

/// Attach the entry context menu to `response`. Returns whether it is open.
fn context_menu(response: &egui::Response, idx: &SpaceIndex, node: u32, action: &mut Option<Action>) -> bool {
    response.context_menu(|ui| {
        if idx.is_dir(node) {
            if ui.button("Zoom into this folder").clicked() {
                *action = Some(Action::Goto(Some(node)));
                ui.close_menu();
            }
        } else if let Some(parent) = idx.parent(node) {
            if ui.button("Zoom into containing folder").clicked() {
                *action = Some(Action::Goto(Some(parent)));
                ui.close_menu();
            }
        }
        if ui.button("Open").clicked() {
            *action = Some(Action::Open(node));
            ui.close_menu();
        }
        if ui.button("Show in Explorer").clicked() {
            *action = Some(Action::Reveal(node));
            ui.close_menu();
        }
        if ui.button("Copy Path").clicked() {
            *action = Some(Action::Copy(node));
            ui.close_menu();
        }
    });
    // Note: the value `context_menu` returns says nothing about whether the
    // menu is open (in egui 0.30 it is `Some` only on the frame it closes).
    response.context_menu_opened()
}

/// The child of the current folder that contains `node` (or is it).
fn top_level_of(idx: &SpaceIndex, cwd: Option<u32>, node: u32) -> u32 {
    let mut cur = node;
    for _ in 0..512 {
        match idx.parent(cur) {
            p if p == cwd => return cur,
            Some(p) => cur = p,
            None => return cur,
        }
    }
    cur
}

fn list(ui: &mut egui::Ui, state: &SpaceState, idx: &SpaceIndex, action: &mut Option<Action>) {
    let entries = idx.entries(state.cwd);
    let total = idx.total_of(state.cwd).max(1);
    let row_height = 22.0;
    let selected_top = state.selected.map(|s| top_level_of(idx, state.cwd, s));

    egui::ScrollArea::vertical()
        .id_salt("space_list")
        .auto_shrink([false, false])
        .show_rows(ui, row_height, entries.len(), |ui, rows| {
            for row in rows {
                let node = entries[row];
                let (rect, response) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), row_height), Sense::click());
                if !ui.is_rect_visible(rect) {
                    continue;
                }
                let is_selected = selected_top == Some(node);
                let painter = ui.painter_at(rect);
                let bg = if is_selected {
                    Color32::from_rgb(0, 90, 170)
                } else if response.hovered() {
                    ui.visuals().widgets.hovered.weak_bg_fill
                } else if row % 2 == 0 {
                    ui.visuals().faint_bg_color
                } else {
                    Color32::TRANSPARENT
                };
                painter.rect_filled(rect, 0.0, bg);

                let size = idx.total(node);
                let frac = size as f32 / total as f32;
                let text = if is_selected { Color32::WHITE } else { ui.visuals().text_color() };
                let weak = if is_selected { Color32::from_gray(220) } else { ui.visuals().weak_text_color() };
                let font = egui::FontId::proportional(13.0);
                let small = egui::FontId::proportional(12.0);

                // Right-aligned columns: share bar, percent, size.
                let bar_w = 64.0;
                let bar = Rect::from_min_size(
                    Pos2::new(rect.max.x - bar_w - 6.0, rect.center().y - 5.0),
                    Vec2::new(bar_w, 10.0),
                );
                painter.rect_filled(bar, 2.0, Color32::from_gray(if ui.visuals().dark_mode { 55 } else { 215 }));
                let fill = Rect::from_min_size(bar.min, Vec2::new(bar_w * frac.clamp(0.0, 1.0), 10.0));
                let fill_color = if idx.is_dir(node) {
                    Color32::from_rgb(230, 170, 60)
                } else {
                    extension_color(&idx.extension(node))
                };
                painter.rect_filled(fill, 2.0, fill_color);
                painter.text(
                    Pos2::new(bar.min.x - 8.0, rect.center().y),
                    egui::Align2::RIGHT_CENTER,
                    format!("{:.1}%", frac * 100.0),
                    small.clone(),
                    weak,
                );
                painter.text(
                    Pos2::new(bar.min.x - 56.0, rect.center().y),
                    egui::Align2::RIGHT_CENTER,
                    format_size(size),
                    small.clone(),
                    text,
                );

                let name_max = (bar.min.x - 56.0 - 70.0 - (rect.min.x + 28.0)).max(20.0);
                let icon = if idx.is_dir(node) { "📁" } else { "📄" };
                painter.text(Pos2::new(rect.min.x + 6.0, rect.center().y), egui::Align2::LEFT_CENTER, icon, font.clone(), text);
                painter.text(
                    Pos2::new(rect.min.x + 28.0, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    truncate_to_width(&painter, &idx.name(node), &font, name_max),
                    font,
                    text,
                );

                if response.double_clicked() {
                    *action = Some(Action::Enter(node));
                } else if response.clicked() {
                    *action = Some(Action::Select(node));
                }
                let response = response.on_hover_ui_at_pointer(|ui| {
                    ui.label(idx.path(node));
                    if idx.is_dir(node) {
                        ui.label(format!("{} in {} files", format_size(size), format_number(idx.files(node) as usize)));
                    } else {
                        ui.label(format_size(size));
                    }
                });
                context_menu(&response, idx, node, action);
            }
        });
}

fn treemap(ui: &mut egui::Ui, state: &mut SpaceState, idx: &SpaceIndex, action: &mut Option<Action>) {
    let (response, painter) = ui.allocate_painter(ui.available_size(), Sense::click());
    let rect = response.rect;
    let dark = ui.visuals().dark_mode;
    painter.rect_filled(rect, 0.0, if dark { Color32::from_gray(18) } else { Color32::from_gray(225) });

    // Layout only changes when the folder, the data or the size changes.
    let key = (
        idx.generation ^ ((idx.metric == SizeMetric::Logical) as u64) << 63,
        state.cwd,
        [rect.min.x as i32, rect.min.y as i32, rect.width() as i32, rect.height() as i32],
    );
    let header_font = egui::FontId::proportional(11.5);
    let label_font = egui::FontId::proportional(11.0);
    let char_width = painter.ctx().fonts(|f| f.glyph_width(&header_font, 'n')).max(1.0);
    if state.tiles_key != Some(key) {
        state.tiles.clear();
        place(idx, idx.entries(state.cwd), idx.total_of(state.cwd), rect, 0, char_width, &mut state.tiles);
        state.tiles_key = Some(key);
    }

    let frame_fill = if dark { Color32::from_gray(34) } else { Color32::from_gray(200) };

    for t in &state.tiles {
        match t.kind {
            TileKind::Frame => {
                painter.rect_filled(t.rect, 0.0, frame_fill);
                if !t.header {
                    continue;
                }
                // Names from the frame's folder down to the one whose
                // contents it shows (more than one for a merged chain).
                let mut names = vec![idx.name(t.inner).into_owned()];
                let mut cur = t.inner;
                while cur != t.node && names.len() < 64 {
                    let Some(parent) = idx.parent(cur) else { break };
                    names.push(idx.name(parent).into_owned());
                    cur = parent;
                }
                names.reverse();
                let max_chars = ((t.rect.width() - 8.0) / char_width) as usize;
                if let Some(label) = fit_header(&names, &format_size(idx.total(t.node)), max_chars) {
                    painter.with_clip_rect(t.rect).text(
                        t.rect.min + Vec2::new(4.0, 1.0),
                        egui::Align2::LEFT_TOP,
                        label,
                        header_font.clone(),
                        if dark { Color32::from_gray(215) } else { Color32::from_gray(30) },
                    );
                }
            }
            TileKind::File | TileKind::Folder | TileKind::Other => {
                let color = match t.kind {
                    TileKind::File => extension_color(&idx.extension(t.node)),
                    TileKind::Folder => Color32::from_rgb(150, 125, 80),
                    _ => Color32::from_rgb(120, 104, 76),
                };
                // A half-point gap on each side reads as a grid line.
                let r = if t.rect.width() > 3.0 && t.rect.height() > 3.0 { t.rect.shrink(0.5) } else { t.rect };
                painter.rect_filled(r, 0.0, color);
                if t.kind == TileKind::File && r.width() > 64.0 && r.height() > 15.0 {
                    let clip = painter.with_clip_rect(r);
                    clip.text(
                        r.min + Vec2::new(3.0, 1.0),
                        egui::Align2::LEFT_TOP,
                        truncate_to_width(&painter, &idx.name(t.node), &label_font, r.width() - 6.0),
                        label_font.clone(),
                        Color32::from_black_alpha(220),
                    );
                    if r.height() > 30.0 {
                        clip.text(
                            r.min + Vec2::new(3.0, 14.0),
                            egui::Align2::LEFT_TOP,
                            format_size(idx.total(t.node)),
                            label_font.clone(),
                            Color32::from_black_alpha(170),
                        );
                    }
                }
            }
        }
    }

    // Selection outline (whichever tile represents the selected entry).
    if let Some(sel) = state.selected {
        if let Some(t) = state.tiles.iter().find(|t| t.node == sel) {
            painter.rect_stroke(t.rect.shrink(1.0), 0.0, Stroke::new(2.0, Color32::from_rgb(255, 220, 60)));
        }
    }

    // Hover: the innermost tile under the pointer.
    let hovered = response.hover_pos().and_then(|pos| {
        state
            .tiles
            .iter()
            .rev()
            .find(|t| t.rect.contains(pos))
            .copied()
    });

    // Context menu. It is anchored to the entry that was right-clicked and
    // has to be shown every frame while open: once the pointer moves onto the
    // menu it is no longer over the map, so nothing here may depend on what is
    // currently hovered (doing so made the menu flicker).
    if response.secondary_clicked() {
        state.menu_node = hovered.map(|t| t.node).filter(|&n| n != NO_NODE);
    }
    if let Some(node) = state.menu_node {
        let open = context_menu(&response, idx, node, action);
        state.menu_open = open;
        if open {
            if let Some(t) = state.tiles.iter().find(|t| t.node == node) {
                painter.rect_stroke(t.rect, 0.0, Stroke::new(1.5, Color32::WHITE));
            }
            return; // no hover highlight or tooltip underneath an open menu
        }
        if !response.secondary_clicked() {
            state.menu_node = None;
        }
    }

    let Some(tile) = hovered else { return };

    let top = if tile.node == NO_NODE { None } else { Some(top_level_of(idx, state.cwd, tile.node)) };
    if let Some(frame) = top.and_then(|n| state.tiles.iter().find(|t| t.node == n)) {
        painter.rect_stroke(frame.rect, 0.0, Stroke::new(1.5, Color32::from_white_alpha(170)));
    }
    painter.rect_stroke(tile.rect, 0.0, Stroke::new(1.5, Color32::WHITE));

    if tile.node == NO_NODE {
        response.on_hover_text_at_pointer("Many small files and folders (zoom in to see them)");
        return;
    }
    let node = tile.node;
    if response.double_clicked() {
        // Zoom one level: into the top-level folder under the pointer.
        if let Some(top) = top.filter(|&n| idx.is_dir(n)) {
            *action = Some(Action::Enter(top));
        }
    } else if response.clicked() {
        *action = Some(Action::Select(node));
    }
    response.on_hover_ui_at_pointer(|ui| {
        ui.label(RichText::new(idx.name(node)).strong());
        ui.label(RichText::new(idx.path(node)).weak().small());
        if idx.is_dir(node) {
            ui.label(format!(
                "{} in {} files",
                format_size(idx.total(node)),
                format_number(idx.files(node) as usize)
            ));
        } else {
            ui.label(format_size(idx.total(node)));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn squarify_fills_the_rectangle_without_overlap() {
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(600.0, 400.0));
        let weights = [60.0, 30.0, 20.0, 20.0, 10.0, 5.0, 3.0, 1.0, 1.0];
        let sum: f32 = weights.iter().sum();
        let items: Vec<(u32, f32)> =
            weights.iter().enumerate().map(|(i, w)| (i as u32, w / sum * rect.area())).collect();
        let mut out = Vec::new();
        squarify(&items, rect, &mut out);

        assert_eq!(out.len(), items.len());
        let mut covered = 0.0;
        for (k, (id, r)) in out.iter().enumerate() {
            assert!(rect.expand(0.01).contains_rect(*r), "tile {id} escapes: {r:?}");
            // Area is proportional to weight.
            assert!((r.area() - items[k].1).abs() < items[k].1 * 0.01 + 1.0, "tile {id} area");
            covered += r.area();
            for (_, other) in &out[k + 1..] {
                let overlap = r.intersect(*other);
                assert!(overlap.width() < 0.01 || overlap.height() < 0.01, "tiles overlap");
            }
        }
        assert!((covered - rect.area()).abs() < rect.area() * 0.001);
        // The point of squarifying: the big tiles are not slivers.
        let (_, first) = out[0];
        assert!(first.aspect_ratio().max(1.0 / first.aspect_ratio()) < 2.5);
    }

    #[test]
    fn header_keeps_the_size_and_shortens_the_name() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Fits: shown in full, WizTree-style.
        assert_eq!(fit_header(&n(&["atto"]), "28.9 GB", 40).unwrap(), "atto\\ (28.9 GB)");
        // Too narrow: the name gives way, the size stays.
        assert_eq!(fit_header(&n(&["symphony_transit"]), "2.0 GB", 18).unwrap(), "symphony… (2.0 GB)");
        assert_eq!(fit_header(&n(&["02_bid_set"]), "649.9 MB", 13).unwrap(), "0… (649.9 MB)");
        // No room for even one character of the name: no header at all.
        assert_eq!(fit_header(&n(&["x"]), "649.9 MB", 11), None);
        assert_eq!(fit_header(&n(&["x"]), "1 B", 2), None);

        // A chain of only-child folders is one header...
        let chain = n(&["atto", "apps", "gui", "src-tauri", "target", "debug"]);
        assert_eq!(
            fit_header(&chain, "23.3 GB", 60).unwrap(),
            "atto\\apps\\gui\\src-tauri\\target\\debug\\ (23.3 GB)"
        );
        // ...reduced to its two ends when space is short...
        assert_eq!(fit_header(&chain, "23.3 GB", 30).unwrap(), "atto\\…\\debug\\ (23.3 GB)");
        // ...and cut further if even that does not fit.
        assert_eq!(fit_header(&chain, "23.3 GB", 18).unwrap(), "atto\\…\\… (23.3 GB)");
        // Every result respects the width it was given.
        for width in 0..70 {
            if let Some(label) = fit_header(&chain, "23.3 GB", width) {
                assert!(label.chars().count() <= width, "{label:?} exceeds {width}");
                assert!(label.ends_with(" (23.3 GB)"));
            }
        }
    }

    #[test]
    fn header_needs_room_for_text_and_contents() {
        let rect = |w, h| Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
        assert!(header_fits(rect(200.0, 100.0), 6.0));
        assert!(!header_fits(rect(60.0, 100.0), 6.0)); // too narrow for name + size
        assert!(!header_fits(rect(200.0, 40.0), 6.0)); // strip would crowd out the contents
        assert!(header_fits(rect(81.0, HEADER_HEIGHT * 3.0 + 2.0), 6.0));
    }

    #[test]
    fn squarify_handles_degenerate_input() {
        let mut out = Vec::new();
        squarify(&[], Rect::from_min_size(Pos2::ZERO, Vec2::new(10.0, 10.0)), &mut out);
        assert!(out.is_empty());
        squarify(&[(1, 5.0)], Rect::from_min_size(Pos2::ZERO, Vec2::ZERO), &mut out);
        assert!(out.is_empty());
        squarify(&[(1, 100.0)], Rect::from_min_size(Pos2::ZERO, Vec2::new(10.0, 10.0)), &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0].1.area() - 100.0).abs() < 0.01);
    }
}

#[cfg(test)]
mod interaction_tests {
    use super::*;
    use glint_core::{FileId, FileRecord, SearchEngine, SizeTable, VolumeInfo};

    fn index() -> Arc<SpaceIndex> {
        let engine = FlatEngine::new();
        let vol = VolumeId::new("V");
        let rec = |id: u64, parent: u64, name: &str, dir: bool| {
            FileRecord::new(FileId::new(id), Some(FileId::new(parent)), vol.clone(), name.into(), format!("C:\\{name}"), dir)
        };
        engine.add_volume_records(
            &VolumeInfo::new(vol.clone(), "C:\\", "NTFS"),
            vec![rec(10, 5, "big.bin", false), rec(11, 5, "dir", true), rec(12, 11, "a.txt", false), rec(13, 11, "b.txt", false)],
        );
        let mut sizes = SizeTable::with_len(20);
        for (id, s) in [(10, 600u64), (12, 250), (13, 150)] {
            sizes.size[id] = s << 20;
            sizes.allocated[id] = s << 20;
        }
        engine.apply_sizes(&vol, &sizes);
        engine.space_index(&vol, SizeMetric::Allocated).unwrap()
    }

    /// Drive the treemap with synthetic pointer events, one frame per call.
    struct Harness {
        ctx: egui::Context,
        state: SpaceState,
        idx: Arc<SpaceIndex>,
        time: f64,
        last_action: Option<Action>,
        shapes: Vec<egui::epaint::ClippedShape>,
    }

    impl Harness {
        fn frame(&mut self, events: Vec<egui::Event>) -> (bool, Option<u32>) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let (state, idx) = (&mut self.state, &self.idx);
            let mut action = None;
            let out = self.ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| treemap(ui, state, idx, &mut action));
            });
            self.shapes = out.shapes;
            if action.is_some() {
                self.last_action = action;
            }
            (self.state.menu_open, self.state.menu_node)
        }

        /// Centre of the text `label` as painted on the last frame.
        fn menu_item_pos(&self, label: &str) -> Option<Pos2> {
            fn find(shape: &egui::Shape, label: &str) -> Option<Pos2> {
                match shape {
                    egui::Shape::Text(t) if t.galley.text() == label => Some(t.visual_bounding_rect().center()),
                    egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, label)),
                    _ => None,
                }
            }
            self.shapes.iter().find_map(|s| find(&s.shape, label))
        }

        fn click(&mut self, pos: Pos2, button: egui::PointerButton) {
            let press = |pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            self.frame(vec![press(true)]);
            self.frame(vec![press(false)]);
        }
    }

    #[test]
    fn context_menu_opens_and_stays_open_while_the_pointer_is_on_it() {
        let mut h = Harness { ctx: egui::Context::default(), state: SpaceState::default(), idx: index(), time: 0.0, last_action: None, shapes: Vec::new() };
        h.frame(vec![]);
        h.frame(vec![]);

        let at = Pos2::new(200.0, 300.0);
        h.click(at, egui::PointerButton::Secondary);
        let (_, node) = h.frame(vec![]);
        let node = node.expect("right-click should target the tile under the pointer");
        assert_eq!(h.idx.name(node), "big.bin");

        // Move onto the menu (it opens at the click position) and stay there.
        for step in 0..30 {
            let pos = at + Vec2::new(12.0 + step as f32 * 0.5, 12.0 + step as f32 * 0.5);
            let (_, n) = h.frame(vec![egui::Event::PointerMoved(pos)]);
            assert_eq!(n, Some(node), "menu lost its target on frame {step}");
            assert!(h.state.menu_open, "menu closed on frame {step}");
        }

        // Choosing an item acts on the entry that was right-clicked, and
        // closes the menu.
        let (open, _) = h.frame(vec![]);
        assert!(open);
        let item = h.menu_item_pos("Copy Path").expect("menu should list Copy Path");
        h.click(item, egui::PointerButton::Primary);
        assert!(matches!(h.last_action, Some(Action::Copy(n)) if n == node), "wrong action");
        let (open, target) = h.frame(vec![]);
        assert!(!open && target.is_none(), "menu should be closed after choosing an item");

        // Clicking elsewhere on the map dismisses a reopened menu.
        h.click(at, egui::PointerButton::Secondary);
        assert!(h.frame(vec![]).0);
        h.click(Pos2::new(700.0, 500.0), egui::PointerButton::Primary);
        assert!(!h.frame(vec![]).0, "menu should close when clicking elsewhere");
    }
}
