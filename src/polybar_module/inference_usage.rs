use std::{
    collections::HashMap,
    env, fs,
    io::{self, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use backon::{BackoffBuilder as _, BlockingRetryable as _};
use itertools::Itertools as _;
use jiff::Timestamp;

use crate::{
    markup,
    polybar_module::{
        RenderablePolybarModule, TCP_REMOTE_TIMEOUT, sleep_suspend_aware, wait_network_ready,
    },
    theme::{self, ICON_WARNING},
};

/// Inference API usage module
pub(crate) struct InferenceUsageModule {
    client: ureq::Agent,
    home_path: String,
    /// Claude state of each credentials file
    claude_accounts: HashMap<PathBuf, ClaudeAccount>,
    /// `ChatGPT` state of each auth file
    chatgpt_accounts: HashMap<PathBuf, ChatGptAccount>,
    degraded_backoff: backon::ExponentialBackoff,
    /// Start of the current run of degraded updates
    degraded_since: Option<SystemTime>,
    /// Last state in which every account reported its usage
    last_complete_state: Option<InferenceUsageModuleState>,
}

/// Claude state of a single account
#[derive(Default)]
struct ClaudeAccount {
    rate_limit: RateLimitBackoff,
    /// Mtime of the credentials whose authentication failed
    auth_failed_mtime: Option<SystemTime>,
    activity: UsageActivity,
}

/// `ChatGPT` state of a single account
#[derive(Default)]
struct ChatGptAccount {
    rate_limit: RateLimitBackoff,
    activity: UsageActivity,
}

/// Recency of a single account's usage
#[derive(Default)]
struct UsageActivity {
    /// Windows of the last usage reading, `None` before the first one
    windows: Option<Vec<UsageWindow>>,
    /// Time the account turns idle, `None` before any detected use
    idle_at: Option<SystemTime>,
}

impl UsageActivity {
    /// Record a usage reading, and return whether the account was used recently
    fn record(&mut self, windows: &[UsageWindow]) -> bool {
        if let Some(prev) = &self.windows
            && windows.iter().any(|window| {
                window.used_since(prev.iter().find(|prev| prev.duration == window.duration))
            })
        {
            self.idle_at = Some(SystemTime::now() + IDLE_DELAY);
        }
        self.windows = Some(windows.to_owned());
        self.idle_at
            .is_some_and(|idle_at| SystemTime::now() < idle_at)
    }
}

/// Escalating delay holding a single account's requests back after a rate limit
///
/// Deadlines are on the wall clock rather than a monotonic one, so that a suspend counts towards
/// them: the throttling they wait out is the provider's, and it expires while we are asleep.
struct RateLimitBackoff {
    backoff: backon::ExponentialBackoff,
    skip_until: Option<SystemTime>,
}

impl Default for RateLimitBackoff {
    fn default() -> Self {
        Self {
            backoff: RATE_LIMIT_BACKOFF.build(),
            skip_until: None,
        }
    }
}

impl RateLimitBackoff {
    /// Return whether requests are currently held back
    fn active(&self) -> bool {
        self.skip_until.is_some_and(|t| SystemTime::now() < t)
    }

    /// Hold requests back for the next delay, and return it
    fn hit(&mut self) -> Duration {
        let delay = self.backoff.next().unwrap();
        self.skip_until = Some(SystemTime::now() + delay);
        delay
    }

    fn reset(&mut self) {
        self.skip_until = None;
        self.backoff = RATE_LIMIT_BACKOFF.build();
    }
}

/// Usage of a single rate limit window
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct UsageWindow {
    duration: Duration,
    quota_left_pct: f64,
    /// Share of the window duration left before it resets, `None` if the window is not running
    time_left_frac: Option<f64>,
}

impl UsageWindow {
    /// Return whether the window shows usage since `prev`, its previous reading if it had one
    fn used_since(&self, prev: Option<&Self>) -> bool {
        let Some(prev) = prev.filter(|prev| prev.time_left_frac.is_some()) else {
            // A window starts running on use
            return self.time_left_frac.is_some();
        };
        // Usage only grows and time left only shrinks within a window, the opposite means a reset
        let reset =
            self.quota_left_pct > prev.quota_left_pct || self.time_left_frac > prev.time_left_frac;
        self.quota_left_pct < prev.quota_left_pct || (reset && self.quota_left_pct < 100.0)
    }
}

/// Usage of a single account
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AccountUsage {
    /// Rate limit windows, ordered by increasing duration
    windows: Vec<UsageWindow>,
    recently_used: bool,
}

/// Claude usage fetch status
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ClaudeUsageStatus {
    /// Successfully fetched usage data
    Available(AccountUsage),
    /// Authentication failed (401), waiting for token refresh
    AuthInvalid,
    /// Generic error
    Error,
}

/// Inference usage state, with one entry per account of each provider
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InferenceUsageModuleState {
    claude_statuses: Vec<ClaudeUsageStatus>,
    chatgpt_statuses: Vec<Option<AccountUsage>>,
}

impl InferenceUsageModuleState {
    /// Return whether some account usage is missing
    fn is_degraded(&self) -> bool {
        self.chatgpt_statuses.iter().any(Option::is_none)
            || self
                .claude_statuses
                .iter()
                .any(|status| !matches!(status, ClaudeUsageStatus::Available(_)))
    }
}

const ICON_INFERENCE_USAGE: &str = "󱩅";
const ICON_CLAUDE: &str = "";
const ICON_CHATGPT: &str = "󰫈";
const ICON_UNAUTHORIZED: &str = "";
const QUOTA: markup::Gauge = markup::Gauge::circle_slices("󰗖"); // nf-md-alert_circle_outline
const RAMP: markup::Gauge = markup::Gauge::ramp();
/// Duration of the Claude short rolling window
const CLAUDE_H5_WINDOW: Duration = Duration::from_hours(5);
/// Duration of the Claude long rolling window
const CLAUDE_D7_WINDOW: Duration = Duration::from_hours(7 * 24);
/// Time without detected use after which an account renders as idle
const IDLE_DELAY: Duration = Duration::from_mins(30);
/// Prefix of the Claude credentials files, relative to the home directory
const CLAUDE_TOKEN_PREFIX: &str = ".config/claude/.credentials";
/// Prefix of the Codex auth files, relative to the home directory
const CODEX_AUTH_PREFIX: &str = ".config/codex/auth.d/auth";
const CLAUDE_USAGE_URL: &str = "https://claude.ai/settings/usage";
const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/codex/settings/usage";
const CHATGPT_USAGE_API_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const CODEX_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_USER_AGENT: &str = "codex_cli_rs/0.144.6";
/// Delay between updates while at least one provider is reachable
const UPDATE_INTERVAL: Duration = Duration::from_mins(3);
/// Timeout of the resolve and connect phases
///
/// Bounds how long an update takes to give up when the network is down, without shortening the
/// global timeout granted to a server that does answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Duration the last complete usage stays displayed while an update is degraded
const DEGRADED_HOLD: Duration = Duration::from_mins(1);
/// Shortest delay between updates while retrying through a degraded update
const DEGRADED_MIN_DELAY: Duration = Duration::from_secs(3);
/// Shortest delay an account is left alone after a rate limit, before jitter
const RATE_LIMIT_MIN_DELAY: Duration = Duration::from_mins(5);
/// Longest delay an account is left alone after a rate limit, before jitter
///
/// Jitter stretches an emitted delay by up to as much again, so it is a ceiling on the escalation
/// rather than on the wait itself.
const RATE_LIMIT_MAX_DELAY: Duration = Duration::from_hours(1);
/// Escalation curve of the delay a rate limited account is left alone for
const RATE_LIMIT_BACKOFF: backon::ExponentialBuilder = backon::ExponentialBuilder::new()
    .with_jitter()
    .with_min_delay(RATE_LIMIT_MIN_DELAY)
    .with_max_delay(RATE_LIMIT_MAX_DELAY)
    .without_max_times();
/// Escalation curve of the delay between updates while retrying through a degraded update
const DEGRADED_BACKOFF: backon::ExponentialBuilder = backon::ExponentialBuilder::new()
    .with_jitter()
    .with_factor(1.5)
    .with_min_delay(DEGRADED_MIN_DELAY)
    .with_max_delay(UPDATE_INTERVAL)
    .without_max_times();
/// Schedule of the attempts to take a codex commit lock
const CODEX_LOCK_BACKOFF: backon::ConstantBuilder = backon::ConstantBuilder::new()
    .with_delay(Duration::from_millis(10))
    .with_max_times(500);
// The constants below are the lock parameters Claude Code passes to `proper-lockfile`
/// Escalation curve of the delay between lock acquisition attempts
const CLAUDE_LOCK_BACKOFF: backon::ExponentialBuilder = backon::ExponentialBuilder::new()
    .with_min_delay(Duration::from_millis(100))
    .with_max_delay(Duration::from_secs(1))
    .with_max_times(10);
/// Lock serializing writes to the credentials directory
const CLAUDE_STORAGE_LOCK: ClaudeLockParams = ClaudeLockParams {
    dir: ".storage-write.lock",
    stale: Duration::from_secs(15),
    heartbeat: None,
};
/// Lock serializing OAuth grants, held across the refresh request
const CLAUDE_REFRESH_LOCK: ClaudeLockParams = ClaudeLockParams {
    dir: ".oauth_refresh.lock",
    stale: Duration::from_secs(60),
    heartbeat: Some(Duration::from_secs(5)),
};

/// Failure of a provider usage fetch
#[derive(Debug, thiserror::Error)]
enum ProviderFetchError {
    #[error("Authentication invalid")]
    AuthInvalid,
    #[error("Rate limited (429)")]
    RateLimited,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl ProviderFetchError {
    /// Classify a Claude token refresh failure
    ///
    /// A request the server turned down leaves nothing to retry, the stored credentials are spent.
    /// Anything else may well resolve on its own, and says nothing about them.
    fn from_claude_refresh(error: ureq::Error) -> Self {
        match error {
            ureq::Error::StatusCode(429) => Self::RateLimited,
            ureq::Error::StatusCode(400..500) => Self::AuthInvalid,
            error => Self::Other(error.into()),
        }
    }
}

/// Fields read from a Claude credentials file
///
/// The file belongs to Claude Code and holds more than these. Updates to it go through
/// `serde_json::Value`; serializing this projection back over it would delete the rest.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCredentials {
    claude_ai_oauth: ClaudeOauth,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeOauth {
    access_token: String,
    refresh_token: String,
    scopes: Vec<String>,
    /// OAuth client the tokens were minted by, absent for the built-in one
    client_id: Option<String>,
}

#[derive(serde::Deserialize)]
struct ClaudeUsageResponse {
    five_hour: ClaudeUsageWindow,
    seven_day: ClaudeUsageWindow,
}

#[derive(serde::Deserialize)]
struct ClaudeUsageWindow {
    utilization: f64,
    /// Null while no window is running, ie. nothing was consumed since the last reset
    resets_at: Option<Timestamp>,
}

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
#[derive(serde::Serialize)]
struct ClaudeTokenRequest {
    grant_type: &'static str,
    refresh_token: String,
    client_id: String,
    scope: String,
}

#[derive(serde::Deserialize)]
struct ClaudeTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

/// Fields read from a Codex auth file
///
/// The file belongs to the Codex CLI and holds more than these. Updates to it go through
/// `serde_json::Value`; serializing this projection back over it would delete the rest.
#[derive(serde::Deserialize)]
struct CodexAuth {
    tokens: CodexTokens,
}

#[derive(serde::Deserialize)]
struct CodexTokens {
    access_token: String,
    refresh_token: String,
    account_id: Option<String>,
}

#[derive(serde::Deserialize)]
struct ChatGptUsageResponse {
    rate_limit: ChatGptRateLimit,
}

#[derive(serde::Deserialize)]
struct ChatGptRateLimit {
    primary_window: Option<ChatGptRateLimitWindow>,
    secondary_window: Option<ChatGptRateLimitWindow>,
}

#[derive(serde::Deserialize)]
struct ChatGptRateLimitWindow {
    used_percent: f64,
    limit_window_seconds: u64,
    reset_after_seconds: u64,
}

#[derive(serde::Serialize)]
struct CodexTokenRequest {
    client_id: &'static str,
    grant_type: &'static str,
    refresh_token: String,
}

#[expect(clippy::struct_field_names)]
#[derive(serde::Deserialize)]
struct CodexTokenResponse {
    id_token: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
}

/// Parameters of one of the locks Claude Code takes around credentials work
struct ClaudeLockParams {
    /// Directory whose creation takes the lock, relative to the credentials directory
    dir: &'static str,
    /// Age at which a held lock is considered abandoned
    stale: Duration,
    /// Delay between refreshes of the lock mtime, `None` to leave it untouched
    heartbeat: Option<Duration>,
}

/// Hold of one of the locks Claude Code takes around credentials work
///
/// A lock is the `ClaudeLockParams::dir` directory of the credentials directory. A hold that runs
/// without a heartbeat must stay well below `ClaudeLockParams::stale`.
struct ClaudeLock {
    lock_dir: PathBuf,
    /// Inode of the directory this hold created
    inode: u64,
    /// Channel end whose drop stops the heartbeat, `None` for a lock that has none
    #[expect(dead_code)]
    heartbeat: Option<mpsc::Sender<()>>,
}

impl ClaudeLock {
    /// Take the lock `params` designates in `dir`, waiting out its holder or stealing an abandoned
    /// one
    fn acquire(dir: &Path, params: &ClaudeLockParams) -> anyhow::Result<Self> {
        let lock_dir = dir.join(params.dir);
        let mut backoff = CLAUDE_LOCK_BACKOFF.build();
        // Steal at most once, so that two acquisitions racing to steal the same lock cannot loop
        let mut may_steal = true;
        loop {
            match fs::create_dir(&lock_dir) {
                Ok(()) => return Self::held(lock_dir, params),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(
                        anyhow::Error::new(error).context(format!("Failed to create {lock_dir:?}"))
                    );
                }
            }
            if may_steal && Self::stale(&lock_dir, params.stale) {
                log::warn!("Stealing abandoned lock {lock_dir:?}");
                may_steal = false;
                // A lock already gone was released in between, the next attempt takes it
                if let Err(error) = fs::remove_dir(&lock_dir)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    return Err(
                        anyhow::Error::new(error).context(format!("Failed to remove {lock_dir:?}"))
                    );
                }
                continue;
            }
            let delay = backoff
                .next()
                .with_context(|| format!("Lock {lock_dir:?} is held"))?;
            thread::sleep(delay);
        }
    }

    /// Build the hold of the lock directory just created, starting its heartbeat if configured
    fn held(lock_dir: PathBuf, params: &ClaudeLockParams) -> anyhow::Result<Self> {
        // Refreshing the directory opened here rather than the path leaves a lock stolen from this
        // hold on its own mtime
        let lock_file =
            fs::File::open(&lock_dir).with_context(|| format!("Failed to open {lock_dir:?}"))?;
        let inode = lock_file.metadata()?.ino();
        let heartbeat = params
            .heartbeat
            .map(|interval| Self::spawn_heartbeat(lock_file, interval));
        Ok(Self {
            lock_dir,
            inode,
            heartbeat,
        })
    }

    /// Refresh `lock_file`'s mtime every `interval`, until the returned sender is dropped
    fn spawn_heartbeat(lock_file: fs::File, interval: Duration) -> mpsc::Sender<()> {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            while matches!(
                receiver.recv_timeout(interval),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                let times = fs::FileTimes::new().set_modified(SystemTime::now());
                if let Err(error) = lock_file.set_times(times) {
                    log::error!("Failed to refresh lock mtime: {error}");
                    break;
                }
            }
        });
        sender
    }

    /// Return whether the lock has been left untouched long enough to be stolen
    fn stale(lock_dir: &Path, stale: Duration) -> bool {
        fs::metadata(lock_dir)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|mtime| mtime.elapsed().ok())
            .is_some_and(|age| age > stale)
    }
}

impl Drop for ClaudeLock {
    fn drop(&mut self) {
        match fs::metadata(&self.lock_dir).map(|metadata| metadata.ino()) {
            Ok(inode) if inode == self.inode => {
                if let Err(error) = fs::remove_dir(&self.lock_dir) {
                    log::error!("Failed to release lock {:?}: {error}", self.lock_dir);
                }
            }
            // Removing a lock another writer took over would leave it writing unprotected
            Ok(_) => log::warn!("Lock {:?} was taken over, leaving it", self.lock_dir),
            Err(error) => log::error!("Failed to stat lock {:?}: {error}", self.lock_dir),
        }
    }
}

impl InferenceUsageModule {
    pub(crate) fn new() -> Self {
        let client = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .tls_config(
                    ureq::tls::TlsConfig::builder()
                        .provider(ureq::tls::TlsProvider::NativeTls)
                        .build(),
                )
                .timeout_global(Some(TCP_REMOTE_TIMEOUT))
                .timeout_resolve(Some(CONNECT_TIMEOUT))
                .timeout_connect(Some(CONNECT_TIMEOUT))
                .build(),
        );
        Self {
            client,
            home_path: env::var("HOME").unwrap(),
            claude_accounts: HashMap::new(),
            chatgpt_accounts: HashMap::new(),
            degraded_backoff: DEGRADED_BACKOFF.build(),
            degraded_since: None,
            last_complete_state: None,
        }
    }

    /// Return the `<prefix>.json` path of the default account, even if absent, followed by the
    /// non-symlink `<prefix>-*.json` paths of the extra ones
    fn account_paths(home: &str, prefix: &str) -> Vec<PathBuf> {
        let mut paths = vec![PathBuf::from(format!("{home}/{prefix}.json"))];
        // Escape the home directory, it would otherwise be a glob pattern of its own
        let extra_pattern = format!("{}/{prefix}-*.json", glob::Pattern::escape(home));
        match glob::glob(&extra_pattern) {
            Ok(entries) => paths.extend(
                entries
                    .filter_map(|entry| {
                        entry
                            .inspect_err(|error| log::error!("Failed to list credentials: {error}"))
                            .ok()
                    })
                    .filter(|path| !path.is_symlink()),
            ),
            Err(error) => log::error!("Invalid credentials pattern {extra_pattern:?}: {error}"),
        }
        paths
    }

    /// Drop the state of the accounts missing from `paths`
    fn retain_accounts<T>(accounts: &mut HashMap<PathBuf, T>, paths: &[PathBuf]) {
        accounts.retain(|path, _| paths.contains(path));
    }

    /// Delay before the next update, shortened while retrying through a degraded update
    ///
    /// A rate limited account is the one thing worth waiting out, so it holds the update back to
    /// its nominal interval.
    fn next_delay(&mut self) -> Duration {
        let delay = if self.degraded_since.is_some() && !self.rate_limited() {
            self.degraded_backoff.next().unwrap()
        } else {
            self.degraded_backoff = DEGRADED_BACKOFF.build();
            UPDATE_INTERVAL
        };
        // Wake up in time to drop a held state the moment it gets too stale, which a rate limit
        // would otherwise postpone to the nominal interval
        self.degraded_since
            .filter(|_| self.last_complete_state.is_some())
            .and_then(Self::degraded_hold_left)
            .map_or(delay, |left| delay.min(left).max(DEGRADED_MIN_DELAY))
    }

    /// Time left before the last complete state gets too stale to display, `None` once it is
    fn degraded_hold_left(since: SystemTime) -> Option<Duration> {
        DEGRADED_HOLD.checked_sub(since.elapsed().ok()?)
    }

    /// Return whether an account is currently holding us back
    fn rate_limited(&self) -> bool {
        self.claude_accounts
            .values()
            .any(|account| account.rate_limit.active())
            || self
                .chatgpt_accounts
                .values()
                .any(|account| account.rate_limit.active())
    }

    fn fetch_chatgpt_usage(&self, path: &Path) -> Result<Vec<UsageWindow>, ProviderFetchError> {
        let auth: CodexAuth = Self::read_json(path)?;

        let mut request = self
            .client
            .get(CHATGPT_USAGE_API_URL)
            .header("User-Agent", CODEX_USER_AGENT)
            .header(
                "Authorization",
                &format!("Bearer {}", auth.tokens.access_token),
            );
        if let Some(account_id) = &auth.tokens.account_id {
            request = request.header("ChatGPT-Account-Id", account_id);
        }
        // An exhausted quota is reported in the body, not by an error code
        let response = request.call().map_err(|error| match error {
            ureq::Error::StatusCode(401) => ProviderFetchError::AuthInvalid,
            ureq::Error::StatusCode(429) => ProviderFetchError::RateLimited,
            error => ProviderFetchError::Other(error.into()),
        })?;

        let body: ChatGptUsageResponse = response
            .into_body()
            .read_json()
            .map_err(|e| ProviderFetchError::Other(e.into()))?;

        Ok(Self::extract_chatgpt_windows(&body.rate_limit))
    }

    /// Each active rate-limit window, ordered by increasing window duration
    #[expect(clippy::cast_precision_loss)]
    fn extract_chatgpt_windows(rate_limit: &ChatGptRateLimit) -> Vec<UsageWindow> {
        [&rate_limit.primary_window, &rate_limit.secondary_window]
            .into_iter()
            .flatten()
            .sorted_by_key(|window| window.limit_window_seconds)
            .map(|window| UsageWindow {
                duration: Duration::from_secs(window.limit_window_seconds),
                quota_left_pct: 100.0 - window.used_percent,
                time_left_frac: Some(
                    (window.reset_after_seconds as f64 / window.limit_window_seconds as f64)
                        .clamp(0.0, 1.0),
                ),
            })
            .collect()
    }

    fn update_chatgpt_usage(&mut self, path: &Path) -> Option<AccountUsage> {
        if self
            .chatgpt_accounts
            .get(path)
            .is_some_and(|account| account.rate_limit.active())
        {
            log::debug!("Skipping ChatGPT usage for {path:?}: rate limited");
            return None;
        }

        let result = self.fetch_chatgpt_usage(path).or_else(|error| {
            if !matches!(error, ProviderFetchError::AuthInvalid) {
                return Err(error);
            }
            log::warn!("ChatGPT usage for {path:?}: auth invalid (401), refreshing token");
            self.refresh_chatgpt_token(path)?;
            self.fetch_chatgpt_usage(path)
        });

        let account = self.chatgpt_accounts.entry(path.to_owned()).or_default();
        match result {
            Ok(windows) => {
                account.rate_limit.reset();
                if windows.is_empty() {
                    log::error!("ChatGPT usage for {path:?}: no rate limit windows");
                    None
                } else {
                    let recently_used = account.activity.record(&windows);
                    Some(AccountUsage {
                        windows,
                        recently_used,
                    })
                }
            }
            Err(ProviderFetchError::RateLimited) => {
                let delay = account.rate_limit.hit();
                log::warn!("ChatGPT usage for {path:?}: rate limited, backing off for {delay:?}");
                None
            }
            Err(error) => {
                log::error!("ChatGPT usage for {path:?}: {error}");
                None
            }
        }
    }

    fn refresh_chatgpt_token(&self, path: &Path) -> Result<(), ProviderFetchError> {
        let auth: CodexAuth = Self::read_json(path)?;

        let request_body = CodexTokenRequest {
            client_id: CODEX_OAUTH_CLIENT_ID,
            grant_type: "refresh_token",
            refresh_token: auth.tokens.refresh_token,
        };

        let tok: CodexTokenResponse = self
            .client
            .post(CODEX_TOKEN_URL)
            .send_json(&request_body)
            .map_err(|error| match error {
                ureq::Error::StatusCode(429) => ProviderFetchError::RateLimited,
                error => ProviderFetchError::Other(error.into()),
            })?
            .into_body()
            .read_json()
            .map_err(|e| ProviderFetchError::Other(e.into()))?;

        if Self::apply_chatgpt_token(path, &request_body.refresh_token, tok)? {
            log::info!("Codex token refreshed for {path:?}");
        } else {
            log::warn!("Codex auth {path:?} replaced by another writer, discarding response");
        }
        Ok(())
    }

    /// Store `tok` in the codex auth at `path` if `refresh_token` is still the one it holds, and
    /// return whether it was updated
    fn apply_chatgpt_token(
        path: &Path,
        refresh_token: &str,
        tok: CodexTokenResponse,
    ) -> anyhow::Result<bool> {
        let _lock = Self::lock_codex_auth(path)?;
        let mut auth: serde_json::Value = Self::read_json(path)?;
        let tokens = auth
            .get_mut("tokens")
            .and_then(serde_json::Value::as_object_mut)
            .context("Missing tokens object in codex auth")?;
        if tokens
            .get("refresh_token")
            .and_then(serde_json::Value::as_str)
            != Some(refresh_token)
        {
            return Ok(false);
        }

        if let Some(access_token) = tok.access_token {
            tokens.insert("access_token".to_owned(), access_token.into());
        }
        if let Some(new_refresh_token) = tok.refresh_token {
            tokens.insert("refresh_token".to_owned(), new_refresh_token.into());
        }
        if let Some(id_token) = tok.id_token {
            tokens.insert("id_token".to_owned(), id_token.into());
        }

        Self::replace_json(path, &auth).context("Failed to write refreshed codex auth")?;
        Ok(true)
    }

    /// Take codex's commit lock of the auth file at `path`, held until the returned file is
    /// dropped
    fn lock_codex_auth(path: &Path) -> anyhow::Result<fs::File> {
        let lock_path = path.with_extension("json.lock");
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .with_context(|| format!("Failed to open {lock_path:?}"))?;
        (|| lock.try_lock())
            .retry(CODEX_LOCK_BACKOFF)
            .when(|error| matches!(error, fs::TryLockError::WouldBlock))
            .call()
            .with_context(|| format!("Failed to lock {lock_path:?}"))?;
        Ok(lock)
    }

    fn token_mtime(path: &Path) -> Option<SystemTime> {
        fs::metadata(path).and_then(|m| m.modified()).ok()
    }

    /// Compute the quota left and the share of `window_len` remaining before `window` resets
    fn claude_window(
        window: &ClaudeUsageWindow,
        window_len: Duration,
        now: Timestamp,
    ) -> UsageWindow {
        UsageWindow {
            duration: window_len,
            quota_left_pct: 100.0 - window.utilization,
            time_left_frac: window.resets_at.map(|resets_at| {
                ((resets_at - now).as_secs_f64() / window_len.as_secs_f64()).clamp(0.0, 1.0)
            }),
        }
    }

    fn fetch_claude_usage(&self, path: &Path) -> Result<Vec<UsageWindow>, ProviderFetchError> {
        let creds: ClaudeCredentials = Self::read_json(path)?;

        let response = self
            .client
            .get("https://api.anthropic.com/api/oauth/usage")
            .header(
                "Authorization",
                &format!("Bearer {}", creds.claude_ai_oauth.access_token),
            )
            .header("anthropic-beta", "oauth-2025-04-20")
            .call()
            .map_err(|error| match error {
                ureq::Error::StatusCode(401) => ProviderFetchError::AuthInvalid,
                ureq::Error::StatusCode(429) => ProviderFetchError::RateLimited,
                error => ProviderFetchError::Other(error.into()),
            })?;

        let body: ClaudeUsageResponse = response
            .into_body()
            .read_json()
            .map_err(|e| ProviderFetchError::Other(e.into()))?;

        let now = Timestamp::now();
        Ok(vec![
            Self::claude_window(&body.five_hour, CLAUDE_H5_WINDOW, now),
            Self::claude_window(&body.seven_day, CLAUDE_D7_WINDOW, now),
        ])
    }

    fn update_claude_status(&mut self, path: &Path) -> ClaudeUsageStatus {
        // Skip if auth failed and token file unchanged, or if rate-limit backoff active
        if let Some(account) = self.claude_accounts.get(path) {
            if let Some(failed_mtime) = account.auth_failed_mtime
                && Self::token_mtime(path) == Some(failed_mtime)
            {
                log::debug!("Skipping Claude usage for {path:?}: auth invalid, token unchanged");
                return ClaudeUsageStatus::AuthInvalid;
            }
            if account.rate_limit.active() {
                log::debug!("Skipping Claude usage for {path:?}: rate limited");
                return ClaudeUsageStatus::Error;
            }
        }

        // Mtime of the credentials the failing request used, captured before each attempt to avoid
        // a race where a login rewrites them between our read and the mtime probe
        let mut tried_creds_mtime = Self::token_mtime(path);

        let result = self.fetch_claude_usage(path).or_else(|error| {
            if !matches!(error, ProviderFetchError::AuthInvalid) {
                return Err(error);
            }
            log::warn!("Claude usage for {path:?}: auth invalid (401), refreshing token");
            self.refresh_claude_token(path)?;
            tried_creds_mtime = Self::token_mtime(path);
            self.fetch_claude_usage(path)
        });

        let account = self.claude_accounts.entry(path.to_owned()).or_default();
        match result {
            Ok(windows) => {
                account.auth_failed_mtime = None;
                account.rate_limit.reset();
                let recently_used = account.activity.record(&windows);
                ClaudeUsageStatus::Available(AccountUsage {
                    windows,
                    recently_used,
                })
            }
            Err(ProviderFetchError::AuthInvalid) => {
                log::error!("Claude usage for {path:?}: auth invalid until credentials change");
                account.auth_failed_mtime = tried_creds_mtime;
                ClaudeUsageStatus::AuthInvalid
            }
            Err(ProviderFetchError::RateLimited) => {
                let delay = account.rate_limit.hit();
                log::warn!("Claude usage for {path:?}: rate limited, backing off for {delay:?}");
                ClaudeUsageStatus::Error
            }
            Err(ProviderFetchError::Other(error)) => {
                log::error!("Claude usage for {path:?}: {error}");
                ClaudeUsageStatus::Error
            }
        }
    }

    fn refresh_claude_token(&self, path: &Path) -> Result<(), ProviderFetchError> {
        let dir = path
            .parent()
            .with_context(|| format!("Path has no parent directory: {path:?}"))?;
        // Claude Code holds this one across its own grant: a refresh token is single use, so two
        // concurrent grants of the same one leave the loser with credentials it cannot refresh
        let _grant_lock = ClaudeLock::acquire(dir, &CLAUDE_REFRESH_LOCK)?;

        let creds: ClaudeCredentials = Self::read_json(path)?;
        let request_body = Self::claude_token_request(creds);
        let tok: ClaudeTokenResponse = self
            .client
            .post("https://platform.claude.com/v1/oauth/token")
            .send_json(&request_body)
            .map_err(ProviderFetchError::from_claude_refresh)?
            .into_body()
            .read_json()
            .map_err(|e| ProviderFetchError::Other(e.into()))?;

        let expires_in = tok.expires_in;
        // The write lock is only taken now: it goes stale in less time than a slow request takes,
        // which would let Claude Code steal it mid flight
        let _write_lock = ClaudeLock::acquire(dir, &CLAUDE_STORAGE_LOCK)?;
        if Self::apply_claude_token(path, &request_body.refresh_token, tok)? {
            log::info!("Claude token refreshed for {path:?}, expires in {expires_in} seconds");
        } else {
            log::warn!("Credentials {path:?} refreshed by another writer, discarding response");
        }
        Ok(())
    }

    /// Build the refresh request `creds` calls for
    ///
    /// The refresh token is bound to the client that minted it, which the credentials name when it
    /// is not the built-in one.
    fn claude_token_request(creds: ClaudeCredentials) -> ClaudeTokenRequest {
        let oauth = creds.claude_ai_oauth;
        ClaudeTokenRequest {
            grant_type: "refresh_token",
            refresh_token: oauth.refresh_token,
            client_id: oauth
                .client_id
                .unwrap_or_else(|| CLAUDE_OAUTH_CLIENT_ID.to_owned()),
            scope: oauth.scopes.join(" "),
        }
    }

    /// Store `tok` in the credentials at `path` if `refresh_token` is still the one they hold, and
    /// return whether they were updated
    ///
    /// Caller holds the credentials write lock.
    fn apply_claude_token(
        path: &Path,
        refresh_token: &str,
        tok: ClaudeTokenResponse,
    ) -> anyhow::Result<bool> {
        let mut creds: serde_json::Value = Self::read_json(path)?;
        let oauth = creds
            .get_mut("claudeAiOauth")
            .and_then(serde_json::Value::as_object_mut)
            .context("Missing claudeAiOauth object in credentials")?;
        if oauth
            .get("refreshToken")
            .and_then(serde_json::Value::as_str)
            != Some(refresh_token)
        {
            return Ok(false);
        }

        #[expect(clippy::cast_possible_truncation)]
        let expires_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
            + tok.expires_in * 1000;
        oauth.insert("accessToken".to_owned(), tok.access_token.into());
        oauth.insert("expiresAt".to_owned(), expires_at.into());
        if let Some(new_refresh_token) = tok.refresh_token {
            oauth.insert("refreshToken".to_owned(), new_refresh_token.into());
        }

        Self::write_json_in_place(path, &creds).context("Failed to write refreshed credentials")?;
        Ok(true)
    }

    fn quota_color(quota_left_pct: f64, recently_used: bool) -> theme::Color {
        if quota_left_pct > 30.0 {
            if recently_used {
                theme::Color::Good
            } else {
                theme::Color::Foreground
            }
        } else if quota_left_pct >= 10.0 {
            theme::Color::Notice
        } else {
            theme::Color::Attention
        }
    }

    /// Render each window quota, followed by the time left before reset for each running window
    fn render_usage(usage: &AccountUsage) -> String {
        usage
            .windows
            .iter()
            .map(|window| {
                let color = Self::quota_color(window.quota_left_pct, usage.recently_used);
                let mut quota = QUOTA.render(window.quota_left_pct / 100.0, color);
                if let Some(time_left_frac) = window.time_left_frac {
                    quota += &RAMP.render(time_left_frac, color);
                }
                quota
            })
            .collect()
    }

    fn provider_markup(label: &str, usage: &str, default: bool, url: &str) -> String {
        if !default {
            return usage.to_owned();
        }
        markup::Markup::new(format!("{label} {usage}"))
            .action(
                markup::PolybarActionType::ClickLeft,
                format!("systemd-run --user firefox --new-tab '{url}'"),
            )
            .into_string()
    }

    /// Deserialize the JSON file at `path`
    fn read_json<T>(path: &Path) -> anyhow::Result<T>
    where
        T: serde::de::DeserializeOwned,
    {
        let data = fs::read_to_string(path).with_context(|| format!("Failed to read {path:?}"))?;
        serde_json::from_str(&data).with_context(|| format!("Failed to deserialize {path:?}"))
    }

    /// Serialize `value` to a new owner-only file atomically replacing `path`
    fn replace_json<T>(path: &Path, value: &T) -> anyhow::Result<()>
    where
        T: serde::Serialize,
    {
        let dir = path
            .parent()
            .with_context(|| format!("No parent directory for {path:?}"))?;
        let mut file = tempfile::NamedTempFile::new_in(dir)
            .with_context(|| format!("Failed to create temporary file in {dir:?}"))?;
        file.write_all(&serde_json::to_vec(value)?)?;
        file.as_file().sync_all()?;
        file.persist(path)
            .with_context(|| format!("Failed to replace {path:?}"))?;
        Ok(())
    }

    /// Serialize `value` over the existing `path`, truncating it rather than replacing it
    ///
    /// The file keeps its inode, which a bind mount of it into a sandbox pins for the life of the
    /// sandbox. A file that is gone is an error: it was deleted by a logout, and recreating it
    /// would restore revoked credentials.
    fn write_json_in_place<T>(path: &Path, value: &T) -> anyhow::Result<()>
    where
        T: serde::Serialize,
    {
        let data = serde_json::to_vec(value)?;
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("Failed to open {path:?}"))?
            .write_all(&data)?;
        Ok(())
    }
}

impl RenderablePolybarModule for InferenceUsageModule {
    type State = InferenceUsageModuleState;

    fn wait_update(&mut self, prev_state: Option<&Self::State>) -> anyhow::Result<()> {
        if prev_state.is_some() {
            sleep_suspend_aware(self.next_delay());
        } else {
            wait_network_ready().unwrap();
        }
        Ok(())
    }

    fn update(&mut self) -> Self::State {
        let claude_paths = Self::account_paths(&self.home_path, CLAUDE_TOKEN_PREFIX);
        Self::retain_accounts(&mut self.claude_accounts, &claude_paths);
        let claude_statuses = claude_paths
            .iter()
            .map(|path| self.update_claude_status(path))
            .collect();

        let chatgpt_paths = Self::account_paths(&self.home_path, CODEX_AUTH_PREFIX);
        Self::retain_accounts(&mut self.chatgpt_accounts, &chatgpt_paths);
        let chatgpt_statuses = chatgpt_paths
            .iter()
            .map(|path| self.update_chatgpt_usage(path))
            .collect();

        let state = InferenceUsageModuleState {
            claude_statuses,
            chatgpt_statuses,
        };

        if !state.is_degraded() {
            self.degraded_since = None;
            self.last_complete_state = Some(state.clone());
            return state;
        }

        // Resuming from suspend leaves the network unusable for a few seconds; keep showing the
        // last complete usage instead of flashing an error, until it gets too stale to be trusted
        let since = *self.degraded_since.get_or_insert_with(SystemTime::now);
        match &self.last_complete_state {
            Some(last) if Self::degraded_hold_left(since).is_some() => {
                log::warn!("Update degraded, holding last complete usage");
                last.clone()
            }
            _ => state,
        }
    }

    fn render(&self, state: &Self::State) -> String {
        let warning = || {
            markup::Markup::new(ICON_WARNING)
                .fg(theme::Color::Attention)
                .into_string()
        };
        // Accounts render in credentials file order, the default one first
        let claude = state
            .claude_statuses
            .iter()
            .map(|status| match status {
                ClaudeUsageStatus::Available(usage) => Self::render_usage(usage),
                ClaudeUsageStatus::AuthInvalid => ICON_UNAUTHORIZED.to_owned(),
                ClaudeUsageStatus::Error => warning(),
            })
            .enumerate()
            .map(|(index, usage)| {
                Self::provider_markup(ICON_CLAUDE, &usage, index == 0, CLAUDE_USAGE_URL)
            })
            .join(" ");
        let chatgpt = state
            .chatgpt_statuses
            .iter()
            .map(|usage| usage.as_ref().map_or_else(warning, Self::render_usage))
            .enumerate()
            .map(|(index, usage)| {
                Self::provider_markup(ICON_CHATGPT, &usage, index == 0, CHATGPT_USAGE_URL)
            })
            .join(" ");

        [
            markup::Markup::new(ICON_INFERENCE_USAGE)
                .fg(theme::Color::MainIcon)
                .into_string(),
            claude,
            chatgpt,
        ]
        .join(" ")
    }
}

#[cfg(test)]
#[expect(clippy::shadow_unrelated)]
mod tests {
    use std::{
        collections::HashSet,
        iter,
        os::unix::fs::{PermissionsExt as _, symlink},
        time::Instant,
    };

    use super::*;

    /// Slack absorbing the time a test itself takes
    const MARGIN: Duration = Duration::from_secs(1);
    /// Delay between checks of a condition a background thread brings about
    const POLL_INTERVAL: Duration = Duration::from_millis(5);
    /// Duration of the short window both providers run
    const H5: Duration = Duration::from_hours(5);
    /// Duration of the long window both providers run
    const D7: Duration = Duration::from_hours(7 * 24);

    /// Return a test account's rate limit backoff, created on first use
    fn rate_limit(module: &mut InferenceUsageModule, claude: bool) -> &mut RateLimitBackoff {
        let path = PathBuf::from("account");
        if claude {
            &mut module.claude_accounts.entry(path).or_default().rate_limit
        } else {
            &mut module.chatgpt_accounts.entry(path).or_default().rate_limit
        }
    }

    fn usage_window(duration: Duration, quota_left_pct: f64, time_left_frac: f64) -> UsageWindow {
        UsageWindow {
            duration,
            quota_left_pct,
            time_left_frac: Some(time_left_frac),
        }
    }

    fn recent_usage(windows: Vec<UsageWindow>) -> AccountUsage {
        AccountUsage {
            windows,
            recently_used: true,
        }
    }

    #[expect(clippy::cast_possible_truncation)]
    fn unix_time_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// Build Claude Code credentials containing fields unknown to this module
    fn claude_credentials(
        access_token: &str,
        refresh_token: &str,
        expires_at: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "claudeAiOauth": {
                "accessToken": access_token,
                "refreshToken": refresh_token,
                "expiresAt": expires_at,
                "refreshTokenExpiresAt": 1_800_000_000_000_u64,
                "scopes": ["user:inference", "user:profile"],
                "subscriptionType": "max",
                "rateLimitTier": "default_max",
                "clientId": "00000000-0000-4000-8000-000000000000",
            },
            "someFutureKey": {"nested": [1, 2]},
        })
    }

    fn claude_token_response() -> ClaudeTokenResponse {
        ClaudeTokenResponse {
            access_token: "new-access".to_owned(),
            refresh_token: Some("new-refresh".to_owned()),
            expires_in: 3600,
        }
    }

    /// Write `creds` to a new credentials file and return its path, kept alive by `dir`
    fn write_claude_credentials(dir: &tempfile::TempDir, creds: &serde_json::Value) -> PathBuf {
        let path = dir.path().join(".credentials.json");
        fs::write(&path, serde_json::to_vec(creds).unwrap()).unwrap();
        path
    }

    #[test]
    fn test_claude_token_request() {
        let creds: ClaudeCredentials =
            serde_json::from_value(claude_credentials("old-access", "old-refresh", 1)).unwrap();
        // A refresh token is bound to the client that minted it, which the credentials name
        assert_eq!(
            InferenceUsageModule::claude_token_request(creds),
            ClaudeTokenRequest {
                grant_type: "refresh_token",
                refresh_token: "old-refresh".to_owned(),
                client_id: "00000000-0000-4000-8000-000000000000".to_owned(),
                scope: "user:inference user:profile".to_owned(),
            }
        );

        // Credentials minted by the built-in client name none
        let mut creds = claude_credentials("old-access", "old-refresh", 1);
        creds["claudeAiOauth"]
            .as_object_mut()
            .unwrap()
            .remove("clientId");
        let creds: ClaudeCredentials = serde_json::from_value(creds).unwrap();
        assert_eq!(
            InferenceUsageModule::claude_token_request(creds).client_id,
            CLAUDE_OAUTH_CLIENT_ID
        );
    }

    #[test]
    fn test_apply_claude_token() {
        let dir = tempfile::TempDir::new().unwrap();
        let path =
            write_claude_credentials(&dir, &claude_credentials("old-access", "old-refresh", 1));
        let inode = fs::metadata(&path).unwrap().ino();

        let before = unix_time_ms();
        assert!(
            InferenceUsageModule::apply_claude_token(&path, "old-refresh", claude_token_response())
                .unwrap()
        );
        let after = unix_time_ms();

        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let expires_at = written["claudeAiOauth"]["expiresAt"].as_u64().unwrap();
        assert!((before + 3_600_000..=after + 3_600_000).contains(&expires_at));
        // Everything Claude Code stores in the file survives the refresh, known to us or not
        assert_eq!(
            written,
            claude_credentials("new-access", "new-refresh", expires_at)
        );
        // A bind mount of the credentials into a sandbox outlives the refresh only if the inode does
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);

        // A response rotating nothing leaves the stored refresh token in place
        assert!(
            InferenceUsageModule::apply_claude_token(
                &path,
                "new-refresh",
                ClaudeTokenResponse {
                    access_token: "newer-access".to_owned(),
                    refresh_token: None,
                    expires_in: 3600,
                }
            )
            .unwrap()
        );

        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let expires_at = written["claudeAiOauth"]["expiresAt"].as_u64().unwrap();
        assert_eq!(
            written,
            claude_credentials("newer-access", "new-refresh", expires_at)
        );
    }

    #[test]
    fn test_apply_claude_token_discards_response_of_a_rotated_token() {
        let dir = tempfile::TempDir::new().unwrap();
        // Another writer refreshed the credentials while our own request was in flight
        let creds = claude_credentials("other-access", "other-refresh", 2);
        let path = write_claude_credentials(&dir, &creds);

        assert!(
            !InferenceUsageModule::apply_claude_token(
                &path,
                "old-refresh",
                claude_token_response()
            )
            .unwrap()
        );

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            creds
        );
    }

    /// Build Codex CLI auth containing fields unknown to this module
    fn codex_auth(access_token: &str, refresh_token: &str) -> serde_json::Value {
        serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": "header.payload.signature",
                "access_token": access_token,
                "refresh_token": refresh_token,
                "account_id": "00000000-0000-4000-8000-000000000000",
            },
            "last_refresh": "2026-05-14T17:10:00.000Z",
            "someFutureKey": {"nested": [1, 2]},
        })
    }

    fn codex_token_response() -> CodexTokenResponse {
        CodexTokenResponse {
            id_token: Some("new.id.token".to_owned()),
            access_token: Some("new-access".to_owned()),
            refresh_token: Some("new-refresh".to_owned()),
        }
    }

    /// Write `auth` to a new codex auth file and return its path, kept alive by `dir`
    fn write_codex_auth(dir: &tempfile::TempDir, auth: &serde_json::Value) -> PathBuf {
        let path = dir.path().join("auth.json");
        fs::write(&path, serde_json::to_vec(auth).unwrap()).unwrap();
        path
    }

    #[test]
    fn test_apply_chatgpt_token() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = write_codex_auth(&dir, &codex_auth("old-access", "old-refresh"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();

        assert!(
            InferenceUsageModule::apply_chatgpt_token(&path, "old-refresh", codex_token_response())
                .unwrap()
        );

        let mut expected = codex_auth("new-access", "new-refresh");
        expected["tokens"]["id_token"] = "new.id.token".into();
        // Everything the Codex CLI stores in the file survives the refresh, known to us or not
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            expected
        );
        // A refresh replaces the auth file with owner-only permissions
        let metadata = fs::metadata(&path).unwrap();
        assert_ne!(metadata.ino(), inode);
        assert_eq!(metadata.mode() & 0o777, 0o600);

        // A response rotating nothing leaves the stored refresh and id tokens in place
        assert!(
            InferenceUsageModule::apply_chatgpt_token(
                &path,
                "new-refresh",
                CodexTokenResponse {
                    id_token: None,
                    access_token: Some("newer-access".to_owned()),
                    refresh_token: None,
                }
            )
            .unwrap()
        );

        expected["tokens"]["access_token"] = "newer-access".into();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            expected
        );
    }

    #[test]
    fn test_apply_chatgpt_token_discards_response_of_a_rotated_token() {
        let dir = tempfile::TempDir::new().unwrap();
        // A login replaced the auth file while our own request was in flight
        let auth = codex_auth("other-access", "other-refresh");
        let path = write_codex_auth(&dir, &auth);

        assert!(
            !InferenceUsageModule::apply_chatgpt_token(
                &path,
                "old-refresh",
                codex_token_response()
            )
            .unwrap()
        );

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            auth
        );
    }

    #[test]
    fn test_apply_chatgpt_token_waits_for_codex_commit() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = write_codex_auth(&dir, &codex_auth("old-access", "old-refresh"));
        let codex_refreshed = codex_auth("codex-access", "codex-refresh");
        let held = Duration::from_millis(300);

        // Codex is committing a refresh of its own when ours completes
        let lock = fs::File::create(dir.path().join("auth.json.lock")).unwrap();
        lock.lock().unwrap();
        let started = Instant::now();
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(held);
                fs::write(&path, serde_json::to_vec(&codex_refreshed).unwrap()).unwrap();
                drop(lock);
            });

            // The token codex rotated is compared once its commit is done, rather than overwritten
            assert!(
                !InferenceUsageModule::apply_chatgpt_token(
                    &path,
                    "old-refresh",
                    codex_token_response()
                )
                .unwrap()
            );
            assert!(started.elapsed() >= held);
        });
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
            codex_refreshed
        );
    }

    #[test]
    fn test_apply_chatgpt_token_leaves_deleted_auth_deleted() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = write_codex_auth(&dir, &codex_auth("old-access", "old-refresh"));
        // A logout deleted the auth while our refresh request was in flight
        fs::remove_file(&path).unwrap();

        let error =
            InferenceUsageModule::apply_chatgpt_token(&path, "old-refresh", codex_token_response())
                .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!path.exists());
    }

    #[test]
    fn test_claude_lock_waits_for_its_holder() {
        let dir = tempfile::TempDir::new().unwrap();
        let held = Duration::from_millis(300);

        let lock = ClaudeLock::acquire(dir.path(), &CLAUDE_STORAGE_LOCK).unwrap();
        assert!(dir.path().join(CLAUDE_STORAGE_LOCK.dir).is_dir());
        let started = Instant::now();
        let holder = thread::spawn(move || {
            thread::sleep(held);
            drop(lock);
        });

        // The lock is waited out rather than written through
        let lock = ClaudeLock::acquire(dir.path(), &CLAUDE_STORAGE_LOCK).unwrap();
        assert!(started.elapsed() >= held);
        holder.join().unwrap();

        drop(lock);
        assert!(!dir.path().join(CLAUDE_STORAGE_LOCK.dir).exists());
    }

    #[test]
    fn test_write_json_in_place_does_not_create() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("gone.json");

        // Credentials a logout deleted stay deleted, rather than coming back with a lax mode
        assert!(InferenceUsageModule::write_json_in_place(&path, &serde_json::json!({})).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn test_claude_lock_leaves_a_taken_over_lock_alone() {
        let dir = tempfile::TempDir::new().unwrap();
        let lock_dir = dir.path().join(CLAUDE_STORAGE_LOCK.dir);
        let lock = ClaudeLock::acquire(dir.path(), &CLAUDE_STORAGE_LOCK).unwrap();
        // Pins our own inode, which the filesystem would otherwise be free to reuse below
        let original = fs::File::open(&lock_dir).unwrap();
        let original_inode = original.metadata().unwrap().ino();

        // Held for so long that another writer took the lock over
        fs::remove_dir(&lock_dir).unwrap();
        fs::create_dir(&lock_dir).unwrap();
        let taken_over = fs::metadata(&lock_dir).unwrap().ino();
        assert_ne!(taken_over, original_inode);
        drop(lock);

        assert_eq!(fs::metadata(&lock_dir).unwrap().ino(), taken_over);
        drop(original);
    }

    #[test]
    fn test_claude_lock_steals_abandoned_lock() {
        let dir = tempfile::TempDir::new().unwrap();
        let lock_dir = dir.path().join(CLAUDE_STORAGE_LOCK.dir);
        fs::create_dir(&lock_dir).unwrap();
        // A holder that died leaves its lock behind, with an mtime it stopped refreshing
        let abandoned = SystemTime::now() - CLAUDE_STORAGE_LOCK.stale - MARGIN;
        fs::File::open(&lock_dir)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(abandoned))
            .unwrap();

        let lock = ClaudeLock::acquire(dir.path(), &CLAUDE_STORAGE_LOCK).unwrap();

        drop(lock);
        assert!(!lock_dir.exists());
    }

    /// Wait for `file`'s mtime to move, panicking once the deadline passes
    fn wait_for_mtime_change(file: &fs::File) {
        let mtime = || file.metadata().unwrap().modified().unwrap();
        let initial = mtime();
        let deadline = Instant::now() + MARGIN;
        while mtime() == initial {
            assert!(Instant::now() < deadline);
            thread::sleep(POLL_INTERVAL);
        }
    }

    #[test]
    fn test_claude_lock_heartbeat_refreshes_its_own_lock_until_released() {
        let dir = tempfile::TempDir::new().unwrap();
        let interval = Duration::from_millis(20);
        let params = ClaudeLockParams {
            heartbeat: Some(interval),
            ..CLAUDE_REFRESH_LOCK
        };
        let lock_dir = dir.path().join(params.dir);

        let lock = ClaudeLock::acquire(dir.path(), &params).unwrap();
        // Pins our own inode, which the filesystem would otherwise be free to reuse below
        let original = fs::File::open(&lock_dir).unwrap();
        // A hold spanning the refresh request does not get to look abandoned
        wait_for_mtime_change(&original);

        // Held for so long that another writer took the lock over
        fs::remove_dir(&lock_dir).unwrap();
        fs::create_dir(&lock_dir).unwrap();
        let successor = fs::File::open(&lock_dir).unwrap();
        assert_ne!(
            successor.metadata().unwrap().ino(),
            original.metadata().unwrap().ino()
        );
        let successor_mtime = successor.metadata().unwrap().modified().unwrap();

        // The heartbeat follows the directory it locked, not whatever the path now resolves to
        wait_for_mtime_change(&original);
        assert_eq!(
            successor.metadata().unwrap().modified().unwrap(),
            successor_mtime
        );

        // Released, the heartbeat stops refreshing it
        drop(lock);
        thread::sleep(5 * interval);
        let released_mtime = original.metadata().unwrap().modified().unwrap();
        thread::sleep(5 * interval);
        assert_eq!(
            original.metadata().unwrap().modified().unwrap(),
            released_mtime
        );
    }

    #[test]
    fn test_account_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().to_str().unwrap();
        let default = dir.path().join(".credentials.json");

        // A provider with no credentials file at all still has its default account
        assert_eq!(
            InferenceUsageModule::account_paths(home, ".credentials"),
            vec![default.clone()]
        );

        for name in [
            ".credentials.json",
            ".credentials-work.json",
            ".credentials-perso.json",
            ".credentials-work.json.bak",
            "auth-work.json",
            "extra.json",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        symlink(&default, dir.path().join(".credentials-alias.json")).unwrap();
        symlink("extra.json", dir.path().join(".credentials-other.json")).unwrap();
        // Default first and only once, followed by sorted non-symlink extra account paths
        assert_eq!(
            InferenceUsageModule::account_paths(home, ".credentials"),
            vec![
                default,
                dir.path().join(".credentials-perso.json"),
                dir.path().join(".credentials-work.json"),
            ]
        );
    }

    #[test]
    fn test_claude_state_is_per_account() {
        let dir = tempfile::TempDir::new().unwrap();
        let failed = dir.path().join("failed.json");
        let limited = dir.path().join("limited.json");
        let other = dir.path().join("other.json");
        // Credentials no request can be built from, so none is sent
        fs::write(&failed, "{}").unwrap();
        fs::write(&other, "{}").unwrap();

        let mut module = InferenceUsageModule::new();
        let account = module.claude_accounts.entry(failed.clone()).or_default();
        account.auth_failed_mtime = InferenceUsageModule::token_mtime(&failed);
        let account = module.claude_accounts.entry(limited).or_default();
        account.rate_limit.hit();

        // A skipped account leaves the others alone, which an entry of their own attests
        assert_eq!(
            module.update_claude_status(&failed),
            ClaudeUsageStatus::AuthInvalid
        );
        assert_eq!(
            module.update_claude_status(&other),
            ClaudeUsageStatus::Error
        );
        assert!(module.claude_accounts.contains_key(&other));
    }

    #[test]
    fn test_chatgpt_state_is_per_account() {
        let dir = tempfile::TempDir::new().unwrap();
        let limited = dir.path().join("limited.json");
        let other = dir.path().join("other.json");
        // Credentials no request can be built from, so none is sent
        fs::write(&other, "{}").unwrap();

        let mut module = InferenceUsageModule::new();
        let account = module.chatgpt_accounts.entry(limited).or_default();
        account.rate_limit.hit();

        // A skipped account leaves the others alone, which an entry of their own attests
        assert_eq!(module.update_chatgpt_usage(&other), None);
        assert!(module.chatgpt_accounts.contains_key(&other));
    }

    #[test]
    fn test_update_discovers_accounts_and_prunes_deleted() {
        let home = tempfile::TempDir::new().unwrap();
        for relative in [
            ".config/claude/.credentials.json",
            ".config/claude/.credentials-work.json",
            ".config/codex/auth.d/auth.json",
            ".config/codex/auth.d/auth-personal.json",
            ".config/codex/auth.d/auth-work.json",
        ] {
            let path = home.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            // Credentials no request can be built from, so none is sent
            fs::write(path, "{}").unwrap();
        }
        let codex_dir = home.path().join(".config/codex");
        // Files codex keeps next to the auth files, none of them an account
        for name in ["auth.json.lock", "auth-work.json.lock", ".auth-a1B2c3"] {
            fs::write(codex_dir.join("auth.d").join(name), "").unwrap();
        }
        symlink("auth.d/auth.json", codex_dir.join("auth.json")).unwrap();
        let claude_default = home.path().join(".config/claude/.credentials.json");
        let claude_work = home.path().join(".config/claude/.credentials-work.json");
        let chatgpt_default = codex_dir.join("auth.d/auth.json");
        let chatgpt_perso = codex_dir.join("auth.d/auth-personal.json");
        let chatgpt_work = codex_dir.join("auth.d/auth-work.json");

        let mut module = InferenceUsageModule::new();
        module.home_path = home.path().to_str().unwrap().to_owned();
        for path in [
            claude_work.clone(),
            home.path().join(".config/claude/.credentials-deleted.json"),
        ] {
            let account = module.claude_accounts.entry(path).or_default();
            account.rate_limit.hit();
        }
        for path in [
            chatgpt_work.clone(),
            codex_dir.join("auth.d/auth-deleted.json"),
        ] {
            let account = module.chatgpt_accounts.entry(path).or_default();
            account.rate_limit.hit();
        }

        // Every discovered account is updated, the default one first
        assert_eq!(
            module.update(),
            InferenceUsageModuleState {
                claude_statuses: vec![ClaudeUsageStatus::Error, ClaudeUsageStatus::Error],
                chatgpt_statuses: vec![None, None, None],
            }
        );
        // A deleted credentials file takes its state with it
        assert_eq!(
            module.claude_accounts.keys().collect::<HashSet<_>>(),
            HashSet::from([&claude_default, &claude_work])
        );
        assert_eq!(
            module.chatgpt_accounts.keys().collect::<HashSet<_>>(),
            HashSet::from([&chatgpt_default, &chatgpt_perso, &chatgpt_work])
        );
        // A live one keeps its backoff, which no update of its own would set back
        assert!(module.rate_limited());
    }

    #[test]
    fn test_quota_color() {
        for (quota_left_pct, recently_used, expected) in [
            (0.0, true, theme::Color::Attention),
            (5.0, true, theme::Color::Attention),
            (10.0, true, theme::Color::Notice),
            (30.0, true, theme::Color::Notice),
            (40.0, true, theme::Color::Good),
            (100.0, true, theme::Color::Good),
            // An idle account loses the good quota color, not the warning ones
            (5.0, false, theme::Color::Attention),
            (30.0, false, theme::Color::Notice),
            (40.0, false, theme::Color::Foreground),
            (100.0, false, theme::Color::Foreground),
        ] {
            assert_eq!(
                InferenceUsageModule::quota_color(quota_left_pct, recently_used),
                expected
            );
        }
    }

    /// Assert `state` renders with the given usage for each account of each provider
    fn assert_render(state: &InferenceUsageModuleState, [claude, chatgpt]: [&[&str]; 2]) {
        let provider = |label: &str, usages: &[&str], url: &str| {
            let (default, extra) = usages.split_first().unwrap();
            let default = markup::Markup::new(format!("{label} {default}"))
                .action(
                    markup::PolybarActionType::ClickLeft,
                    format!("systemd-run --user firefox --new-tab '{url}'"),
                )
                .into_string();
            iter::once(default.as_str())
                .chain(extra.iter().copied())
                .join(" ")
        };
        assert_eq!(
            InferenceUsageModule::new().render(state),
            [
                markup::Markup::new(ICON_INFERENCE_USAGE)
                    .fg(theme::Color::MainIcon)
                    .into_string(),
                provider(ICON_CLAUDE, claude, CLAUDE_USAGE_URL),
                provider(ICON_CHATGPT, chatgpt, CHATGPT_USAGE_URL),
            ]
            .join(" ")
        );
    }

    #[test]
    fn test_render_accounts() {
        let att_warn = markup::Markup::new(ICON_WARNING)
            .fg(theme::Color::Attention)
            .into_string();

        // Extra accounts render after the default one, space separated
        let state = InferenceUsageModuleState {
            claude_statuses: vec![
                ClaudeUsageStatus::Available(recent_usage(vec![
                    usage_window(H5, 50.0, 0.75),
                    usage_window(D7, 80.0, 0.9),
                ])),
                ClaudeUsageStatus::AuthInvalid,
            ],
            chatgpt_statuses: vec![
                Some(recent_usage(vec![usage_window(D7, 81.0, 0.5)])),
                None,
                Some(recent_usage(vec![usage_window(D7, 20.0, 0.3)])),
            ],
        };
        assert_render(
            &state,
            [
                &[
                    "%{F#819500}󰪡%{F-}%{F#819500}▆%{F-}%{F#819500}󰪣%{F-}%{F#819500}▇%{F-}",
                    ICON_UNAUTHORIZED,
                ],
                &[
                    "%{F#819500}󰪣%{F-}%{F#819500}▄%{F-}",
                    &att_warn,
                    "%{F#ac8300}󰪟%{F-}%{F#ac8300}▂%{F-}",
                ],
            ],
        );
    }

    #[test]
    fn test_render() {
        let att_warn = markup::Markup::new(ICON_WARNING)
            .fg(theme::Color::Attention)
            .into_string();

        let state = InferenceUsageModuleState {
            claude_statuses: vec![ClaudeUsageStatus::Available(recent_usage(vec![
                usage_window(H5, 50.0, 0.75),
                usage_window(D7, 80.0, 0.9),
            ]))],
            chatgpt_statuses: vec![Some(recent_usage(vec![
                usage_window(H5, 81.0, 0.5),
                usage_window(D7, 90.0, 1.0),
            ]))],
        };
        assert_render(
            &state,
            [
                &["%{F#819500}󰪡%{F-}%{F#819500}▆%{F-}%{F#819500}󰪣%{F-}%{F#819500}▇%{F-}"],
                &["%{F#819500}󰪣%{F-}%{F#819500}▄%{F-}%{F#819500}󰪤%{F-}%{F#819500}█%{F-}"],
            ],
        );

        // Idle accounts: the good quota color is dropped from gauges and reset bars alike
        let state = InferenceUsageModuleState {
            claude_statuses: vec![ClaudeUsageStatus::Available(AccountUsage {
                windows: vec![usage_window(H5, 50.0, 0.75), usage_window(D7, 20.0, 0.9)],
                recently_used: false,
            })],
            chatgpt_statuses: vec![Some(AccountUsage {
                windows: vec![usage_window(H5, 5.0, 0.8), usage_window(D7, 90.0, 1.0)],
                recently_used: false,
            })],
        };
        assert_render(
            &state,
            [
                &["%{F#8faaab}󰪡%{F-}%{F#8faaab}▆%{F-}%{F#ac8300}󰪟%{F-}%{F#ac8300}▇%{F-}"],
                &["%{F#d56500}󰪞%{F-}%{F#d56500}▆%{F-}%{F#8faaab}󰪤%{F-}%{F#8faaab}█%{F-}"],
            ],
        );

        // All errors
        let state = InferenceUsageModuleState {
            claude_statuses: vec![ClaudeUsageStatus::Error],
            chatgpt_statuses: vec![None],
        };
        assert_render(&state, [&[&att_warn], &[&att_warn]]);

        let state = InferenceUsageModuleState {
            claude_statuses: vec![ClaudeUsageStatus::Available(recent_usage(vec![
                usage_window(H5, 95.0, 0.125),
                usage_window(D7, 95.0, 0.4),
            ]))],
            chatgpt_statuses: vec![Some(recent_usage(vec![
                usage_window(H5, 95.0, 0.0),
                usage_window(D7, 95.0, 0.6),
            ]))],
        };
        assert_render(
            &state,
            [
                &["%{F#819500}󰪤%{F-}%{F#819500}▁%{F-}%{F#819500}󰪤%{F-}%{F#819500}▃%{F-}"],
                &["%{F#819500}󰪤%{F-}%{F#819500}—%{F-}%{F#819500}󰪤%{F-}%{F#819500}▅%{F-}"],
            ],
        );

        // Claude auth invalid (401)
        let state = InferenceUsageModuleState {
            claude_statuses: vec![ClaudeUsageStatus::AuthInvalid],
            chatgpt_statuses: vec![Some(recent_usage(vec![
                usage_window(H5, 20.0, 0.3),
                usage_window(D7, 5.0, 0.8),
            ]))],
        };
        assert_render(
            &state,
            [
                &[ICON_UNAUTHORIZED],
                &["%{F#ac8300}󰪟%{F-}%{F#ac8300}▂%{F-}%{F#d56500}󰪞%{F-}%{F#d56500}▆%{F-}"],
            ],
        );

        // Claude 5h window not running yet: full quota, no reset bar
        let state = InferenceUsageModuleState {
            claude_statuses: vec![ClaudeUsageStatus::Available(recent_usage(vec![
                UsageWindow {
                    duration: H5,
                    quota_left_pct: 100.0,
                    time_left_frac: None,
                },
                usage_window(D7, 80.0, 0.9),
            ]))],
            chatgpt_statuses: vec![None],
        };
        assert_render(
            &state,
            [
                &["%{F#819500}󰪥%{F-}%{F#819500}󰪣%{F-}%{F#819500}▇%{F-}"],
                &[&att_warn],
            ],
        );

        // ChatGPT with a single window renders a single quota icon, still with its reset bar
        let state = InferenceUsageModuleState {
            claude_statuses: vec![ClaudeUsageStatus::Error],
            chatgpt_statuses: vec![Some(recent_usage(vec![usage_window(D7, 82.0, 1.0)]))],
        };
        assert_render(
            &state,
            [&[&att_warn], &["%{F#819500}󰪤%{F-}%{F#819500}█%{F-}"]],
        );
    }

    #[test]
    fn test_claude_window() {
        let body = r#"{"utilization":12.0,"resets_at":"2026-05-14T19:40:00+00:00"}"#;
        let window: ClaudeUsageWindow = serde_json::from_str(body).unwrap();
        let now = "2026-05-14T17:10:00+00:00".parse::<Timestamp>().unwrap();
        assert_eq!(
            InferenceUsageModule::claude_window(&window, H5, now),
            UsageWindow {
                duration: H5,
                quota_left_pct: 88.0,
                time_left_frac: Some(0.5),
            }
        );
    }

    #[test]
    fn test_claude_window_reset_beyond_window() {
        let body = r#"{"utilization":12.0,"resets_at":"2026-05-14T23:10:00+00:00"}"#;
        let window: ClaudeUsageWindow = serde_json::from_str(body).unwrap();
        let now = "2026-05-14T17:10:00+00:00".parse::<Timestamp>().unwrap();
        assert_eq!(
            InferenceUsageModule::claude_window(&window, H5, now),
            UsageWindow {
                duration: H5,
                quota_left_pct: 88.0,
                time_left_frac: Some(1.0),
            }
        );
    }

    #[test]
    fn test_claude_window_past_reset() {
        let body = r#"{"utilization":0.0,"resets_at":"2026-05-14T19:40:00+00:00"}"#;
        let window: ClaudeUsageWindow = serde_json::from_str(body).unwrap();
        let now = "2026-05-15T00:00:00+00:00".parse::<Timestamp>().unwrap();
        assert_eq!(
            InferenceUsageModule::claude_window(&window, H5, now),
            UsageWindow {
                duration: H5,
                quota_left_pct: 100.0,
                time_left_frac: Some(0.0),
            }
        );
    }

    #[test]
    fn test_claude_window_no_active_window() {
        let body = r#"{"utilization":0.0,"resets_at":null}"#;
        let window: ClaudeUsageWindow = serde_json::from_str(body).unwrap();
        let now = "2026-05-14T17:10:00+00:00".parse::<Timestamp>().unwrap();
        assert_eq!(
            InferenceUsageModule::claude_window(&window, H5, now),
            UsageWindow {
                duration: H5,
                quota_left_pct: 100.0,
                time_left_frac: None,
            }
        );
    }

    #[test]
    fn test_extract_chatgpt_windows_single() {
        let body = r#"{"rate_limit":{"allowed":true,"limit_reached":false,"primary_window":{"used_percent":18,"limit_window_seconds":604800,"reset_after_seconds":567359,"reset_at":1784539045},"secondary_window":null}}"#;
        let resp: ChatGptUsageResponse = serde_json::from_str(body).unwrap();
        assert_eq!(
            InferenceUsageModule::extract_chatgpt_windows(&resp.rate_limit),
            vec![UsageWindow {
                duration: D7,
                quota_left_pct: 82.0,
                time_left_frac: Some(567_359.0 / 604_800.0),
            }]
        );
    }

    #[test]
    fn test_extract_chatgpt_windows_both_sorted_by_duration() {
        // Backend lists the weekly window first; output must be ordered by increasing duration
        let body = r#"{"rate_limit":{"allowed":true,"limit_reached":false,"primary_window":{"used_percent":10,"limit_window_seconds":604800,"reset_after_seconds":302400,"reset_at":1},"secondary_window":{"used_percent":19,"limit_window_seconds":18000,"reset_after_seconds":4500,"reset_at":1}}}"#;
        let resp: ChatGptUsageResponse = serde_json::from_str(body).unwrap();
        assert_eq!(
            InferenceUsageModule::extract_chatgpt_windows(&resp.rate_limit),
            vec![
                UsageWindow {
                    duration: H5,
                    quota_left_pct: 81.0,
                    time_left_frac: Some(0.25),
                },
                UsageWindow {
                    duration: D7,
                    quota_left_pct: 90.0,
                    time_left_frac: Some(0.5),
                },
            ]
        );
    }

    #[test]
    fn test_is_degraded() {
        let available = || {
            ClaudeUsageStatus::Available(recent_usage(vec![
                usage_window(H5, 50.0, 0.5),
                usage_window(D7, 50.0, 0.5),
            ]))
        };
        let complete = InferenceUsageModuleState {
            claude_statuses: vec![available()],
            chatgpt_statuses: vec![Some(recent_usage(vec![usage_window(D7, 50.0, 0.5)]))],
        };
        assert!(!complete.is_degraded());

        for state in [
            InferenceUsageModuleState {
                claude_statuses: vec![ClaudeUsageStatus::AuthInvalid],
                ..complete.clone()
            },
            // A single failing account is enough
            InferenceUsageModuleState {
                claude_statuses: vec![available(), ClaudeUsageStatus::Error],
                ..complete.clone()
            },
            InferenceUsageModuleState {
                chatgpt_statuses: vec![Some(recent_usage(vec![usage_window(D7, 50.0, 0.5)])), None],
                ..complete.clone()
            },
        ] {
            assert!(state.is_degraded());
        }
    }

    #[test]
    fn test_next_delay_shortened_while_degraded() {
        // Jitter can double each computed delay
        let base_range = DEGRADED_MIN_DELAY..(2 * DEGRADED_MIN_DELAY);
        let mut module = InferenceUsageModule::new();
        assert_eq!(module.next_delay(), UPDATE_INTERVAL);

        module.degraded_since = Some(SystemTime::now());
        assert!(base_range.contains(&module.next_delay()));
        // Grows, then converges back to the nominal interval instead of drifting further away
        let grown = iter::repeat_with(|| module.next_delay()).nth(4).unwrap();
        assert!(grown > base_range.end);
        let capped = iter::repeat_with(|| module.next_delay()).nth(19).unwrap();
        assert!((UPDATE_INTERVAL..(2 * UPDATE_INTERVAL)).contains(&capped));

        // Complete again: back to the nominal interval, and the backoff restarts from its floor
        module.degraded_since = None;
        assert_eq!(module.next_delay(), UPDATE_INTERVAL);
        module.degraded_since = Some(SystemTime::now());
        assert!(base_range.contains(&module.next_delay()));
    }

    #[test]
    fn test_next_delay_nominal_while_rate_limited() {
        // Either provider throttling us holds the update back, they answer 429 for the same reason
        for claude in [true, false] {
            let mut module = InferenceUsageModule::new();
            module.degraded_since = Some(SystemTime::now());
            rate_limit(&mut module, claude).hit();
            assert_eq!(module.next_delay(), UPDATE_INTERVAL);
            assert_eq!(module.next_delay(), UPDATE_INTERVAL);

            // Once it stops, the backoff resumes from its floor rather than mid-curve
            rate_limit(&mut module, claude).reset();
            assert!((DEGRADED_MIN_DELAY..(2 * DEGRADED_MIN_DELAY)).contains(&module.next_delay()));
        }
    }

    #[test]
    fn test_next_delay_capped_by_degraded_hold() {
        let complete = InferenceUsageModuleState {
            claude_statuses: vec![ClaudeUsageStatus::Available(recent_usage(vec![
                usage_window(H5, 50.0, 0.5),
                usage_window(D7, 50.0, 0.5),
            ]))],
            chatgpt_statuses: vec![Some(recent_usage(vec![usage_window(D7, 50.0, 0.5)]))],
        };
        let mut module = InferenceUsageModule::new();
        module.degraded_since = Some(SystemTime::now());
        module.last_complete_state = Some(complete.clone());

        // A rate limit stretches the interval past the hold, the held state still expires on time
        rate_limit(&mut module, true).hit();
        assert!(module.next_delay() <= DEGRADED_HOLD);

        // A hold about to run out does not collapse the delay into a busy retry
        module.degraded_since =
            SystemTime::now().checked_sub(DEGRADED_HOLD.checked_sub(MARGIN).unwrap());
        assert_eq!(module.next_delay(), DEGRADED_MIN_DELAY);

        // Once the hold has run out there is nothing left to expire early
        module.degraded_since = SystemTime::now().checked_sub(2 * DEGRADED_HOLD);
        assert_eq!(module.next_delay(), UPDATE_INTERVAL);

        // Neither is there when no complete state is being held
        module.degraded_since = Some(SystemTime::now());
        module.last_complete_state = None;
        assert_eq!(module.next_delay(), UPDATE_INTERVAL);

        // An escalated retry is capped too, its ceiling is above the hold even without a rate limit
        let mut ordinary = InferenceUsageModule::new();
        ordinary.degraded_since = SystemTime::now().checked_sub(DEGRADED_HOLD / 2);
        ordinary.last_complete_state = Some(complete);
        let delay = iter::repeat_with(|| ordinary.next_delay()).nth(19).unwrap();
        let hold_left = DEGRADED_HOLD / 2;
        assert!((hold_left.checked_sub(MARGIN).unwrap()..=hold_left).contains(&delay));
    }

    #[test]
    fn test_degraded_hold_left_none_when_clock_moves_backwards() {
        // A hold starting in the future has an unknown age, it does not get to count as fresh
        let future_start = SystemTime::now() + UPDATE_INTERVAL;
        assert_eq!(InferenceUsageModule::degraded_hold_left(future_start), None);
    }

    #[test]
    fn test_provider_fetch_error_from_claude_refresh() {
        // Whichever way the server words it, a rejected refresh means the credentials are spent
        for status in (400..500).filter(|status| *status != 429) {
            assert!(matches!(
                ProviderFetchError::from_claude_refresh(ureq::Error::StatusCode(status)),
                ProviderFetchError::AuthInvalid
            ));
        }
        assert!(matches!(
            ProviderFetchError::from_claude_refresh(ureq::Error::StatusCode(429)),
            ProviderFetchError::RateLimited
        ));
        // A server or transport failure says nothing about the credentials
        for error in [
            ureq::Error::StatusCode(500),
            ureq::Error::StatusCode(503),
            ureq::Error::HostNotFound,
            ureq::Error::ConnectionFailed,
        ] {
            assert!(matches!(
                ProviderFetchError::from_claude_refresh(error),
                ProviderFetchError::Other(_)
            ));
        }
    }

    #[test]
    fn test_rate_limit_backoff() {
        let mut backoff = RateLimitBackoff::default();
        assert!(!backoff.active());

        // Jitter can double each computed delay
        let delay = backoff.hit();
        assert!((RATE_LIMIT_MIN_DELAY..(2 * RATE_LIMIT_MIN_DELAY)).contains(&delay));
        assert!(backoff.active());

        // Consecutive rate limits escalate, up to the ceiling
        assert!(backoff.hit() > delay);
        let escalated = iter::repeat_with(|| backoff.hit()).nth(9).unwrap();
        assert!((RATE_LIMIT_MAX_DELAY..(2 * RATE_LIMIT_MAX_DELAY)).contains(&escalated));

        backoff.reset();
        assert!(!backoff.active());
        assert!((RATE_LIMIT_MIN_DELAY..(2 * RATE_LIMIT_MIN_DELAY)).contains(&backoff.hit()));

        backoff.skip_until = SystemTime::now().checked_sub(Duration::from_secs(1));
        assert!(!backoff.active());
    }

    #[test]
    fn test_extract_chatgpt_windows_none() {
        let body = r#"{"rate_limit":{"primary_window":null,"secondary_window":null}}"#;
        let resp: ChatGptUsageResponse = serde_json::from_str(body).unwrap();
        assert_eq!(
            InferenceUsageModule::extract_chatgpt_windows(&resp.rate_limit),
            Vec::new()
        );
    }

    #[test]
    fn test_usage_window_used_since() {
        let running =
            |quota_left_pct, time_left_frac| usage_window(H5, quota_left_pct, time_left_frac);
        let stopped = UsageWindow {
            duration: H5,
            quota_left_pct: 100.0,
            time_left_frac: None,
        };
        for (prev, next, used) in [
            (running(60.0, 0.5), running(58.0, 0.5), true),
            (running(60.0, 0.5), running(60.0, 0.5), false),
            (running(60.0, 0.5), running(60.0, 0.4), false),
            // A reset followed by use, shown by the quota, the time left or both, then a reset alone
            (running(40.0, 0.1), running(97.0, 0.9), true),
            (running(60.0, 0.1), running(60.0, 0.9), true),
            (running(40.0, 0.9), running(97.0, 0.1), true),
            (running(40.0, 0.1), running(100.0, 0.9), false),
            // A window starts running on use, even below the reported resolution
            (stopped.clone(), running(100.0, 0.5), true),
            (running(40.0, 0.5), stopped.clone(), false),
            (stopped.clone(), stopped.clone(), false),
        ] {
            assert_eq!(next.used_since(Some(&prev)), used);
        }
    }

    #[test]
    fn test_usage_activity_matches_windows_by_duration() {
        let mut activity = UsageActivity::default();
        // The first reading has nothing to be compared to
        assert!(!activity.record(&[usage_window(H5, 90.0, 0.5), usage_window(D7, 80.0, 0.5)]));
        assert!(!activity.record(&[usage_window(D7, 80.0, 0.5)]));

        // A window missing from the previous reading was not running
        assert!(activity.record(&[usage_window(H5, 100.0, 1.0), usage_window(D7, 80.0, 0.5)]));
    }

    #[test]
    fn test_usage_activity_expires() {
        let mut activity = UsageActivity::default();
        activity.record(&[usage_window(H5, 60.0, 0.5), usage_window(D7, 80.0, 0.5)]);
        // Use in any window renews the idle time, an earlier one included
        activity.idle_at = SystemTime::now().checked_add(MARGIN);
        let used_at = SystemTime::now();
        assert!(activity.record(&[usage_window(H5, 60.0, 0.5), usage_window(D7, 78.0, 0.5)]));
        assert!(
            (used_at + IDLE_DELAY..=SystemTime::now() + IDLE_DELAY)
                .contains(&activity.idle_at.unwrap())
        );

        // Recent use outlives readings showing none, a window reset included
        assert!(activity.record(&[usage_window(H5, 100.0, 1.0)]));
        activity.idle_at = SystemTime::now().checked_add(MARGIN);
        assert!(activity.record(&[usage_window(H5, 100.0, 1.0)]));

        activity.idle_at = SystemTime::now().checked_sub(MARGIN);
        assert!(!activity.record(&[usage_window(H5, 100.0, 1.0)]));
    }
}
