//! Password input must not restore a secret from a discarded draft.

use super::*;
use egui_kittest::{Harness, kittest::Queryable};

#[test]
fn password_undo_cannot_restore_discarded_draft() {
    let mut app = Harness::builder().allow_missing_glyphs().build_ui_state(
        |ui, draft: &mut LoginDraft| draft.show(ui, "QRZ", false),
        LoginDraft::default(),
    );

    app.get_by_label("Password").focus();
    app.step();
    app.get_by_label("Password").type_text("draft-secret");
    // Let egui reach a stable undo point on the simulated clock.
    app.run_steps(6);
    assert_eq!(app.state().password.as_str(), "draft-secret");

    *app.state_mut() = LoginDraft::default();
    app.step();
    app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Z);
    app.step();

    assert!(app.state().password.is_empty());
}
