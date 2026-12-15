//! [`BaseClient`]: configuration, credentials, storage and events shared by
//! every service, plus the thrift request pipeline.

mod events;
mod session;

pub use events::{ClientEvent, EVENT_CAPACITY};
pub(crate) use session::now_epoch_sec as session_now;
pub use session::{LEGY_BACKUP_HOST, LEGY_HOST, LogoutReason, ProxyConfig};

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use tokio::sync::{Mutex, broadcast};

use crate::device::{Device, DeviceDetails};
use crate::e2ee::E2eeState;
use crate::error::{Error, Result};
use crate::polling::SyncData;
use crate::request::legy::LegyEncryptedTransport;
use crate::storage::{MemoryStorage, Storage};
use crate::thrift::Value;

/// Whether requests go through the LEGY encrypted gateway
/// (`gf.line.naver.jp/enc`).
///
/// The gateway came from the old LINE Chrome extension. LINE stopped serving
/// it in November 2026: every request answers 404. The Android app sends
/// Thrift straight to the LEGY host over TLS, and so does `Auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LegyMode {
    /// Send every request straight to the LEGY host over TLS, like the
    /// Android app.
    #[default]
    Auto,
    /// Send requests that carry an access token through the encrypted
    /// gateway, which LINE no longer serves.
    Always,
    /// Never use the gateway. Same as `Auto` now.
    Never,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Request timeout (default 30s).
    pub timeout: Duration,
    /// Long-poll timeout (default 180s).
    pub long_timeout: Duration,
    /// How long a media download may wait for its response or for the
    /// next part of the body (default 30s). Downloads have no total limit,
    /// so a large video on a slow line still finishes.
    pub download_idle_timeout: Duration,
    /// Refresh a v3 access token in the background once the stored
    /// `expire` (issue time + `durationUntilRefreshInSec`, minus
    /// `refresh_margin`) has passed: the request that notices goes out
    /// with the current
    /// token, later requests use the new one. Default on. With it off the
    /// token is only refreshed after the server answers
    /// `MUST_REFRESH_V3_TOKEN`.
    pub proactive_refresh: bool,
    /// How long before `expire` to refresh (default 0: `expire` already
    /// lies before the token's real expiry).
    pub refresh_margin: Duration,
    /// Call `reportRefreshedAccessToken` after a refresh, in the background
    /// and with retries (best effort, default on).
    pub report_refreshed_token: bool,
    /// Adopt the token in an `X-Line-Next-Access` response header (default
    /// off). Off, the header is
    /// ignored; on, the new token is used and reported as
    /// [`ClientEvent::UpdateAuthToken`].
    pub apply_next_access: bool,
    /// Recover from `E2EE_*` `sendMessage` errors: look the chat's key up again and re-encrypt,
    /// recreate the group
    /// key, reload our key, or send plain (see
    /// [`crate::e2ee::send_recovery`] and
    /// [`BaseClient::send_with_e2ee_recovery`]). Default on. Off, the only
    /// retry is the linejs one: a plain message refused with an `E2EE*`
    /// code is sent once more encrypted.
    pub e2ee_send_recovery: bool,
    /// `x-lal` on every request, e.g. `th_TH`. LINE writes the text it
    /// generates (event cards, system messages, errors) in this language.
    /// Default `th_TH`.
    pub language: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            long_timeout: Duration::from_secs(180),
            download_idle_timeout: Duration::from_secs(30),
            proactive_refresh: true,
            refresh_margin: Duration::ZERO,
            report_refreshed_token: true,
            apply_next_access: false,
            e2ee_send_recovery: true,
            language: "th_TH".to_string(),
        }
    }
}

/// Builder for [`BaseClient`].
pub struct ClientBuilder {
    device: Device,
    version: Option<String>,
    endpoint: Option<String>,
    backup_endpoints: Option<Vec<String>>,
    proxy: Option<ProxyConfig>,
    storage: Option<Arc<dyn Storage>>,
    http: Option<reqwest::Client>,
    legy_mode: LegyMode,
    legy_endpoint: Option<String>,
    config: Config,
    device_name: Option<String>,
}

impl ClientBuilder {
    /// The device's name LINE shows in the phone's list of logged-in
    /// devices, sent at login as `modelName` and `systemName`. Default:
    /// [`default_device_name`](crate::device::default_device_name), the
    /// computer's model.
    pub fn device_name(mut self, name: impl Into<String>) -> Self {
        self.device_name = Some(name.into());
        self
    }
    /// LINE app version to emulate.
    pub fn version(mut self, v: impl Into<String>) -> Self {
        self.version = Some(v.into());
        self
    }
    /// API host (default `legy.line-apps.com`).
    pub fn endpoint(mut self, host: impl Into<String>) -> Self {
        self.endpoint = Some(host.into());
        self
    }
    /// Hosts to fail over to when the API host cannot be reached. Default:
    /// `legy-backup.line-apps.com` with the default endpoint, none with a
    /// custom one. Pass an empty list to disable failover.
    pub fn backup_endpoints<I: IntoIterator<Item = S>, S: Into<String>>(
        mut self,
        hosts: I,
    ) -> Self {
        self.backup_endpoints = Some(hosts.into_iter().map(Into::into).collect());
        self
    }
    /// Route all traffic through an HTTP or SOCKS proxy. Cannot be combined
    /// with [`http_client`](Self::http_client) (configure the proxy on that
    /// client instead).
    pub fn proxy(mut self, proxy: ProxyConfig) -> Self {
        self.proxy = Some(proxy);
        self
    }
    pub fn storage(mut self, s: impl Storage + 'static) -> Self {
        self.storage = Some(Arc::new(s));
        self
    }
    pub fn storage_arc(mut self, s: Arc<dyn Storage>) -> Self {
        self.storage = Some(s);
        self
    }
    /// Use a custom HTTP client (proxy, custom TLS, ...).
    pub fn http_client(mut self, c: reqwest::Client) -> Self {
        self.http = Some(c);
        self
    }
    pub fn legy(mut self, mode: LegyMode) -> Self {
        self.legy_mode = mode;
        self
    }
    pub fn legy_endpoint(mut self, url: impl Into<String>) -> Self {
        self.legy_endpoint = Some(url.into());
        self
    }
    pub fn config(mut self, c: Config) -> Self {
        self.config = c;
        self
    }

    pub fn build(self) -> Result<BaseClient> {
        // linejs sends everything over HTTP/1.1 (`createNodeFetch(false)`)
        // and only PUSH over HTTP/2; LEGY answers some REST paths (e.g.
        // `/kp`) differently over h2. A custom client is used for both.
        let (http, push_http) = match (self.http, &self.proxy) {
            (Some(_), Some(_)) => {
                return Err(Error::internal(
                    "ConfigError",
                    "proxy cannot be combined with a custom http client",
                ));
            }
            (Some(h), None) => (h.clone(), h),
            (None, proxy) => {
                let builder = || -> Result<reqwest::ClientBuilder> {
                    let mut b = reqwest::Client::builder().connect_timeout(self.config.timeout);
                    if let Some(p) = proxy {
                        b = b.proxy(p.to_reqwest()?);
                    }
                    Ok(b)
                };
                (builder()?.http1_only().build()?, builder()?.build()?)
            }
        };
        let backup_endpoints = match (self.backup_endpoints, &self.endpoint) {
            (Some(b), _) => b,
            (None, None) => vec![LEGY_BACKUP_HOST.to_string()],
            (None, Some(_)) => Vec::new(),
        };
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let mut device_details = self.device.details(self.version.as_deref());
        if let Some(name) = self.device_name {
            device_details.device_name = name;
        }
        Ok(BaseClient(Arc::new(Inner {
            device_details,
            device: self.device,
            endpoint: self.endpoint.unwrap_or_else(|| LEGY_HOST.into()),
            backup_endpoints,
            active_endpoint: AtomicUsize::new(0),
            proxy: self.proxy,
            storage: self
                .storage
                .unwrap_or_else(|| Arc::new(MemoryStorage::new())),
            http,
            push_http,
            legy_mode: self.legy_mode,
            legy_endpoint: self.legy_endpoint,
            config: self.config,
            auth_token: RwLock::new(None),
            profile: RwLock::new(None),
            events,
            reqseq: Mutex::new(None),
            legy_transport: OnceLock::new(),
            disabled: AtomicBool::new(false),
            kicked_out: RwLock::new(None),
            token_expire: RwLock::new(None),
            refresh_lock: Mutex::new(()),
            refresh_running: AtomicBool::new(false),
            refresh_not_before: AtomicI64::new(0),
            session_check_not_before: AtomicI64::new(0),
            e2ee: E2eeState::default(),
            obs_state: Default::default(),
            sync: Mutex::new(SyncData::default()),
            sync_loaded: AtomicBool::new(false),
            sync_saved: Mutex::new(None),
            push: crate::push::PushState::default(),
            calendar_token: Mutex::new(None),
        })))
    }
}

/// The low-level LINE client. Cheap to clone (shared state behind an `Arc`).
#[derive(Clone)]
pub struct BaseClient(Arc<Inner>);

pub struct Inner {
    pub device: Device,
    pub device_details: DeviceDetails,
    /// Primary API host. Requests go to [`BaseClient::current_endpoint`],
    /// which moves to a backup host after a connection failure.
    pub endpoint: String,
    /// Hosts tried after `endpoint`, in order.
    pub backup_endpoints: Vec<String>,
    active_endpoint: AtomicUsize,
    pub proxy: Option<ProxyConfig>,
    pub storage: Arc<dyn Storage>,
    /// HTTP/1.1-only client for Thrift and REST calls (as linejs).
    pub http: reqwest::Client,
    /// Client for PUSH (`/PUSH/1/subs`), which needs HTTP/2.
    pub push_http: reqwest::Client,
    pub legy_mode: LegyMode,
    pub legy_endpoint: Option<String>,
    pub config: Config,
    auth_token: RwLock<Option<String>>,
    profile: RwLock<Option<Value>>,
    events: broadcast::Sender<ClientEvent>,
    reqseq: Mutex<Option<HashMap<String, i64>>>,
    legy_transport: OnceLock<LegyEncryptedTransport>,
    disabled: AtomicBool,
    kicked_out: RwLock<Option<LogoutReason>>,
    /// Cached `expire` (`None` = not loaded from storage yet).
    token_expire: RwLock<Option<Option<i64>>>,
    pub(crate) refresh_lock: Mutex<()>,
    /// A background (proactive) refresh is running.
    pub(crate) refresh_running: AtomicBool,
    /// No proactive refresh before this Unix time (after a failed one).
    pub(crate) refresh_not_before: AtomicI64,
    /// No session check before this Unix time (after the last one).
    pub(crate) session_check_not_before: AtomicI64,
    pub(crate) e2ee: E2eeState,
    /// OBS access token and per-chat media flows.
    pub(crate) obs_state: crate::obs::ObsState,
    pub(crate) sync: Mutex<SyncData>,
    /// Whether `sync` was restored from storage or set by the caller.
    pub(crate) sync_loaded: AtomicBool,
    /// Last `SyncData` written to storage (skips identical writes).
    pub(crate) sync_saved: Mutex<Option<SyncData>>,
    pub(crate) push: crate::push::PushState,
    /// LINE Calendar channel token and its expiry (epoch ms).
    pub(crate) calendar_token: Mutex<Option<(String, i64)>>,
}

impl Deref for BaseClient {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl BaseClient {
    pub fn builder(device: Device) -> ClientBuilder {
        ClientBuilder {
            device,
            version: None,
            endpoint: None,
            backup_endpoints: None,
            proxy: None,
            storage: None,
            http: None,
            legy_mode: LegyMode::Auto,
            legy_endpoint: None,
            config: Config::default(),
            device_name: None,
        }
    }

    pub fn new(device: Device) -> Result<Self> {
        Self::builder(device).build()
    }

    pub fn auth_token(&self) -> Option<String> {
        self.auth_token.read().unwrap().clone()
    }

    pub fn set_auth_token(&self, token: Option<String>) {
        *self.auth_token.write().unwrap() = token;
    }

    /// Profile of the logged-in user (set by login).
    pub fn profile(&self) -> Option<Value> {
        self.profile.read().unwrap().clone()
    }

    pub fn set_profile(&self, profile: Option<Value>) {
        *self.profile.write().unwrap() = profile;
    }

    /// The logged-in user's mid.
    pub fn mid(&self) -> Option<String> {
        self.profile()
            .and_then(|p| p["mid"].as_str().map(str::to_string))
    }

    /// The account's service region (`Profile.regionCode`, e.g. `TH`).
    pub fn region_code(&self) -> Option<String> {
        self.profile().and_then(|p| {
            p["regionCode"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
    }

    /// Subscribe to client events. Subscribe before calling login to see
    /// `QrCall`/`PinCall`.
    ///
    /// The channel keeps the last [`EVENT_CAPACITY`] events for each
    /// receiver. A receiver that falls further behind gets
    /// `Err(RecvError::Lagged(n))`: `n` events are lost to it and it goes on
    /// with the oldest one still kept. Treat that like
    /// [`ClientEvent::FullSyncRequired`] with `categories = [All]`: reload
    /// what you show (chat list, recent messages), then keep receiving.
    /// `Err(RecvError::Closed)` only happens when the client is dropped.
    pub fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.events.subscribe()
    }

    pub fn emit(&self, event: ClientEvent) {
        let _ = self.events.send(event);
    }

    pub(crate) fn log(&self, kind: &str, data: serde_json::Value) {
        tracing::debug!(kind, %data);
        self.emit(ClientEvent::Log {
            kind: kind.to_string(),
            data,
        });
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Relaxed)
    }

    /// Disable the client: subsequent requests fail with `ClientClosed`.
    pub fn disable(&self) {
        self.disabled.store(true, Ordering::Relaxed);
    }

    /// Why the server ended this session, if it did.
    pub fn kicked_out(&self) -> Option<LogoutReason> {
        self.kicked_out.read().unwrap().clone()
    }

    /// End the session: drop the token, disable the client and emit
    /// `KickedOut(reason)` then `End`. Only the first call has an effect.
    pub fn kick_out(&self, reason: LogoutReason) {
        {
            let mut k = self.kicked_out.write().unwrap();
            if k.is_some() {
                return;
            }
            *k = Some(reason.clone());
        }
        tracing::warn!(%reason, "session ended by server");
        self.set_auth_token(None);
        self.disable();
        self.emit(ClientEvent::KickedOut(reason));
        self.emit(ClientEvent::End(self.profile()));
    }

    /// Whether a server error made with this client's token means the
    /// session is gone ([`LogoutReason::from_error_for`], with the extra
    /// codes for secondary devices when this client is one).
    pub fn logout_reason(&self, e: &Error) -> Option<LogoutReason> {
        LogoutReason::from_error_for(e, session::is_secondary_device(self.device))
    }

    /// The logout reason `e` names, even from a service whose answer alone
    /// does not end the session ([`LogoutReason::named_by`]).
    pub(crate) fn logout_named_by(&self, e: &Error) -> Option<LogoutReason> {
        LogoutReason::named_by(e, session::is_secondary_device(self.device))
    }

    /// Host requests currently go to (primary or a backup after failover).
    pub fn current_endpoint(&self) -> &str {
        let i = self.active_endpoint.load(Ordering::Relaxed);
        if i == 0 {
            &self.endpoint
        } else {
            self.backup_endpoints
                .get(i - 1)
                .map_or(&self.endpoint, String::as_str)
        }
    }

    /// Number of hosts (primary + backups).
    pub(crate) fn endpoint_count(&self) -> usize {
        1 + self.backup_endpoints.len()
    }

    /// Move to the host after `failed` (by index) unless another request
    /// already did. Returns the index now active.
    pub(crate) fn fail_over_from(&self, failed: usize) -> usize {
        let next = (failed + 1) % self.endpoint_count();
        match self.active_endpoint.compare_exchange(
            failed,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                tracing::warn!(
                    from = failed,
                    to = next,
                    host = self.current_endpoint(),
                    "LEGY host failover"
                );
                self.log(
                    "Failover",
                    serde_json::json!({"host": self.current_endpoint()}),
                );
                next
            }
            Err(now) => now,
        }
    }

    pub(crate) fn active_endpoint_index(&self) -> usize {
        self.active_endpoint.load(Ordering::Relaxed)
    }

    /// When the access token should be refreshed (Unix seconds), from the
    /// cached or stored `expire`.
    pub async fn token_expire(&self) -> Result<Option<i64>> {
        if let Some(cached) = *self.token_expire.read().unwrap() {
            return Ok(cached);
        }
        let stored = self.storage.get("expire").await?.and_then(|v| match v {
            serde_json::Value::Number(n) => n.as_i64(),
            serde_json::Value::String(s) => s.parse().ok(),
            _ => None,
        });
        *self.token_expire.write().unwrap() = Some(stored);
        Ok(stored)
    }

    /// Persist `expire` (Unix seconds) and update the cache.
    pub async fn set_token_expire(&self, expire: i64) -> Result<()> {
        *self.token_expire.write().unwrap() = Some(Some(expire));
        self.storage.set("expire", expire.into()).await
    }

    pub(crate) fn legy_transport(&self) -> &LegyEncryptedTransport {
        self.legy_transport
            .get_or_init(|| LegyEncryptedTransport::new(self.legy_endpoint.as_deref()))
    }

    /// `toType` for a mid (`u` user, `r` room, `c` chat, `s` square, ...).
    pub fn get_to_type(mid: &str) -> Option<i32> {
        Some(match mid.chars().next()? {
            'u' => 0,
            'r' => 1,
            'c' => 2,
            's' => 3,
            'm' => 4,
            'p' => 5,
            'v' => 6,
            't' => 7,
            _ => return None,
        })
    }

    /// Next request sequence number for `name` (persisted in storage).
    pub async fn get_reqseq(&self, name: &str) -> Result<i64> {
        let mut guard = self.reqseq.lock().await;
        if guard.is_none() {
            let stored = self.storage.get("reqseq").await?;
            let map = match stored {
                Some(serde_json::Value::String(s)) => serde_json::from_str(&s).unwrap_or_default(),
                Some(v @ serde_json::Value::Object(_)) => {
                    serde_json::from_value(v).unwrap_or_default()
                }
                _ => HashMap::new(),
            };
            *guard = Some(map);
        }
        let map = guard.as_mut().unwrap();
        let entry = map.entry(name.to_string()).or_insert(0);
        let seq = *entry;
        *entry += 1;
        let snapshot = serde_json::to_string(map)?;
        self.storage.set("reqseq", snapshot.into()).await?;
        Ok(seq)
    }

    pub(crate) fn require_token(&self) -> Result<String> {
        self.auth_token()
            .ok_or_else(|| Error::internal("NotAuthorized", "try login first"))
    }
}
