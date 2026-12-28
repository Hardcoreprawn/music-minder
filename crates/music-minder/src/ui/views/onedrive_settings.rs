//! Read-only personal OneDrive account and selected-folder controls.

use iced::{
    Element,
    widget::{button, checkbox, column, row, text, text_input},
};

use crate::ui::{cloud::CloudMessage, messages::Message, state::LoadedState};

/// Render account setup, browser sign-in, and app-level folder-selection controls.
pub fn onedrive_settings(s: &LoadedState) -> Element<'_, Message> {
    let cloud = &s.cloud;
    let can_edit_account = !cloud.busy && !cloud.has_session();
    let can_use_account = !cloud.busy && cloud.has_session();
    let can_connect =
        !cloud.busy && !cloud.client_id.trim().is_empty() && (cfg!(windows) || cloud.session_only);
    let can_disconnect = !cloud.busy && (cfg!(windows) || cloud.session_only);
    let mut client_id = text_input(
        "Developer override: Microsoft application (client) ID",
        &cloud.client_id,
    );
    let mut session_only =
        checkbox(cloud.session_only).label("Session only — do not persist sign-in credentials");
    if can_edit_account {
        client_id = client_id.on_input(|id| Message::Cloud(CloudMessage::ClientId(id)));
        session_only =
            session_only.on_toggle(|value| Message::Cloud(CloudMessage::SessionOnly(value)));
    }
    let persistence_help = if cfg!(windows) {
        "Windows protects saved tokens with current-user DPAPI. If protected storage fails, credentials are not saved in plaintext."
    } else {
        "Protected token storage is unavailable on this platform. Enable Session only to keep credentials in memory for this app session."
    };

    let mut controls = column![
        text("OneDrive · personal Microsoft account · read-only").size(18),
        text("Sign in with your personal Microsoft account and approve read-only file access. You do not need an enterprise account or your own Entra tenant.")
            .size(13),
        session_only,
        text(persistence_help).size(12),
        row![
            button("Sign in with Microsoft").on_press_maybe(
                can_connect.then_some(Message::Cloud(CloudMessage::Connect))
            ),
            button("Disconnect").on_press_maybe(
                can_disconnect.then_some(Message::Cloud(CloudMessage::Disconnect))
            ),
            button("Cancel").on_press_maybe(
                cloud.busy.then_some(Message::Cloud(CloudMessage::Cancel))
            ),
        ]
        .spacing(8),
        text(&cloud.status).size(13),
        text("Developer configuration").size(14),
        text("The application ID identifies Music Minder, not your Microsoft account. It should be supplied by the app publisher. This optional override is for development; see docs/ONEDRIVE.md.")
            .size(12),
        client_id,
        text("Folder selection controls which remote audio is indexed in the library. It does not restrict OAuth access. Sync adds or updates catalog metadata and never modifies OneDrive files.")
            .size(12),
        row![
            button("Browse drive root").on_press_maybe(
                can_use_account.then_some(Message::Cloud(CloudMessage::Browse(None)))
            ),
            button("Sync selected folders").on_press_maybe(
                (can_use_account && !cloud.selected.is_empty())
                    .then_some(Message::Cloud(CloudMessage::Sync))
            ),
        ]
        .spacing(8),
    ]
    .spacing(8);

    if cloud.client_id.trim().is_empty() {
        controls =
            controls.push(text("This development build has no configured Microsoft app registration. Its publisher must provide one before Sign in works; this is not a problem with your personal OneDrive account.").size(12));
    } else if !cfg!(windows) && !cloud.session_only {
        controls = controls.push(
            text("Sign-in is disabled until Session only is enabled; this platform has no protected persistent token store.")
                .size(12),
        );
    }

    if cloud.folders.is_empty() {
        controls = controls.push(
            text("No remote folders are currently listed. Browse the drive root to load folders; an empty folder may have no child folders.")
                .size(12),
        );
    }
    for (id, name) in &cloud.folders {
        let selected = cloud.selected.contains(id);
        controls = controls.push(
            row![
                button(text(format!("{name}  ›"))).on_press_maybe(
                    can_use_account
                        .then_some(Message::Cloud(CloudMessage::Browse(Some(id.clone()))))
                ),
                button(if selected {
                    "Remove from library"
                } else {
                    "Select for library"
                })
                .on_press_maybe(
                    can_use_account
                        .then_some(Message::Cloud(CloudMessage::Select(id.clone(), !selected)))
                ),
            ]
            .spacing(8),
        );
    }

    if cloud.selected.is_empty() {
        controls = controls
            .push(text("No folders selected. Select at least one folder before syncing.").size(12));
    } else {
        controls = controls.push(text("Selected folders").size(14));
        for id in &cloud.selected {
            controls = controls.push(
                row![
                    text(format!("Folder ID: {id}")).size(12),
                    button("Remove").on_press_maybe(
                        can_use_account
                            .then_some(Message::Cloud(CloudMessage::Select(id.clone(), false)))
                    ),
                ]
                .spacing(8),
            );
        }
    }

    for source in &cloud.sources {
        controls = controls.push(
            button(text(format!(
                "Browse saved {} offline",
                source.display_name
            )))
            .on_press_maybe(
                (!cloud.busy)
                    .then_some(Message::Cloud(CloudMessage::Offline(source.source.clone()))),
            ),
        );
    }

    controls.into()
}
