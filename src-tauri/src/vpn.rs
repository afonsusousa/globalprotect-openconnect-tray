//! VPN control through `gpservice`, the same privileged backend the official GUI uses.
//!
//! 1. `gpservice --desktop-credentials` is started via pkexec. The packaged polkit
//!    policy (`com.yuezk.gpgui.service`, `allow_active=yes`) authorizes it without
//!    a password for the active desktop user, exactly as for the official GUI.
//! 2. The service writes a one-off session credential to our stdout pipe; we use it
//!    for the Noise-encrypted WebSocket handshake. Closing its stdin (i.e. quitting
//!    the tray) makes the service disconnect and exit.
//! 3. Sign-in runs unprivileged: `gpclient connect --cookie-only` does the portal,
//!    SAML/password and gateway login as the desktop user and prints the cookie.
//! 4. The cookie is handed to the service in a `Connect` request; it builds the tunnel.
//!
//! Once a connection is up it becomes the *target*: if the tunnel drops unexpectedly, or
//! the network comes back after NetworkManager took the VPN down (suspend, Wi-Fi loss),
//! the same sign-in and connect run again, a few times with backoff. Disconnecting by
//! hand clears the target.

use std::{
  collections::{HashMap, VecDeque},
  env,
  path::PathBuf,
  process::Stdio,
  sync::{Arc, Mutex},
  time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use gpapi::{
  gateway::Gateway,
  hip::HipSource,
  os_profile::{
    OsProfile,
    desktop::{collect_profile, runtime_client_os},
  },
  service::{
    event::WsEvent,
    request::{ConnectRequest, DisconnectRequest, WsRequest},
    transport::{
      ClientMessage, ClientPrelude, HIP_PROTOCOL_VERSION, MAX_WS_MESSAGE, NoiseInitiator, NoiseTransport, ServerMessage,
      ServerPrelude, ServiceResult, SessionCredential,
    },
    vpn_state::{ConnectInfo, VpnState},
  },
  session::{
    GatewayAuthentication, InternalSessionPolicy,
    desktop::{AuthenticatedGateway, ConnectionPlan},
  },
  utils::endpoint::ws_endpoint,
};
use serde::Serialize;
use tokio::{
  io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
  net::TcpStream,
  process::{ChildStdout, Command},
  sync::{mpsc, oneshot},
};
use tokio_tungstenite::{
  MaybeTlsStream, WebSocketStream, connect_async_with_config,
  tungstenite::{Message, protocol::WebSocketConfig},
};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::profile::Profile;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const MAX_LOG_LINES: usize = 1000;
const MAX_CREDENTIAL_FRAME: usize = 4096;
/// How long to wait before each automatic reconnect attempt; after the last one, give up.
const RETRY_DELAYS: [Duration; 3] = [Duration::from_secs(3), Duration::from_secs(10), Duration::from_secs(30)];

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Status {
  Disconnected,
  Connecting {
    profile_id: String,
    profile_name: String,
    /// An automatic attempt after a drop or network resume, not one the user started.
    reconnecting: bool,
  },
  Connected {
    profile_id: Option<String>,
    profile_name: Option<String>,
    since: u64,
  },
  Disconnecting,
  Error {
    message: String,
  },
}

impl Status {
  pub fn label(&self) -> String {
    match self {
      Status::Disconnected => "Disconnected".into(),
      Status::Connecting {
        profile_name,
        reconnecting: true,
        ..
      } => format!("Reconnecting to {profile_name}…"),
      Status::Connecting { profile_name, .. } => format!("Connecting to {profile_name}…"),
      Status::Connected {
        profile_name: Some(name),
        ..
      } => format!("Connected to {name}"),
      Status::Connected { .. } => "Connected".into(),
      Status::Disconnecting => "Disconnecting…".into(),
      Status::Error { message } => format!("Error: {message}"),
    }
  }

  fn is_idle(&self) -> bool {
    matches!(self, Status::Disconnected | Status::Error { .. })
  }
}

#[derive(Serialize, Clone, Debug)]
pub struct LogLine {
  pub time: u64,
  pub level: String,
  pub message: String,
}

/// Shows a desktop notification: summary, body.
pub type Notify = Box<dyn Fn(&str, &str) + Send + Sync>;

pub struct Hooks {
  pub on_status: Box<dyn Fn(&Status) + Send + Sync>,
  pub on_log: Box<dyn Fn(&LogLine) + Send + Sync>,
  pub on_notify: Notify,
}

type Reply = oneshot::Sender<anyhow::Result<()>>;

/// A connection to (re)establish: the profile and where its sign-in is remembered.
#[derive(Clone, Debug)]
pub struct Target {
  pub profile: Profile,
  pub sign_in_cache: Option<PathBuf>,
}

/// What to do after the VPN dropped or an automatic reconnect attempt failed.
#[derive(Debug)]
enum Recovery {
  /// Try again: the attempt number (1-based) and the delay before it.
  Retry(Target, usize, Duration),
  /// Stop, and show this message.
  GiveUp(String),
}

#[derive(Default)]
struct Inner {
  status: Option<Status>,
  logs: VecDeque<LogLine>,
  last_error: Option<String>,
  /// The connection we started (or are starting), for labelling service states.
  current: Option<Target>,
  /// The connection to restore after a drop or network resume: the last one that came
  /// up. Cleared when the user disconnects or cancels.
  target: Option<Target>,
  /// Automatic reconnect attempts since the connection was last up.
  retries: usize,
  /// An automatic attempt has handed its cookie to the service and awaits the outcome.
  pending_auto: bool,
  /// A "connection lost" notification is showing, so success should say "reconnected".
  notified_loss: bool,
  /// The service attempt whose drop was last handled; the service repeats its state in
  /// later events and snapshots, and each drop must be acted on once.
  handled_drop: Option<u64>,
  /// Set while `gpclient --cookie-only` is signing in; sending cancels it.
  cancel_auth: Option<oneshot::Sender<()>>,
  /// Counts connect attempts, so a finished attempt never touches a newer one's state.
  attempt: u64,
  /// Channel to the attached service session, once ready.
  service: Option<mpsc::Sender<(WsRequest, Reply)>>,
  service_starting: bool,
}

impl Inner {
  /// Decides how to recover from a drop (or a failed automatic attempt), and records it.
  fn recovery(&mut self, reason: String) -> Recovery {
    self.pending_auto = false;
    let retryable = self
      .target
      .as_ref()
      .is_some_and(|t| t.profile.auto_reconnect && !t.profile.needs_password());
    if retryable && self.retries < RETRY_DELAYS.len() {
      let delay = RETRY_DELAYS[self.retries];
      self.retries += 1;
      return Recovery::Retry(self.target.clone().unwrap(), self.retries, delay);
    }
    let gave_up = self.retries > 0;
    self.target = None;
    self.retries = 0;
    self.notified_loss = false;
    Recovery::GiveUp(if gave_up {
      format!("Could not reconnect: {reason}")
    } else {
      reason
    })
  }
}

pub struct Vpn {
  inner: Mutex<Inner>,
  hooks: Hooks,
}

/// A sign-in the user cancelled (as opposed to one that failed).
#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("cancelled")
  }
}

impl std::error::Error for Cancelled {}

fn now() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or_default()
}

impl Vpn {
  pub fn new(hooks: Hooks) -> Self {
    Self {
      inner: Mutex::new(Inner::default()),
      hooks,
    }
  }

  pub fn status(&self) -> Status {
    self.inner.lock().unwrap().status.clone().unwrap_or(Status::Disconnected)
  }

  pub fn logs(&self) -> Vec<LogLine> {
    self.inner.lock().unwrap().logs.iter().cloned().collect()
  }

  pub fn clear_logs(&self) {
    self.inner.lock().unwrap().logs.clear();
  }

  fn set_status(&self, status: Status) {
    {
      let mut inner = self.inner.lock().unwrap();
      if inner.status.as_ref() == Some(&status) {
        return;
      }
      inner.status = Some(status.clone());
    }
    (self.hooks.on_status)(&status);
  }

  pub fn log(&self, level: &str, message: impl Into<String>) {
    let line = LogLine {
      time: now(),
      level: level.to_uppercase(),
      message: message.into(),
    };
    log::info!(target: "tray", "{} {}", line.level, line.message);
    {
      let mut inner = self.inner.lock().unwrap();
      if line.level == "ERROR" && inner.last_error.is_none() {
        let first = line.message.lines().next().unwrap_or_default();
        let first = first.strip_prefix("Error: ").unwrap_or(first).trim();
        if !first.is_empty() {
          inner.last_error = Some(first.to_string());
        }
      }
      if inner.logs.len() >= MAX_LOG_LINES {
        inner.logs.pop_front();
      }
      inner.logs.push_back(line.clone());
    }
    (self.hooks.on_log)(&line);
  }

  /// gpclient emits JSON lines (`--log-format json`); gpservice and helpers emit text.
  fn log_raw(&self, raw: &str) {
    let raw = raw.trim_end();
    if raw.is_empty() {
      return;
    }
    match serde_json::from_str::<serde_json::Value>(raw) {
      Ok(v) if v.get("message").is_some() => {
        let level = v["level"].as_str().unwrap_or("INFO");
        let message = v["message"].as_str().map(str::to_string).unwrap_or_else(|| v["message"].to_string());
        self.log(level, message);
      }
      _ => self.log(text_level(raw), raw),
    }
  }

  // ---- service session ------------------------------------------------------------

  /// Starts gpservice and keeps a session attached, unless one is already running.
  pub fn start_service(self: &Arc<Self>) {
    {
      let mut inner = self.inner.lock().unwrap();
      if inner.service.is_some() || inner.service_starting {
        return;
      }
      inner.service_starting = true;
    }
    let this = self.clone();
    tokio::spawn(async move {
      let result = this.clone().run_service().await;
      let (was_busy, signing_in) = {
        let mut inner = this.inner.lock().unwrap();
        inner.service = None;
        inner.service_starting = false;
        (
          !inner.status.as_ref().is_none_or(Status::is_idle),
          inner.cancel_auth.is_some(),
        )
      };
      if let Err(err) = result {
        // A sign-in in progress restarts the service when it needs it, and reports
        // its own failure; showing an idle error now would re-enable Connect mid-attempt
        // (and an ERROR line would become that sign-in's error message).
        let level = if signing_in { "WARN" } else { "ERROR" };
        this.log(level, format!("VPN service stopped: {err:#}"));
        if !signing_in {
          this.set_status(Status::Error {
            message: format!("{err:#}"),
          });
        }
      } else if was_busy && !signing_in {
        this.set_status(Status::Disconnected);
      }
    });
  }

  async fn run_service(self: Arc<Self>) -> anyhow::Result<()> {
    let gpservice = common::binary_paths::gpservice();
    self.log("INFO", format!("Starting {} --desktop-credentials", gpservice.display()));
    let mut child = Command::new("pkexec")
      .arg("--user")
      .arg("root")
      .arg(&gpservice)
      .arg("--desktop-credentials")
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn()
      .context("Cannot start pkexec; is polkit installed?")?;

    // Held for the whole session: EOF tells the service to disconnect and exit.
    let _control = child.stdin.take().context("Service control pipe is unavailable")?;
    let mut output = child.stdout.take().context("Service credential pipe is unavailable")?;
    if let Some(stderr) = child.stderr.take() {
      spawn_reader(self.clone(), stderr);
    }

    let credential = tokio::select! {
      credential = read_credential(&mut output) => credential?,
      status = child.wait() => {
        let status = status?;
        match status.code() {
          Some(126 | 127) => bail!(
            "Not authorized to start gpservice. Is the GlobalProtect-openconnect polkit policy installed?"
          ),
          _ => bail!("gpservice exited during startup ({status}); see the log for details"),
        }
      }
    };
    ensure!(
      credential.product_version() == env!("GPAPI_VERSION"),
      "Installed gpservice {} does not match this tray's protocol version {}; rebuild the tray against the installed release",
      credential.product_version(),
      env!("GPAPI_VERSION")
    );
    // A new service numbers its attempts from scratch.
    self.inner.lock().unwrap().handled_drop = None;

    let (tx, mut rx) = mpsc::channel::<(WsRequest, Reply)>(8);
    let mut tx = Some(tx);
    let mut failures = 0;
    loop {
      let attempt = tokio::select! {
        result = self.attach(&credential) => result,
        status = child.wait() => bail!("gpservice exited ({})", status?),
      };
      let (mut socket, mut noise) = match attempt {
        Ok(session) => {
          failures = 0;
          session
        }
        Err(err) => {
          failures += 1;
          ensure!(failures < 20, "Cannot attach to gpservice: {err:#}");
          tokio::time::sleep(Duration::from_millis(250)).await;
          continue;
        }
      };
      if let Some(tx) = tx.take() {
        let mut inner = self.inner.lock().unwrap();
        inner.service = Some(tx);
        inner.service_starting = false;
      }
      self.log("INFO", "Attached to gpservice");

      let mut pending: HashMap<Uuid, Reply> = HashMap::new();
      let result: anyhow::Result<()> = async {
        loop {
          tokio::select! {
            status = child.wait() => bail!("gpservice exited ({})", status?),
            command = rx.recv() => {
              let Some((request, reply)) = command else { return Ok(()) };
              let id = Uuid::new_v4();
              let message = ClientMessage::Request { id, request };
              match socket.send(Message::Binary(noise.encrypt(&message)?.into())).await {
                Ok(()) => { pending.insert(id, reply); }
                Err(err) => { let _ = reply.send(Err(err.into())); bail!("Service connection lost"); }
              }
            }
            frame = socket.next() => match frame.context("Service closed the connection")?? {
              Message::Binary(data) => match noise.decrypt::<ServerMessage>(&data)? {
                ServerMessage::Reply { id, result } => {
                  if let Some(reply) = pending.remove(&id) {
                    let _ = reply.send(match result {
                      ServiceResult::Rejected(rejection) => Err(anyhow::anyhow!("{}", rejection.message())),
                      _ => Ok(()),
                    });
                  }
                }
                ServerMessage::Event { event: WsEvent::VpnState(state), .. } => self.apply_service_state(state),
                // NetworkManager's hook: the network is back after it took the VPN down.
                ServerMessage::Event { event: WsEvent::ResumeConnection, .. } => self.resume(),
                ServerMessage::Event { event: WsEvent::VpnEnv(env), .. }
                | ServerMessage::Snapshot { snapshot: env, .. } => self.apply_service_state(env.vpn_state),
                ServerMessage::Event { .. } | ServerMessage::TunnelStatistics { .. } => {}
                ServerMessage::Attached { .. } => bail!("Service sent a duplicate attach response"),
              },
              Message::Ping(data) => socket.send(Message::Pong(data)).await?,
              Message::Close(_) => bail!("Service closed the connection"),
              _ => {}
            },
          }
        }
      }
      .await;
      for (_, reply) in pending.drain() {
        let _ = reply.send(Err(anyhow::anyhow!("Service connection lost")));
      }
      match result {
        Ok(()) => return Ok(()),
        Err(err) => self.log("WARN", format!("{err:#}; reattaching")),
      }
    }
  }

  async fn attach(self: &Arc<Self>, credential: &SessionCredential) -> anyhow::Result<(Socket, NoiseTransport)> {
    let endpoint = ws_endpoint().await.context("gpservice is not listening yet")?;
    let config = WebSocketConfig::default()
      .max_message_size(Some(MAX_WS_MESSAGE))
      .max_frame_size(Some(MAX_WS_MESSAGE));
    let (mut socket, _) = tokio::time::timeout(
      Duration::from_secs(5),
      connect_async_with_config(&endpoint, Some(config), false),
    )
    .await
    .context("Service connection timed out")??;
    let prelude = ClientPrelude {
      product_version: credential.product_version().to_owned(),
      hip_protocol_version: HIP_PROTOCOL_VERSION,
      service_instance_id: credential.service_instance_id(),
      session_id: credential.session_id(),
    };
    socket.send(Message::Binary(prelude.encode()?.into())).await?;
    match ServerPrelude::decode(&receive_binary(&mut socket).await?)? {
      ServerPrelude::Ready => {}
      ServerPrelude::Rejected(reason) => bail!("Service rejected the session: {reason:?}"),
    }
    let mut initiator = NoiseInitiator::new(
      credential.product_version(),
      credential.service_instance_id(),
      credential.session_id(),
      credential.secret(),
    )?;
    socket.send(Message::Binary(initiator.write_first()?.into())).await?;
    let mut noise = initiator.read_response(&receive_binary(&mut socket).await?)?;
    let attach = ClientMessage::Attach {
      last_event_revision: None,
    };
    socket.send(Message::Binary(noise.encrypt(&attach)?.into())).await?;
    match noise.decrypt::<ServerMessage>(&receive_binary(&mut socket).await?)? {
      ServerMessage::Attached { snapshot, .. } => self.apply_service_state(snapshot.vpn_state),
      _ => bail!("Service did not attach the session"),
    }
    Ok((socket, noise))
  }

  fn apply_service_state(self: &Arc<Self>, state: VpnState) {
    let (signing_in, pending_auto, current) = {
      let inner = self.inner.lock().unwrap();
      (inner.cancel_auth.is_some(), inner.pending_auto, inner.current.clone())
    };
    // While we are signing in the service is idle, and any end state it reports is from
    // before; keep showing "Connecting".
    if signing_in && !matches!(state, VpnState::Connecting(_) | VpnState::Connected(_)) {
      return;
    }
    let (profile_id, profile_name) = match current {
      Some(t) => (Some(t.profile.id), Some(t.profile.name)),
      None => (None, None),
    };
    let status = match state {
      VpnState::Disconnected => Status::Disconnected,
      VpnState::Connecting(info) => Status::Connecting {
        profile_id: profile_id.unwrap_or_default(),
        profile_name: profile_name.unwrap_or_else(|| info.portal().to_string()),
        reconnecting: pending_auto,
      },
      VpnState::Connected(connected) => {
        let name = profile_name.or_else(|| Some(connected.info().portal().to_string()));
        self.connection_up(name.as_deref().unwrap_or_default());
        Status::Connected {
          profile_id,
          profile_name: name,
          since: u64::from(connected.connected_at()),
        }
      }
      VpnState::Disconnecting => Status::Disconnecting,
      // An automatic attempt got as far as the service, which then failed it.
      VpnState::Failed(message) if pending_auto => return self.connection_lost(message),
      VpnState::Failed(message) => Status::Error { message },
      VpnState::UnexpectedDisconnect { attempt, reason, .. } => {
        if self.first_report_of_drop(attempt) {
          self.connection_lost(reason.unwrap_or_else(|| "The VPN disconnected unexpectedly".into()));
        }
        return;
      }
      // Only raised for a network change in script-tun mode, which the tray doesn't use;
      // a plain connect replaces the stalled attempt.
      VpnState::ReconnectRequired(request) => {
        if self.first_report_of_drop(request.attempt) {
          self.connection_lost("The network changed".into());
        }
        return;
      }
    };
    self.set_status(status);
  }

  fn first_report_of_drop(&self, attempt: u64) -> bool {
    let mut inner = self.inner.lock().unwrap();
    inner.handled_drop.replace(attempt) != Some(attempt)
  }

  /// The service reports the tunnel up: this is now the connection to restore.
  fn connection_up(&self, name: &str) {
    let reconnected = {
      let mut inner = self.inner.lock().unwrap();
      inner.target = inner.current.clone();
      inner.retries = 0;
      inner.pending_auto = false;
      std::mem::take(&mut inner.notified_loss)
    };
    if reconnected {
      self.log("INFO", format!("Reconnected to {name}"));
      (self.hooks.on_notify)("VPN reconnected", &format!("Connected to {name} again."));
    }
  }

  /// The tunnel dropped, or an automatic reconnect failed: retry with backoff, or give up.
  fn connection_lost(self: &Arc<Self>, reason: String) {
    let recovery = self.inner.lock().unwrap().recovery(reason.clone());
    match recovery {
      Recovery::Retry(target, n, delay) => {
        let announce = {
          let mut inner = self.inner.lock().unwrap();
          !std::mem::replace(&mut inner.notified_loss, true)
        };
        if announce {
          (self.hooks.on_notify)(
            "VPN connection lost",
            &format!("Reconnecting to {}…", target.profile.name),
          );
        }
        self.log(
          "WARN",
          format!(
            "{reason}; reconnecting in {}s (attempt {n} of {})",
            delay.as_secs(),
            RETRY_DELAYS.len()
          ),
        );
        self.reconnect(target, delay);
      }
      Recovery::GiveUp(message) => {
        (self.hooks.on_notify)("VPN disconnected", &message);
        self.set_status(Status::Error { message });
      }
    }
  }

  /// NetworkManager brought the network back after taking the VPN down for it (suspend,
  /// Wi-Fi loss): restore the connection that was up, unless the user ended it.
  fn resume(self: &Arc<Self>) {
    let target = {
      let mut inner = self.inner.lock().unwrap();
      let idle = inner.status.as_ref().is_none_or(Status::is_idle);
      if !idle || inner.cancel_auth.is_some() {
        return;
      }
      let Some(target) = inner.target.clone() else { return };
      if !target.profile.auto_reconnect || target.profile.needs_password() {
        drop(inner);
        (self.hooks.on_notify)(
          "Network is back",
          &format!("Connect to {} again from the tray.", target.profile.name),
        );
        return;
      }
      // Counts as the first attempt, so failures continue the usual backoff.
      inner.retries = 1;
      target
    };
    self.log("INFO", format!("Network is back; reconnecting to {}", target.profile.name));
    self.reconnect(target, RETRY_DELAYS[0]);
  }

  fn reconnect(self: &Arc<Self>, target: Target, delay: Duration) {
    if let Err(err) = self.start(target, None, None, Some(delay)) {
      self.log("ERROR", format!("{err:#}"));
      self.set_status(Status::Error {
        message: format!("{err:#}"),
      });
    }
  }

  async fn request(&self, request: WsRequest) -> anyhow::Result<()> {
    let sender = self.inner.lock().unwrap().service.clone();
    let sender = match sender {
      Some(sender) => sender,
      None => self.wait_for_service().await?,
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    sender
      .send((request, reply_tx))
      .await
      .map_err(|_| anyhow::anyhow!("VPN service is not running"))?;
    reply_rx.await.map_err(|_| anyhow::anyhow!("VPN service did not reply"))?
  }

  async fn wait_for_service(&self) -> anyhow::Result<mpsc::Sender<(WsRequest, Reply)>> {
    for _ in 0..80 {
      {
        let inner = self.inner.lock().unwrap();
        if let Some(sender) = inner.service.clone() {
          return Ok(sender);
        }
        if !inner.service_starting {
          bail!("VPN service is not running; check the log for details");
        }
      }
      tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("VPN service is not available; check the log for details")
  }

  // ---- connect / disconnect -----------------------------------------------------

  pub async fn connect(
    self: Arc<Self>,
    profile: Profile,
    password: Option<String>,
    sign_in_cache: Option<PathBuf>,
    clean_marker: Option<PathBuf>,
  ) -> anyhow::Result<()> {
    self.start(Target { profile, sign_in_cache }, password, clean_marker, None)
  }

  /// Starts a sign-in and connect. `retry_delay` marks an automatic attempt, which waits
  /// that long first (cancellable) and, if it fails, continues the reconnect backoff.
  fn start(
    self: &Arc<Self>,
    target: Target,
    password: Option<String>,
    clean_marker: Option<PathBuf>,
    retry_delay: Option<Duration>,
  ) -> anyhow::Result<()> {
    let profile = &target.profile;
    profile.validate()?;
    let password = password.filter(|p| !p.is_empty()).map(Zeroizing::new);
    if profile.needs_password() && password.is_none() {
      bail!("A password is required for this connection");
    }
    let gpclient = find_gpclient()?;
    let auto = retry_delay.is_some();

    // Check and claim in one step, so two quick clicks can't both start a sign-in.
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let connecting = Status::Connecting {
      profile_id: profile.id.clone(),
      profile_name: profile.name.clone(),
      reconnecting: auto,
    };
    let attempt = {
      let mut inner = self.inner.lock().unwrap();
      // An automatic attempt follows a drop or failure, while still showing "Connecting".
      let idle = auto || inner.status.as_ref().is_none_or(Status::is_idle);
      if !idle || inner.cancel_auth.is_some() {
        bail!("A connection is already in progress");
      }
      if !auto {
        inner.retries = 0;
        inner.notified_loss = false;
      }
      inner.attempt += 1;
      inner.last_error = None;
      inner.cancel_auth = Some(cancel_tx);
      inner.current = Some(target.clone());
      inner.status = Some(connecting.clone());
      inner.attempt
    };
    (self.hooks.on_status)(&connecting);
    self.start_service();

    let this = self.clone();
    tokio::spawn(async move {
      let result = this
        .sign_in_and_connect(&gpclient, &target, password, clean_marker, cancel_rx, retry_delay)
        .await;
      {
        let mut inner = this.inner.lock().unwrap();
        if inner.attempt != attempt {
          return;
        }
        inner.cancel_auth = None;
      }
      match result {
        Ok(()) => {}
        Err(err) if err.is::<Cancelled>() => {
          this.log("INFO", "Sign-in cancelled");
          this.set_status(Status::Disconnected);
        }
        Err(err) => {
          let message = this
            .inner
            .lock()
            .unwrap()
            .last_error
            .take()
            .unwrap_or_else(|| format!("{err:#}"));
          this.log("ERROR", format!("{err:#}"));
          if auto {
            this.connection_lost(message);
          } else {
            this.set_status(Status::Error { message });
          }
        }
      }
    });
    Ok(())
  }

  async fn sign_in_and_connect(
    self: &Arc<Self>,
    gpclient: &PathBuf,
    target: &Target,
    password: Option<Zeroizing<String>>,
    clean_marker: Option<PathBuf>,
    mut cancel: oneshot::Receiver<()>,
    retry_delay: Option<Duration>,
  ) -> anyhow::Result<()> {
    if let Some(delay) = retry_delay {
      tokio::select! {
        _ = tokio::time::sleep(delay) => {}
        _ = &mut cancel => return Err(Cancelled.into()),
      }
    }
    let Target { profile, sign_in_cache } = target;
    let clean = clean_marker.is_some();
    if let Some(dir) = sign_in_cache.as_deref().and_then(|p| p.parent()) {
      create_private_dir(dir)?;
    }
    let args = profile.sign_in_args(sign_in_cache.as_deref(), clean);
    self.log("INFO", format!("Signing in: {} {}", gpclient.display(), args.join(" ")));
    let mut child = Command::new(gpclient)
      .args(&args)
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .kill_on_drop(true)
      .spawn()
      .with_context(|| format!("Cannot run {}", gpclient.display()))?;

    if let Some(mut stdin) = child.stdin.take() {
      if let Some(password) = &password {
        let line = Zeroizing::new(format!("{}\n", password.as_str()));
        stdin.write_all(line.as_bytes()).await.context("Cannot send the password")?;
      }
      // Closing stdin makes unexpected prompts fail instead of hanging.
      drop(stdin);
    }
    drop(password);
    if let Some(stderr) = child.stderr.take() {
      spawn_reader(self.clone(), stderr);
    }
    let stdout = child.stdout.take().context("gpclient output is unavailable")?;

    let (output, status) = tokio::select! {
      result = async { tokio::join!(read_cookie_output(stdout), child.wait()) } => result,
      _ = &mut cancel => {
        let _ = child.kill().await;
        return Err(Cancelled.into());
      }
    };
    let status = status?;
    let output = output?;
    for line in &output.other {
      self.log_raw(line);
    }
    if !status.success() {
      bail!("Sign-in failed (gpclient exited with {status})");
    }
    let (cookie, host) = output.into_parts().context("gpclient did not print a gateway cookie")?;
    // The fresh sign-in happened, so "Delete credentials" is fully honoured now.
    if let Some(marker) = clean_marker {
      let _ = std::fs::remove_file(marker);
    }
    self.log("INFO", format!("Signed in; connecting to gateway {host}"));

    // Same OS profile gpclient used for gateway login, so the cookie stays valid. Collecting
    // it reads host facts (with its own time limit), so keep it off the async workers.
    let os_profile = tokio::task::spawn_blocking(|| collect_profile(OsProfile::builder(runtime_client_os()), None))
      .await
      .context("Cannot collect the OS profile")?;
    let request = build_connect_request(profile, cookie, host, &os_profile)?;

    // From here the service owns progress reporting.
    {
      let mut inner = self.inner.lock().unwrap();
      if inner.cancel_auth.take().is_none() {
        return Err(Cancelled.into());
      }
      inner.pending_auto = retry_delay.is_some();
    }
    // Restarts the service if it stopped while we were signing in.
    self.start_service();
    self.request(WsRequest::Connect(Box::new(request))).await
  }

  /// Cancels a sign-in (or a pending reconnect), or asks the service to disconnect. Either
  /// way the connection is no longer restored automatically.
  pub async fn disconnect(self: Arc<Self>) -> anyhow::Result<()> {
    let cancel = {
      let mut inner = self.inner.lock().unwrap();
      inner.target = None;
      inner.current = None;
      inner.retries = 0;
      inner.pending_auto = false;
      inner.notified_loss = false;
      inner.cancel_auth.take()
    };
    if let Some(cancel) = cancel {
      let _ = cancel.send(());
      return Ok(());
    }
    if self.inner.lock().unwrap().service.is_none() {
      self.set_status(Status::Disconnected);
      return Ok(());
    }
    self.set_status(Status::Disconnecting);
    self.request(WsRequest::Disconnect(DisconnectRequest)).await
  }
}

fn build_connect_request(
  profile: &Profile,
  cookie: String,
  host: String,
  os_profile: &OsProfile,
) -> anyhow::Result<ConnectRequest> {
  let gateway = Gateway::new(host.clone(), host);
  let info = ConnectInfo::new(profile.portal.clone(), gateway.clone(), vec![gateway.clone()]);
  let plan = ConnectionPlan::new(
    vec![AuthenticatedGateway {
      gateway,
      authentication: GatewayAuthentication::new(cookie, "tunnel".into())?,
      binding: None,
    }],
    vec![],
    InternalSessionPolicy::default(),
  )?;
  Ok(
    ConnectRequest::new(info, plan)
      .with_os_profile(os_profile)
      .with_ignore_tls_errors(profile.ignore_tls_errors)
      .with_hip_source(if profile.hip {
        HipSource::Generated
      } else {
        HipSource::Disabled
      }),
  )
}

#[derive(Default)]
struct CookieOutput {
  cookie: Option<String>,
  host: Option<String>,
  other: Vec<String>,
}

impl CookieOutput {
  fn into_parts(self) -> Option<(String, String)> {
    Some((self.cookie?, self.host?))
  }
}

fn quoted<'a>(line: &'a str, key: &str) -> Option<&'a str> {
  line.strip_prefix(key)?.strip_prefix("='")?.strip_suffix('\'')
}

/// Parses `COOKIE='…'` / `HOST='…'` from `gpclient --cookie-only`. The cookie is never logged.
async fn read_cookie_output(stdout: ChildStdout) -> anyhow::Result<CookieOutput> {
  let mut out = CookieOutput::default();
  let mut lines = BufReader::new(stdout).lines();
  while let Some(line) = lines.next_line().await? {
    parse_cookie_line(&mut out, line);
  }
  Ok(out)
}

fn parse_cookie_line(out: &mut CookieOutput, line: String) {
  let trimmed = line.trim();
  if let Some(cookie) = quoted(trimmed, "COOKIE") {
    out.cookie = Some(cookie.to_string());
  } else if let Some(host) = quoted(trimmed, "HOST") {
    out.host = Some(host.to_string());
  } else if !trimmed.is_empty() {
    out.other.push(line);
  }
}

async fn read_credential(reader: &mut ChildStdout) -> anyhow::Result<SessionCredential> {
  let mut header = [0u8; 2];
  reader
    .read_exact(&mut header)
    .await
    .context("gpservice closed before issuing a session credential")?;
  let length = usize::from(u16::from_be_bytes(header));
  ensure!(
    length != 0 && length + 2 <= MAX_CREDENTIAL_FRAME,
    "Invalid service credential length"
  );
  let mut frame = Zeroizing::new(vec![0; length + 2]);
  frame[..2].copy_from_slice(&header);
  reader.read_exact(&mut frame[2..]).await?;
  Ok(SessionCredential::decode_frame(&frame)?)
}

async fn receive_binary(socket: &mut Socket) -> anyhow::Result<Vec<u8>> {
  match tokio::time::timeout(Duration::from_secs(5), socket.next())
    .await
    .context("Service handshake timed out")?
  {
    Some(Ok(Message::Binary(data))) => Ok(data.to_vec()),
    Some(Ok(_)) => bail!("Service sent an unexpected handshake frame"),
    Some(Err(err)) => Err(err.into()),
    None => bail!("Service closed during handshake"),
  }
}

fn text_level(line: &str) -> &'static str {
  for level in ["ERROR", "WARN", "DEBUG", "TRACE"] {
    if line.contains(&format!(" {level} ")) || line.contains(&format!("[{level}")) {
      return level;
    }
  }
  "INFO"
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(vpn: Arc<Vpn>, stream: R) {
  tokio::spawn(async move {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
      vpn.log_raw(&line);
    }
  });
}

fn create_private_dir(dir: &std::path::Path) -> anyhow::Result<()> {
  use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
  std::fs::DirBuilder::new()
    .recursive(true)
    .mode(0o700)
    .create(dir)
    .with_context(|| format!("Cannot create {}", dir.display()))?;
  std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
  Ok(())
}

fn find_gpclient() -> anyhow::Result<PathBuf> {
  if let Some(path) = env::var_os("GPTRAY_GPCLIENT").map(PathBuf::from) {
    ensure!(path.is_file(), "GPTRAY_GPCLIENT does not point to a file");
    return Ok(path);
  }
  let path = common::binary_paths::gpclient();
  ensure!(
    path.is_file(),
    "Cannot find gpclient at {}; is GlobalProtect-openconnect installed?",
    path.display()
  );
  Ok(path)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn vpn() -> Arc<Vpn> {
    Arc::new(Vpn::new(Hooks {
      on_status: Box::new(|_| {}),
      on_log: Box::new(|_| {}),
      on_notify: Box::new(|_, _| {}),
    }))
  }

  fn target(profile: Profile) -> Target {
    Target {
      profile: Profile {
        id: "p1".into(),
        name: "Work".into(),
        portal: "vpn.example.com".into(),
        ..profile
      },
      sign_in_cache: None,
    }
  }

  fn saml() -> Profile {
    Profile {
      auto_reconnect: true,
      ..Default::default()
    }
  }

  #[test]
  fn cookie_output_is_parsed_and_other_lines_kept() {
    let mut out = CookieOutput::default();
    for line in [
      "COOKIE='authcookie=abc&user=alice'",
      "something else",
      "HOST='gw.example.com'",
    ] {
      parse_cookie_line(&mut out, line.to_string());
    }
    assert_eq!(out.other, ["something else"]);
    assert_eq!(
      out.into_parts(),
      Some(("authcookie=abc&user=alice".to_string(), "gw.example.com".to_string()))
    );
  }

  #[test]
  fn connect_request_carries_gateway_cookie() {
    let profile = Profile {
      portal: "vpn.example.com".into(),
      name: "Work".into(),
      ..Default::default()
    };
    let os_profile = collect_profile(OsProfile::builder(runtime_client_os()), None);
    let request = build_connect_request(
      &profile,
      "authcookie=abc&user=alice".into(),
      "gw.example.com".into(),
      &os_profile,
    )
    .unwrap();
    assert_eq!(request.plan().members()[0].gateway.server(), "gw.example.com");
    assert!(build_connect_request(&profile, "nonsense".into(), "gw".into(), &os_profile).is_err());
  }

  #[test]
  fn reconnects_with_backoff_then_gives_up() {
    let mut inner = Inner {
      target: Some(target(saml())),
      ..Default::default()
    };
    for (n, delay) in RETRY_DELAYS.iter().enumerate() {
      match inner.recovery("boom".into()) {
        Recovery::Retry(t, attempt, d) => {
          assert_eq!((t.profile.id.as_str(), attempt, d), ("p1", n + 1, *delay));
        }
        other => panic!("expected a retry, got {other:?}"),
      }
    }
    match inner.recovery("boom".into()) {
      Recovery::GiveUp(message) => assert_eq!(message, "Could not reconnect: boom"),
      other => panic!("expected to give up, got {other:?}"),
    }
    assert!(inner.target.is_none(), "giving up forgets the connection");
    assert_eq!(inner.retries, 0);
  }

  #[test]
  fn does_not_reconnect_without_a_target_or_when_it_cannot() {
    let mut inner = Inner::default();
    assert!(matches!(inner.recovery("dropped".into()), Recovery::GiveUp(m) if m == "dropped"));

    let password = Profile {
      auth: crate::profile::AuthMethod::Password,
      username: "alice".into(),
      ..saml()
    };
    let off = Profile {
      auto_reconnect: false,
      ..saml()
    };
    for profile in [password, off] {
      let mut inner = Inner {
        target: Some(target(profile)),
        ..Default::default()
      };
      assert!(matches!(inner.recovery("dropped".into()), Recovery::GiveUp(m) if m == "dropped"));
      assert!(inner.target.is_none());
    }
  }

  #[test]
  fn an_unexpected_drop_is_handled_once() {
    let notices = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = notices.clone();
    let vpn = Arc::new(Vpn::new(Hooks {
      on_status: Box::new(|_| {}),
      on_log: Box::new(|_| {}),
      on_notify: Box::new(move |summary, _| seen.lock().unwrap().push(summary.to_string())),
    }));
    let drop = |attempt| VpnState::UnexpectedDisconnect {
      attempt,
      owner: Uuid::new_v4(),
      reason: Some("tunnel died".into()),
    };
    // No connection to restore: report it and stop.
    vpn.apply_service_state(drop(4));
    assert_eq!(
      vpn.status(),
      Status::Error {
        message: "tunnel died".into()
      }
    );
    // The service repeats its state in later events; the same drop must not act again.
    vpn.set_status(Status::Disconnected);
    vpn.apply_service_state(drop(4));
    assert_eq!(vpn.status(), Status::Disconnected);
    assert_eq!(*notices.lock().unwrap(), ["VPN disconnected"]);
  }

  #[test]
  fn json_logs_are_parsed_and_first_error_is_kept() {
    let vpn = vpn();
    vpn.log_raw(r#"{"timestamp":"t","level":"INFO","target":"gpclient","message":"hello"}"#);
    vpn.log_raw(r#"{"level":"ERROR","message":"Error: portal unreachable\n\nCaused by: x"}"#);
    vpn.log_raw(r#"{"level":"ERROR","message":"hint"}"#);
    vpn.log_raw("[2026-11-02T20:00:00Z WARN  gpservice] plain text");
    let logs = vpn.logs();
    assert_eq!(logs.len(), 4);
    assert_eq!(logs[0].message, "hello");
    assert_eq!(logs[3].level, "WARN");
    assert_eq!(vpn.inner.lock().unwrap().last_error.as_deref(), Some("portal unreachable"));
  }

  #[test]
  fn status_serializes_for_the_frontend() {
    let json = serde_json::to_value(Status::Connecting {
      profile_id: "a".into(),
      profile_name: "Work".into(),
      reconnecting: true,
    })
    .unwrap();
    assert_eq!(
      json,
      serde_json::json!({"state": "connecting", "profileId": "a", "profileName": "Work", "reconnecting": true})
    );
  }

  #[test]
  fn service_states_map_to_status() {
    let vpn = vpn();
    vpn.inner.lock().unwrap().current = Some(target(saml()));
    vpn.apply_service_state(VpnState::Failed("boom".into()));
    assert_eq!(vpn.status(), Status::Error { message: "boom".into() });
    vpn.apply_service_state(VpnState::Disconnecting);
    assert_eq!(vpn.status(), Status::Disconnecting);

    // While signing in, an idle service must not reset our "Connecting" state.
    let (tx, _rx) = oneshot::channel();
    vpn.inner.lock().unwrap().cancel_auth = Some(tx);
    vpn.set_status(Status::Connecting {
      profile_id: "p1".into(),
      profile_name: "Work".into(),
      reconnecting: false,
    });
    vpn.apply_service_state(VpnState::Disconnected);
    vpn.apply_service_state(VpnState::Failed("stale".into()));
    assert!(matches!(vpn.status(), Status::Connecting { .. }));
  }
}
