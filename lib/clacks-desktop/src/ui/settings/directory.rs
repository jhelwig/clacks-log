//! Draft inputs for the Callsign lookup section.

use clacks_model::directory::values::{DirectoryLogin, DirectoryProvider, DirectorySettings};
use clacks_sync::client::ClientRecord;
use eframe::egui;
use zeroize::Zeroizing;

use super::super::feedback;

/// Unsubmitted changes to one provider login.
#[derive(Default)]
struct LoginDraft {
    /// Username or callsign to submit for this provider.
    username: Zeroizing<String>,
    /// Replacement password, with an empty value preserving the saved password.
    password: Zeroizing<String>,
    /// Whether Apply should remove the provider login.
    remove: bool,
}

impl LoginDraft {
    /// Start editing a provider without copying its saved password into the input.
    fn new(login: Option<&DirectoryLogin>) -> Self {
        Self {
            username: Zeroizing::new(
                login
                    .map(|login| login.username.clone())
                    .unwrap_or_default(),
            ),
            ..Self::default()
        }
    }

    /// Report whether Apply would change this provider login.
    fn changed(&self, saved: Option<&DirectoryLogin>) -> bool {
        self.remove
            || !self.password.is_empty()
            || self.username.as_str() != saved.map_or("", |login| login.username.as_str())
    }

    /// Build the provider login to apply, preserving a saved password when omitted.
    fn value(&self, saved: Option<&DirectoryLogin>) -> Option<DirectoryLogin> {
        if self.remove || !self.changed(saved) {
            return if self.remove { None } else { saved.cloned() };
        }
        Some(DirectoryLogin {
            username: self.username.to_string(),
            password: if self.password.is_empty() {
                saved
                    .map(|login| login.password.clone())
                    .unwrap_or_default()
            } else {
                self.password.to_string()
            },
        })
    }

    /// Render the credentials and removal controls for one provider.
    fn show(&mut self, ui: &mut egui::Ui, provider: &str, saved: bool) {
        ui.push_id(provider, |ui| {
            ui.heading(provider);
            ui.add_enabled_ui(!self.remove, |ui| {
                let username = ui.label("Username or callsign");
                ui.add(egui::TextEdit::singleline(&mut *self.username))
                    .labelled_by(username.id);
                let password = egui::TextEdit::singleline(&mut *self.password).password(true);
                let password = if saved {
                    password.hint_text("Password saved")
                } else {
                    password
                };
                let label = ui.label("Password");
                let mut edit = password.show(ui);
                let response = edit.response.response.labelled_by(label.id);
                // egui records plaintext undo history even for a masked field.
                edit.state.clear_undoer();
                edit.state.store(ui.ctx(), response.id);
            });
            if self.remove {
                ui.label("Credentials will be removed when you apply.");
                if ui.button("Keep credentials").clicked() {
                    self.remove = false;
                }
            } else if saved && ui.button("Remove credentials").clicked() {
                self.remove = true;
            }
        });
    }
}

/// Pending changes and their original basis for the Callsign lookup section.
pub(super) struct Draft {
    /// Record read when editing began, if it existed.
    basis: Option<ClientRecord>,
    /// Settings shown when editing began.
    original: DirectorySettings,
    /// Provider to activate on Apply, with no selection disabling lookup.
    selected: Option<DirectoryProvider>,
    /// Pending changes to the QRZ login.
    qrz: LoginDraft,
    /// Pending changes to the HamQTH login.
    hamqth: LoginDraft,
}

/// Save inputs and the basis used to detect concurrent settings changes.
pub(super) struct Submission {
    /// Record read when editing began, if available.
    pub(super) expected: Option<ClientRecord>,
    /// Settings shown when editing began, including any legacy local values.
    pub(super) original: DirectorySettings,
    /// Settings the user wants to save.
    pub(super) next: DirectorySettings,
}

impl Draft {
    /// Create a draft from the latest settings read by the editor.
    pub(super) fn new(basis: Option<ClientRecord>, settings: DirectorySettings) -> Self {
        Self {
            basis,
            selected: settings.selected,
            qrz: LoginDraft::new(settings.qrz.as_ref()),
            hamqth: LoginDraft::new(settings.hamqth.as_ref()),
            original: settings,
        }
    }

    /// Report whether the draft has changes to apply.
    pub(super) fn dirty(&self) -> bool {
        self.selected != self.original.selected
            || self.qrz.changed(self.original.qrz.as_ref())
            || self.hamqth.changed(self.original.hamqth.as_ref())
    }

    /// Build the guarded Apply request without consuming the draft.
    pub(super) fn submission(&self) -> Submission {
        Submission {
            expected: self.basis.clone(),
            original: self.original.clone(),
            next: DirectorySettings {
                selected: self.selected,
                qrz: self.qrz.value(self.original.qrz.as_ref()),
                hamqth: self.hamqth.value(self.original.hamqth.as_ref()),
            },
        }
    }

    /// Render the provider selection, editable logins, and last apply error.
    pub(super) fn show(&mut self, ui: &mut egui::Ui, error: Option<&str>) {
        ui.heading("Callsign lookup");
        let provider = ui.label("Lookup provider");
        let choice = egui::ComboBox::from_id_salt("lookup-provider")
            .selected_text(match self.selected {
                None => "Disabled",
                Some(DirectoryProvider::Qrz) => "QRZ",
                Some(DirectoryProvider::HamQth) => "HamQTH",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.selected, None, "Disabled");
                ui.selectable_value(&mut self.selected, Some(DirectoryProvider::Qrz), "QRZ");
                ui.selectable_value(
                    &mut self.selected,
                    Some(DirectoryProvider::HamQth),
                    "HamQTH",
                );
            });
        choice.response.labelled_by(provider.id);
        ui.separator();
        self.qrz.show(ui, "QRZ", self.original.qrz.is_some());
        ui.separator();
        self.hamqth
            .show(ui, "HamQTH", self.original.hamqth.is_some());
        if let Some(error) = error {
            feedback::problem(ui, error);
        }
    }
}

#[cfg(test)]
mod tests;
