use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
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
    Disconnect,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Failure {
    NotRunning,
    BadCredentials,
    Denied,
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning => write!(f, "Discord is not running"),
            Self::BadCredentials => write!(f, "Discord rejected the Client ID or Client Secret"),
            Self::Denied => write!(f, "the authorization was declined in Discord"),
            Self::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Failure {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    Idle,
    Connecting,
    Connected(String),
    Failed(Failure),
}

static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
static REVISION: AtomicU64 = AtomicU64::new(0);
static NEXT_HOLD: AtomicU64 = AtomicU64::new(1);

fn set_status(status: Status) {
    *STATUS.lock().unwrap_or_else(|error| error.into_inner()) = status;
    REVISION.fetch_add(1, Ordering::Release);
}

pub fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

pub fn reset_status() {
    set_status(Status::Idle);
}

static LINKED: Mutex<Option<Option<(String, String)>>> = Mutex::new(None);

pub fn linked_user(client_id: &str) -> Option<String> {
    let mut linked = LINKED.lock().unwrap_or_else(|error| error.into_inner());
    let entry = linked.get_or_insert_with(|| {
        Tokens::load_any().map(|tokens| (tokens.client_id, tokens.username))
    });
    match entry {
        Some((id, name)) if id == client_id => Some(name.clone()),
        _ => None,
    }
}

fn set_linked(value: Option<(String, String)>) {
    *LINKED.lock().unwrap_or_else(|error| error.into_inner()) = Some(value);
    REVISION.fetch_add(1, Ordering::Release);
}

pub fn disconnect() {
    if let Some(worker) = worker() {
        let _ = worker.send(Request::Disconnect);
    }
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
            id: NEXT_HOLD.fetch_add(1, Ordering::Relaxed),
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
                Request::Disconnect => {
                    self.restore();
                    self.holders.clear();
                    self.client = None;
                    self.app = None;
                    Tokens::forget();
                    set_linked(None);
                    set_status(Status::Idle);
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
                    Ok((client, username)) => {
                        set_status(Status::Connected(username));
                        self.client = Some(client);
                    }
                    Err(error) => {
                        let failure = match error.downcast_ref::<Failure>() {
                            Some(failure) => failure.clone(),
                            None => Failure::Other(error.to_string()),
                        };
                        set_status(Status::Failed(failure));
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
            Request::Engage { .. } | Request::Connect(_) | Request::Disconnect => None,
        })
        .collect();
    let engaged: HashSet<u64> = requests
        .iter()
        .filter_map(|request| match request {
            Request::Engage { id, .. } => Some(*id),
            Request::Release { .. } | Request::Connect(_) | Request::Disconnect => None,
        })
        .collect();
    requests
        .into_iter()
        .filter(|request| match request {
            Request::Engage { id, .. } => !released.contains(id),
            Request::Release { id } => !engaged.contains(id),
            Request::Connect(_) | Request::Disconnect => true,
        })
        .collect()
}

#[cfg(target_os = "windows")]
type Pipe = std::fs::File;

#[cfg(target_os = "macos")]
type Pipe = std::os::unix::net::UnixStream;

struct Client {
    pipe: Pipe,
    nonce: u64,
}

impl Client {
    fn connect(app: DiscordApp) -> Result<(Self, String)> {
        let pipe = open_pipe()?;
        let mut client = Self { pipe, nonce: 0 };
        client.write(OP_HANDSHAKE, &json!({ "v": 1, "client_id": app.client_id }))?;
        let (op, ready) = client.read()?;
        if op == OP_CLOSE || ready["evt"] != "READY" {
            bail!("Discord refused the connection: {ready}");
        }
        let username = client.authenticate(&app)?;
        Ok((client, username))
    }

    fn authenticate(&mut self, app: &DiscordApp) -> Result<String> {
        if let Some(mut saved) = Tokens::load(&app.client_id) {
            if !saved.expired()
                && let Some(username) = self.try_token(&saved.access_token)?
            {
                if saved.username != username {
                    saved.username = username.clone();
                    saved.save();
                }
                return Ok(username);
            }
            if let Ok(mut fresh) = Tokens::refresh(app, &saved.refresh_token)
                && let Some(username) = self.try_token(&fresh.access_token)?
            {
                fresh.username = username.clone();
                fresh.save();
                return Ok(username);
            }
        }
        let authorized = self
            .command(
                "AUTHORIZE",
                json!({ "client_id": app.client_id, "scopes": SCOPES }),
            )
            .map_err(|error| match error.downcast_ref::<Refused>() {
                Some(refused) => {
                    tracing::warn!(%refused, "Discord refused the authorization");
                    Failure::Denied.into()
                }
                None => error,
            })?;
        let code = authorized["code"]
            .as_str()
            .ok_or_else(|| eyre!("Discord sent no authorization code"))?;
        let mut tokens = Tokens::exchange(app, code).map_err(|_| eyre!(Failure::BadCredentials))?;
        let Some(username) = self.try_token(&tokens.access_token)? else {
            bail!(Failure::BadCredentials);
        };
        tokens.username = username.clone();
        tokens.save();
        Ok(username)
    }

    fn try_token(&mut self, token: &str) -> Result<Option<String>> {
        match self.command("AUTHENTICATE", json!({ "access_token": token })) {
            Ok(data) => {
                let user = &data["user"];
                let name = user["global_name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .or_else(|| user["username"].as_str())
                    .unwrap_or("Discord")
                    .to_owned();
                Ok(Some(name))
            }
            Err(error) if error.downcast_ref::<Refused>().is_some() => Ok(None),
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

#[cfg(target_os = "windows")]
fn open_pipe() -> Result<Pipe> {
    for index in 0..10 {
        let path = format!(r"\\.\pipe\discord-ipc-{index}");
        if let Ok(pipe) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            return Ok(pipe);
        }
    }
    bail!(Failure::NotRunning)
}

#[cfg(target_os = "macos")]
fn open_pipe() -> Result<Pipe> {
    let mut dirs: Vec<PathBuf> = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    dirs.push(std::env::temp_dir());
    dirs.push(PathBuf::from("/tmp"));
    for dir in dirs {
        for index in 0..10 {
            if let Ok(stream) =
                std::os::unix::net::UnixStream::connect(dir.join(format!("discord-ipc-{index}")))
            {
                return Ok(stream);
            }
        }
    }
    bail!(Failure::NotRunning)
}

#[derive(Deserialize, Serialize)]
struct Tokens {
    client_id: String,
    access_token: String,
    refresh_token: String,
    expires_at: u64,
    #[serde(default)]
    username: String,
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

    fn load_any() -> Option<Self> {
        let bytes = std::fs::read(Self::path()?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn load(client_id: &str) -> Option<Self> {
        Self::load_any().filter(|tokens| tokens.client_id == client_id)
    }

    fn forget() {
        if let Some(path) = Self::path() {
            let _ = std::fs::remove_file(path);
        }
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
        set_linked(Some((self.client_id.clone(), self.username.clone())));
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
            username: String::new(),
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
                Request::Connect(_) | Request::Disconnect => (false, 0),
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
