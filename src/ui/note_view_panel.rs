//! "Note View" rack panel: what you are playing right now (note or chord name) and
//! where that pitch lives on the fretboard.

use eframe::egui::{self, CornerRadius, Margin, RichText, Stroke};

use crate::dsp::note_view::{MAX_FRET, PlayedSound, TuningPreset, fret_candidates, midi_name};
use crate::ui::app::AmpApp;
use crate::ui::fretboard::draw_fretboard;
use crate::ui::theme::{Palette, rack_card, section_title};
use crate::ui::widgets::status_pill_led;

impl AmpApp {
    pub(super) fn set_note_view_enabled(&mut self, enabled: bool) {
        self.show_note_view = enabled;
        if !enabled {
            self.note_view.clear();
        }
        self.sync_dry_input_feed();
    }

    pub(super) fn render_note_view_panel(&mut self, ui: &mut egui::Ui) {
        let sound = self.note_view.current().clone();
        let live = sound != PlayedSound::Silence;
        let open_strings = self.note_view_tuning.open_strings();

        rack_card(
            ui,
            Some(if live {
                Palette::ACCENT_CYAN
            } else {
                Palette::BORDER_STRONG
            }),
            |ui| {
                // Header row
                ui.horizontal(|ui| {
                    ui.label(section_title("NOTE VIEW"));
                    ui.add_space(6.0);
                    if self.host.is_none() {
                        status_pill_led(
                            ui,
                            "AUDIO OFF",
                            Palette::TEXT_MUTED,
                            Palette::BG_SUBCARD,
                            false,
                        );
                    } else if live {
                        status_pill_led(
                            ui,
                            "LIVE",
                            Palette::ACCENT_CYAN,
                            Palette::ACCENT_CYAN_DIM,
                            true,
                        );
                    } else {
                        status_pill_led(
                            ui,
                            "LISTENING",
                            Palette::TEXT_MUTED,
                            Palette::BG_SUBCARD,
                            false,
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Hide").clicked() {
                            self.set_note_view_enabled(false);
                        }
                        egui::ComboBox::from_id_salt("note_view_tuning")
                            .selected_text(self.note_view_tuning.label())
                            .width(190.0)
                            .show_ui(ui, |ui| {
                                for preset in TuningPreset::ALL {
                                    ui.selectable_value(
                                        &mut self.note_view_tuning,
                                        preset,
                                        preset.label(),
                                    );
                                }
                            });
                        ui.label(
                            RichText::new("Tuning")
                                .size(11.5)
                                .color(Palette::TEXT_MUTED),
                        );
                    });
                });

                ui.add_space(8.0);

                // Readout
                ui.horizontal(|ui| {
                    let label_color = match sound {
                        PlayedSound::Silence => Palette::TEXT_MUTED,
                        PlayedSound::Note { .. } => Palette::ACCENT_CYAN,
                        PlayedSound::Chord { .. } => Palette::ACCENT_VIOLET,
                        PlayedSound::Notes { .. } => Palette::TEXT_PRIMARY,
                    };
                    egui::Frame::new()
                        .fill(Palette::BG_WELL)
                        .stroke(Stroke::new(1.0_f32, Palette::BORDER))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(14, 6))
                        .show(ui, |ui| {
                            let size = if matches!(sound, PlayedSound::Notes { .. }) {
                                18.0
                            } else {
                                32.0
                            };
                            ui.add_sized(
                                [120.0, 40.0],
                                egui::Label::new(
                                    RichText::new(sound.label())
                                        .strong()
                                        .size(size)
                                        .color(label_color),
                                ),
                            );
                        });

                    ui.add_space(10.0);
                    ui.vertical(|ui| {
                        let (line1, line2) = match &sound {
                            PlayedSound::Silence => (
                                if self.host.is_none() {
                                    "Start the audio engine to see what you play.".to_string()
                                } else {
                                    "Play a note or a chord...".to_string()
                                },
                                String::new(),
                            ),
                            PlayedSound::Note {
                                midi,
                                cents,
                                frequency_hz,
                            } => (
                                format!("{frequency_hz:.1} Hz  ·  {cents:+.0} ct"),
                                format!(
                                    "{} position(s) on the neck",
                                    fret_candidates(*midi, &open_strings, MAX_FRET).len()
                                ),
                            ),
                            PlayedSound::Chord { notes, .. } => (
                                notes
                                    .iter()
                                    .map(|&m| midi_name(m))
                                    .collect::<Vec<_>>()
                                    .join("  "),
                                "Chord estimate (major / minor / power)".to_string(),
                            ),
                            PlayedSound::Notes { .. } => {
                                ("No chord match".to_string(), String::new())
                            }
                        };
                        ui.label(RichText::new(line1).size(13.0).color(Palette::TEXT_PRIMARY));
                        if !line2.is_empty() {
                            ui.label(RichText::new(line2).size(11.5).color(Palette::TEXT_MUTED));
                        }
                    });
                });

                ui.add_space(8.0);
                draw_fretboard(ui, &open_strings, &sound, &self.note_view_expected);
            },
        );
    }
}
