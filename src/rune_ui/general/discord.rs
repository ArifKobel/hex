use rune::{El, TextEdit};
use rune_kit::{Button, ButtonVariant, ControlSize, TextInput};

use super::super::Ui;
use super::super::controls::{ButtonKind, CardRow, Paint, button, icon_row};
use super::super::icons::{GLOBE, KEYBOARD, MUTE};
use crate::app_settings::DiscordVoice;
use crate::desktop::i18n::tr;

const PORTAL_URL: &str = "https://discord.com/developers/applications";
const FIELD_WIDTH: f32 = 220.0;

#[derive(Default)]
pub(in crate::rune_ui) struct DiscordForm {
    client_id: TextEdit,
    client_secret: TextEdit,
}

pub(super) fn rows(ui: &Ui, p: Paint, layer: &mut Vec<El>) -> Vec<CardRow> {
    if ui.platform.caps.os != super::super::platform::Os::Windows {
        return Vec::new();
    }
    let settings = &ui.settings;
    let mut rows = vec![
        icon_row(
            p,
            "discord-voice",
            &MUTE,
            tr("Discord while dictating"),
            Some(tr("Mute: your microphone. Full mute: microphone and sound.")),
            super::pick_select(
                ui,
                p,
                "discord-voice-pick",
                tr("Discord while dictating"),
                DiscordVoice::ALL
                    .iter()
                    .map(|mode| tr(mode.label()))
                    .collect(),
                DiscordVoice::ALL
                    .iter()
                    .position(|mode| *mode == settings.discord_voice)
                    .unwrap_or(0),
                |ui, index| {
                    let mode = DiscordVoice::ALL[index];
                    if ui.settings.discord_voice != mode {
                        ui.update(|settings| settings.discord_voice = mode);
                    }
                },
                layer,
            ),
        )
        .into(),
        icon_row(
            p,
            "discord-guide",
            &GLOBE,
            tr("Set up once"),
            Some(tr(
                "1. Create an application in the Discord Developer Portal. 2. Under OAuth2, copy the Client ID, reset and copy the Client Secret, and add http://localhost as a redirect. 3. Paste both below, press Connect, and approve Hex in Discord.",
            )),
            portal_link(p),
        )
        .into(),
    ];
    let saved_id = settings.discord_client_id.clone().unwrap_or_default();
    rows.push(
        icon_row(
            p,
            "discord-client-id",
            &KEYBOARD,
            tr("Client ID"),
            None,
            TextInput::new(&ui.discord.client_id)
                .placeholder(if saved_id.is_empty() {
                    "123456789012345678".to_owned()
                } else {
                    saved_id
                })
                .label(tr("Client ID"))
                .width(Some(FIELD_WIDTH))
                .on_edit(|ui: &mut Ui| &mut ui.discord.client_id)
                .build(p.k)
                .key("discord-client-id-field"),
        )
        .into(),
    );
    let secret_saved = settings
        .discord_client_secret
        .as_deref()
        .is_some_and(|secret| !secret.trim().is_empty());
    rows.push(
        icon_row(
            p,
            "discord-client-secret",
            &KEYBOARD,
            tr("Client secret"),
            None,
            TextInput::new(&ui.discord.client_secret)
                .placeholder(if secret_saved {
                    tr("Saved").to_owned()
                } else {
                    String::new()
                })
                .label(tr("Client secret"))
                .secure()
                .width(Some(FIELD_WIDTH))
                .on_edit(|ui: &mut Ui| &mut ui.discord.client_secret)
                .build(p.k)
                .key("discord-client-secret-field"),
        )
        .into(),
    );
    rows.push(
        icon_row(
            p,
            "discord-connection",
            &GLOBE,
            tr("Connection"),
            Some(&status_line()),
            button(
                p,
                "discord-connect",
                tr("Connect"),
                ButtonKind::Secondary,
                |ui: &mut Ui, _| connect(ui),
            ),
        )
        .into(),
    );
    rows
}

fn portal_link(p: Paint) -> El {
    Button::new(tr("Open portal"))
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(|ui: &mut Ui| {
            if ui.live()
                && let Err(error) = crate::desktop::opencode_catalog::open_url(PORTAL_URL)
            {
                ui.error = Some(format!("{error:#}"));
            }
        })
        .build(p.k)
        .key("discord-portal")
}

fn connect(ui: &mut Ui) {
    let typed_id = ui.discord.client_id.text.trim().to_owned();
    let typed_secret = ui.discord.client_secret.text.trim().to_owned();
    if !typed_id.is_empty() || !typed_secret.is_empty() {
        ui.update(|settings| {
            if !typed_id.is_empty() {
                settings.discord_client_id = Some(typed_id.clone());
            }
            if !typed_secret.is_empty() {
                settings.discord_client_secret = Some(typed_secret.clone());
            }
        });
        ui.discord = DiscordForm::default();
    }
    let app = match (
        ui.settings.discord_client_id.as_deref().map(str::trim),
        ui.settings.discord_client_secret.as_deref().map(str::trim),
    ) {
        (Some(id), Some(secret)) if !id.is_empty() && !secret.is_empty() => {
            crate::app_settings::DiscordApp {
                client_id: id.to_owned(),
                client_secret: secret.to_owned(),
            }
        }
        _ => {
            ui.error = Some(tr("Enter the Client ID and Client Secret first").to_owned());
            return;
        }
    };
    if ui.live() {
        start(app);
    }
}

#[cfg(target_os = "windows")]
fn start(app: crate::app_settings::DiscordApp) {
    crate::windows::discord_voice::connect(app);
}

#[cfg(not(target_os = "windows"))]
fn start(_app: crate::app_settings::DiscordApp) {}

#[cfg(target_os = "windows")]
fn status_line() -> String {
    use crate::windows::discord_voice::Status;
    match crate::windows::discord_voice::status() {
        Status::Idle => tr("Not connected yet").to_owned(),
        Status::Connecting => tr("Approve Hex in the Discord window").to_owned(),
        Status::Connected => tr("Connected").to_owned(),
        Status::Failed(error) => format!("{}: {error}", tr("Could not connect")),
    }
}

#[cfg(not(target_os = "windows"))]
fn status_line() -> String {
    String::new()
}
