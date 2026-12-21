//! Fretboard painter used by the Note View panel.

use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, Vec2};

use crate::dsp::note_view::{
    ExpectedNote, MAX_FRET, PITCH_CLASS_NAMES, PlayedSound, fret_candidates,
};
use crate::ui::theme::Palette;

const INLAY_FRETS: [u8; 9] = [3, 5, 7, 9, 12, 15, 17, 19, 21];

/// Draws a horizontal fretboard (string 1 on top, like tab) with the sounding pitches.
pub fn draw_fretboard(
    ui: &mut egui::Ui,
    open_strings: &[i32; 6],
    sound: &PlayedSound,
    expected: &[ExpectedNote],
) {
    let width = ui.available_width().max(320.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 168.0), Sense::hover());
    let p = ui.painter_at(rect);

    p.rect_filled(rect, CornerRadius::same(8), Palette::BG_WELL);

    let label_w = 30.0;
    let open_w = 26.0;
    let board = Rect::from_min_max(
        Pos2::new(rect.min.x + label_w + open_w, rect.min.y + 14.0),
        Pos2::new(rect.max.x - 10.0, rect.max.y - 26.0),
    );
    let fret_w = board.width() / MAX_FRET as f32;
    let string_gap = board.height() / 5.0;
    let string_y = |s: u8| board.min.y + (s as f32 - 1.0) * string_gap;
    // Centre of a fret cell (fret 0 = left of the nut).
    let fret_x = |f: u8| {
        if f == 0 {
            board.min.x - open_w * 0.5
        } else {
            board.min.x + (f as f32 - 0.5) * fret_w
        }
    };

    // Wood + inlays
    p.rect_filled(board, CornerRadius::same(2), Color32::from_rgb(38, 30, 24));
    let mid_y = (string_y(3) + string_y(4)) * 0.5;
    for f in INLAY_FRETS {
        let c = Color32::from_rgb(92, 84, 70);
        if f == 12 {
            p.circle_filled(Pos2::new(fret_x(f), string_y(2) + string_gap * 0.5), 3.5, c);
            p.circle_filled(Pos2::new(fret_x(f), string_y(4) + string_gap * 0.5), 3.5, c);
        } else {
            p.circle_filled(Pos2::new(fret_x(f), mid_y), 3.5, c);
        }
    }

    // Frets + nut
    for f in 0..=MAX_FRET {
        let x = board.min.x + f as f32 * fret_w;
        let stroke = if f == 0 {
            Stroke::new(4.0_f32, Color32::from_rgb(220, 214, 196))
        } else {
            Stroke::new(1.2_f32, Color32::from_rgb(150, 150, 158))
        };
        p.line_segment(
            [Pos2::new(x, board.min.y), Pos2::new(x, board.max.y)],
            stroke,
        );
    }
    // Fret numbers
    for f in [1u8, 3, 5, 7, 9, 12, 15, 17, 19, 21] {
        p.text(
            Pos2::new(fret_x(f), board.max.y + 13.0),
            Align2::CENTER_CENTER,
            f.to_string(),
            FontId::proportional(10.0),
            Palette::TEXT_MUTED,
        );
    }

    // Strings + open-string names
    for s in 1..=6u8 {
        let y = string_y(s);
        let thickness = 0.8 + (s as f32 - 1.0) * 0.35;
        p.line_segment(
            [
                Pos2::new(board.min.x - open_w, y),
                Pos2::new(board.max.x, y),
            ],
            Stroke::new(thickness, Color32::from_rgb(200, 196, 186)),
        );
        let open = open_strings[(s - 1) as usize];
        p.text(
            Pos2::new(rect.min.x + label_w * 0.5 + 2.0, y),
            Align2::CENTER_CENTER,
            PITCH_CLASS_NAMES[open.rem_euclid(12) as usize],
            FontId::monospace(11.0),
            Palette::TEXT_SECONDARY,
        );
    }

    // Expected (tab) positions: amber rings.
    let pitches = sound.pitches();
    for note in expected {
        let pos = note.pos;
        if pos.fret > MAX_FRET || !(1..=6).contains(&pos.string) {
            continue;
        }
        // Compare sounding pitch, so a different tuning preset can't cause false misses.
        let hit = pitches.contains(&note.midi);
        let center = Pos2::new(fret_x(pos.fret), string_y(pos.string));
        if hit {
            p.circle_filled(center, 9.0, Palette::LED_GREEN);
        }
        p.circle_stroke(
            center,
            9.5,
            Stroke::new(
                2.0_f32,
                if hit {
                    Palette::LED_GREEN
                } else {
                    Palette::ACCENT_AMBER
                },
            ),
        );
    }

    // Sounding pitches: every place on the neck that produces them.
    let (fill, radius) = match sound {
        PlayedSound::Note { .. } => (Palette::ACCENT_CYAN, 8.0),
        _ => (
            Color32::from_rgba_unmultiplied(
                Palette::ACCENT_VIOLET.r(),
                Palette::ACCENT_VIOLET.g(),
                Palette::ACCENT_VIOLET.b(),
                150,
            ),
            6.0,
        ),
    };
    for midi in pitches {
        for pos in fret_candidates(midi, open_strings, MAX_FRET) {
            if expected.iter().any(|e| e.pos == pos) {
                continue; // already drawn as a tab ring / green hit
            }
            let center = Pos2::new(fret_x(pos.fret), string_y(pos.string));
            p.circle_filled(center, radius, fill);
            if matches!(sound, PlayedSound::Note { .. }) {
                p.text(
                    center,
                    Align2::CENTER_CENTER,
                    PITCH_CLASS_NAMES[midi.rem_euclid(12) as usize],
                    FontId::proportional(8.5),
                    Palette::BG_WELL,
                );
            }
        }
    }
}
