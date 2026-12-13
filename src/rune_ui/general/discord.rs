use std::time::{Duration, Instant};

use rune::{El, TextEdit, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Loader, TextInput};

use super::super::Ui;
use super::super::controls::{
    ButtonKind, CardRow, DESCRIPTION, ModalWidth, Paint, button, button_enabled, fixed_select,
    icon_row, modal_panel, modal_sheet,
};
use super::super::icons::{GLOBE, MUTE};
use super::super::overlays::Modal;
use crate::app_settings::{DiscordApp, DiscordVoice};
use crate::desktop::i18n::tr;

const PORTAL_URL: &str = "https://discord.com/developers/applications";
const REDIRECT_URI: &str = "http://localhost";
const FIELD_WIDTH: f32 = 300.0;
const CLOSE_AFTER: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Step {
    #[default]
    CreateApp,
    Credentials,
    Approve,
}

impl Step {
    const fn index(self) -> usize {
        match self {
            Self::CreateApp => 0,
            Self::Credentials => 1,
            Self::Approve => 2,
        }
    }
}

#[derive(Default)]
pub(in crate::rune_ui) struct DiscordForm {
    step: Step,
    client_id: TextEdit,
    client_secret: TextEdit,
    redirect: TextEdit,
    seen_revision: u64,
    close_at: Option<Instant>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Link {
    Off,
    Linked(String),
}

fn link(ui: &Ui) -> Link {
    let Some(id) = ui
        .settings
        .discord_client_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Link::Off;
    };
    match linked_user(id) {
        Some(name) => Link::Linked(name),
        None => Link::Off,
    }
}

pub(super) fn rows(ui: &Ui, p: Paint, layer: &mut Vec<El>) -> Vec<CardRow> {
    if !matches!(
        ui.platform.caps.os,
        super::super::platform::Os::Windows | super::super::platform::Os::Macos
    ) {
        return Vec::new();
    }
    let linked = link(ui);
    let connection = match &linked {
        Link::Linked(name) if name.is_empty() => icon_row(
            p,
            "discord-connection",
            &GLOBE,
            tr("Discord connection"),
            Some(tr("Connected")),
            disconnect_button(p),
        ),
        Link::Linked(name) => icon_row(
            p,
            "discord-connection",
            &GLOBE,
            tr("Discord connection"),
            Some(&format!("{} {name}", tr("Connected as"))),
            disconnect_button(p),
        ),
        Link::Off => icon_row(
            p,
            "discord-connection",
            &GLOBE,
            tr("Discord connection"),
            Some(tr("Not connected")),
            button(
                p,
                "discord-set-up",
                tr("Set up"),
                ButtonKind::Secondary,
                |ui: &mut Ui, _| open(ui),
            ),
        ),
    };
    let selected = DiscordVoice::ALL
        .iter()
        .position(|mode| *mode == ui.settings.discord_voice)
        .unwrap_or(0);
    let mode = if linked == Link::Off {
        icon_row(
            p,
            "discord-voice",
            &MUTE,
            tr("While dictating"),
            Some(tr("Available once Discord is connected")),
            fixed_select(
                p,
                "discord-voice-pick",
                tr("While dictating"),
                tr(DiscordVoice::ALL[selected].label()),
            ),
        )
    } else {
        icon_row(
            p,
            "discord-voice",
            &MUTE,
            tr("While dictating"),
            Some(tr(
                "Mute: microphone off. Full mute: microphone and sound off.",
            )),
            super::pick_select(
                ui,
                p,
                "discord-voice-pick",
                tr("While dictating"),
                DiscordVoice::ALL
                    .iter()
                    .map(|mode| tr(mode.label()))
                    .collect(),
                selected,
                |ui, index| {
                    let mode = DiscordVoice::ALL[index];
                    if ui.settings.discord_voice != mode {
                        ui.update(|settings| settings.discord_voice = mode);
                    }
                },
                layer,
            ),
        )
    };
    vec![connection.into(), mode.into()]
}

fn disconnect_button(p: Paint) -> El {
    Button::new(tr("Disconnect"))
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(|ui: &mut Ui| {
            ui.update(|settings| {
                settings.discord_client_id = None;
                settings.discord_client_secret = None;
                settings.discord_voice = DiscordVoice::Off;
            });
            if ui.live() {
                disconnect();
            }
        })
        .build(p.k)
        .key("discord-disconnect")
}

fn open(ui: &mut Ui) {
    ui.discord = DiscordForm {
        client_id: TextEdit::new(ui.settings.discord_client_id.clone().unwrap_or_default()),
        redirect: TextEdit::new(REDIRECT_URI.to_owned()),
        seen_revision: revision(),
        ..DiscordForm::default()
    };
    reset_status();
    ui.open_modal(Modal::DiscordSetup);
}

pub(in crate::rune_ui) fn close(ui: &mut Ui) {
    ui.close_modal_if(Modal::DiscordSetup);
}

pub(in crate::rune_ui) fn on_close(ui: &mut Ui) {
    ui.discord = DiscordForm::default();
}

pub(in crate::rune_ui) fn poll(ui: &mut Ui) -> bool {
    if ui.modal != Some(Modal::DiscordSetup) {
        let fresh = revision();
        let changed = fresh != ui.discord.seen_revision;
        ui.discord.seen_revision = fresh;
        return changed;
    }
    if let Some(at) = ui.discord.close_at
        && Instant::now() >= at
    {
        close(ui);
        return true;
    }
    let fresh = revision();
    if fresh == ui.discord.seen_revision {
        return false;
    }
    ui.discord.seen_revision = fresh;
    if ui.discord.step == Step::Approve && matches!(status(), Status::Connected(_)) {
        ui.discord.close_at = Some(Instant::now() + CLOSE_AFTER);
        if ui.settings.discord_voice == DiscordVoice::Off {
            ui.update(|settings| settings.discord_voice = DiscordVoice::Mute);
        }
    }
    true
}

fn id_valid(id: &str) -> bool {
    (17..=20).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn connect(ui: &mut Ui) {
    let id = ui.discord.client_id.text.trim().to_owned();
    let typed_secret = ui.discord.client_secret.text.trim().to_owned();
    let secret = if typed_secret.is_empty() {
        ui.settings
            .discord_client_secret
            .clone()
            .unwrap_or_default()
    } else {
        typed_secret
    };
    if !id_valid(&id) || secret.trim().is_empty() {
        return;
    }
    ui.update(|settings| {
        settings.discord_client_id = Some(id.clone());
        settings.discord_client_secret = Some(secret.clone());
    });
    ui.discord.step = Step::Approve;
    ui.discord.close_at = None;
    if ui.live() {
        start(DiscordApp {
            client_id: id,
            client_secret: secret,
        });
    }
}

pub(in crate::rune_ui) fn modal(ui: &Ui, p: Paint) -> Vec<El> {
    let form = &ui.discord;
    let mut body = vec![progress(p, form.step)];
    let footer = match form.step {
        Step::CreateApp => {
            body.push(lead(
                p,
                tr("Create your own Discord application. Hex uses it to switch your mute on and off. It takes about a minute."),
            ));
            body.push(
                row()
                    .key("discord-portal-row")
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(tr("Developer Portal, then New Application"))
                            .key("discord-portal-hint")
                            .font(DESCRIPTION)
                            .color(p.muted())
                            .grow(1.0)
                            .wrap(),
                    )
                    .child(portal_button(p)),
            );
            vec![
                button(
                    p,
                    "discord-cancel",
                    tr("Cancel"),
                    ButtonKind::Secondary,
                    |ui: &mut Ui, _| close(ui),
                ),
                button(
                    p,
                    "discord-next",
                    tr("Next"),
                    ButtonKind::Primary,
                    |ui: &mut Ui, _| ui.discord.step = Step::Credentials,
                )
                .default_button(),
            ]
        }
        Step::Credentials => {
            let id = form.client_id.text.trim();
            let secret_saved = ui
                .settings
                .discord_client_secret
                .as_deref()
                .is_some_and(|secret| !secret.trim().is_empty());
            let ready =
                id_valid(id) && (!form.client_secret.text.trim().is_empty() || secret_saved);
            body.push(lead(
                p,
                tr("In your application, open OAuth2 and copy both values."),
            ));
            body.push(field(
                p,
                "discord-client-id",
                tr("Client ID"),
                TextInput::new(&form.client_id)
                    .placeholder("123456789012345678")
                    .label(tr("Client ID"))
                    .invalid(!id.is_empty() && !id_valid(id))
                    .width(Some(FIELD_WIDTH))
                    .on_edit(|ui: &mut Ui| &mut ui.discord.client_id)
                    .build(p.k),
                None,
            ));
            body.push(field(
                p,
                "discord-client-secret",
                tr("Client secret"),
                TextInput::new(&form.client_secret)
                    .placeholder(if secret_saved {
                        tr("Saved").to_owned()
                    } else {
                        String::new()
                    })
                    .label(tr("Client secret"))
                    .secure()
                    .width(Some(FIELD_WIDTH))
                    .on_edit(|ui: &mut Ui| &mut ui.discord.client_secret)
                    .build(p.k),
                Some(tr("Under Reset Secret. Stays on this computer.")),
            ));
            body.push(field(
                p,
                "discord-redirect",
                tr("Redirect"),
                TextInput::new(&form.redirect)
                    .label(tr("Redirect"))
                    .read_only(true)
                    .copy_button()
                    .width(Some(FIELD_WIDTH))
                    .on_edit(|ui: &mut Ui| &mut ui.discord.redirect)
                    .build(p.k),
                Some(tr("Add this under Redirects and save.")),
            ));
            vec![
                button(
                    p,
                    "discord-back",
                    tr("Back"),
                    ButtonKind::Secondary,
                    |ui: &mut Ui, _| ui.discord.step = Step::CreateApp,
                ),
                button_enabled(
                    p,
                    "discord-connect",
                    tr("Connect"),
                    ButtonKind::Primary,
                    ready,
                    |ui: &mut Ui, _| connect(ui),
                )
                .default_button(),
            ]
        }
        Step::Approve => approve(p, &mut body),
    };
    let panel = modal_panel(
        p,
        "discord-sheet",
        tr("Connect Discord"),
        ModalWidth::Narrow,
        body,
        footer,
    );
    Vec::from(modal_sheet(p, "discord", panel, close))
}

fn approve(p: Paint, body: &mut Vec<El>) -> Vec<El> {
    let back = button(
        p,
        "discord-back",
        tr("Back"),
        ButtonKind::Secondary,
        |ui: &mut Ui, _| {
            ui.discord.step = Step::Credentials;
            ui.discord.close_at = None;
        },
    );
    match status() {
        Status::Connected(name) => {
            let line = if name.is_empty() {
                tr("Connected").to_owned()
            } else {
                format!("{} {name}", tr("Connected as"))
            };
            body.push(centered(p, None, &line, None));
            vec![
                button(
                    p,
                    "discord-done",
                    tr("Done"),
                    ButtonKind::Primary,
                    |ui: &mut Ui, _| close(ui),
                )
                .default_button(),
            ]
        }
        Status::Failed(failure) => {
            body.push(
                text(tr("Could not connect"))
                    .key("discord-failed")
                    .color(p.danger())
                    .mx(super::super::controls::METRICS.row_px),
            );
            body.push(lead(p, &failure_text(&failure)));
            vec![
                back,
                button(
                    p,
                    "discord-retry",
                    tr("Try again"),
                    ButtonKind::Primary,
                    |ui: &mut Ui, _| connect(ui),
                )
                .default_button(),
            ]
        }
        Status::Idle | Status::Connecting => {
            body.push(centered(
                p,
                Some(Loader::new().build(p.k)),
                tr("Approve Hex in Discord."),
                Some(tr("Discord now shows a window. Click Authorize there.")),
            ));
            vec![
                back,
                button_enabled(
                    p,
                    "discord-done",
                    tr("Done"),
                    ButtonKind::Primary,
                    false,
                    |_: &mut Ui, _| {},
                ),
            ]
        }
    }
}

fn failure_text(failure: &Failure) -> String {
    match failure {
        Failure::NotRunning => {
            tr("Discord is not running. Start Discord and try again.").to_owned()
        }
        Failure::BadCredentials => tr(
            "Discord did not accept the Client ID or Client Secret. Check both and the redirect.",
        )
        .to_owned(),
        Failure::Denied => tr("The request was declined in Discord.").to_owned(),
        Failure::Other(error) => error.clone(),
    }
}

fn progress(p: Paint, step: Step) -> El {
    let segment = |index: usize| {
        el().key(format!("discord-step-{index}"))
            .h(3.0)
            .grow(1.0)
            .radius(2.0)
            .fill(if index <= step.index() {
                p.text()
            } else {
                p.k.c.border_weak
            })
    };
    row()
        .key("discord-steps")
        .role("none")
        .gap(6.0)
        .mx(super::super::controls::METRICS.row_px)
        .children((0..3).map(segment))
}

fn lead(p: Paint, copy: &str) -> El {
    text(copy)
        .key("discord-lead")
        .color(p.text())
        .wrap()
        .mx(super::super::controls::METRICS.row_px)
}

fn field(p: Paint, key: &str, label: &str, input: El, hint: Option<&str>) -> El {
    let mut column = col()
        .key(key.to_owned())
        .gap(4.0)
        .mx(super::super::controls::METRICS.row_px)
        .child(text(label).key("label").font(DESCRIPTION).color(p.muted()))
        .child(input.key("field"));
    if let Some(hint) = hint {
        column = column.child(
            text(hint)
                .key("hint")
                .font(DESCRIPTION)
                .color(p.muted())
                .wrap(),
        );
    }
    column
}

fn centered(p: Paint, icon: Option<El>, title: &str, detail: Option<&str>) -> El {
    let mut column = col()
        .key("discord-approve")
        .gap(8.0)
        .center()
        .py(8.0)
        .children(icon);
    column = column.child(text(title).key("title").color(p.text()).wrap());
    if let Some(detail) = detail {
        column = column.child(
            text(detail)
                .key("detail")
                .font(DESCRIPTION)
                .color(p.muted())
                .wrap(),
        );
    }
    column
}

fn portal_button(p: Paint) -> El {
    button(
        p,
        "discord-portal",
        tr("Open portal"),
        ButtonKind::Secondary,
        |ui: &mut Ui, _| {
            if ui.live()
                && let Err(error) = crate::desktop::opencode_catalog::open_url(PORTAL_URL)
            {
                ui.error = Some(format!("{error:#}"));
            }
        },
    )
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
use crate::discord_voice::{Failure, Status};

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn status() -> Status {
    crate::discord_voice::status()
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn revision() -> u64 {
    crate::discord_voice::revision()
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn reset_status() {
    crate::discord_voice::reset_status();
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn linked_user(client_id: &str) -> Option<String> {
    crate::discord_voice::linked_user(client_id)
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn start(app: DiscordApp) {
    crate::discord_voice::connect(app);
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn disconnect() {
    crate::discord_voice::disconnect();
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
enum Failure {
    NotRunning,
    BadCredentials,
    Denied,
    Other(String),
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[allow(dead_code)]
#[derive(Clone, Debug, Eq, PartialEq)]
enum Status {
    Idle,
    Connecting,
    Connected(String),
    Failed(Failure),
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn status() -> Status {
    Status::Idle
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn revision() -> u64 {
    0
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn reset_status() {}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn linked_user(_client_id: &str) -> Option<String> {
    None
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn start(_app: DiscordApp) {}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn disconnect() {}

#[cfg(test)]
mod tests {
    use super::id_valid;

    #[test]
    fn a_client_id_is_a_discord_snowflake() {
        assert!(id_valid("1581681244033388666"));
        assert!(!id_valid("12345"));
        assert!(!id_valid("15816812440333886x6"));
    }
}
