//! Settings ▸ Timeline ▸ Show Clip Mismatch Warning dialog: the first clip put in an empty sequence
//! whose frame size, frame rate or pixel aspect ratio differ (a 120 fps phone or game capture in a
//! 23.976 fps sequence) asks whether the sequence takes the clip's settings, for a drag or a file
//! dropped onto the Timeline and for Insert / Overwrite. The answer runs the edit with
//! `matchSequence` ([`filmcraft_engine::commands::clip_mismatch`]); Escape puts nothing in.
//!
//! Automation ids: `clipMismatch.change`, `clipMismatch.keep`.

use egui::{Frame, Margin, RichText};
use filmcraft_engine::project::{ItemId, SequenceSettings};
use serde_json::{Value, json};

use crate::{Dialog, FilmcraftApp};

/// The clip an edit puts in the sequence: `timeline.place`'s `item` (or the first of its `items`),
/// the Source monitor's clip for Insert and Overwrite.
fn clip_of(app: &FilmcraftApp, command: &str, params: &Value) -> Option<ItemId> {
    match command {
        "timeline.place" => params.get("item").and_then(Value::as_u64).or_else(|| params.get("items")?.as_array()?.first()?.as_u64()).map(ItemId),
        "source.insert" | "source.overwrite" => app.session.state.source_item,
        _ => None,
    }
}

/// Opens the warning instead of running `command` when it would put a first clip in an empty
/// sequence that doesn't match it; true when it did. Parameters that already answer it
/// (`matchSequence`) and the setting turned off run the edit as it is.
pub(crate) fn ask(app: &mut FilmcraftApp, command: &str, params: &Value) -> bool {
    if !app.session.prefs.timeline.clip_mismatch_warning || params.get("matchSequence").is_some() {
        return false;
    }
    let Some(item) = clip_of(app, command, params) else { return false };
    if filmcraft_engine::commands::clip_mismatch(&app.session, item).is_none() {
        return false;
    }
    let _ = app.ui.movavi.check_item_aspect_mismatch(&app.session, item);
    app.clip_mismatch = Some((command.to_string(), params.clone()));
    app.dialog = Some(Dialog::ClipMismatch);
    true
}

/// Runs an edit dropped onto the Timeline, asking first when [`ask`] does.
pub(crate) fn execute(app: &mut FilmcraftApp, command: &str, params: Value) -> Result<Value, String> {
    if ask(app, command, &params) {
        return Ok(json!({"dialog": "clipMismatch"}));
    }
    app.session.execute(command, params).map_err(|e| e.to_string())
}

/// `1920 x 1080 · 120 fps`, with the pixel aspect ratio when it isn't square.
fn describe(st: &SequenceSettings) -> String {
    let (n, d) = st.par;
    let par = if n == d { String::new() } else { format!(" ({:.4})", f64::from(n) / f64::from(d.max(1))) };
    format!("{} x {}{par} · {} fps", st.width, st.height, st.frame_rate.label())
}

/// The warning; returns whether it stays open.
pub fn show(app: &mut FilmcraftApp, ctx: &egui::Context) -> bool {
    let Some((command, params)) = app.clip_mismatch.clone() else { return false };
    let target_item = clip_of(app, &command, &params);
    // the sequence or the clip may have changed under it (an undo, another sequence opened)
    let clip = target_item.and_then(|i| filmcraft_engine::commands::clip_mismatch(&app.session, i));
    let (Some(clip), Some(seq)) = (clip, app.session.active_sequence().map(|q| q.settings.clone())) else {
        app.clip_mismatch = None;
        return false;
    };
    let aspect_notice = filmcraft_engine::movavi_editor::detect_aspect_mismatch(clip.width, clip.height, seq.width, seq.height);
    let t = app.tokens;
    let mut answer: Option<bool> = None;
    let mut vertical_fix = false;
    let r = egui::Modal::new(egui::Id::unique("clip-mismatch-modal")).frame(super::file_dialogs::modal_frame(&t)).show(ctx, |ui| {
        ui.set_width(if aspect_notice.is_some() { 560.0 } else { 500.0 });
        Frame::new().inner_margin(Margin { left: 28, right: 28, top: 24, bottom: 20 }).show(ui, |ui| {
            ui.label(RichText::new(tl!("Clip Mismatch Warning")).size(18.0).strong().color(t.text));
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
            ui.label(RichText::new(tl!("This clip does not match the sequence settings.")).size(13.5).color(t.text));
            ui.add_space(8.0);
            ui.label(RichText::new(tlf!("Clip: {settings}", settings = describe(&clip))).size(12.5).color(t.text_dim));
            ui.label(RichText::new(tlf!("Sequence: {settings}", settings = describe(&seq))).size(12.5).color(t.text_dim));
            if let Some(notice) = &aspect_notice {
                ui.add_space(6.0);
                let hint = if notice.is_vertical_in_landscape {
                    tl!("Vertical 9:16 clip in a landscape sequence: apply a blurred backdrop or switch the sequence to 9:16.")
                } else {
                    tl!("Aspect ratio differs from the sequence: apply a blurred backdrop fill or match sequence settings.")
                };
                ui.label(RichText::new(hint).size(12.0).color(t.accent));
            }
            ui.add_space(8.0);
            ui.label(RichText::new(tl!("Change the sequence to match the clip's settings?")).size(13.5).color(t.text));
            ui.add_space(18.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let change_label = if aspect_notice.as_ref().is_some_and(|n| n.is_vertical_in_landscape) {
                    tl!("Change Sequence to 9:16")
                } else {
                    tl!("Change Sequence Settings")
                };
                if super::file_dialogs::button(app, ui, "clipMismatch.change", change_label, true) {
                    answer = Some(true);
                }
                if aspect_notice.is_some()
                    && super::file_dialogs::button(app, ui, "clipMismatch.verticalFix", tl!("Apply Blurred Backdrop (Vertical Fix)"), false)
                {
                    vertical_fix = true;
                }
                if super::file_dialogs::button(app, ui, "clipMismatch.keep", tl!("Keep Existing Settings"), false) {
                    answer = Some(false);
                }
            });
        });
    });
    if vertical_fix {
        app.clip_mismatch = None;
        let mut params = params;
        if let Some(p) = params.as_object_mut() {
            p.insert("matchSequence".into(), json!(false));
        }
        match app.session.execute(&command, params) {
            Ok(_) => {
                if let Some(item) = target_item
                    && let Err(e) = crate::movavi_ui::apply_vertical_backdrop_to_sequence(app, item)
                {
                    app.ui.status = e;
                }
            }
            Err(e) => app.ui.status = e.to_string(),
        }
        return false;
    }
    if let Some(change) = answer {
        app.clip_mismatch = None;
        app.ui.movavi.aspect_mismatch_prompt = None;
        let mut params = params;
        if let Some(p) = params.as_object_mut() {
            p.insert("matchSequence".into(), json!(change));
        }
        if let Err(e) = app.session.execute(&command, params) {
            app.ui.status = e.to_string();
        }
        return false;
    }
    // (the modal's own close also fires on Escape: not while a drag is being cancelled, #580)
    if r.should_close() && !ctx.input(|i| i.pointer.any_down()) {
        app.clip_mismatch = None;
        return false;
    }
    true
}
