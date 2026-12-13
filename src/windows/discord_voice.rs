use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use color_eyre::eyre::{Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::app_settings::{DiscordApp, DiscordVoice};

const TOKEN_URL: &str = "https://discord.com/api/oauth2/token";
const SCOPES: [&str; 3] = ["rpc", "rpc.voice.read", "rpc.voice.write"];
const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const MAX_FRAME: usize = 1 << 20;

enum Request {
    Engage { id: u64, mode: DiscordVoice },
    Release { id: u64 },
    Connect(DiscordApp),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    Idle,
    Connecting,
    Connected,
    Failed(String),
}

static STATUS: Mutex<Status> = Mutex::new(Status::Idle);

fn set_status(status: Status) {
    *STATUS.lock().unwrap_or_else(|error| error.into_inner()) = status;
}

pub fn status() -> Status {
    STATUS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

pub fn connect(app: DiscordApp) {
    if let Some(worker) = worker() {
        let _ = worker.send(Request::Connect(app));
    }
}

pub struct DiscordHold {
    id: u64,
    engaged: bool,
}

impl DiscordHold {
    pub fn new() -> Self {
        Self {
            id: crate::audio::effect_holds::next_session_id(),
            engaged: false,
        }
    }

    pub fn engage(&mut self) {
        let mode = crate::app_settings::discord_voice();
        if mode == DiscordVoice::Off || self.engaged {
            return;
        }
        if let Some(worker) = worker() {
            self.engaged = worker.send(Request::Engage { id: self.id, mode }).is_ok();
        }
    }

    pub fn release(&mut self) {
        if !self.engaged {
            return;
        }
        self.engaged = false;
        if let Some(worker) = worker() {
            let _ = worker.send(Request::Release { id: self.id });
        }
    }
}

impl Drop for DiscordHold {
    fn drop(&mut self) {
        self.release();
    }
}

fn worker() -> Option<Sender<Request>> {
    static WORKER: OnceLock<Option<Sender<Request>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (requests, receiver) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("discord-voice".into())
                .spawn(move || Worker::default().serve(receiver));
            if let Err(error) = &spawned {
                tracing::warn!(%error, "could not start Discord voice control");
            }
            spawned.ok().map(|_| requests)
        })
        .clone()
}

#[derive(Clone, Copy)]
struct VoiceState {
    mute: bool,
    deaf: bool,
}

#[derive(Default)]
struct Worker {
    client: Option<Client>,
    holders: HashSet<u64>,
    before: Option<VoiceState>,
    app: Option<DiscordApp>,
}

impl Worker {
    fn serve(mut self, receiver: Receiver<Request>) {
        while let Ok(request) = receiver.recv() {
            let mut pending = vec![request];
            while let Ok(next) = receiver.try_recv() {
                pending.push(next);
            }
            self.handle(collapse(pending));
        }
        self.restore();
    }

    fn handle(&mut self, requests: Vec<Request>) {
        for request in requests {
            match request {
                Request::Engage { id, mode } => {
                    let first = self.holders.is_empty();
                    self.holders.insert(id);
                    if first {
                        self.silence(mode);
                    }
                }
                Request::Release { id } => {
                    if self.holders.remove(&id) && self.holders.is_empty() {
                        self.restore();
                    }
                }
                Request::Connect(app) => {
                    if self.holders.is_empty() {
                        self.client = None;
                    }
                    self.app = Some(app);
                    if let Err(error) = self.with_client(|_| Ok(())) {
                        tracing::warn!(error = %error, "could not connect to Discord");
                    }
                }
            }
        }
    }

    fn silence(&mut self, mode: DiscordVoice) {
        let wanted = match mode {
            DiscordVoice::Off => return,
            DiscordVoice::Mute => json!({ "mute": true }),
            DiscordVoice::Deafen => json!({ "deaf": true }),
        };
        let result = self.with_client(|client| {
            let before = client.voice_state()?;
            client.set_voice(wanted.clone())?;
            Ok(before)
        });
        match result {
            Ok(before) => self.before = Some(before),
            Err(error) => tracing::warn!(error = %error, "could not silence Discord"),
        }
    }

    fn restore(&mut self) {
        let Some(before) = self.before.take() else {
            return;
        };
        let result = self.with_client(|client| {
            client.set_voice(json!({ "deaf": before.deaf, "mute": before.mute }))
        });
        if let Err(error) = result {
            tracing::warn!(error = %error, "could not restore Discord voice state");
        }
    }

    fn with_client<T>(&mut self, mut action: impl FnMut(&mut Client) -> Result<T>) -> Result<T> {
        for attempt in 0..2 {
            if self.client.is_none() {
                let app = self
                    .app
                    .clone()
                    .or_else(crate::app_settings::discord_app)
                    .ok_or_else(|| eyre!("enter the Client ID and Client Secret first"))?;
                set_status(Status::Connecting);
                match Client::connect(app) {
                    Ok(client) => {
                        set_status(Status::Connected);
                        self.client = Some(client);
                    }
                    Err(error) => {
                        set_status(Status::Failed(error.to_string()));
                        return Err(error);
                    }
                }
            }
            let client = self.client.as_mut().expect("connected above");
            match action(client) {
                Ok(value) => return Ok(value),
                Err(error) if attempt == 0 => {
                    tracing::info!(error = %error, "reconnecting to Discord");
                    self.client = None;
                }
                Err(error) => return Err(error),
            }
        }
        unreachable!("the loop returns on its second attempt")
    }
}

fn collapse(requests: Vec<Request>) -> Vec<Request> {
    let released: HashSet<u64> = requests
        .iter()
        .filter_map(|request| match request {
            Request::Release { id } => Some(*id),
            Request::Engage { .. } | Request::Connect(_) => None,
        })
        .collect();
    let engaged: HashSet<u64> = requests
        .iter()
        .filter_map(|request| match request {
            Request::Engage { id, .. } => Some(*id),
            Request::Release { .. } | Request::Connect(_) => None,
        })
        .collect();
    requests
        .into_iter()
        .filter(|request| match request {
            Request::Engage { id, .. } => !released.contains(id),
            Request::Release { id } => !engaged.contains(id),
            Request::Connect(_) => true,
        })
        .collect()
}

struct Client {
    pipe: File,
    nonce: u64,
}

impl Client {
    fn connect(app: DiscordApp) -> Result<Self> {
        let pipe = open_pipe()?;
        let mut client = Self { pipe, nonce: 0 };
        client.write(OP_HANDSHAKE, &json!({ "v": 1, "client_id": app.client_id }))?;
        let (op, ready) = client.read()?;
        if op == OP_CLOSE || ready["evt"] != "READY" {
            bail!("Discord refused the connection: {ready}");
        }
        client.authenticate(&app)?;
        Ok(client)
    }

    fn authenticate(&mut self, app: &DiscordApp) -> Result<()> {
        if let Some(saved) = Tokens::load(&app.client_id) {
            if !saved.expired() && self.try_token(&saved.access_token)? {
                return Ok(());
            }
            if let Ok(fresh) = Tokens::refresh(app, &saved.refresh_token)
                && self.try_token(&fresh.access_token)?
            {
                fresh.save();
                return Ok(());
            }
        }
        let authorized = self.command(
            "AUTHORIZE",
            json!({ "client_id": app.client_id, "scopes": SCOPES }),
        )?;
        let code = authorized["code"]
            .as_str()
            .ok_or_else(|| eyre!("Discord sent no authorization code"))?;
        let tokens = Tokens::exchange(app, code)?;
        if !self.try_token(&tokens.access_token)? {
            bail!("Discord rejected the new access token");
        }
        tokens.save();
        Ok(())
    }

    fn try_token(&mut self, token: &str) -> Result<bool> {
        match self.command("AUTHENTICATE", json!({ "access_token": token })) {
            Ok(_) => Ok(true),
            Err(error) if error.downcast_ref::<Refused>().is_some() => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn voice_state(&mut self) -> Result<VoiceState> {
        let data = self.command("GET_VOICE_SETTINGS", json!({}))?;
        Ok(VoiceState {
            mute: data["mute"].as_bool().unwrap_or(false),
            deaf: data["deaf"].as_bool().unwrap_or(false),
        })
    }

    fn set_voice(&mut self, args: Value) -> Result<()> {
        self.command("SET_VOICE_SETTINGS", args).map(|_| ())
    }

    fn command(&mut self, cmd: &str, args: Value) -> Result<Value> {
        self.nonce += 1;
        let nonce = self.nonce.to_string();
        self.write(
            OP_FRAME,
            &json!({ "cmd": cmd, "args": args, "nonce": nonce }),
        )?;
        loop {
            let (op, reply) = self.read()?;
            if op == OP_CLOSE {
                bail!("Discord closed the connection: {reply}");
            }
            if reply["nonce"] != nonce.as_str() {
                continue;
            }
            if reply["evt"] == "ERROR" {
                return Err(Refused(reply["data"].to_string()).into());
            }
            return Ok(reply["data"].clone());
        }
    }

    fn write(&mut self, op: u32, payload: &Value) -> Result<()> {
        let body = serde_json::to_vec(payload)?;
        let mut frame = Vec::with_capacity(8 + body.len());
        frame.extend_from_slice(&op.to_le_bytes());
        frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
        frame.extend_from_slice(&body);
        self.pipe.write_all(&frame)?;
        self.pipe.flush()?;
        Ok(())
    }

    fn read(&mut self) -> Result<(u32, Value)> {
        let mut header = [0u8; 8];
        self.pipe.read_exact(&mut header)?;
        let op = u32::from_le_bytes(header[..4].try_into().expect("four bytes"));
        let len = u32::from_le_bytes(header[4..].try_into().expect("four bytes")) as usize;
        if len > MAX_FRAME {
            bail!("Discord sent a frame of {len} bytes");
        }
        let mut body = vec![0u8; len];
        self.pipe.read_exact(&mut body)?;
        Ok((op, serde_json::from_slice(&body)?))
    }
}

#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Discord refused: {}", self.0)
    }
}

impl std::error::Error for Refused {}

fn open_pipe() -> Result<File> {
    for index in 0..10 {
        let path = format!(r"\\.\pipe\discord-ipc-{index}");
        if let Ok(pipe) = OpenOptions::new().read(true).write(true).open(&path) {
            return Ok(pipe);
        }
    }
    bail!("Discord is not running")
}

#[derive(Deserialize, Serialize)]
struct Tokens {
    client_id: String,
    access_token: String,
    refresh_token: String,
    expires_at: u64,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
}

impl Tokens {
    fn path() -> Option<PathBuf> {
        crate::app_paths::support_dir()
            .ok()
            .map(|dir| dir.join("discord-rpc.json"))
    }

    fn load(client_id: &str) -> Option<Self> {
        let bytes = std::fs::read(Self::path()?).ok()?;
        let tokens: Self = serde_json::from_slice(&bytes).ok()?;
        (tokens.client_id == client_id).then_some(tokens)
    }

    fn save(&self) {
        let Some(path) = Self::path() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = crate::app_paths::create_private_dir(dir);
        }
        if let Ok(bytes) = serde_json::to_vec(self)
            && let Err(error) = std::fs::write(&path, bytes)
        {
            tracing::warn!(%error, "could not save the Discord token");
        }
    }

    fn expired(&self) -> bool {
        now() + 60 >= self.expires_at
    }

    fn exchange(app: &DiscordApp, code: &str) -> Result<Self> {
        Self::request(app, &[("grant_type", "authorization_code"), ("code", code)]).or_else(|_| {
            Self::request(
                app,
                &[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", "http://localhost"),
                ],
            )
        })
    }

    fn refresh(app: &DiscordApp, refresh_token: &str) -> Result<Self> {
        Self::request(
            app,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ],
        )
    }

    fn request(app: &DiscordApp, grant: &[(&str, &str)]) -> Result<Self> {
        let agent = crate::net::agent(TOKEN_URL, |config| {
            config
                .timeout_global(Some(Duration::from_secs(15)))
                .http_status_as_error(true)
        });
        let mut form = vec![
            ("client_id", app.client_id.as_str()),
            ("client_secret", app.client_secret.as_str()),
        ];
        form.extend_from_slice(grant);
        let mut response = agent.post(TOKEN_URL).send_form(form).map_err(|error| {
            eyre!(
                "Discord token request failed: {}",
                crate::net::reason(&error)
            )
        })?;
        let reply: TokenReply = serde_json::from_slice(&response.body_mut().read_to_vec()?)?;
        Ok(Self {
            client_id: app.client_id.clone(),
            access_token: reply.access_token,
            refresh_token: reply.refresh_token,
            expires_at: now() + reply.expires_in,
        })
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(requests: &[Request]) -> Vec<(bool, u64)> {
        requests
            .iter()
            .map(|request| match request {
                Request::Engage { id, .. } => (true, *id),
                Request::Release { id } => (false, *id),
                Request::Connect(_) => (false, 0),
            })
            .collect()
    }

    #[test]
    fn a_hold_released_while_queued_never_reaches_discord() {
        let requests = vec![
            Request::Engage {
                id: 1,
                mode: DiscordVoice::Mute,
            },
            Request::Release { id: 1 },
            Request::Engage {
                id: 2,
                mode: DiscordVoice::Deafen,
            },
        ];
        assert_eq!(ids(&collapse(requests)), vec![(true, 2)]);
    }

    #[test]
    fn overlapping_holds_restore_only_after_the_last() {
        let mut worker = Worker::default();
        worker.holders.insert(1);
        worker.holders.insert(2);
        worker.handle(vec![Request::Release { id: 1 }]);
        assert_eq!(worker.holders.len(), 1);
    }
}
