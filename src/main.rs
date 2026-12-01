//! Gemini Usage is a macOS menu-bar app that shows your Antigravity Gemini
//! quota as percentages in the menu-bar title - "<5h>% · <weekly>%", the two
//! limits of the Gemini group - and lists the windows of every model group with
//! their reset times in the dropdown. It reads the quota summary that
//! Antigravity CLI (`agy`) shows in /usage, directly from Google with agy's
//! stored OAuth token, and posts a Notification Centre banner when a window
//! crosses a threshold.
//!
//! It also polls Google's Workspace Status Dashboard: when a Gemini product has
//! a running incident, a red dot appears in front of the percentages and the
//! dropdown lists what is going on.
//!
//! # What these numbers are, and are not
//!
//! These are Antigravity quotas - the meters behind `agy`. They are NOT the
//! meters of the Gemini app at https://gemini.google.com/usage, which has no
//! token-authenticated API and is reachable only with whole-account Google
//! session cookies. This app does not touch those cookies.
//!
//! The Gemini app's meters come in from the browser extension in `extension/`
//! instead (see the web module). Once the extension has reported, its two
//! windows take the title, and the Antigravity windows stay in the dropdown.
//!
//! The two sources are polled at different rates. The status dashboard needs
//! no credentials and has no rate limit, so it is read every POLL_SECONDS. The
//! quota endpoint is cheap but not free, so it has its own USAGE_SECONDS cadence
//! and backs off if it refuses.
//!
//! Environment overrides:
//!
//!     POLL_SECONDS          status-dashboard interval in seconds (default 60, minimum 10)
//!     USAGE_SECONDS         quota-endpoint interval in seconds (default 60, minimum 30)
//!     ALERT_PERCENT         notify when a tier first reaches this % (default 80, 0=off)
//!     STATUS_URL            incident feed to poll (default the Workspace dashboard)
//!     CLOUDCODE_ENDPOINT    quota host (default https://daily-cloudcode-pa.googleapis.com)
//!     AGY_BIN               the agy binary for the User-Agent and the token refresh
//!     GOOGLE_CLOUD_PROJECT  API key row: skip the key lookup and use this project id
//!     GEMINI_WEB_PORT       local port for the browser extension (default 47614)

mod duration;
mod env;
mod http;
mod icon;
mod json;
mod login;
mod notify;
mod status;
#[cfg(test)]
mod testserver;
mod tray;
mod usage;
mod web;

use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, TimeDelta, Utc};
use crossbeam_channel::{Receiver, Select, Sender, after, bounded, select, tick};

use tray::MenuItem;
use usage::Kind;

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(60);

const BLINK_INTERVAL: Duration = Duration::from_millis(700);

// Unlike Anthropic's usage endpoint - which allows approximately one request
// per two minutes per token and forced the 120 s floor of claude-usage - the
// Cloud Code quota endpoint has been comfortable at this rate. Do not copy the
// floor of claude-usage over: it is not the same endpoint and not the same
// limit. A 429 still backs off.
const DEFAULT_USAGE_INTERVAL: Duration = Duration::from_secs(60);
const MIN_USAGE_INTERVAL: Duration = Duration::from_secs(30);
const MAX_USAGE_BACKOFF: Duration = Duration::from_secs(15 * 60);

// The row under "⚠ OAuth token expired". A click runs `agy models`, which
// refreshes agy's token; it takes a few seconds.
const AGY_REFRESH_TITLE: &str = "Run `agy` to refresh";
const AGY_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

// The usage page of the Gemini app. These numbers do NOT come from it - see the
// module comment - but it is the page people mean by "Gemini usage", so the
// menu offers it, with a tooltip that says which is which.
const USAGE_PAGE_URL: &str = "https://gemini.google.com/usage";
// The API key row opens AI Studio usage, which shows the requests and spend of
// the same project.
const AI_STUDIO_USAGE_URL: &str = "https://aistudio.google.com/usage";
const STATUS_PAGE_URL: &str = "https://www.google.com/appsstatus/dashboard/";

const APP_NAME: &str = "Gemini Usage";
const REPO_URL: &str = "https://github.com/lobner/gemini-usage";
const MAX_TIER_ROWS: usize = 6; // a fixed pool of tier rows (rows are never removed)
const MAX_STATUS_ITEMS: usize = 5; // a fixed pool of incident rows
const STATUS_ROW_MAX_LEN: usize = 64; // characters for each incident row

// Build stamps, set by build/make-app.sh through the environment of `cargo
// build`. A plain `cargo build` or `cargo run` leaves them at these defaults,
// which is what "dev" in the About row means.
const VERSION: &str = match option_env!("GEMINIUSAGE_VERSION") {
    Some(v) => v,
    None => "dev",
};
const COMMIT: &str = match option_env!("GEMINIUSAGE_COMMIT") {
    Some(v) => v,
    None => "",
};
const BUILD_DATE: &str = match option_env!("GEMINIUSAGE_BUILD_DATE") {
    Some(v) => v,
    None => "",
};

/// The environment overrides, read once at startup.
struct Config {
    poll_interval: Duration,
    usage_interval: Duration,
    alert_percent: i64,
    status_url: String,
}

static CONFIG: LazyLock<Config> = LazyLock::new(|| Config {
    poll_interval: poll_interval_from(&env::var("POLL_SECONDS")),
    usage_interval: usage_interval_from(&env::var("USAGE_SECONDS")),
    alert_percent: alert_percent_from(&env::var("ALERT_PERCENT")),
    status_url: env_or("STATUS_URL", status::DEFAULT_URL),
});

/// The rows that change after startup.
struct Menu {
    // The Gemini app's two windows from the browser extension, each with its
    // reset line, and a header over the Antigravity rows below them. All are
    // hidden until the extension first reports.
    web: Vec<MenuItem>,
    web_resets: Vec<MenuItem>,
    antigravity_header: MenuItem,
    // Tier rows come in pairs - the meter and its reset line - because Google
    // decides the number of tiers the endpoint returns, not us.
    tiers: Vec<MenuItem>,
    tier_resets: Vec<MenuItem>,
    status: MenuItem,
    status_items: Vec<MenuItem>,
    affected: MenuItem,
    last_check: MenuItem,
    login: MenuItem,
    key: MenuItem,
}

static MENU: OnceLock<Menu> = OnceLock::new();

fn menu() -> &'static Menu {
    MENU.get().expect("the menu is built in on_ready")
}

type Chan<T> = LazyLock<(Sender<T>, Receiver<T>)>;

static REFRESH_NOW: Chan<()> = LazyLock::new(|| bounded(1));

// The icon state, owned by icon_loop. check_status reports what the dashboard
// says. Opening the menu acknowledges an outage.
static ICON_UPDATES: Chan<IconUpdate> = LazyLock::new(|| bounded(1));
static ICON_ACK: Chan<()> = LazyLock::new(|| bounded(1));

// Shared between the poll thread (writer) and the click threads (readers).
static INCIDENT_URLS: Mutex<[String; MAX_STATUS_ITEMS]> =
    Mutex::new([const { String::new() }; MAX_STATUS_ITEMS]);

fn main() {
    tray::run(on_ready);
}

fn on_ready() {
    set_quota_header("…", "Gemini usage — checking…", (None, None));

    // The Gemini app rows, filled by the browser extension's reports.
    let mut web = Vec::with_capacity(2);
    let mut web_resets = Vec::with_capacity(2);
    for _ in 0..2 {
        let mi = tray::add_item("", "");
        mi.disable();
        mi.hide();
        web.push(mi);

        let reset = tray::add_item("", "");
        reset.disable();
        reset.hide();
        web_resets.push(reset);
    }
    let antigravity_header = tray::add_item(
        "Antigravity (agy):",
        "The quota of Antigravity CLI, as `agy` shows it in /usage",
    );
    antigravity_header.disable();
    antigravity_header.hide();

    // The tier rows. They are relabelled, shown and hidden on each poll.
    let mut tiers = Vec::with_capacity(MAX_TIER_ROWS);
    let mut tier_resets = Vec::with_capacity(MAX_TIER_ROWS);
    for _ in 0..MAX_TIER_ROWS {
        let mi = tray::add_item("", "");
        mi.disable();
        mi.hide();
        tiers.push(mi);

        let reset = tray::add_item("", "");
        reset.disable();
        reset.hide();
        tier_resets.push(reset);
    }
    tiers[0].set_title("Antigravity quota: …");
    tiers[0].show();

    tray::add_separator();

    // The row of the Gemini API key, hidden until a key is found. It is below
    // the separator, not above one of its own: a separator cannot be hidden,
    // so a separator of its own would leave a double line with no key.
    let key = tray::add_item("", "Open AI Studio usage for the API key's project");
    key.hide();

    let status = tray::add_item(
        "Service status: checking…",
        "Open the Google Workspace Status Dashboard",
    );

    let mut clicks = ClickRouter::default();

    // A fixed pool of incident rows, shown, hidden and relabelled on each poll.
    let mut status_items = Vec::with_capacity(MAX_STATUS_ITEMS);
    for idx in 0..MAX_STATUS_ITEMS {
        let mi = tray::add_item("", "");
        mi.hide();
        clicks.on(&mi, move || open_url(&incident_url(idx)));
        status_items.push(mi);
    }
    let affected = tray::add_item("", "");
    affected.disable();
    affected.hide();

    tray::add_separator();
    let open_page = tray::add_item(
        "Open usage page",
        "Open gemini.google.com/usage - the Gemini app's own meters",
    );
    let refresh = tray::add_item("Refresh now", "Fetch quota immediately");
    let last_check = tray::add_item("", "");
    last_check.disable();
    tray::add_separator();

    let login = tray::add_checkbox(
        "Launch at Login",
        "Open Gemini Usage automatically when you log in",
        login::enabled(),
    );
    if login::bundle_path().is_none() || !login::supported() {
        login.hide(); // nothing to register: not a bundle, or macOS 12 or earlier
    }
    tray::add_separator();

    let about = tray::add_item(&about_title(), &about_tooltip());
    let quit = tray::add_item("Quit", "Quit Gemini Usage");

    clicks.on(&key, || open_url(AI_STUDIO_USAGE_URL));
    clicks.on(&open_page, || open_url(USAGE_PAGE_URL));
    clicks.on(&status, || open_url(STATUS_PAGE_URL));
    clicks.on(&refresh, trigger_refresh);
    clicks.on_async(&tier_resets[0], run_agy_refresh);
    clicks.on_async(&login, toggle_launch_at_login);
    clicks.on(&about, || open_url(&release_notes_url()));
    clicks.on(&quit, tray::quit);
    clicks.spawn();

    // Opening the menu means the user has seen the outage: stop the blinking.
    tray::on_menu_will_open(|| {
        let _ = ICON_ACK.0.try_send(()); // or an acknowledgement is already queued
    });

    let _ = MENU.set(Menu {
        web,
        web_resets,
        antigravity_header,
        tiers,
        tier_resets,
        status,
        status_items,
        affected,
        last_check,
        login,
        key,
    });

    // Without the port, for example when a second copy runs, the app works as
    // before: the Gemini app rows stay hidden.
    if let Err(e) = web::start(on_web_report) {
        eprintln!("gemini-usage: no browser extension listener: {e}");
    }

    thread::spawn(icon_loop);
    thread::spawn(|| Poller::default().run());
    thread::spawn(offer_launch_at_login);
}

/// Dispatches clicks for every menu row on a single OS thread instead of
/// keeping one idle thread per row. Slow handlers (`on_async`) run on a
/// short-lived worker thread with a re-entrancy guard so they neither block
/// other clicks (like Quit) nor overlap with themselves.
type ClickHandler = Box<dyn Fn() + Send>;

#[derive(Default)]
struct ClickRouter {
    handlers: Vec<(Receiver<()>, ClickHandler)>,
}

impl ClickRouter {
    fn on(&mut self, item: &MenuItem, f: impl Fn() + Send + 'static) {
        self.handlers.push((item.clicked().clone(), Box::new(f)));
    }

    fn on_async(&mut self, item: &MenuItem, f: fn()) {
        let busy = std::sync::Arc::new(AtomicBool::new(false));
        self.on(item, move || {
            if busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            let busy = std::sync::Arc::clone(&busy);
            thread::spawn(move || {
                struct Reset(std::sync::Arc<AtomicBool>);
                impl Drop for Reset {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _reset = Reset(busy);
                f();
            });
        });
    }

    fn spawn(self) {
        thread::spawn(move || {
            let mut sel = Select::new();
            for (rx, _) in &self.handlers {
                sel.recv(rx);
            }
            loop {
                let oper = sel.select();
                let idx = oper.index();
                if oper.recv(&self.handlers[idx].0).is_ok() {
                    (self.handlers[idx].1)();
                } else {
                    break;
                }
            }
        });
    }
}

/// Names the app and the build in one line, so the version is visible without
/// a click.
fn about_title() -> String {
    format!("About {APP_NAME} {VERSION}")
}

/// Carries what is necessary to identify a build in a bug report. The
/// architecture is there because the released archives are for Apple silicon
/// only, and the commit because these builds are unsigned - "which build is
/// that?" otherwise has no answer.
fn about_tooltip() -> String {
    let mut parts = Vec::with_capacity(4);
    if !COMMIT.is_empty() {
        parts.push(format!("commit {COMMIT}"));
    }
    if !BUILD_DATE.is_empty() {
        parts.push(format!("built {BUILD_DATE}"));
    }
    parts.push(platform());
    parts.join(" · ") + " — click for the release notes"
}

/// The platform in Go's GOOS/GOARCH words, which the About tooltip and the
/// User-Agent have always used.
pub(crate) fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    format!("{os}/{arch}")
}

/// Points at the notes of this exact version when the build came from a clean
/// tag, and at the release list otherwise, since there is nothing to link a
/// dev build to.
fn release_notes_url() -> String {
    release_notes_url_for(VERSION)
}

fn release_notes_url_for(version: &str) -> String {
    if version.starts_with('v') && !version.contains(['-', '+']) {
        format!("{REPO_URL}/releases/tag/{version}")
    } else {
        format!("{REPO_URL}/releases")
    }
}

/// Asks - once - whether the app should open at login, and registers it as a
/// login item if so. It stays quiet when there is nothing to offer: when the
/// user has already answered either way, when the binary is not running from
/// its .app bundle, or on a macOS without SMAppService.
fn offer_launch_at_login() {
    if login::bundle_path().is_none() || !login::supported() {
        return;
    }
    let m = menu();

    // Already answered: do not ask again, but make the system match what we
    // recorded - see login::reconcile for why it cannot be read back instead.
    if login::answered() {
        if login::answer() {
            if login::reconcile() {
                m.login.check();
            } else {
                m.login.uncheck();
            }
        }
        return;
    }

    let Ok(yes) = notify::confirm(
        "Launch Gemini Usage at login?",
        "Gemini Usage can start automatically when you log in, so your model quota is always in the menu bar.",
        "Launch at Login",
        "Not Now",
    ) else {
        return; // the dialog itself failed; try again next launch, do not guess
    };
    if !yes {
        let _ = login::record_answer(false);
        return;
    }

    if let Err(e) = login::enable() {
        // Do not record the answer, so the offer is made again next launch.
        let _ = notify::banner("Gemini Usage", &format!("Could not open at login: {e}"));
        return;
    }
    let _ = login::record_answer(true);
    m.login.check();
    warn_if_needs_approval();
}

/// Flips the Launch at Login checkbox. The checkbox changes only after the
/// change has gone through, so a failure leaves the menu showing the truth.
fn toggle_launch_at_login() {
    let m = menu();
    if m.login.checked() {
        if let Err(e) = login::disable() {
            let _ = notify::banner(
                "Gemini Usage",
                &format!("Could not stop opening at login: {e}"),
            );
            return;
        }
        let _ = login::record_answer(false);
        m.login.uncheck();
        return;
    }

    if let Err(e) = login::enable() {
        let _ = notify::banner("Gemini Usage", &format!("Could not open at login: {e}"));
        return;
    }
    let _ = login::record_answer(true);
    m.login.check();
    warn_if_needs_approval();
}

/// Covers the case where the user has switched the login item off in System
/// Settings before: the registration succeeds, but macOS holds it back until
/// they switch it on there.
fn warn_if_needs_approval() {
    if login::needs_approval() {
        let _ = notify::banner(
            "Gemini Usage",
            "Switch Gemini Usage on under System Settings → General → Login Items to finish enabling it.",
        );
    }
}

/// Tolerance for timer jitter when checking whether a normal interval has
/// elapsed, so a 60s usage poll aligned to a 60s ticker never skips a beat.
const TICK_SLACK: Duration = Duration::from_secs(1);

/// The state of the poll thread. Nothing else reads or writes it.
#[derive(Default)]
struct Poller {
    first_run_done: bool,
    alerted: HashMap<String, bool>,
    have_status: bool,
    last_incidents: HashSet<String>,
    status_cache: status::Cache,

    /// The last good reading of the API key. It takes the place of the title
    /// when there are no quota meters.
    last_key: Option<usage::KeyUsage>,

    // The pacing of the quota endpoint. next_usage is when the endpoint may be
    // called again. The backoff grows while it keeps saying no.
    next_usage: Option<Instant>,
    usage_backoff: Duration,
    /// When the API key row may be read again.
    next_key: Option<Instant>,
}

enum PollEvent {
    Status(Result<status::Summary, String>),
    ApiKey(Result<usage::KeyUsage, usage::Error>),
    Usage(Result<usage::Usage, usage::Error>),
}

fn is_due(next: Option<Instant>, now: Instant, slack: Duration) -> bool {
    next.is_none_or(|t| now + slack >= t)
}

impl Poller {
    fn run(mut self) {
        self.check(); // the first check is immediate
        let ticker = tick(CONFIG.poll_interval);
        loop {
            select! {
                recv(ticker) -> _ => self.check(),
                recv(REFRESH_NOW.1) -> _ => {
                    // "Refresh now" means now: drop the pacing so that the
                    // quota endpoint is called. If it refuses, the menu says so.
                    self.next_usage = None;
                    self.usage_backoff = Duration::ZERO;
                    usage::forget_api_key();
                    self.next_key = None;
                    self.check();
                }
            }
        }
    }

    fn check(&mut self) {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(25);

        // The extension reports on its own clock. Re-render on every poll, so
        // the reset times count down and a stale reading gives the title back.
        render_web();

        let due_key = is_due(self.next_key, started, TICK_SLACK);
        // Never fire early while honouring a rate-limit backoff.
        let usage_slack = if self.usage_backoff.is_zero() {
            TICK_SLACK
        } else {
            Duration::ZERO
        };
        let due_usage = is_due(self.next_usage, started, usage_slack);

        // Fetch the independent sources in parallel so a slow status dashboard
        // or API-key check cannot starve or delay the Antigravity quota fetch,
        // and apply each result as soon as it arrives.
        let mut want_key_title = false;
        let mut status_cache = std::mem::take(&mut self.status_cache);
        let (tx, rx) = bounded(3);

        thread::scope(|s| {
            let tx_status = tx.clone();
            let cache = &mut status_cache;
            s.spawn(move || {
                let res = cache.fetch(&CONFIG.status_url, deadline);
                let _ = tx_status.send(PollEvent::Status(res));
            });

            if due_key {
                let tx_key = tx.clone();
                s.spawn(move || {
                    let res = usage::fetch_api_key(deadline);
                    let _ = tx_key.send(PollEvent::ApiKey(res));
                });
            }

            if due_usage {
                let tx_usage = tx.clone();
                s.spawn(move || {
                    let res = usage::fetch(deadline);
                    let _ = tx_usage.send(PollEvent::Usage(res));
                });
            }
            drop(tx);

            for event in rx {
                match event {
                    PollEvent::Status(res) => self.apply_status(res),
                    PollEvent::ApiKey(res) => {
                        self.apply_api_key(res);
                        self.next_key = Some(started + CONFIG.usage_interval);
                        if want_key_title {
                            self.key_title_or_warn();
                        }
                    }
                    PollEvent::Usage(res) => {
                        if self.apply_usage(res, started) {
                            want_key_title = true;
                            self.key_title();
                        }
                    }
                }
            }
        });
        self.status_cache = status_cache;
    }

    /// Applies the quota result and returns true when the title should fall
    /// back to the API key request count if available.
    fn apply_usage(
        &mut self,
        result: Result<usage::Usage, usage::Error>,
        started: Instant,
    ) -> bool {
        let m = menu();
        let now = Instant::now();
        let wall = Local::now();
        let stamp = wall.format("%H:%M:%S").to_string();

        let err = match result {
            Ok(u) => {
                self.usage_backoff = Duration::ZERO;
                self.next_usage = Some(started + CONFIG.usage_interval);

                tray::batch(|| {
                    update_ui(&u);
                    m.last_check.set_title(&format!("Last checked {stamp}"));
                    m.last_check.set_tooltip("");
                });
                self.notify_thresholds(&u);
                return false;
            }
            Err(err) => err,
        };

        match &err.kind {
            Kind::RateLimited { retry_after } => {
                // Not a fault: keep the numbers on screen and space out.
                let wait = self.back_off_usage(*retry_after);
                self.next_usage = Some(now + wait);
                let retry_at = wall + wait;
                tray::batch(|| {
                    m.last_check.set_title(&format!(
                        "Rate limited; retrying {}",
                        retry_at.format("%H:%M:%S")
                    ));
                    m.last_check.set_tooltip(&format!(
                        "The quota endpoint refused the request. Backing off {}.",
                        duration::go_string(duration::round_to_second(wait))
                    ));
                });
                false
            }
            Kind::NoCredentials => {
                show_problem(
                    "⚠ Antigravity CLI not logged in",
                    "Run `agy` once to sign in",
                    "Gemini usage - not signed in to Antigravity",
                    &format!("Not signed in {stamp}"),
                    Some(&err),
                );
                self.next_usage = Some(started + CONFIG.usage_interval);
                true
            }
            Kind::TokenExpired => {
                // Keep the last known numbers. Only flag that the token needs a
                // refresh.
                tray::batch(|| {
                    show_problem(
                        "⚠ OAuth token expired",
                        AGY_REFRESH_TITLE,
                        "Gemini usage - token expired; refresh by running agy",
                        &format!("Token expired {stamp}"),
                        None,
                    );
                    // The row runs agy when clicked. Signing in (NoCredentials)
                    // needs a browser, so that row stays text only.
                    m.tier_resets[0].set_tooltip(
                        "Run `agy models`, which refreshes agy's token, then refresh the quota",
                    );
                    m.tier_resets[0].enable();
                });
                self.next_usage = Some(started + CONFIG.usage_interval);
                false
            }
            Kind::NotEligible(detail) => {
                let text = match detail {
                    Some(ne) if ne.code == "SUBSCRIPTION_REQUIRED" => {
                        "Google wants a licence for this account"
                    }
                    _ => "This account has no Antigravity quota",
                };
                tray::batch(|| {
                    show_problem(
                        "⚠ No Antigravity quota",
                        text,
                        "Gemini usage - no Antigravity quota for this account",
                        &format!("Not eligible {stamp}"),
                        Some(&err),
                    );
                    if let Some(ne) = detail
                        && !ne.message.is_empty()
                    {
                        m.tier_resets[0].set_tooltip(&ne.message);
                    }
                });
                // Nothing about this resolves by itself, so back right off
                // instead of asking the same doomed question every minute.
                self.next_usage = Some(now + MAX_USAGE_BACKOFF);
                true
            }
            _ => {
                // Say what went wrong: a bare "failed" looks the same as the
                // rate limiting above, which made this hard to diagnose.
                tray::batch(|| {
                    set_quota_tooltip("Gemini usage — update failed");
                    m.last_check.set_title(&format!(
                        "Last check failed {stamp} — {}",
                        truncate(&reason(&err.to_string()), 48)
                    ));
                    m.last_check.set_tooltip(&err.to_string());
                });
                self.next_usage = Some(started + CONFIG.usage_interval);
                false
            }
        }
    }

    /// Reads the request count of the Gemini API key into the key row. No key
    /// is normal and hides the row. Other problems show in the row itself, so
    /// they never hide the quota meters.
    fn apply_api_key(&mut self, result: Result<usage::KeyUsage, usage::Error>) {
        let key = &menu().key;
        tray::batch(|| {
            match result {
                Ok(k) => {
                    key.set_title(&format!("API key: {} today", plural(k.requests, "request")));
                    key.set_tooltip(&format!(
                        "Gemini API generateContent requests in project {} since {} (midnight Pacific). Click for AI Studio usage.",
                        k.project,
                        k.since.with_timezone(&Local).format("%H:%M")
                    ));
                    self.last_key = Some(k);
                }
                Err(err) => match err.kind {
                    Kind::NoApiKey => {
                        self.last_key = None;
                        key.hide();
                        return;
                    }
                    Kind::KeyInvalid => {
                        self.last_key = None;
                        key.set_title("⚠ API key not valid - replace GEMINI_API_KEY");
                        key.set_tooltip(
                            "Google rejected the key. Get a new one at aistudio.google.com/apikey.",
                        );
                    }
                    Kind::NoAdc => {
                        key.set_title("⚠ API key: run gcloud auth application-default login");
                        key.set_tooltip(&format!(
                            "The request count comes from Cloud Monitoring, which needs a gcloud login. {err}"
                        ));
                    }
                    Kind::RateLimited { .. } => return, // keep the last reading on screen
                    _ => {
                        key.set_title(&format!(
                            "API key: count failed - {}",
                            truncate(&reason(&err.to_string()), 40)
                        ));
                        key.set_tooltip(&err.to_string());
                    }
                },
            }
            key.show();
        });
    }

    /// Puts the request count of the API key in the title when there are no
    /// quota meters, so a setup with only an API key does not show "⚠" for
    /// ever.
    fn key_title(&self) {
        if let Some(k) = &self.last_key {
            set_quota_title(&format!("{} req", k.requests));
        }
    }

    fn key_title_or_warn(&self) {
        match &self.last_key {
            Some(k) => set_quota_title(&format!("{} req", k.requests)),
            None => set_quota_title("⚠"),
        }
    }

    /// Doubles the wait each time the endpoint refuses, from one usage interval
    /// up to MAX_USAGE_BACKOFF, and uses the server's Retry-After instead when
    /// that asks for longer.
    fn back_off_usage(&mut self, retry_after: Duration) -> Duration {
        if self.usage_backoff.is_zero() {
            self.usage_backoff = CONFIG.usage_interval;
        } else if self.usage_backoff < MAX_USAGE_BACKOFF {
            self.usage_backoff *= 2;
        }
        if self.usage_backoff > MAX_USAGE_BACKOFF {
            self.usage_backoff = MAX_USAGE_BACKOFF;
        }
        if retry_after > self.usage_backoff {
            return retry_after;
        }
        self.usage_backoff
    }

    /// Sends a banner the first time a tier reaches the alert percentage, and
    /// arms again after it drops back below (for example after a reset). The
    /// first poll only sets a baseline, so a launch while already high does not
    /// spam.
    fn notify_thresholds(&mut self, u: &usage::Usage) {
        let alert = CONFIG.alert_percent;
        if alert <= 0 {
            return;
        }
        for m in &u.tiers {
            let high = m.percent >= alert;
            let alerted = self.alerted.get(&m.name).copied().unwrap_or(false);
            if self.first_run_done && high && !alerted {
                let _ = notify::banner(
                    &format!("{} quota high", m.name),
                    &format!("{} at {}%", m.name, m.percent),
                );
            }
            self.alerted.insert(m.name.clone(), high);
        }
        self.first_run_done = true;
    }

    /// Refreshes the dot and the incident rows from a status poll result. A
    /// failed poll keeps what was last known: a flaky network must not
    /// silently claim that everything is fine.
    fn apply_status(&mut self, result: Result<status::Summary, String>) {
        let s = match result {
            Ok(s) => s,
            Err(_) => {
                if !self.have_status {
                    menu().status.set_title("Service status unavailable");
                }
                return;
            }
        };
        self.have_status = true;
        update_status_ui(&s);
        // Outside update_status_ui on purpose: that holds INCIDENT_URLS, and this
        // send can block, which would stall the click handlers that need it.
        self.report_status_to_icon(&s);
    }

    /// Tells icon_loop what the dashboard says: whether anything is wrong, and
    /// whether any of it is new since the last poll. An outage with no listed
    /// incidents still counts as ongoing - the indicator alone is enough.
    fn report_status_to_icon(&mut self, s: &status::Summary) {
        let cur: HashSet<String> = s.incidents.iter().map(|i| i.id.clone()).collect();
        let is_new = cur.iter().any(|id| !self.last_incidents.contains(id));
        self.last_incidents = cur;
        let _ = ICON_UPDATES.0.send(IconUpdate {
            ongoing: !s.all_operational(),
            is_new,
        });
    }
}

fn plural(n: i64, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Puts a credential-shaped problem in the first two tier rows and hides the
/// rest, so the menu explains itself instead of showing stale numbers with no
/// hint of why they stopped moving.
fn show_problem(
    headline: &str,
    detail: &str,
    tooltip: &str,
    last_check: &str,
    err: Option<&usage::Error>,
) {
    let m = menu();
    tray::batch(|| {
        set_quota_header("⚠", tooltip, (None, None));

        m.tiers[0].set_title(headline);
        m.tiers[0].show();
        m.tier_resets[0].set_title(&format!("    {detail}"));
        m.tier_resets[0].set_tooltip("");
        m.tier_resets[0].disable(); // the token-expired case enables it again
        m.tier_resets[0].show();
        for i in 1..MAX_TIER_ROWS {
            m.tiers[i].hide();
            m.tier_resets[i].hide();
        }

        m.last_check.set_title(last_check);
        match err {
            Some(err) => m.last_check.set_tooltip(&err.to_string()),
            None => m.last_check.set_tooltip(""),
        }
    });
}

/// Reduces an error to something that fits in a menu row: the first line,
/// without the multi-line JSON body that some failures carry.
fn reason(s: &str) -> String {
    let first = s.split(['\n', '\r']).next().unwrap_or_default();
    let first = first.trim();
    first.strip_suffix(':').unwrap_or(first).trim().to_string()
}

fn update_ui(u: &usage::Usage) {
    let m = menu();
    tray::batch(|| {
        set_quota_header(
            &title(u),
            &format!("Antigravity quota - {}", tooltip_summary(u)),
            agy_windows(u),
        );

        // The first reset row may have been the clickable agy row.
        m.tier_resets[0].set_tooltip("");
        m.tier_resets[0].disable();
        for i in 0..MAX_TIER_ROWS {
            let Some(meter) = u.tiers.get(i) else {
                m.tiers[i].hide();
                m.tier_resets[i].hide();
                continue;
            };
            m.tiers[i].set_title(&format!("{}: {}%", meter.name, meter.percent));
            m.tiers[i].set_tooltip(&format!(
                "{}% of the {} limit used (bucket {})",
                meter.percent, meter.name, meter.bucket
            ));
            m.tiers[i].show();
            set_reset(&m.tier_resets[i], meter);
        }
    });
}

/// What the Antigravity side last asked for in the title and the tooltip, plus
/// its highest 5-hour and weekly percentages. Every writer goes through
/// set_quota_header, set_quota_title or set_quota_tooltip, and render_title
/// combines them with the browser extension's Gemini app reading.
struct QuotaTitle {
    title: String,
    tooltip: String,
    windows: (Option<i64>, Option<i64>),
}

static QUOTA_TITLE: Mutex<QuotaTitle> = Mutex::new(QuotaTitle {
    title: String::new(),
    tooltip: String::new(),
    windows: (None, None),
});

fn set_quota_header(title: &str, tooltip: &str, windows: (Option<i64>, Option<i64>)) {
    {
        let mut q = QUOTA_TITLE.lock().unwrap();
        q.title = title.to_string();
        q.tooltip = tooltip.to_string();
        q.windows = windows;
    }
    render_title();
}

fn set_quota_title(title: &str) {
    {
        let mut q = QUOTA_TITLE.lock().unwrap();
        q.title = title.to_string();
        q.windows = (None, None);
    }
    render_title();
}

fn set_quota_tooltip(tooltip: &str) {
    QUOTA_TITLE.lock().unwrap().tooltip = tooltip.to_string();
    render_title();
}

/// Updates the menu-bar title and tooltip from whichever sources have reported.
/// When both Gemini app (browser extension) and Antigravity have reported, each
/// slot shows the higher percentage across both sources:
/// `<max 5h>% · <max weekly>%`. A stale Gemini app reading still participates
/// (with any reset window treated as 0%): the last numbers are still the best
/// ones there are. It holds the lock while it writes, so two threads cannot
/// leave an older title on screen.
fn render_title() {
    let q = QUOTA_TITLE.lock().unwrap();
    let now = Utc::now();
    tray::batch(|| match web::state().reading {
        Some(r) => {
            let mut tip = format!(
                "Gemini app - {}% current, {}% weekly",
                r.five_hour.percent_at(now),
                r.weekly.percent_at(now)
            );
            if r.is_stale(now) {
                tip += &format!(
                    " (not updated since {})",
                    r.read_at.with_timezone(&Local).format("%H:%M")
                );
            }
            tray::set_title(&combined_title(Some((&r, now)), q.windows, &q.title));
            tray::set_tooltip(&format!("{tip} · {}", q.tooltip));
        }
        None => {
            tray::set_title(&combined_title(None, q.windows, &q.title));
            tray::set_tooltip(&q.tooltip);
        }
    });
}

/// Formats the menu-bar title from whichever sources have reported: the highest
/// 5-hour percentage and highest weekly percentage across Gemini app and
/// Antigravity, falling back to `fallback` ("…", "⚠", or API key request count)
/// when neither has percentage windows.
fn combined_title(
    web: Option<(&web::Reading, DateTime<Utc>)>,
    agy: (Option<i64>, Option<i64>),
    fallback: &str,
) -> String {
    let web_five_h = web.map(|(r, now)| r.five_hour.percent_at(now));
    let web_weekly = web.map(|(r, now)| r.weekly.percent_at(now));
    let five_h = max_opt(web_five_h, agy.0);
    let weekly = max_opt(web_weekly, agy.1);
    match (five_h, weekly) {
        (Some(h), Some(w)) => format!("{h}% · {w}%"),
        (Some(p), None) | (None, Some(p)) => format!("{p}%"),
        (None, None) => fallback.to_string(),
    }
}

fn max_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Highest 5-hour and weekly percentages across all Antigravity meters.
fn agy_windows(u: &usage::Usage) -> (Option<i64>, Option<i64>) {
    let mut five_h: Option<i64> = None;
    let mut weekly: Option<i64> = None;
    for m in &u.tiers {
        match m.window.as_str() {
            "5h" => five_h = Some(five_h.map_or(m.percent, |p| p.max(m.percent))),
            "weekly" => weekly = Some(weekly.map_or(m.percent, |p| p.max(m.percent))),
            _ => {}
        }
    }
    (five_h, weekly)
}

/// Shows the browser extension's last report in the Gemini app rows and
/// refreshes the combined menu-bar title.
fn render_web() {
    let m = menu();
    let st = web::state();
    let now = Utc::now();
    tray::batch(|| {
        let Some(r) = &st.reading else {
            for mi in m.web_resets.iter().chain(&m.web[1..]) {
                mi.hide();
            }
            match &st.error {
                None => {
                    m.web[0].hide();
                    m.antigravity_header.hide();
                }
                Some(e) => {
                    m.web[0].set_title(&format!("⚠ Gemini app: {}", truncate(e, 48)));
                    m.web[0].set_tooltip(&format!(
                        "The browser extension could not read gemini.google.com/usage: {e}"
                    ));
                    m.web[0].show();
                    m.antigravity_header.show();
                }
            }
            render_title();
            return;
        };

        let mut tip = format!(
            "From gemini.google.com/usage through the browser extension, read {}",
            r.read_at.with_timezone(&Local).format("%H:%M:%S")
        );
        if !r.plan.is_empty() {
            tip += &format!(" ({} plan)", r.plan);
        }
        if let Some(e) = &st.error {
            tip += &format!(". The last read failed: {e}");
        }
        let stale = r.is_stale(now);
        let windows = [("5h", &r.five_hour), ("weekly", &r.weekly)];
        for (i, (label, w)) in windows.into_iter().enumerate() {
            m.web[i].set_title(&format!("Gemini app {label}: {}%", w.percent_at(now)));
            m.web[i].set_tooltip(&tip);
            m.web[i].show();
            if i == 0 && stale {
                // The browser is closed, or the extension stopped: say so where
                // the numbers are, as the title keeps the last numbers.
                m.web_resets[0].set_title(&format!(
                    "    not updated since {} - is the browser running?",
                    r.read_at.with_timezone(&Local).format("%H:%M")
                ));
                m.web_resets[0].show();
                continue;
            }
            match w.resets_at {
                Some(t) if t <= now => {
                    m.web_resets[i].set_title(&format!(
                        "    reset at {}",
                        t.with_timezone(&Local).format("%H:%M")
                    ));
                    m.web_resets[i].show();
                }
                Some(t) => {
                    m.web_resets[i].set_title(&format!("    resets {}", humanize_reset(t, now)));
                    m.web_resets[i].show();
                }
                None => m.web_resets[i].hide(),
            }
        }
        m.antigravity_header.show();
        render_title();
    });
}

fn on_web_report(r: &web::Report) {
    if let web::Report::Usage(reading) = r {
        notify_web(reading);
    }
    render_web();
}

/// The alert state of the two Gemini app windows. It is None until the first
/// reading, which only sets the baseline, as for the Antigravity tiers.
static WEB_ALERTED: Mutex<Option<[bool; 2]>> = Mutex::new(None);

/// Sends a banner the first time a Gemini app window reaches the alert
/// percentage, and arms again after it drops back below.
fn notify_web(r: &web::Reading) {
    let alert = CONFIG.alert_percent;
    if alert <= 0 {
        return;
    }
    let windows = [
        ("Gemini app 5h", r.five_hour.percent),
        ("Gemini app weekly", r.weekly.percent),
    ];
    let mut to_notify = Vec::new();
    {
        let mut alerted = WEB_ALERTED.lock().unwrap();
        let mut high = [false; 2];
        for (i, (name, percent)) in windows.into_iter().enumerate() {
            high[i] = percent >= alert;
            if let Some(was) = *alerted
                && high[i]
                && !was[i]
            {
                to_notify.push((name, percent));
            }
        }
        *alerted = Some(high);
    }
    for (name, percent) in to_notify {
        let _ = notify::banner(
            &format!("{name} quota high"),
            &format!("{name} at {percent}%"),
        );
    }
}

/// The Antigravity menu-bar text: the highest 5-hour and highest weekly
/// percentages across all Antigravity groups, in the "<a>% · <b>%" shape of
/// claude-usage. Falls back to the headline tiers when window names are unknown.
fn title(u: &usage::Usage) -> String {
    match agy_windows(u) {
        (Some(five_h), Some(weekly)) => format!("{five_h}% · {weekly}%"),
        (Some(p), None) | (None, Some(p)) => format!("{p}%"),
        (None, None) => {
            let h = u.headline();
            if h.is_empty() {
                return "…".into();
            }
            h.iter()
                .map(|m| format!("{}%", m.percent))
                .collect::<Vec<_>>()
                .join(" · ")
        }
    }
}

fn tooltip_summary(u: &usage::Usage) -> String {
    if u.tiers.is_empty() {
        return "no windows reported".into();
    }
    u.tiers
        .iter()
        .map(|m| format!("{} {}%", m.name, m.percent))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn set_reset(mi: &MenuItem, meter: &usage::Meter) {
    let Some(t) = meter.resets_at else {
        mi.hide();
        return;
    };
    if meter.idle {
        // Google reports "now + window" until the first request, so a date
        // here would move on every poll.
        mi.set_title(&format!(
            "    resets {} after first use",
            window_words(usage::window_length(&meter.window))
        ));
    } else {
        mi.set_title(&format!("    resets {}", humanize_reset(t, Utc::now())));
    }
    mi.show();
}

/// Says a window length the way a person would: "5h", "7 days".
fn window_words(d: Duration) -> String {
    const DAY: u64 = 24 * 3600;
    let secs = d.as_secs();
    if secs >= DAY && d.as_nanos().is_multiple_of(u128::from(DAY) * 1_000_000_000) {
        format!("{} days", secs / DAY)
    } else {
        format!("{}h", secs / 3600)
    }
}

/// Formats a reset time as a short relative string for windows that reset
/// within a day ("in 1h 59m"), or as an absolute weekday, date and time
/// otherwise ("on Thu 22/10 16:52").
fn humanize_reset(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let d = t - now;
    if d <= TimeDelta::zero() {
        "now".into()
    } else if d < TimeDelta::hours(1) {
        format!("in {}m", d.num_minutes())
    } else if d < TimeDelta::hours(24) {
        format!("in {}h {}m", d.num_hours(), d.num_minutes() % 60)
    } else {
        // With the date: a weekly window resets on the same weekday, so
        // "Thu 16:52" alone reads as today.
        format!("on {}", t.with_timezone(&Local).format("%a %-d/%-m %H:%M"))
    }
}

fn update_status_ui(s: &status::Summary) {
    let m = menu();
    {
        let mut urls = INCIDENT_URLS.lock().unwrap();
        for (i, u) in urls.iter_mut().enumerate() {
            match s.incidents.get(i) {
                Some(inc) if !s.all_operational() => u.clone_from(&inc.url),
                _ => u.clear(),
            }
        }
    }

    tray::batch(|| {
        if s.all_operational() {
            m.status.set_title("✓  All Gemini services operational");
            m.status
                .set_tooltip("The Workspace Status Dashboard reports no running Gemini incidents");
            for mi in &m.status_items {
                mi.hide();
            }
            m.affected.hide();
            return;
        }

        let desc = if s.description.is_empty() {
            format!("{} service disruption", status::human(&s.indicator))
        } else {
            s.description.clone()
        };
        let headline = if s.incidents.len() > MAX_STATUS_ITEMS {
            format!(
                "●  {desc}  (showing {MAX_STATUS_ITEMS} of {})",
                s.incidents.len()
            )
        } else {
            format!("●  {desc}")
        };
        m.status.set_title(&headline);
        m.status
            .set_tooltip("Google Workspace Status Dashboard — click to open it");

        for (i, mi) in m.status_items.iter().enumerate() {
            let Some(inc) = s.incidents.get(i) else {
                mi.hide();
                continue;
            };
            let label = if inc.status.is_empty() {
                inc.name.clone()
            } else {
                format!("{} — {}", status::human(&inc.status), inc.name)
            };
            mi.set_title(&format!("    {}", truncate(&label, STATUS_ROW_MAX_LEN)));
            mi.set_tooltip(&incident_tooltip(inc));
            mi.show();
        }

        if s.affected.is_empty() {
            m.affected.hide();
            return;
        }
        let list = s
            .affected
            .iter()
            .map(|c| format!("{} ({})", c.name, status::human(&c.status)))
            .collect::<Vec<_>>()
            .join(", ");
        m.affected.set_title(&format!(
            "    Affected: {}",
            truncate(&list, STATUS_ROW_MAX_LEN)
        ));
        m.affected.set_tooltip(&format!("Affected: {list}"));
        m.affected.show();
    });
}

fn incident_tooltip(inc: &status::Incident) -> String {
    let mut tip = inc.name.clone();
    if !inc.latest_update.is_empty() {
        tip += " — ";
        tip += &inc.latest_update;
    }
    truncate(&tip, 300)
}

/// What the latest status poll saw.
struct IconUpdate {
    ongoing: bool,
    is_new: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum IconState {
    /// All operational: no icon at all, text only.
    Ok,
    /// An outage the user has not seen yet: a blinking red dot.
    Alert,
    /// Seen by the user: a steady red dot.
    Ack,
}

/// Owns the menu-bar icon. It is the only writer, so the blink can never race a
/// state change and leave the wrong icon on screen. The dot blinks until the
/// user opens the menu, then stays solid for as long as the outage lasts.
fn icon_loop() {
    let mut st = IconState::Ok;
    let mut red = false;

    let set_red = |red: &mut bool, on: bool| {
        *red = on;
        if on {
            tray::set_icon(Some(icon::red_dot_png()));
        } else {
            // The blink is off, the outage is not over: a transparent image of
            // the same size holds the icon slot so the percentages do not move.
            tray::set_icon(Some(icon::blank_png()));
        }
    };
    let apply = |st: &mut IconState, red: &mut bool, next: IconState| {
        *st = next;
        match next {
            IconState::Ok => {
                // All clear: remove the icon, so it is text only again.
                *red = false;
                tray::set_icon(None);
            }
            IconState::Alert => set_red(red, true), // start lit, so it is seen immediately
            IconState::Ack => {
                *red = true;
                tray::set_icon(Some(icon::red_dot_png()));
            }
        }
    };

    loop {
        if st == IconState::Alert {
            let blink = after(BLINK_INTERVAL);
            select! {
                recv(ICON_UPDATES.1) -> u => {
                    let Ok(u) = u else { return };
                    if !u.ongoing {
                        apply(&mut st, &mut red, IconState::Ok);
                    } else if u.is_new {
                        apply(&mut st, &mut red, IconState::Alert);
                    }
                }
                recv(ICON_ACK.1) -> _ => {
                    apply(&mut st, &mut red, IconState::Ack);
                }
                recv(blink) -> _ => {
                    let on = !red;
                    set_red(&mut red, on);
                }
            }
        } else {
            // No outage blinking: block without any timer so idle wakeups stay
            // at zero while services are operational or already acknowledged.
            select! {
                recv(ICON_UPDATES.1) -> u => {
                    let Ok(u) = u else { return };
                    if !u.ongoing {
                        if st != IconState::Ok {
                            apply(&mut st, &mut red, IconState::Ok);
                        }
                    } else if u.is_new || st == IconState::Ok {
                        // A new incident starts the blink again, even if an earlier
                        // one has already been acknowledged.
                        apply(&mut st, &mut red, IconState::Alert);
                    }
                }
                recv(ICON_ACK.1) -> _ => {}
            }
        }
    }
}

/// Cuts `s` to `n` characters, with "…" as the last one when it is cut.
fn truncate(s: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let mut indices = s.char_indices();
    let Some((cut, _)) = indices.nth(n - 1) else {
        return s.to_string();
    };
    if indices.next().is_none() {
        return s.to_string();
    }
    let mut out = String::with_capacity(cut + '…'.len_utf8());
    out.push_str(&s[..cut]);
    out.push('…');
    out
}

fn incident_url(i: usize) -> String {
    INCIDENT_URLS
        .lock()
        .unwrap()
        .get(i)
        .cloned()
        .unwrap_or_default()
}

fn trigger_refresh() {
    let _ = REFRESH_NOW.0.try_send(()); // or a refresh is already queued
}

/// Runs agy so that it refreshes its expired token, then refreshes the quota.
/// The row is disabled while agy runs, so a second click cannot start a second
/// agy.
fn run_agy_refresh() {
    let row = &menu().tier_resets[0];
    row.disable();
    row.set_title("    Running `agy`…");
    match usage::refresh_agy_token(Instant::now() + AGY_REFRESH_TIMEOUT) {
        Ok(()) => trigger_refresh(), // the poll relabels the row
        Err(e) => {
            let _ = notify::banner("Gemini Usage", &format!("Could not refresh the token: {e}"));
            row.set_title(&format!("    {AGY_REFRESH_TITLE}"));
            row.enable();
        }
    }
}

/// Opens `u` in the default browser, without waiting for it.
fn open_url(u: &str) {
    if u.is_empty() {
        return;
    }
    let child = Command::new("/usr/bin/open")
        .arg(u)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        thread::spawn(move || child.wait());
    }
}

/// Parses a whole number as Go's strconv.Atoi does: an optional sign, then
/// digits only.
fn atoi(v: &str) -> Option<i64> {
    v.parse().ok()
}

/// Reads USAGE_SECONDS, and refuses anything below MIN_USAGE_INTERVAL: the
/// endpoint is cheap but not free, and the windows are hours long, so a faster
/// poll buys nothing.
fn usage_interval_from(v: &str) -> Duration {
    match atoi(v) {
        Some(n) if n >= MIN_USAGE_INTERVAL.as_secs() as i64 => Duration::from_secs(n as u64),
        _ => DEFAULT_USAGE_INTERVAL,
    }
}

fn poll_interval_from(v: &str) -> Duration {
    match atoi(v) {
        Some(n) if n >= 10 => Duration::from_secs(n as u64),
        _ => DEFAULT_POLL_INTERVAL,
    }
}

fn env_or(key: &str, def: &str) -> String {
    let v = env::var(key);
    if v.is_empty() { def.to_string() } else { v }
}

fn alert_percent_from(v: &str) -> i64 {
    match atoi(v) {
        Some(n) if (0..=100).contains(&n) => n,
        _ => 80,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(name: &str, group: &str, bucket: &str, percent: i64) -> usage::Meter {
        usage::Meter {
            name: name.into(),
            group: group.into(),
            bucket: bucket.into(),
            percent,
            ..Default::default()
        }
    }

    #[test]
    fn truncate_counts_characters() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("much too long", 5), "much…");
        assert_eq!(truncate("æøå æøå", 4), "æøå…");
        assert_eq!(truncate("x", 0), "");
    }

    #[test]
    fn reason_takes_the_first_line() {
        assert_eq!(
            reason("retrieveUserQuotaSummary HTTP 500: {\n \"a\": 1}"),
            "retrieveUserQuotaSummary HTTP 500: {"
        );
        assert_eq!(reason("  parsing failed:  \nbody"), "parsing failed");
    }

    #[test]
    fn release_notes_url_only_for_clean_tags() {
        assert_eq!(
            release_notes_url_for("v1.2.0"),
            "https://github.com/lobner/gemini-usage/releases/tag/v1.2.0"
        );
        for v in ["dev", "v1.2.0-2-gabc1234", "v1.2.0-dirty", "v1.2.0+meta"] {
            assert_eq!(
                release_notes_url_for(v),
                "https://github.com/lobner/gemini-usage/releases"
            );
        }
    }

    #[test]
    fn env_parsing() {
        assert_eq!(poll_interval_from(""), DEFAULT_POLL_INTERVAL);
        assert_eq!(poll_interval_from("9"), DEFAULT_POLL_INTERVAL);
        assert_eq!(poll_interval_from("10"), Duration::from_secs(10));
        assert_eq!(usage_interval_from("29"), DEFAULT_USAGE_INTERVAL);
        assert_eq!(usage_interval_from("30"), Duration::from_secs(30));
        assert_eq!(usage_interval_from("-500"), DEFAULT_USAGE_INTERVAL);
        assert_eq!(alert_percent_from(""), 80);
        assert_eq!(alert_percent_from("0"), 0);
        assert_eq!(alert_percent_from("101"), 80);
    }

    #[test]
    fn back_off_doubles_up_to_the_cap() {
        let mut p = Poller::default();
        let base = CONFIG.usage_interval;
        assert_eq!(p.back_off_usage(Duration::ZERO), base);
        assert_eq!(p.back_off_usage(Duration::ZERO), base * 2);
        assert_eq!(
            p.back_off_usage(Duration::from_secs(3600)),
            Duration::from_secs(3600)
        );
        for _ in 0..10 {
            p.back_off_usage(Duration::ZERO);
        }
        assert_eq!(p.back_off_usage(Duration::ZERO), MAX_USAGE_BACKOFF);
    }

    #[test]
    fn cadence_is_due_tolerates_jitter_but_respects_backoff() {
        let base = Instant::now();
        let next = Some(base + Duration::from_secs(60));
        assert!(is_due(None, base, Duration::ZERO));
        assert!(!is_due(next, base + Duration::from_secs(50), TICK_SLACK));
        assert!(is_due(
            next,
            base + Duration::from_millis(59_500),
            TICK_SLACK
        ));
        assert!(!is_due(
            next,
            base + Duration::from_millis(59_500),
            Duration::ZERO
        ));
        assert!(is_due(next, base + Duration::from_secs(60), Duration::ZERO));
    }

    #[test]
    fn humanize_reset_forms() {
        let now = Utc::now();
        let mins = |m: i64| now + TimeDelta::minutes(m) + TimeDelta::seconds(30);
        assert_eq!(humanize_reset(now, now), "now");
        assert_eq!(humanize_reset(mins(5), now), "in 5m");
        assert_eq!(humanize_reset(mins(119), now), "in 1h 59m");
        let far = now + TimeDelta::days(3);
        assert_eq!(
            humanize_reset(far, now),
            format!(
                "on {}",
                far.with_timezone(&Local).format("%a %-d/%-m %H:%M")
            )
        );
    }

    #[test]
    fn window_words_cases() {
        assert_eq!(window_words(usage::window_length("5h")), "5h");
        assert_eq!(window_words(usage::window_length("weekly")), "7 days");
        assert_eq!(window_words(Duration::from_secs(36 * 3600)), "36h");
    }

    #[test]
    fn title_and_summary() {
        let u = usage::Usage {
            tiers: vec![
                meter("Gemini 5h", "Gemini", "gemini-5h", 63),
                meter("Gemini weekly", "Gemini", "gemini-weekly", 10),
                meter("Claude and GPT 5h", "Claude and GPT", "3p-5h", 0),
            ],
        };
        assert_eq!(title(&u), "63% · 10%");
        assert_eq!(
            tooltip_summary(&u),
            "Gemini 5h 63% · Gemini weekly 10% · Claude and GPT 5h 0%"
        );
        let empty = usage::Usage::default();
        assert_eq!(title(&empty), "…");
        assert_eq!(tooltip_summary(&empty), "no windows reported");
    }

    #[test]
    fn agy_windows_and_title_take_highest_per_window() {
        let win =
            |name: &str, group: &str, window: &str, bucket: &str, percent: i64| usage::Meter {
                name: name.into(),
                group: group.into(),
                window: window.into(),
                bucket: bucket.into(),
                percent,
                ..Default::default()
            };
        let u = usage::Usage {
            tiers: vec![
                win("Gemini 5h", "Gemini", "5h", "gemini-5h", 3),
                win("Gemini weekly", "Gemini", "weekly", "gemini-weekly", 5),
                win("Claude and GPT 5h", "Claude and GPT", "5h", "3p-5h", 17),
                win(
                    "Claude and GPT weekly",
                    "Claude and GPT",
                    "weekly",
                    "3p-weekly",
                    12,
                ),
                win(
                    "Gemini 4 Argon weekly",
                    "Gemini 4 Argon",
                    "weekly",
                    "gemini-argon-wtu-weekly",
                    24,
                ),
            ],
        };
        assert_eq!(agy_windows(&u), (Some(17), Some(24)));
        assert_eq!(title(&u), "17% · 24%");

        let weekly_only = usage::Usage {
            tiers: vec![win(
                "Gemini 4 Argon weekly",
                "Gemini 4 Argon",
                "weekly",
                "gemini-argon-wtu-weekly",
                20,
            )],
        };
        assert_eq!(agy_windows(&weekly_only), (None, Some(20)));
        assert_eq!(title(&weekly_only), "20%");
    }

    #[test]
    fn combined_title_picks_highest_across_web_and_agy() {
        let now = Utc::now();
        let future = Some(now + TimeDelta::hours(2));
        let past = Some(now - TimeDelta::minutes(5));
        let reading = |five_h: i64, five_h_reset, weekly: i64, weekly_reset| web::Reading {
            five_hour: web::Window {
                percent: five_h,
                resets_at: five_h_reset,
            },
            weekly: web::Window {
                percent: weekly,
                resets_at: weekly_reset,
            },
            plan: "PRO".into(),
            read_at: now,
        };

        // 3% Gemini app and 17% agy -> 17%; weekly takes Gemini app's 11% over agy's 5%.
        let r = reading(3, future, 11, future);
        assert_eq!(
            combined_title(Some((&r, now)), (Some(17), Some(5)), "17% · 5%"),
            "17% · 11%"
        );

        // Gemini app higher on both windows.
        let r_high = reading(42, future, 60, future);
        assert_eq!(
            combined_title(Some((&r_high, now)), (Some(17), Some(5)), "17% · 5%"),
            "42% · 60%"
        );

        // agy higher on weekly only; agy has no 5h window.
        assert_eq!(
            combined_title(Some((&r, now)), (None, Some(25)), "25%"),
            "3% · 25%"
        );

        // Gemini app 5h reset passed (-> 0%), agy still at 17%.
        let r_reset = reading(30, past, 11, future);
        assert_eq!(
            combined_title(Some((&r_reset, now)), (Some(17), Some(5)), "17% · 5%"),
            "17% · 11%"
        );

        // Gemini app only (e.g. agy not logged in).
        assert_eq!(
            combined_title(Some((&r, now)), (None, None), "⚠"),
            "3% · 11%"
        );

        // agy only (no browser extension).
        assert_eq!(
            combined_title(None, (Some(17), Some(5)), "17% · 5%"),
            "17% · 5%"
        );

        // Neither source has windows -> fallback ("…", "⚠", or API key count).
        assert_eq!(combined_title(None, (None, None), "…"), "…");
        assert_eq!(combined_title(None, (None, None), "6 req"), "6 req");
    }

    #[test]
    fn plural_forms() {
        assert_eq!(plural(1, "request"), "1 request");
        assert_eq!(plural(0, "request"), "0 requests");
        assert_eq!(plural(6, "request"), "6 requests");
    }

    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn platform_uses_go_names() {
        assert_eq!(platform(), "darwin/arm64");
    }
}
