//! "Tab Player" rack panel in the main window: load a tab file and open the separate
//! Tab Player window. The notes being played there feed the Note View fretboard.

use std::path::{Path, PathBuf};

use eframe::egui::{self, Color32, RichText};

use crate::dsp::note_view::{ExpectedNote, FretPos, PITCH_CLASS_NAMES, TuningPreset, midi_name};
use crate::tab::{TAB_FILE_EXTENSIONS, TabCommand, TabEvent, TabFileKind, TabWebViewHost};
use crate::ui::app::AmpApp;
use crate::ui::theme::{Palette, accent_button, rack_card, section_title};
use crate::ui::widgets::status_pill_led;

/// Largest tab file we pass into the page (Guitar Pro files are typically < 1 MB).
const MAX_TAB_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// What the Tab Player reported after loading a file.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedTabInfo {
    pub title: String,
    pub bars: usize,
    /// Open-string MIDI notes, highest string first.
    pub tuning: Vec<i32>,
}

/// Matches a tab's tuning (highest string first) to one of the Note View presets.
pub fn preset_for_tuning(tuning: &[i32]) -> Option<TuningPreset> {
    TuningPreset::ALL
        .into_iter()
        .find(|p| p.open_strings().as_slice() == tuning)
}

fn tuning_label(tuning: &[i32]) -> String {
    tuning
        .iter()
        .rev()
        .map(|&m| PITCH_CLASS_NAMES[m.rem_euclid(12) as usize])
        .collect::<Vec<_>>()
        .join(" ")
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

impl AmpApp {
    /// Opens (or focuses) the Tab Player window, spawning its thread on first use.
    pub(super) fn tab_open_window(&mut self) {
        if let Some(ref host) = self.tab_host {
            host.send(TabCommand::Show);
            return;
        }
        match TabWebViewHost::spawn() {
            Ok(host) => {
                self.tab_host = Some(host);
                self.tab_page_ready = false;
                self.tab_error = None;
                // Reopen the last tab automatically.
                if self.tab_pending.is_none()
                    && let Some(path) = self.tab_path.clone()
                    && path.is_file()
                {
                    self.tab_queue_file(&path);
                }
            }
            Err(err) => {
                self.tab_error = Some(format!("Could not open the Tab Player window: {err}"));
            }
        }
    }

    fn tab_queue_file(&mut self, path: &Path) {
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if size > MAX_TAB_FILE_BYTES {
            self.tab_error = Some(format!(
                "'{}' is too large for a tab file.",
                file_name(path)
            ));
            return;
        }
        match std::fs::read(path) {
            Ok(data) => {
                let cmd = TabCommand::Load {
                    kind: TabFileKind::from_path(path),
                    name: file_name(path),
                    data,
                };
                self.tab_path = Some(path.to_path_buf());
                self.tab_info = None;
                self.tab_error = None;
                self.tab_status = Some(format!("Loading '{}'...", file_name(path)));
                if self.tab_page_ready
                    && let Some(ref host) = self.tab_host
                {
                    host.send(cmd);
                    host.send(TabCommand::Show);
                } else {
                    self.tab_pending = Some(cmd);
                }
            }
            Err(err) => {
                self.tab_error = Some(format!("Could not read '{}': {err}", path.display()));
            }
        }
    }

    pub(super) fn tab_load_dialog(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .set_title("Load Tab")
            .add_filter("Tab files", TAB_FILE_EXTENSIONS)
            .add_filter("All files", &["*"]);
        if let Some(dir) = self.tab_path.as_ref().and_then(|p| p.parent()) {
            dialog = dialog.set_directory(dir);
        }
        let Some(path): Option<PathBuf> = dialog.pick_file() else {
            return;
        };
        self.tab_open_window();
        self.tab_queue_file(&path);
    }

    pub(super) fn tab_clear(&mut self) {
        if let Some(ref host) = self.tab_host {
            host.send(TabCommand::Clear);
        }
        self.tab_pending = None;
        self.tab_info = None;
        self.tab_path = None;
        self.tab_status = None;
        self.note_view_expected.clear();
    }

    pub(super) fn poll_tab_events(&mut self) {
        let Some(ref host) = self.tab_host else {
            return;
        };
        for event in host.drain_events() {
            match event {
                TabEvent::PageReady => {
                    self.tab_page_ready = true;
                    if let Some(cmd) = self.tab_pending.take()
                        && let Some(ref host) = self.tab_host
                    {
                        host.send(cmd);
                    }
                }
                TabEvent::WindowOpened => self.tab_window_open = true,
                TabEvent::WindowClosed => {
                    self.tab_window_open = false;
                    self.tab_playing = false;
                    self.note_view_expected.clear();
                }
                TabEvent::Loaded {
                    title,
                    bars,
                    tuning,
                } => {
                    self.tab_status = None;
                    // Follow the tab's tuning in the Note View when it is a known preset.
                    if let Some(preset) = preset_for_tuning(&tuning) {
                        self.note_view_tuning = preset;
                    }
                    self.tab_info = Some(LoadedTabInfo {
                        title,
                        bars,
                        tuning,
                    });
                }
                TabEvent::Notes(notes) => {
                    self.note_view_expected = notes
                        .into_iter()
                        .map(|n| ExpectedNote {
                            pos: FretPos {
                                string: n.string,
                                fret: n.fret,
                            },
                            midi: n.midi,
                        })
                        .collect();
                }
                TabEvent::PlayState { playing, stopped } => {
                    self.tab_playing = playing;
                    // Keep the last positions on the fretboard while paused.
                    if stopped {
                        self.note_view_expected.clear();
                    }
                }
                TabEvent::Error(msg) => {
                    self.tab_status = None;
                    self.tab_error = Some(msg);
                }
            }
        }
    }

    pub(super) fn render_tab_panel(&mut self, ui: &mut egui::Ui) {
        rack_card(
            ui,
            Some(if self.tab_playing {
                Palette::ACCENT_AMBER
            } else {
                Palette::BORDER_STRONG
            }),
            |ui| {
                ui.horizontal(|ui| {
                    ui.label(section_title("TAB PLAYER"));
                    ui.add_space(6.0);
                    if self.tab_playing {
                        status_pill_led(
                            ui,
                            "PLAYING",
                            Palette::ACCENT_AMBER,
                            Palette::ACCENT_AMBER_DIM,
                            true,
                        );
                    } else if self.tab_window_open {
                        status_pill_led(
                            ui,
                            "WINDOW OPEN",
                            Palette::LED_GREEN,
                            Palette::LED_GREEN_BG,
                            true,
                        );
                    } else {
                        status_pill_led(
                            ui,
                            "CLOSED",
                            Palette::TEXT_MUTED,
                            Palette::BG_SUBCARD,
                            false,
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Hide").clicked() {
                            self.show_tab_panel = false;
                        }
                    });
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(accent_button(
                            "Load Tab...",
                            Palette::BG_CONTROL_ACTIVE,
                            Color32::WHITE,
                        ))
                        .on_hover_text("alphaTex (.atex), Guitar Pro 3-8, MusicXML")
                        .clicked()
                    {
                        self.tab_load_dialog();
                    }
                    let open_label = if self.tab_window_open {
                        "Show Window"
                    } else {
                        "Open Window"
                    };
                    if ui.button(open_label).clicked() {
                        self.tab_open_window();
                    }
                    if self.tab_path.is_some() && ui.button("Clear").clicked() {
                        self.tab_clear();
                    }
                });

                ui.add_space(6.0);
                match (&self.tab_path, &self.tab_info) {
                    (Some(path), Some(info)) => {
                        let title = if info.title.trim().is_empty() {
                            file_name(path)
                        } else {
                            format!("{}  ({})", info.title.trim(), file_name(path))
                        };
                        ui.label(RichText::new(title).size(13.0).color(Palette::TEXT_PRIMARY));
                        let tuning_note = match preset_for_tuning(&info.tuning) {
                            Some(p) => format!("Note View tuning set to {}", p.label()),
                            None => "Tuning not in Note View presets (positions still shown)"
                                .to_string(),
                        };
                        ui.label(
                            RichText::new(format!(
                                "{} bars  ·  Tuning {}  ·  {tuning_note}",
                                info.bars,
                                tuning_label(&info.tuning)
                            ))
                            .size(11.5)
                            .color(Palette::TEXT_MUTED),
                        );
                    }
                    (Some(path), None) => {
                        ui.label(
                            RichText::new(file_name(path))
                                .size(13.0)
                                .color(Palette::TEXT_SECONDARY),
                        );
                    }
                    _ => {
                        ui.label(
                            RichText::new(
                                "Load a tab to play it in its own window. Open Notes to see \
                                 where to fret each note.",
                            )
                            .italics()
                            .size(12.0)
                            .color(Palette::TEXT_MUTED),
                        );
                    }
                }

                if !self.note_view_expected.is_empty() {
                    let now: Vec<String> = self
                        .note_view_expected
                        .iter()
                        .map(|n| {
                            format!(
                                "{} (str {} fret {})",
                                midi_name(n.midi),
                                n.pos.string,
                                n.pos.fret
                            )
                        })
                        .collect();
                    ui.label(
                        RichText::new(format!("Now: {}", now.join("  ")))
                            .size(12.0)
                            .color(Palette::ACCENT_AMBER),
                    );
                }
                if let Some(ref status) = self.tab_status {
                    ui.label(RichText::new(status).size(11.5).color(Palette::TEXT_MUTED));
                }
                if let Some(ref err) = self.tab_error {
                    ui.label(RichText::new(err).size(11.5).color(Palette::LED_RED));
                }
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_tuning_maps_to_presets() {
        assert_eq!(
            preset_for_tuning(&[64, 59, 55, 50, 45, 40]),
            Some(TuningPreset::Standard)
        );
        assert_eq!(
            preset_for_tuning(&[63, 58, 54, 49, 44, 39]),
            Some(TuningPreset::HalfStepDown)
        );
        assert_eq!(preset_for_tuning(&[62, 57, 55, 50, 45, 38]), None); // DADGAD
        assert_eq!(tuning_label(&[63, 58, 54, 49, 44, 39]), "D# G# C# F# A# D#");
    }
}
