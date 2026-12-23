//! UI components for the Glint GUI.

use crate::app::{format_number, format_size, GlintApp, IndexPhase, View};
#[cfg(windows)]
use crate::service::ServiceStatus;
use crate::update::UpdateStatus;
use eframe::egui::{self, Color32, RichText, Sense};

// Local helper function
fn format_volume_size(bytes: u64) -> String {
    format_size(bytes)
}

/// Colours for the title bar and the search row's controls.
struct Palette {
    bar: Color32,
    control: Color32,
    control_hover: Color32,
    selected: Color32,
    selected_text: Color32,
    text: Color32,
    field: Color32,
    field_stroke: Color32,
    icon: Color32,
}

fn palette(visuals: &egui::Visuals) -> Palette {
    if visuals.dark_mode {
        Palette {
            bar: Color32::from_gray(38),
            control: Color32::from_gray(46),
            control_hover: Color32::from_gray(58),
            selected: Color32::from_gray(92),
            selected_text: Color32::WHITE,
            text: Color32::from_gray(175),
            field: Color32::from_gray(44),
            field_stroke: Color32::from_gray(70),
            icon: Color32::from_gray(150),
        }
    } else {
        Palette {
            bar: Color32::from_gray(232),
            control: Color32::from_gray(220),
            control_hover: Color32::from_gray(208),
            selected: Color32::WHITE,
            selected_text: Color32::from_gray(20),
            text: Color32::from_gray(70),
            field: Color32::WHITE,
            field_stroke: Color32::from_gray(200),
            icon: Color32::from_gray(110),
        }
    }
}

const ACCENT: Color32 = Color32::from_rgb(40, 100, 170);

/// The app that shows a file in its folder.
pub fn file_manager() -> &'static str {
    if cfg!(target_os = "macos") {
        "Finder"
    } else if cfg!(windows) {
        "Explorer"
    } else {
        "File Manager"
    }
}

/// A shortcut as this platform writes it (`⌘L` on a Mac, `Ctrl+L` elsewhere).
fn shortcut(ctx: &egui::Context, modifiers: egui::Modifiers, key: egui::Key) -> String {
    ctx.format_shortcut(&egui::KeyboardShortcut::new(modifiers, key))
}

/// The strip at the top of the window: the view switcher and the app menu.
/// On macOS it is the title bar (the window's content runs under it), so it
/// leaves room for the traffic lights and moves the window when dragged.
pub fn title_bar(ctx: &egui::Context, app: &mut GlintApp) {
    let colors = palette(&ctx.style().visuals);
    let lights = if cfg!(target_os = "macos") { 78.0 } else { 10.0 };
    let frame = egui::Frame::none()
        .fill(colors.bar)
        .inner_margin(egui::Margin { left: lights, right: 10.0, top: 0.0, bottom: 0.0 });
    egui::TopBottomPanel::top("title_bar").exact_height(38.0).frame(frame).show(ctx, |ui| {
        // Registered first, so the controls on the bar take precedence.
        if cfg!(target_os = "macos") {
            let bar = ui.interact(ui.max_rect(), ui.id().with("drag"), Sense::click_and_drag());
            if bar.drag_started() {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if bar.double_clicked() {
                let zoomed = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!zoomed));
            }
        }

        ui.horizontal_centered(|ui| {
            ui.label(RichText::new("Glint").strong());
            let views = [(View::Search, "Search"), (View::DiskUsage, "Disk Usage")];
            let centre = ui.max_rect().center().x - segmented_width(ui, &views, 13.0) / 2.0;
            ui.add_space((centre - ui.cursor().min.x).max(0.0));
            segmented(ui, &mut app.view, &views, 26.0, 13.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| app_menu(ui, app));
        });
    });
}

/// The ⚙ menu: everything that used to be in the window's menu bar.
fn app_menu(ui: &mut egui::Ui, app: &mut GlintApp) {
    let ctx = ui.ctx().clone();
    let button = egui::Button::new(RichText::new("⚙").size(15.0)).min_size(egui::vec2(28.0, 26.0));
    egui::menu::menu_custom_button(ui, button, |ui| {
        ui.set_min_width(200.0);
        if ui.button("Build Index...").clicked() {
            app.show_index_builder = true;
            ui.close_menu();
        }
        if ui.add(egui::Button::new("Reload Index").shortcut_text("F5")).clicked() {
            app.reload_index();
            ui.close_menu();
        }
        let settings = shortcut(&ctx, egui::Modifiers::COMMAND, egui::Key::Comma);
        if ui.add(egui::Button::new("Settings...").shortcut_text(settings)).clicked() {
            app.show_settings = true;
            ui.close_menu();
        }
        #[cfg(windows)]
        ui.menu_button("Service", |ui| service_menu(ui, &ctx, app));
        ui.separator();
        if ui.button("About Glint").clicked() {
            app.show_about = true;
            ui.close_menu();
        }
        if ui.button("Quit Glint").clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    });
}

/// Install, start and stop the background service (Windows only).
#[cfg(windows)]
fn service_menu(ui: &mut egui::Ui, ctx: &egui::Context, app: &mut GlintApp) {
    let status = app.service_status;
    let status_text = match status {
        ServiceStatus::NotInstalled => "Not installed",
        ServiceStatus::Stopped => "Stopped",
        ServiceStatus::Running => "Running",
        ServiceStatus::Unknown => "Unknown",
    };
    ui.label(format!("Status: {}", status_text));
    ui.separator();

    let toggle_text = match status {
        ServiceStatus::NotInstalled => "Install & Start Service",
        ServiceStatus::Stopped => "Start Service",
        ServiceStatus::Running => "Stop Service",
        ServiceStatus::Unknown => "Refresh Status",
    };
    if ui.button(toggle_text).clicked() {
        if status == ServiceStatus::Unknown {
            app.refresh_service_status();
        } else {
            app.toggle_service(ctx);
        }
        ui.close_menu();
    }
    if status != ServiceStatus::NotInstalled {
        ui.separator();
        if ui.button("Uninstall Service").clicked() {
            app.service_operation("uninstall", ctx);
            ui.close_menu();
        }
    }
    ui.separator();
    if ui.button("Refresh Status").clicked() {
        app.refresh_service_status();
        ui.close_menu();
    }
}

fn segmented_width<T>(ui: &egui::Ui, options: &[(T, &str)], size: f32) -> f32 {
    let font = egui::FontId::proportional(size);
    let text: f32 = options
        .iter()
        .map(|(_, label)| ui.fonts(|f| f.layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE).size().x))
        .sum();
    text + options.len() as f32 * 24.0 + 4.0
}

/// Mutually exclusive choices in one rounded control; returns whether the
/// choice changed.
fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, options: &[(T, &str)], height: f32, size: f32) -> bool {
    let colors = palette(ui.visuals());
    let font = egui::FontId::proportional(size);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(segmented_width(ui, options, size), height), Sense::hover());
    let painter = ui.painter().clone();
    painter.rect_filled(rect, 7.0, colors.control);
    let mut changed = false;
    let mut x = rect.min.x + 2.0;
    for (option, label) in options {
        let width = ui.fonts(|f| f.layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE).size().x) + 24.0;
        let segment = egui::Rect::from_min_size(egui::pos2(x, rect.min.y + 2.0), egui::vec2(width, height - 4.0));
        let response = ui.interact(segment, ui.id().with(*label), Sense::click());
        let on = *value == *option;
        if on {
            painter.rect_filled(segment, 5.0, colors.selected);
        } else if response.hovered() {
            painter.rect_filled(segment, 5.0, colors.control_hover);
        }
        let color = if on { colors.selected_text } else { colors.text };
        painter.text(segment.center(), egui::Align2::CENTER_CENTER, *label, font.clone(), color);
        if response.clicked() && !on {
            *value = *option;
            changed = true;
        }
        x += width;
    }
    changed
}

/// A small on/off button inside the search field (match case, regex).
fn field_toggle(ui: &mut egui::Ui, on: &mut bool, label: &str, hint: &str) -> bool {
    let colors = palette(ui.visuals());
    let (rect, response) = ui.allocate_exact_size(egui::vec2(28.0, 22.0), Sense::click());
    if *on {
        ui.painter().rect_filled(rect, 4.0, ACCENT);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, 4.0, colors.control_hover);
    }
    let color = if *on { Color32::WHITE } else { colors.icon };
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::monospace(12.0), color);
    let clicked = response.on_hover_text(hint).clicked();
    if clicked {
        *on = !*on;
    }
    clicked
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    All,
    Files,
    Folders,
}

/// The search row: the query field (with clear, match case and regex inside
/// it) and the All / Files / Folders choice.
pub fn top_panel(ctx: &egui::Context, app: &mut GlintApp) {
    let frame = egui::Frame::side_top_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(12.0, 10.0));
    egui::TopBottomPanel::top("search_panel").frame(frame).show(ctx, |ui| {
        ui.horizontal(|ui| {
            let kinds = [(Kind::All, "All"), (Kind::Files, "Files"), (Kind::Folders, "Folders")];
            let field_width = ui.available_width() - segmented_width(ui, &kinds, 13.0) - ui.spacing().item_spacing.x;
            search_field(ui, app, field_width, 36.0);

            let mut kind = if app.search.files_only {
                Kind::Files
            } else if app.search.dirs_only {
                Kind::Folders
            } else {
                Kind::All
            };
            if segmented(ui, &mut kind, &kinds, 36.0, 13.0) {
                app.search.files_only = kind == Kind::Files;
                app.search.dirs_only = kind == Kind::Folders;
                app.search.mark_dirty();
            }
        });
    });
}

fn search_field(ui: &mut egui::Ui, app: &mut GlintApp, width: f32, height: f32) {
    let colors = palette(ui.visuals());
    egui::Frame::none()
        .fill(colors.field)
        .stroke(egui::Stroke::new(1.0_f32, colors.field_stroke))
        .rounding(7.0)
        .inner_margin(egui::Margin::symmetric(10.0, 0.0))
        .show(ui, |ui| {
            ui.set_width(width - 20.0);
            ui.set_height(height - 2.0);
            ui.horizontal_centered(|ui| {
                ui.label(RichText::new("🔍").size(15.0).color(colors.icon));
                let controls = if app.search.query.is_empty() { 70.0 } else { 98.0 };
                let response = ui.add_sized(
                    [ui.available_width() - controls, height - 6.0],
                    egui::TextEdit::singleline(&mut app.search.query)
                        .frame(false)
                        .hint_text("Search files")
                        .font(egui::FontId::proportional(16.0))
                        .vertical_align(egui::Align::Center),
                );
                if response.changed() {
                    app.search.mark_dirty();
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    app.search.search();
                }
                // Searches start as you type; an empty query lists recent files.
                if app.search.should_search() {
                    app.search.search();
                }
                if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::L)) {
                    response.request_focus();
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if field_toggle(ui, &mut app.search.use_regex, ".*", "Regular expression") {
                        app.search.mark_dirty();
                    }
                    if field_toggle(ui, &mut app.search.case_sensitive, "Aa", "Match case") {
                        app.search.mark_dirty();
                    }
                    if !app.search.query.is_empty() {
                        let clear = egui::Label::new(RichText::new("×").size(18.0).color(colors.icon)).sense(Sense::click());
                        if ui.add(clear).on_hover_text("Clear (Esc)").clicked() {
                            app.search.query.clear();
                            app.search.clear();
                        }
                    }
                });
            });
        });
}

/// Bottom status bar.
pub fn bottom_panel(ctx: &egui::Context, app: &mut GlintApp) {
    egui::TopBottomPanel::bottom("bottom_panel")
        .exact_height(24.0)
        .show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                if app.view == View::Search && !app.search.results.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "{} results in {:.1} ms",
                            format_number(app.search.results.len()),
                            app.search.search_time.as_secs_f64() * 1000.0
                        ))
                        .small(),
                    );
                    ui.add_space(8.0);
                }
                ui.label(RichText::new(&app.status_message).small().color(Color32::GRAY));

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    update_status(ctx, ui, app);
                    if app.remote.is_some() {
                        ui.label(RichText::new("● Live").small().color(Color32::from_rgb(90, 200, 110)))
                            .on_hover_text("Connected to the Glint service: the index follows file changes as they happen");
                    } else {
                        ui.label(RichText::new("○ Local index").small().color(Color32::GRAY))
                            .on_hover_text("The Glint service is not running: results reflect the last index build");
                    }
                    if app.view == View::Search {
                        let (cmd, none) = (egui::Modifiers::COMMAND, egui::Modifiers::NONE);
                        let hints = format!(
                            "F5 Reload    {} Focus    {} Open    {} Copy path   ",
                            shortcut(ctx, cmd, egui::Key::L),
                            shortcut(ctx, none, egui::Key::Enter),
                            shortcut(ctx, cmd, egui::Key::C),
                        );
                        ui.label(RichText::new(hints).small().color(Color32::GRAY));
                    }
                });
            });
        });
}

/// The self-update's progress, with a button to restart into a new version.
fn update_status(ctx: &egui::Context, ui: &mut egui::Ui, app: &GlintApp) {
    let Some(updater) = &app.updater else { return };
    match updater.status() {
        UpdateStatus::Idle => {}
        UpdateStatus::Installing(version) => {
            ui.label(RichText::new(format!("Updating to {version}…")).small().color(Color32::GRAY));
            ui.add_space(8.0);
        }
        UpdateStatus::Ready(version) => {
            let restart = ui
                .small_button(format!("Restart to update to {version}"))
                .on_hover_text("The new version is installed and starts when Glint does");
            if restart.clicked() {
                updater.relaunch(ctx);
            }
            ui.add_space(8.0);
        }
    }
}

/// Paint one line of text inside `rect`, cut off with "…" when it doesn't fit.
fn paint_elided(ui: &egui::Ui, rect: egui::Rect, text: &str, font: egui::FontId, color: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(0.0));
    let galley = ui.fonts(|f| f.layout_job(job));
    let top = rect.center().y - galley.size().y / 2.0;
    ui.painter().galley(egui::pos2(rect.left(), top), galley, color);
}

/// Central panel with search results.
pub fn central_panel(ctx: &egui::Context, app: &mut GlintApp) {
    egui::CentralPanel::default().show(ctx, |ui| {
        // Handle keyboard navigation
        if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
            app.search.select_previous();
        }
        if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
            app.search.select_next();
        }
        if ui.input(|i| i.key_pressed(egui::Key::PageUp)) {
            app.search.page_up(20);
        }
        if ui.input(|i| i.key_pressed(egui::Key::PageDown)) {
            app.search.page_down(20);
        }
        if ui.input(|i| i.key_pressed(egui::Key::Home) && i.modifiers.command) {
            app.search.select_first();
        }
        if ui.input(|i| i.key_pressed(egui::Key::End) && i.modifiers.command) {
            app.search.select_last();
        }
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            app.search.open_selected();
        }
        if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::C)) {
            if let Err(e) = app.search.copy_selected_path() {
                app.status_message = format!("Failed to copy: {}", e);
            } else {
                app.status_message = "Path copied to clipboard".to_string();
            }
        }

        // Show error if any
        if let Some(error) = &app.search.error {
            ui.colored_label(Color32::RED, error);
            return;
        }

        // Show empty or in-flight state
        if app.search.results.is_empty() {
            ui.centered_and_justified(|ui| {
                if app.search.is_in_flight() {
                    ui.label(
                        RichText::new("Searching...")
                            .size(18.0)
                            .color(Color32::GRAY),
                    );
                } else if app.search.query.is_empty() {
                    ui.label(
                        RichText::new("Start typing to search files...")
                            .size(18.0)
                            .color(Color32::GRAY),
                    );
                } else {
                    ui.label(
                        RichText::new("No results found")
                            .size(18.0)
                            .color(Color32::GRAY),
                    );
                }
            });
            return;
        }

        // Results list with virtual scrolling
        let row_height = 24.0;
        let total_rows = app.search.results.len();

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, row_height, total_rows, |ui, row_range| {
                // Scroll to selected if needed
                if app.search.scroll_to_selected && row_range.contains(&app.search.selected) {
                    app.search.scroll_to_selected = false;
                }

                for row in row_range {
                    if let Some(result) = app.search.results.get(row) {
                        let record = &result.record;
                        let is_selected = row == app.search.selected;

                        // Row background
                        let bg_color = if is_selected {
                            Color32::from_rgb(0, 120, 212) // Blue selection
                        } else if row % 2 == 0 {
                            Color32::from_gray(30)
                        } else {
                            Color32::from_gray(35)
                        };

                        let text_color = if is_selected {
                            Color32::WHITE
                        } else {
                            Color32::from_gray(200)
                        };

                        let secondary_color = if is_selected {
                            Color32::from_gray(220)
                        } else {
                            Color32::from_gray(128)
                        };

                        // Draw row
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), row_height),
                            Sense::click(),
                        );

                        if ui.is_rect_visible(rect) {
                            ui.painter().rect_filled(rect, 0.0, bg_color);

                            // Icon
                            let icon = if record.is_dir { "📁" } else { "📄" };
                            let icon_rect = egui::Rect::from_min_size(
                                rect.min + egui::vec2(8.0, 2.0),
                                egui::vec2(20.0, 20.0),
                            );
                            ui.painter().text(
                                icon_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                icon,
                                egui::FontId::proportional(14.0),
                                text_color,
                            );

                            // Filename
                            let name_rect = egui::Rect::from_min_max(
                                rect.min + egui::vec2(32.0, 0.0),
                                egui::pos2(rect.min.x + 280.0, rect.max.y),
                            );
                            paint_elided(ui, name_rect, &record.name, egui::FontId::proportional(13.0), text_color);

                            // Path (directory part)
                            let path_dir = std::path::Path::new(&record.path)
                                .parent()
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let path_rect = egui::Rect::from_min_max(
                                egui::pos2(rect.min.x + 290.0, rect.min.y),
                                egui::pos2(rect.max.x - 200.0, rect.max.y),
                            );
                            paint_elided(ui, path_rect, &path_dir, egui::FontId::proportional(12.0), secondary_color);

                            // Size (for files)
                            if !record.is_dir {
                                if let Some(size) = record.size {
                                    let size_rect = egui::Rect::from_min_max(
                                        egui::pos2(rect.max.x - 190.0, rect.min.y),
                                        egui::pos2(rect.max.x - 120.0, rect.max.y),
                                    );
                                    ui.painter().text(
                                        size_rect.right_center(),
                                        egui::Align2::RIGHT_CENTER,
                                        format_size(size),
                                        egui::FontId::proportional(12.0),
                                        secondary_color,
                                    );
                                }
                            }

                            // Modified date
                            if let Some(modified) = record.modified {
                                let date_rect = egui::Rect::from_min_max(
                                    egui::pos2(rect.max.x - 110.0, rect.min.y),
                                    egui::pos2(rect.max.x - 8.0, rect.max.y),
                                );
                                ui.painter().text(
                                    date_rect.right_center(),
                                    egui::Align2::RIGHT_CENTER,
                                    modified.format("%Y-%m-%d %H:%M").to_string(),
                                    egui::FontId::proportional(12.0),
                                    secondary_color,
                                );
                            }
                        }

                        // Handle clicks
                        if response.clicked() {
                            app.search.selected = row;
                        }
                        if response.double_clicked() {
                            app.search.open_selected();
                        }

                        // Copy the name for use in context menu (avoids borrow issues)
                        let record_name = record.name.clone();

                        // Context menu
                        response.context_menu(|ui| {
                            if ui.button("Open").clicked() {
                                app.search.selected = row;
                                app.search.open_selected();
                                ui.close_menu();
                            }
                            if ui.button("Copy Path").clicked() {
                                app.search.selected = row;
                                if let Err(e) = app.search.copy_selected_path() {
                                    app.status_message = format!("Failed to copy: {}", e);
                                } else {
                                    app.status_message = "Path copied to clipboard".to_string();
                                }
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui.button("Copy Name").clicked() {
                                if let Ok(mut clipboard) = arboard::Clipboard::new() {
                                    let _ = clipboard.set_text(&record_name);
                                    app.status_message = "Name copied to clipboard".to_string();
                                }
                                ui.close_menu();
                            }
                        });
                    }
                }
            });
    });
}

/// Settings window.
pub fn settings_window(ctx: &egui::Context, app: &mut GlintApp) {
    let mut show = app.show_settings;
    egui::Window::new("Settings")
        .open(&mut show)
        .resizable(true)
        .default_width(450.0)
        .show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading("Appearance");
                ui.checkbox(&mut app.dark_mode, "Dark mode");

                ui.add_space(10.0);
                ui.separator();

                ui.heading("Search");
                ui.horizontal(|ui| {
                    ui.label("Max results:");
                    ui.add(
                        egui::DragValue::new(&mut app.search.max_results)
                            .range(100..=100000)
                            .speed(100),
                    );
                });

                ui.add_space(10.0);
                ui.separator();

                ui.heading("Index");
                let stats = app.engine.stats();
                ui.label(format!(
                    "Files: {}",
                    format_number(stats.total_files as usize)
                ));
                ui.label(format!(
                    "Directories: {}",
                    format_number(stats.total_dirs as usize)
                ));
                ui.label(format!("Volumes: {}", stats.volume_count));

                ui.add_space(10.0);

                if ui.button("Reload Index (F5)").clicked() {
                    app.reload_index();
                }

                ui.add_space(10.0);
                ui.separator();

                ui.heading("Excluded Folders");
                ui.label("These folders will be skipped during indexing:");

                // Show current exclusions
                let mut to_remove: Option<usize> = None;
                for (i, path) in app.config.exclude.paths.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(format!("📁 {}", path));
                        if ui.small_button("×").on_hover_text("Remove").clicked() {
                            to_remove = Some(i);
                        }
                    });
                }

                // Remove if requested
                if let Some(idx) = to_remove {
                    app.config.exclude.paths.remove(idx);
                    if let Err(e) = app.config.save() {
                        app.status_message = format!("Failed to save config: {}", e);
                    }
                }

                // Add folder button with native picker
                if ui.button("➕ Add Excluded Folder...").clicked() {
                    if let Some(folder) = rfd::FileDialog::new()
                        .set_title("Select folder to exclude from indexing")
                        .pick_folder()
                    {
                        let path_str = folder.to_string_lossy().to_string();
                        if !app.config.exclude.paths.contains(&path_str) {
                            app.config.exclude.paths.push(path_str);
                            if let Err(e) = app.config.save() {
                                app.status_message = format!("Failed to save config: {}", e);
                            } else {
                                app.status_message =
                                    "Folder added to exclusions. Re-index to apply.".to_string();
                            }
                        }
                    }
                }

                ui.add_space(10.0);
                ui.separator();

                ui.heading("Index Location");
                let index_path = app
                    .config
                    .index_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| "Unknown".to_string());
                ui.horizontal(|ui| {
                    ui.label(&index_path);
                    if ui
                        .small_button("📂")
                        .on_hover_text(format!("Show in {}", file_manager()))
                        .clicked()
                    {
                        let _ = open::that(&index_path);
                    }
                });
            });
        });
    app.show_settings = show;
}

/// About window.
pub fn about_window(ctx: &egui::Context, app: &mut GlintApp) {
    let mut show = app.show_about;
    egui::Window::new("About Glint")
        .open(&mut show)
        .resizable(false)
        .show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.heading("Glint");
                ui.label("Fast File Search");
                ui.add_space(10.0);
                ui.label("Version 0.1.0");
                ui.add_space(10.0);
                ui.label("A blazingly fast file search tool");
                ui.label("inspired by Voidtools Everything.");
                ui.add_space(10.0);
                ui.hyperlink_to("GitHub Repository", "https://github.com/padiauj/glint");
                ui.add_space(10.0);
                ui.label("Licensed under MIT or Apache-2.0");
            });
        });
    app.show_about = show;
}

/// Index builder window for first run or rebuilding index.
pub fn index_builder_window(ctx: &egui::Context, app: &mut GlintApp) {
    let mut show = app.show_index_builder;
    egui::Window::new("Build Index")
        .open(&mut show)
        .resizable(false)
        .collapsible(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.heading("Welcome to Glint!");
            ui.add_space(10.0);

            ui.label("Select volumes to index:");
            ui.add_space(5.0);

            // List available volumes
            egui::ScrollArea::vertical()
                .max_height(150.0)
                .show(ui, |ui| {
                    for volume in &mut app.available_volumes {
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut volume.selected, "");
                            ui.label(format!(
                                "{} ({}) - {}",
                                volume.mount,
                                volume.label,
                                format_size(volume.size)
                            ));
                        });
                    }
                });

            ui.add_space(10.0);
            ui.separator();
            ui.add_space(10.0);

            // Service option (the service exists on Windows only)
            #[cfg(windows)]
            ui.checkbox(
                &mut app.enable_service_on_index,
                "Enable background service for real-time updates",
            );
            #[cfg(windows)]
            ui.label(
                egui::RichText::new(
                    "Recommended. The service indexes in seconds (it can read the MFT), keeps the index current, and needs administrator approval once.",
                )
                .small()
                .weak(),
            );

            ui.add_space(15.0);

            if app.indexing {
                ui.separator();
                ui.add_space(10.0);
                ui.label(egui::RichText::new("Indexing in progress...").strong());
                if let Some(p) = &app.index_progress {
                    if let Some(v) = &p.volume {
                        ui.label(format!("Volume: {}", v));
                    }
                    match p.phase {
                        IndexPhase::Scanning => {
                            ui.label(format!(
                                "Reading file names: {} files, {} folders",
                                format_number(p.files_scanned as usize),
                                format_number(p.dirs_scanned as usize)
                            ));
                        }
                        IndexPhase::Building => {
                            ui.label("Building index...");
                        }
                        IndexPhase::Sizes => {
                            let frac = if p.dirs_scanned > 0 {
                                p.files_scanned as f32 / p.dirs_scanned as f32
                            } else {
                                0.0
                            };
                            ui.label("Reading file sizes from the MFT...");
                            ui.add(egui::ProgressBar::new(frac).show_percentage());
                        }
                        IndexPhase::Saving => {
                            ui.label("Saving index...");
                        }
                    }
                }
                if let Some(t) = app.index_started_at {
                    ui.label(format!("Elapsed: {:.0}s", t.elapsed().as_secs_f64()));
                }
                ui.add(egui::Spinner::new());
                ui.add_space(10.0);
            }

            // Build button
            ui.horizontal(|ui| {
                let build_btn = ui.add_enabled(!app.indexing, egui::Button::new("Build Index"));
                if build_btn.clicked() {
                    // Collect selected volumes
                    let selected: Vec<String> = app
                        .available_volumes
                        .iter()
                        .filter(|v| v.selected)
                        .map(|v| v.mount.clone())
                        .collect();

                    if !selected.is_empty() {
                        // Trigger async index rebuild (non-blocking)
                        // Never blocks: indexing happens in the background
                        // service or on a worker thread.
                        app.start_index_build(ctx);

                        // Keep the window open while indexing to show progress.
                        if !app.indexing {
                            app.show_index_builder = false;
                        }
                    } else {
                        app.status_message = "Please select at least one volume".to_string();
                    }
                }

                if ui
                    .add_enabled(!app.indexing, egui::Button::new("Cancel"))
                    .clicked()
                {
                    app.show_index_builder = false;
                }
            });
        });
    app.show_index_builder = show;
}
