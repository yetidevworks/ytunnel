use anyhow::Result;
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, Event, KeyCode,
        KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};
use std::io;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use rand::Rng;
use std::collections::{HashMap, HashSet};

use crate::cloudflare;
use crate::config;
use crate::config::Account;
use crate::daemon;
use crate::metrics::TunnelMetrics;
use crate::state::{write_tunnel_config, PersistentTunnel, TunnelState, TunnelStatus};

use super::ui;

// Lines kept per tunnel for the scrollable log pane
const LOG_LINES: usize = 5000;

// How long a Cloudflare tunnel listing stays good before we re-query. Tunnels
// created elsewhere don't appear often, and `r` forces a refresh anyway.
const DISCOVERY_TTL: Duration = Duration::from_secs(60);

// Consecutive failed probes before a tunnel is reported down. With a probe
// every 30 seconds that's about 90 seconds, long enough to ride out a Wi-Fi
// or DNS blip on this machine without a down/up notification pair.
const HEALTH_FAILS_TO_DOWN: u32 = 3;

// How long one probe may take. The request goes out through Cloudflare's edge
// and back to the local origin, and a cold PHP site can be slow to answer.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);

// Edge connections cloudflared keeps open when all is well. ytunnel starts it
// without --ha-connections, so this is cloudflared's default.
const HA_NORMAL: u64 = 4;

// A tunnel that had fewer than HA_NORMAL connections this recently is treated
// as reconnecting: cloudflared lost its link to Cloudflare and is already
// fixing it, so a failed probe then says more about this machine's network
// than about the tunnel, and isn't counted.
const RECONNECT_WINDOW: Duration = Duration::from_secs(60);

// A tunnel that keeps failing for this long is reported down even if none of
// the failures counted, so one that can't reconnect at all still gets noticed
const FAILING_LIMIT: Duration = Duration::from_secs(5 * 60);

// cloudflared sometimes gives up after a long run of failed reconnects: the
// process stays alive with no edge connections and stops logging, so the
// tunnel is dead until it's restarted. A tunnel whose probe fails while it has
// had no connections, and written nothing to its log, for this long is
// restarted. A cloudflared that's still retrying logs every attempt (its
// backoff tops out around 30 seconds), so it never goes this quiet.
const STALL_LIMIT: Duration = Duration::from_secs(60);

// Minimum time between automatic restarts of the same tunnel, so one that
// can't connect at all doesn't get restarted every round
const RESTART_COOLDOWN: Duration = Duration::from_secs(5 * 60);

// health.log is rotated to health.log.1 once it passes this size
const HEALTH_LOG_MAX: u64 = 1024 * 1024;

// What one health probe saw
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    // Any 2xx, 3xx or 4xx: the tunnel and origin are reachable
    Ok(u16),
    // Cloudflare or the origin answered with a 5xx
    ServerError(u16),
    // No HTTP response at all: timeout, DNS or connection failure
    NoResponse(&'static str),
}

impl Probe {
    fn is_ok(self) -> bool {
        matches!(self, Probe::Ok(_))
    }

    fn describe(self) -> String {
        match self {
            Probe::Ok(code) | Probe::ServerError(code) => format!("HTTP {}", code),
            Probe::NoResponse(why) => why.to_string(),
        }
    }
}

// Turn an HTTP probe result into a Probe
fn classify_probe(result: reqwest::Result<reqwest::Response>) -> Probe {
    match result {
        Ok(resp) if resp.status().is_server_error() => Probe::ServerError(resp.status().as_u16()),
        Ok(resp) => Probe::Ok(resp.status().as_u16()), // 4xx is still "reachable"
        Err(e) if e.is_timeout() => Probe::NoResponse("timeout"),
        Err(e) if e.is_connect() => Probe::NoResponse("no connection"),
        Err(_) => Probe::NoResponse("request error"),
    }
}

// Current UTC time as 2026-11-13T04:10:38Z, the format cloudflared logs use,
// so health.log lines up with the tunnel logs
fn utc_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    utc_timestamp_at(secs)
}

fn utc_timestamp_at(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since the epoch to a civil date (Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// What a health probe needs to know about a tunnel
struct ProbeTarget {
    name: String,
    hostname: String,
    metrics_url: String,
    log_path: Option<std::path::PathBuf>,
}

fn probe_target(entry: &TunnelEntry) -> ProbeTarget {
    ProbeTarget {
        name: entry.tunnel.name.clone(),
        hostname: entry.tunnel.hostname.clone(),
        metrics_url: entry.tunnel.metrics_url(),
        log_path: entry.tunnel.log_path().ok(),
    }
}

// cloudflared's current edge connection count, or None if it didn't answer
async fn ha_connections(metrics_url: &str) -> Option<u64> {
    let metrics = TunnelMetrics::fetch(metrics_url).await;
    metrics.available.then_some(metrics.ha_connections)
}

// How long ago cloudflared last wrote to its log
fn log_quiet_for(path: Option<&std::path::Path>) -> Option<Duration> {
    std::fs::metadata(path?)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()
}

// Append lines to health.log in the config folder, next to tunnels.toml.
// Best effort: a write failure never gets in the way of the TUI.
fn append_health_log(lines: &[String]) {
    use std::io::Write;

    if lines.is_empty() {
        return;
    }
    let Ok(dir) = config::config_dir() else {
        return;
    };
    let path = dir.join("health.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > HEALTH_LOG_MAX) {
        std::fs::rename(&path, dir.join("health.log.1")).ok();
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let ts = utc_timestamp();
        for line in lines {
            writeln!(file, "{} {}", ts, line).ok();
        }
    }
}

// Restart a stalled cloudflared. Unlike restart_tunnel_op this doesn't touch
// DNS or the tunnel config, which only need the Cloudflare API when nothing
// about them has changed, and the API may well be unreachable right now.
async fn restart_stalled_tunnel(name: String, account_name: String) {
    daemon::stop_daemon(&name, &account_name).await.ok();
    if let Err(e) = daemon::start_daemon(&name, &account_name).await {
        append_health_log(&[format!("{} restart failed: {}", name, e)]);
    }
}

// One health.log line (without the timestamp) for a probe result
fn health_log_line(r: &ProbeResult, verdict: &str) -> String {
    let ha = |v: Option<u64>| v.map_or("?".to_string(), |n| n.to_string());
    let status = if r.probe.is_ok() { "ok" } else { "fail" };
    format!(
        "{} {} {} ha={}->{}{}",
        r.name,
        status,
        r.probe.describe(),
        ha(r.ha_before),
        ha(r.ha_after),
        verdict
    )
}

// Check if a key event is a cancel key (Esc or Ctrl+C)
fn is_cancel_key(key: &crossterm::event::KeyEvent) -> bool {
    if key.kind == KeyEventKind::Release {
        return false;
    }
    key.code == KeyCode::Esc
        || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
}

// Standalone async operation: start a tunnel (doesn't borrow App)
async fn start_tunnel_op(
    name: String,
    account_name: String,
    tunnel: PersistentTunnel,
) -> Result<String> {
    // Ensure DNS record exists (recreates if manually deleted)
    let cfg = config::load_config()?;
    if let Some(acct) = cfg.accounts.iter().find(|a| a.name == account_name) {
        let client = cloudflare::Client::new(&acct.api_token);
        client
            .ensure_dns_record(&tunnel.zone_id, &tunnel.hostname, &tunnel.tunnel_id)
            .await?;
    }

    write_tunnel_config(&tunnel)?;
    daemon::install_daemon(&tunnel).await?;
    daemon::start_daemon(&name, &account_name).await?;

    let mut state = TunnelState::load()?;
    if let Some(t) = state.find_mut(&name) {
        t.enabled = true;
    }
    state.save()?;

    Ok(name)
}

// Standalone async operation: stop a tunnel
async fn stop_tunnel_op(name: String, account_name: String) -> Result<String> {
    daemon::stop_daemon(&name, &account_name).await?;

    let mut state = TunnelState::load()?;
    if let Some(t) = state.find_mut(&name) {
        t.enabled = false;
    }
    state.save()?;

    Ok(name)
}

// Standalone async operation: restart a tunnel
async fn restart_tunnel_op(
    name: String,
    account_name: String,
    tunnel: PersistentTunnel,
) -> Result<String> {
    daemon::stop_daemon(&name, &account_name).await.ok();

    // Ensure DNS record exists (recreates if manually deleted)
    let cfg = config::load_config()?;
    if let Some(acct) = cfg.accounts.iter().find(|a| a.name == account_name) {
        let client = cloudflare::Client::new(&acct.api_token);
        client
            .ensure_dns_record(&tunnel.zone_id, &tunnel.hostname, &tunnel.tunnel_id)
            .await?;
    }

    daemon::install_daemon(&tunnel).await?;
    daemon::start_daemon(&name, &account_name).await?;

    let mut state = TunnelState::load()?;
    if let Some(t) = state.find_mut(&name) {
        t.enabled = true;
    }
    state.save()?;

    Ok(name)
}

// Standalone async operation: create a new tunnel
async fn create_tunnel_op(
    name: String,
    target: String,
    zone: config::ZoneConfig,
    account: Account,
) -> Result<(String, PersistentTunnel)> {
    let client = cloudflare::Client::new(&account.api_token);

    let tunnel_name = format!("ytunnel-{}", name);
    let hostname = format!("{}.{}", name, zone.name);

    // Check if tunnel exists, create if not
    let (tunnel, _credentials_path) = match client
        .get_tunnel_by_name(&account.account_id, &tunnel_name)
        .await?
    {
        Some(t) => {
            let creds_path = t.credentials_path()?;
            if !creds_path.exists() {
                anyhow::bail!("Credentials missing for existing tunnel");
            }
            (t, creds_path)
        }
        None => {
            let result = client
                .create_tunnel(&account.account_id, &tunnel_name)
                .await?;
            (result.tunnel, result.credentials_path)
        }
    };

    // Ensure DNS record exists
    client
        .ensure_dns_record(&zone.id, &hostname, &tunnel.id)
        .await?;

    // Create persistent tunnel
    let persistent = PersistentTunnel {
        name: name.clone(),
        account_name: account.name.clone(),
        target,
        zone_id: zone.id,
        zone_name: zone.name,
        hostname,
        tunnel_id: tunnel.id,
        enabled: true,
        auto_start: false,
        metrics_port: None,
    };

    // Write tunnel config
    write_tunnel_config(&persistent)?;

    // Install daemon
    daemon::install_daemon(&persistent).await?;

    // Save to state
    let mut state = TunnelState::load()?;
    state.add(persistent.clone());
    state.save()?;

    // Start the daemon
    daemon::start_daemon(&name, &account.name).await?;

    Ok((name, persistent))
}

// Standalone async operation: import an ephemeral tunnel
async fn import_tunnel_op(
    name: String,
    target: String,
    zone: config::ZoneConfig,
    tunnel_id: String,
    account: Account,
) -> Result<String> {
    let client = cloudflare::Client::new(&account.api_token);
    let hostname = format!("{}.{}", name, zone.name);

    // Ensure DNS record exists
    client
        .ensure_dns_record(&zone.id, &hostname, &tunnel_id)
        .await?;

    // Create persistent tunnel
    let persistent = PersistentTunnel {
        name: name.clone(),
        account_name: account.name.clone(),
        target,
        zone_id: zone.id,
        zone_name: zone.name,
        hostname,
        tunnel_id,
        enabled: true,
        auto_start: false,
        metrics_port: None,
    };

    // Write tunnel config
    write_tunnel_config(&persistent)?;

    // Install daemon
    daemon::install_daemon(&persistent).await?;

    // Save to state
    let mut state = TunnelState::load()?;
    state.add(persistent);
    state.save()?;

    // Start the daemon
    daemon::start_daemon(&name, &account.name).await?;

    Ok(name)
}

// Standalone async operation: edit a tunnel
#[allow(clippy::too_many_arguments)]
async fn edit_tunnel_op(
    name: String,
    new_target: String,
    new_zone: config::ZoneConfig,
    original_zone_id: String,
    original_hostname: String,
    tunnel_id: String,
    was_running: bool,
    account: Account,
) -> Result<String> {
    let client = cloudflare::Client::new(&account.api_token);

    // Compute new hostname
    let new_hostname = format!("{}.{}", name, new_zone.name);
    let zone_changed = new_zone.id != original_zone_id;

    // If zone changed, handle DNS records
    if zone_changed {
        // Clear every record pointing at this tunnel before pointing the new
        // hostname at it, so moving zones can't strand the old CNAME
        let cleanup = client
            .delete_tunnel_dns_records(&account.zones, &tunnel_id)
            .await;
        if !cleanup.errors.is_empty() {
            anyhow::bail!(
                "Could not remove the old DNS record for {}: {}",
                original_hostname,
                cleanup.errors.join("; ")
            );
        }

        // Create new DNS record
        client
            .ensure_dns_record(&new_zone.id, &new_hostname, &tunnel_id)
            .await?;
    }

    // Update state
    let mut state = TunnelState::load()?;
    if let Some(tunnel) = state.find_mut(&name) {
        tunnel.target = new_target;
        tunnel.zone_id = new_zone.id;
        tunnel.zone_name = new_zone.name;
        tunnel.hostname = new_hostname;
    }
    state.save()?;

    // Regenerate config YAML
    if let Some(tunnel) = state.find(&name) {
        write_tunnel_config(tunnel)?;

        // Reinstall daemon with updated config
        daemon::install_daemon(tunnel).await?;

        // Restart daemon if it was running
        if was_running {
            daemon::start_daemon(&name, &account.name).await?;
        }
    }

    Ok(name)
}

// Report mouse clicks and the wheel, but not movement. crossterm's
// EnableMouseCapture also turns on all-motion tracking (?1003h), which would
// send an event, and so a redraw, for every mouse move over the window.
// ?1000h = button presses and wheel, ?1006h = SGR encoding (any column).
// DisableMouseCapture turns these off again.
struct EnableClickCapture;

impl crossterm::Command for EnableClickCapture {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b[?1000h\x1b[?1006h")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> std::io::Result<()> {
        crossterm::event::EnableMouseCapture.execute_winapi()
    }
}

// Handle a mouse event in Normal mode. A left click focuses the pane under
// the pointer (and selects the tunnel clicked on); the wheel scrolls the pane
// under the pointer. Returns true when the selected tunnel changed, so the
// caller can run the same health check as keyboard navigation.
fn handle_mouse(app: &mut App, mouse: MouseEvent) -> bool {
    let (col, row) = (mouse.column, mouse.row);
    let over = |area: ratatui::layout::Rect| area.contains((col, row).into());
    let tunnels = app.tunnels_area.get();
    let logs = app.logs_area.get();
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if over(tunnels) {
                app.focus = Focus::Tunnels;
                // Rows inside the border map one-to-one to tunnels
                if row > tunnels.y && row < tunnels.bottom().saturating_sub(1) {
                    return app.select_index((row - tunnels.y - 1) as usize);
                }
            } else if over(logs) {
                app.focus = Focus::Logs;
            }
            false
        }
        MouseEventKind::ScrollUp if over(logs) => {
            app.scroll_logs_up(3);
            false
        }
        MouseEventKind::ScrollDown if over(logs) => {
            app.scroll_logs_down(3);
            false
        }
        MouseEventKind::ScrollUp if over(tunnels) => app.select_previous(),
        MouseEventKind::ScrollDown if over(tunnels) => app.select_next(),
        _ => false,
    }
}

// Standalone async operation: delete a tunnel
async fn delete_tunnel_op(
    name: String,
    account_name: String,
    is_ephemeral: bool,
    tunnel_id: Option<String>,
    account: Option<Account>,
) -> Result<String> {
    if is_ephemeral {
        // Ephemeral tunnel: remove it from Cloudflare along with the CNAME that
        // `ytunnel run` created for it
        if let (Some(acct), Some(tid)) = (account, tunnel_id) {
            let client = cloudflare::Client::new(&acct.api_token);
            let cleanup = client.delete_tunnel_dns_records(&acct.zones, &tid).await;
            if !cleanup.errors.is_empty() {
                anyhow::bail!("{}", cleanup.errors.join("; "));
            }
            client.delete_tunnel(&acct.account_id, &tid).await.ok();

            // Remove credentials file if it exists
            let config_dir = crate::config::config_dir()?;
            let creds_path = config_dir.join(format!("{}.json", tid));
            std::fs::remove_file(&creds_path).ok();
        }
    } else {
        // Managed tunnel: full cleanup
        daemon::stop_daemon(&name, &account_name).await?;
        daemon::uninstall_daemon(&name, &account_name).await?;

        // Remove from state and get tunnel info
        let mut state = TunnelState::load()?;
        if let Some(tunnel) = state.remove(&name) {
            // Delete from Cloudflare
            if let Some(acct) = account {
                let client = cloudflare::Client::new(&acct.api_token);

                // Delete the DNS CNAME records, matched by what they point at
                // rather than a stored hostname that may be stale
                let cleanup = client
                    .delete_tunnel_dns_records(&acct.zones, &tunnel.tunnel_id)
                    .await;
                if !cleanup.errors.is_empty() {
                    anyhow::bail!("{}", cleanup.errors.join("; "));
                }

                client
                    .delete_tunnel(&acct.account_id, &tunnel.tunnel_id)
                    .await
                    .ok();
            }

            // Remove credentials file
            if let Ok(creds_path) = tunnel.credentials_path() {
                std::fs::remove_file(&creds_path).ok();
            }

            // Remove config file
            if let Ok(config_path) = tunnel.config_path() {
                std::fs::remove_file(&config_path).ok();
            }

            // Remove log file
            if let Ok(log_path) = tunnel.log_path() {
                std::fs::remove_file(&log_path).ok();
            }
        }
        state.save()?;
    }

    Ok(name)
}

// Parse an ephemeral tunnel's config file to extract hostname and target
fn parse_ephemeral_config(tunnel_id: &str) -> Option<(String, String)> {
    let config_dir = crate::config::config_dir().ok()?;
    let config_path = config_dir.join(format!("tunnel-{}.yml", tunnel_id));

    if !config_path.exists() {
        return None;
    }

    let content = std::fs::read_to_string(&config_path).ok()?;

    // Parse simple YAML - look for hostname and service lines
    // Format is:
    //   ingress:
    //     - hostname: example.com
    //       service: http://localhost:8080
    //     - service: http_status:404
    let mut hostname = None;
    let mut service = None;

    for line in content.lines() {
        // Strip leading whitespace and list marker
        let line = line.trim().trim_start_matches('-').trim();

        if line.starts_with("hostname:") {
            hostname = line.strip_prefix("hostname:").map(|s| s.trim().to_string());
        } else if line.starts_with("service:") {
            let svc = line.strip_prefix("service:").map(|s| s.trim().to_string());
            // Skip the fallback http_status:404 service, take first real service
            if let Some(ref s) = svc {
                if !s.contains("http_status") && service.is_none() {
                    service = svc;
                }
            }
        }
    }

    match (hostname, service) {
        (Some(h), Some(s)) => Some((h, s)),
        _ => None,
    }
}

// Message for an action attempted on a tunnel ytunnel doesn't own. `action` is
// a bare verb, e.g. "start" or "edit".
fn unmanaged_message(entry: &TunnelEntry, action: &str) -> String {
    match entry.kind {
        TunnelKind::Ephemeral => format!(
            "Cannot {} an ephemeral tunnel. Import it first with [m].",
            action
        ),
        TunnelKind::External => format!(
            "Cannot {} '{}' - it isn't managed by ytunnel.",
            action, entry.tunnel.name
        ),
        TunnelKind::Managed => String::new(),
    }
}

// Build the detail pane text for a tunnel ytunnel didn't create. There are no
// logs to read because there's no local cloudflared process behind it.
fn external_detail(entry: &TunnelEntry) -> Vec<String> {
    vec![
        "Not managed by ytunnel".to_string(),
        String::new(),
        format!("Name:      {}", entry.tunnel.name),
        format!("Tunnel ID: {}", entry.tunnel.tunnel_id),
        format!(
            "Status:    {} (reported by Cloudflare)",
            entry.cf_status.as_deref().unwrap_or("unknown")
        ),
        String::new(),
        "This tunnel exists on your Cloudflare account but wasn't created by".to_string(),
        "ytunnel, so there's no local config, credentials, or daemon for it.".to_string(),
        "Its cloudflared may be running on a different machine.".to_string(),
        String::new(),
        "ytunnel can't start, stop, edit, or delete it. Manage it from the".to_string(),
        "Cloudflare dashboard or with cloudflared on the machine running it.".to_string(),
    ]
}

// Which pane currently has keyboard focus in Normal mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Tunnels,
    Logs,
}

// Input mode for the TUI
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    AddName,
    AddTarget,
    AddZone,
    EditTarget,
    EditZone,
    Confirm,
    Help,
}

// Whether a tunnel is managed (persistent), ephemeral, or someone else's
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelKind {
    // Managed tunnel with launchd daemon
    Managed,
    // Ephemeral tunnel (created with `ytunnel run`, not in state)
    Ephemeral,
    // Exists on the Cloudflare account but wasn't created by ytunnel. Its
    // cloudflared may be running on a different machine entirely, so the only
    // thing we can do is show it.
    External,
}

impl TunnelKind {
    // Whether ytunnel owns this tunnel's lifecycle (daemon, config, DNS)
    pub fn is_managed(&self) -> bool {
        *self == TunnelKind::Managed
    }
}

// Health check status for a tunnel
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HealthStatus {
    #[default]
    Unknown,
    Healthy,
    Unhealthy,
    Checking,
}

// Animated spinner for async operations
#[derive(Debug, Clone, Default)]
pub struct Spinner {
    // Braille dots animation frames
    frames: Vec<char>,
    // Current frame index
    frame_idx: usize,
    // Message to display with spinner
    pub message: Option<String>,
}

impl Spinner {
    pub fn new() -> Self {
        Self {
            // Classic braille dots spinner
            frames: vec!['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'],
            frame_idx: 0,
            message: None,
        }
    }

    // Start the spinner with a message
    pub fn start(&mut self, message: &str) {
        self.message = Some(message.to_string());
        self.frame_idx = 0;
    }

    // Stop the spinner
    pub fn stop(&mut self) {
        self.message = None;
    }

    // Check if spinner is active
    pub fn is_active(&self) -> bool {
        self.message.is_some()
    }

    // Advance to next frame
    pub fn tick(&mut self) {
        if self.is_active() {
            self.frame_idx = (self.frame_idx + 1) % self.frames.len();
        }
    }

    // Get current display string (spinner char + message)
    pub fn display(&self) -> Option<String> {
        self.message
            .as_ref()
            .map(|msg| format!("{} {}", self.frames[self.frame_idx], msg))
    }
}

// Historical metrics for sparkline display
#[derive(Debug, Clone, Default)]
pub struct MetricsHistory {
    // Request counts over time (last 30 samples)
    pub request_samples: Vec<u64>,
    // Last known total requests (to calculate delta)
    pub last_total: u64,
}

impl MetricsHistory {
    const MAX_SAMPLES: usize = 30;

    // Record a new sample
    pub fn record(&mut self, total_requests: u64) {
        // Calculate delta since last sample
        let delta = if total_requests >= self.last_total {
            total_requests - self.last_total
        } else {
            // Counter reset, just use total
            total_requests
        };

        self.request_samples.push(delta);

        // Keep only last N samples
        if self.request_samples.len() > Self::MAX_SAMPLES {
            self.request_samples.remove(0);
        }

        self.last_total = total_requests;
    }

    // Generate sparkline string using Unicode blocks
    pub fn sparkline(&self) -> String {
        if self.request_samples.is_empty() {
            return String::new();
        }

        let blocks = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let max = *self.request_samples.iter().max().unwrap_or(&1).max(&1);

        self.request_samples
            .iter()
            .map(|&val| {
                let idx = if max > 0 {
                    ((val as f64 / max as f64) * 7.0).round() as usize
                } else {
                    0
                };
                blocks[idx.min(7)]
            })
            .collect()
    }
}

// A tunnel entry with its runtime status
#[derive(Debug, Clone)]
pub struct TunnelEntry {
    pub tunnel: PersistentTunnel,
    pub status: TunnelStatus,
    pub kind: TunnelKind,
    pub metrics: Option<TunnelMetrics>,
    pub metrics_history: MetricsHistory,
    pub health: HealthStatus,
    // Cloudflare's reported status, only set for External tunnels where it's
    // the only thing we know about them
    pub cf_status: Option<String>,
}

// Application state
pub struct App {
    // Current input mode
    pub input_mode: InputMode,
    // List of tunnels with status
    pub tunnels: Vec<TunnelEntry>,
    // Currently selected tunnel index
    pub selected: usize,
    // Per-tunnel byte-offset log tails (keyed by tunnel name)
    pub log_tails: HashMap<String, crate::tui::log_tail::LogTail>,
    // Lines scrolled up from the newest one. 0 = at the bottom.
    pub log_scroll: usize,
    // False once the user scrolls up: new lines then keep the view still
    // instead of pulling it down. End (or scrolling back down) resumes.
    pub log_follow: bool,
    // Written by the renderer each frame: the largest useful log_scroll for
    // the current pane size, and the pane's height in rows (for paging)
    pub log_max_scroll: std::cell::Cell<usize>,
    pub log_page: std::cell::Cell<usize>,
    // Where the tunnel list and log pane were last drawn, for mouse clicks
    pub tunnels_area: std::cell::Cell<ratatui::layout::Rect>,
    pub logs_area: std::cell::Cell<ratatui::layout::Rect>,
    // Input buffer for add dialog
    pub input: String,
    // Temporary storage for new tunnel name during add flow
    pub new_tunnel_name: Option<String>,
    // Temporary storage for new tunnel target during add flow
    pub new_tunnel_target: Option<String>,
    // Available zones for selection
    pub zones: Vec<config::ZoneConfig>,
    // Selected zone index during add flow
    pub zone_selected: usize,
    // Confirmation message
    pub confirm_message: Option<String>,
    // Action to perform on confirmation
    pub pending_action: Option<PendingAction>,
    // Status message to display
    pub status_message: Option<String>,
    // Should quit
    pub should_quit: bool,
    // Config loaded
    pub config: Option<config::Config>,
    // Whether we're importing (vs adding) a tunnel
    pub is_importing: bool,
    // Available accounts
    pub accounts: Vec<Account>,
    // Selected account index
    pub selected_account_idx: usize,
    // Name of tunnel being edited (for edit flow)
    pub editing_tunnel_name: Option<String>,
    // Original zone ID (for DNS cleanup if zone changes during edit)
    pub original_zone_id: Option<String>,
    // Original hostname (for DNS cleanup if zone changes during edit)
    pub original_hostname: Option<String>,
    // Spinner for async operations
    pub spinner: Spinner,
    // Demo mode flag (synthetic data, no real API calls)
    pub demo: bool,
    // What Cloudflare last told us was on each account, keyed by account name.
    // Cached so a reload never waits on the network to draw the local tunnels.
    discovered: HashMap<String, Vec<cloudflare::Tunnel>>,
    // When each account's discovery last completed
    discovery_at: HashMap<String, Instant>,
    // Accounts with a discovery request currently running
    discovery_in_flight: HashSet<String>,
    // Background discovery results arrive here
    discovery_tx: mpsc::UnboundedSender<DiscoveryResult>,
    discovery_rx: mpsc::UnboundedReceiver<DiscoveryResult>,
    // Counted failed health probes in a row per tunnel name. Cleared by a
    // success. Failures while the tunnel is reconnecting aren't counted.
    health_fails: HashMap<String, u32>,
    // When each tunnel's current run of failed probes began, counted or not
    failing_since: HashMap<String, Instant>,
    // When each tunnel was last seen with fewer than HA_NORMAL connections
    ha_short_at: HashMap<String, Instant>,
    // Consecutive periodic rounds in which no tunnel answered at all
    offline_rounds: u32,
    // When each tunnel's probes started reading zero edge connections
    ha_zero_since: HashMap<String, Instant>,
    // When ytunnel last restarted each tunnel's stalled cloudflared
    last_restart: HashMap<String, Instant>,
    // Tunnels with a health probe currently running
    health_in_flight: HashSet<String>,
    // Background health probe results arrive here
    health_tx: mpsc::UnboundedSender<HealthRound>,
    health_rx: mpsc::UnboundedReceiver<HealthRound>,
    // Which pane has keyboard focus in Normal mode.
    pub focus: Focus,
}

// Outcome of one background query to Cloudflare for an account's tunnels
struct DiscoveryResult {
    account_name: String,
    tunnels: Result<Vec<cloudflare::Tunnel>>,
}

// One tunnel's probe, with cloudflared's connection count read just before
// and just after it (None if the metrics endpoint didn't answer)
struct ProbeResult {
    name: String,
    probe: Probe,
    ha_before: Option<u64>,
    ha_after: Option<u64>,
    // How long ago cloudflared last wrote to its log, read after the probe
    log_quiet: Option<Duration>,
}

// Outcome of one batch of health probes, keyed by tunnel name since the
// tunnel list can change while the probes run
struct HealthRound {
    results: Vec<ProbeResult>,
    // Started by the user (h, or selecting an unchecked tunnel) rather than
    // the 30-second timer
    manual: bool,
}

// Actions that require confirmation
#[derive(Debug, Clone)]
pub enum PendingAction {
    Delete(String),
}

impl App {
    pub fn new(initial_account: Option<&str>) -> Self {
        // Try to load config and determine initial account index
        let (config, accounts, selected_account_idx) = if let Ok(cfg) = config::load_config() {
            let accounts = cfg.accounts.clone();
            let idx = if let Some(name) = initial_account {
                accounts.iter().position(|a| a.name == name).unwrap_or(0)
            } else {
                accounts
                    .iter()
                    .position(|a| a.name == cfg.selected_account)
                    .unwrap_or(0)
            };
            (Some(cfg), accounts, idx)
        } else {
            (None, Vec::new(), 0)
        };

        let (discovery_tx, discovery_rx) = mpsc::unbounded_channel();
        let (health_tx, health_rx) = mpsc::unbounded_channel();

        Self {
            input_mode: InputMode::Normal,
            tunnels: Vec::new(),
            selected: 0,
            log_tails: HashMap::new(),
            log_scroll: 0,
            log_follow: true,
            log_max_scroll: std::cell::Cell::new(0),
            log_page: std::cell::Cell::new(10),
            tunnels_area: std::cell::Cell::new(ratatui::layout::Rect::default()),
            logs_area: std::cell::Cell::new(ratatui::layout::Rect::default()),
            input: String::new(),
            new_tunnel_name: None,
            new_tunnel_target: None,
            zones: Vec::new(),
            zone_selected: 0,
            confirm_message: None,
            pending_action: None,
            status_message: None,
            should_quit: false,
            config,
            is_importing: false,
            accounts,
            selected_account_idx,
            editing_tunnel_name: None,
            original_zone_id: None,
            original_hostname: None,
            spinner: Spinner::new(),
            demo: false,
            discovered: HashMap::new(),
            discovery_at: HashMap::new(),
            discovery_in_flight: HashSet::new(),
            discovery_tx,
            discovery_rx,
            health_fails: HashMap::new(),
            failing_since: HashMap::new(),
            ha_short_at: HashMap::new(),
            offline_rounds: 0,
            ha_zero_since: HashMap::new(),
            last_restart: HashMap::new(),
            health_in_flight: HashSet::new(),
            health_tx,
            health_rx,
            focus: Focus::Tunnels,
        }
    }

    // Create an App pre-loaded with synthetic demo data
    pub fn new_demo() -> Self {
        let demo_account = Account {
            name: "demo".to_string(),
            api_token: String::new(),
            account_id: String::new(),
            default_zone_id: "zone-1".to_string(),
            default_zone_name: "example.com".to_string(),
            zones: vec![
                config::ZoneConfig {
                    id: "zone-1".to_string(),
                    name: "example.com".to_string(),
                },
                config::ZoneConfig {
                    id: "zone-2".to_string(),
                    name: "dev.example.com".to_string(),
                },
            ],
        };

        let (discovery_tx, discovery_rx) = mpsc::unbounded_channel();
        let (health_tx, health_rx) = mpsc::unbounded_channel();

        Self {
            input_mode: InputMode::Normal,
            tunnels: Vec::new(),
            selected: 0,
            log_tails: HashMap::new(),
            log_scroll: 0,
            log_follow: true,
            log_max_scroll: std::cell::Cell::new(0),
            log_page: std::cell::Cell::new(10),
            tunnels_area: std::cell::Cell::new(ratatui::layout::Rect::default()),
            logs_area: std::cell::Cell::new(ratatui::layout::Rect::default()),
            input: String::new(),
            new_tunnel_name: None,
            new_tunnel_target: None,
            zones: demo_account.zones.clone(),
            zone_selected: 0,
            confirm_message: None,
            pending_action: None,
            status_message: None,
            should_quit: false,
            config: None,
            is_importing: false,
            accounts: vec![demo_account],
            selected_account_idx: 0,
            editing_tunnel_name: None,
            original_zone_id: None,
            original_hostname: None,
            spinner: Spinner::new(),
            demo: true,
            discovered: HashMap::new(),
            discovery_at: HashMap::new(),
            discovery_in_flight: HashSet::new(),
            discovery_tx,
            discovery_rx,
            health_fails: HashMap::new(),
            failing_since: HashMap::new(),
            ha_short_at: HashMap::new(),
            offline_rounds: 0,
            ha_zero_since: HashMap::new(),
            last_restart: HashMap::new(),
            health_in_flight: HashSet::new(),
            health_tx,
            health_rx,
            focus: Focus::Tunnels,
        }
    }

    // Load synthetic tunnels for demo mode
    pub fn load_demo_tunnels(&mut self) {
        let tunnels_spec: Vec<(
            &str,
            TunnelStatus,
            TunnelKind,
            HealthStatus,
            bool,
            &str,
            &str,
        )> = vec![
            (
                "webapp",
                TunnelStatus::Running,
                TunnelKind::Managed,
                HealthStatus::Healthy,
                true,
                "localhost:3000",
                "example.com",
            ),
            (
                "api",
                TunnelStatus::Running,
                TunnelKind::Managed,
                HealthStatus::Healthy,
                true,
                "localhost:8080",
                "example.com",
            ),
            (
                "staging",
                TunnelStatus::Running,
                TunnelKind::Managed,
                HealthStatus::Unhealthy,
                false,
                "localhost:3001",
                "dev.example.com",
            ),
            (
                "docs",
                TunnelStatus::Running,
                TunnelKind::Managed,
                HealthStatus::Healthy,
                false,
                "localhost:4000",
                "example.com",
            ),
            (
                "backend",
                TunnelStatus::Stopped,
                TunnelKind::Managed,
                HealthStatus::Unknown,
                false,
                "localhost:9000",
                "example.com",
            ),
            (
                "preview-k8f2x",
                TunnelStatus::Running,
                TunnelKind::Ephemeral,
                HealthStatus::Unknown,
                false,
                "localhost:5173",
                "dev.example.com",
            ),
            (
                "homeserver",
                TunnelStatus::Running,
                TunnelKind::External,
                HealthStatus::Unknown,
                false,
                "",
                "example.com",
            ),
        ];

        let mut rng = rand::rng();

        for (name, status, kind, health, auto_start, target, zone_name) in tunnels_spec {
            // We don't know an external tunnel's hostname, it lives in a config
            // file on whatever machine is actually running cloudflared
            let hostname = if kind == TunnelKind::External {
                String::new()
            } else {
                format!("{}.{}", name, zone_name)
            };
            let tunnel = PersistentTunnel {
                name: name.to_string(),
                account_name: "demo".to_string(),
                target: target.to_string(),
                zone_id: if zone_name == "example.com" {
                    "zone-1"
                } else {
                    "zone-2"
                }
                .to_string(),
                zone_name: zone_name.to_string(),
                hostname,
                tunnel_id: format!("demo-{}", name),
                enabled: status == TunnelStatus::Running,
                auto_start,
                metrics_port: None,
            };

            // Build pre-seeded metrics for running managed tunnels
            let (metrics, metrics_history) =
                if status == TunnelStatus::Running && kind == TunnelKind::Managed {
                    let (total, errors, concurrent, ha, codes, locations, samples) = match name {
                        "webapp" => (
                            12847u64,
                            23u64,
                            8u64,
                            4u64,
                            vec![(200u16, 11500u64), (301, 420), (404, 85), (500, 23)],
                            vec!["dfw08", "den01", "iad02", "lax01"],
                            vec![
                                45, 52, 38, 61, 55, 48, 72, 65, 43, 58, 51, 67, 44, 53, 60, 47, 56,
                                42, 63, 50,
                            ],
                        ),
                        "api" => (
                            5432,
                            7,
                            3,
                            4,
                            vec![(200, 4800), (201, 320), (400, 52), (404, 30), (500, 7)],
                            vec!["dfw08", "den01", "iad02", "lax01"],
                            vec![
                                20, 18, 25, 22, 15, 28, 19, 24, 17, 21, 26, 14, 23, 20, 27, 16, 22,
                                25, 18, 24,
                            ],
                        ),
                        "staging" => (
                            342,
                            41,
                            1,
                            2,
                            vec![(200, 280), (404, 15), (502, 35), (503, 6)],
                            vec!["dfw08", "den01"],
                            vec![3, 5, 2, 4, 1, 6, 2, 3, 5, 1, 4, 2, 3, 5, 2, 4, 1, 6, 3, 2],
                        ),
                        "docs" => (
                            89,
                            0,
                            0,
                            4,
                            vec![(200, 82), (304, 7)],
                            vec!["dfw08", "den01", "iad02", "lax01"],
                            vec![1, 0, 2, 1, 0, 1, 0, 0, 1, 2, 0, 1, 0, 1, 0, 0, 1, 0, 2, 1],
                        ),
                        _ => (0, 0, 0, 0, vec![], vec![], vec![]),
                    };

                    let mut response_codes = HashMap::new();
                    for (code, count) in codes {
                        response_codes.insert(code, count);
                    }

                    let m = TunnelMetrics {
                        total_requests: total,
                        request_errors: errors,
                        concurrent_requests: concurrent,
                        ha_connections: ha,
                        response_codes,
                        edge_locations: locations.into_iter().map(|s| s.to_string()).collect(),
                        available: true,
                    };

                    let mut history = MetricsHistory {
                        last_total: total.saturating_sub(samples.iter().sum::<u64>()),
                        ..Default::default()
                    };
                    for &s in &samples {
                        // Manually push samples (not using record() to avoid delta math on seeded data)
                        history.request_samples.push(s + rng.random_range(0u64..3));
                    }

                    (Some(m), history)
                } else {
                    (None, MetricsHistory::default())
                };

            self.tunnels.push(TunnelEntry {
                tunnel,
                status,
                kind,
                metrics,
                metrics_history,
                health,
                cf_status: if kind == TunnelKind::External {
                    Some("healthy".to_string())
                } else {
                    None
                },
            });
        }

        self.refresh_demo_logs();
    }

    // Generate cloudflared-style log lines for demo tunnels (writes into log_tails)
    fn refresh_demo_logs(&mut self) {
        let lines: Vec<String> = if let Some(entry) = self.tunnels.get(self.selected) {
            match entry.kind {
                TunnelKind::Ephemeral => vec![
                    "Ephemeral tunnel (created with `ytunnel run`)".to_string(),
                    String::new(),
                    format!("Hostname: {}", entry.tunnel.hostname),
                    format!("Target:   {}", entry.tunnel.target),
                    format!("Zone:     {}", entry.tunnel.zone_name),
                    String::new(),
                    "[demo mode] Press [m] to import as managed tunnel".to_string(),
                    "[demo mode] Press [d] to delete from Cloudflare".to_string(),
                ],
                TunnelKind::External => external_detail(entry),
                TunnelKind::Managed => match entry.status {
                    TunnelStatus::Running => {
                        let name = entry.tunnel.name.clone();
                        let hostname = entry.tunnel.hostname.clone();
                        let target = entry.tunnel.target.clone();
                        vec![
                            format!("INF Starting tunnel tunnelID=demo-{}", name),
                            "INF Version 2024.12.2".to_string(),
                            format!("INF ICMP proxy will use {}:0 as source for both IPv4 and IPv6", target.split(':').next().unwrap_or("localhost")),
                            "INF Starting metrics server on 127.0.0.1:20241".to_string(),
                            "INF Registered tunnel connection connIndex=0 connection=demo-conn-0 event=0 ip=198.41.192.77 location=dfw08 protocol=quic".to_string(),
                            "INF Registered tunnel connection connIndex=1 connection=demo-conn-1 event=0 ip=198.41.200.33 location=den01 protocol=quic".to_string(),
                            "INF Registered tunnel connection connIndex=2 connection=demo-conn-2 event=0 ip=198.41.200.13 location=iad02 protocol=quic".to_string(),
                            "INF Registered tunnel connection connIndex=3 connection=demo-conn-3 event=0 ip=198.41.192.47 location=lax01 protocol=quic".to_string(),
                            format!("INF Updated tunnel route dns={} tunnelID=demo-{}", hostname, name),
                            "INF Connection established connIndex=0 connection=demo-conn-0 location=dfw08".to_string(),
                            String::new(),
                            format!("INF GET {} 200 12ms", hostname),
                            format!("INF GET {} 200 8ms", hostname),
                            format!("INF POST {}/api/data 201 45ms", hostname),
                            format!("INF GET {} 200 6ms", hostname),
                        ]
                    }
                    TunnelStatus::Stopped => {
                        let name = entry.tunnel.name.clone();
                        vec![
                            format!("INF Starting tunnel tunnelID=demo-{}", name),
                            "INF Registered tunnel connection connIndex=0 location=dfw08"
                                .to_string(),
                            "INF Registered tunnel connection connIndex=1 location=den01"
                                .to_string(),
                            String::new(),
                            "INF Initiating graceful shutdown due to signal".to_string(),
                            "INF Quitting...".to_string(),
                            "INF Unregistered tunnel connection connIndex=1".to_string(),
                            "INF Unregistered tunnel connection connIndex=0".to_string(),
                        ]
                    }
                    TunnelStatus::Error => vec![
                        "ERR Unable to establish connection".to_string(),
                        "ERR Retrying in 5s...".to_string(),
                    ],
                },
            }
        } else {
            return;
        };

        // Demo lines go in a placeholder tail so render_logs can read them
        if let Some(entry) = self.tunnels.get(self.selected) {
            self.log_tails.insert(
                entry.tunnel.name.clone(),
                crate::tui::log_tail::LogTail::placeholder(lines),
            );
        }
    }

    // Randomly increment demo metrics for sparkline animation
    fn refresh_demo_metrics(&mut self) {
        let mut rng = rand::rng();

        for entry in &mut self.tunnels {
            if entry.kind != TunnelKind::Managed || entry.status != TunnelStatus::Running {
                continue;
            }

            if let Some(ref mut m) = entry.metrics {
                // Increment based on tunnel traffic profile
                let (req_delta, err_chance) = match entry.tunnel.name.as_str() {
                    "webapp" => (rng.random_range(30u64..80), 0.02),
                    "api" => (rng.random_range(10u64..35), 0.01),
                    "staging" => (rng.random_range(1u64..8), 0.15),
                    "docs" => (rng.random_range(0u64..3), 0.0),
                    _ => (0, 0.0),
                };

                m.total_requests += req_delta;
                if rng.random_range(0.0f64..1.0) < err_chance {
                    m.request_errors += 1;
                }
                m.concurrent_requests = rng.random_range(0u64..=req_delta.min(12));

                // Record to history for sparkline
                entry.metrics_history.request_samples.push(req_delta);
                if entry.metrics_history.request_samples.len() > MetricsHistory::MAX_SAMPLES {
                    entry.metrics_history.request_samples.remove(0);
                }
                entry.metrics_history.last_total = m.total_requests;
            }
        }
    }

    // Guard for demo mode: returns true (and sets status) if in demo mode
    fn demo_guard(&mut self) -> bool {
        if self.demo {
            self.status_message = Some("Demo mode — actions disabled".to_string());
            true
        } else {
            false
        }
    }

    // Get the current account name
    pub fn current_account_name(&self) -> &str {
        self.accounts
            .get(self.selected_account_idx)
            .map(|a| a.name.as_str())
            .unwrap_or("default")
    }

    // Get the current account
    pub fn current_account(&self) -> Option<&Account> {
        self.accounts.get(self.selected_account_idx)
    }

    // Switch to the next account
    pub fn next_account(&mut self) {
        if !self.accounts.is_empty() {
            self.selected_account_idx = (self.selected_account_idx + 1) % self.accounts.len();
            self.status_message = Some(format!(
                "Switched to account: {}",
                self.current_account_name()
            ));
        }
    }

    // Load tunnels and their statuses from local state. Cloudflare discovery
    // runs in the background, so this never blocks on the network.
    pub async fn load_tunnels(&mut self) -> Result<()> {
        self.load_tunnels_inner(false).await
    }

    // Same, but always re-query Cloudflare even if the cache is still fresh
    pub async fn reload_tunnels(&mut self) -> Result<()> {
        self.load_tunnels_inner(true).await
    }

    async fn load_tunnels_inner(&mut self, force: bool) -> Result<()> {
        // Load config
        self.config = config::load_config().ok();
        if let Some(ref cfg) = self.config {
            self.accounts = cfg.accounts.clone();
            // Update zones from current account
            if let Some(acct) = self.current_account() {
                self.zones = acct.zones.clone();
            }
        }

        // Get current account name for filtering
        let current_account_name = self.current_account_name().to_string();

        // Load tunnel state with migration (assigns empty account_name to first account,
        // since that's typically the original account before multi-account was added)
        let first_account = self
            .accounts
            .first()
            .map(|a| a.name.as_str())
            .unwrap_or(&current_account_name);
        let state = TunnelState::load_and_migrate(first_account)?;
        // Only get tunnels for the current account
        let managed_tunnels: Vec<_> = state.tunnels_for_account(&current_account_name);
        let managed_names: std::collections::HashSet<String> =
            managed_tunnels.iter().map(|t| t.name.clone()).collect();
        let managed_ids: std::collections::HashSet<String> = managed_tunnels
            .iter()
            .map(|t| t.tunnel_id.clone())
            .collect();

        // Get status for each managed tunnel
        let mut entries = Vec::new();
        for tunnel in managed_tunnels.into_iter().cloned() {
            let status = daemon::get_daemon_status(&tunnel).await;
            // Fetch metrics for running tunnels
            let (metrics, mut history) = if status == TunnelStatus::Running {
                let m = TunnelMetrics::fetch(&tunnel.metrics_url()).await;
                if m.available {
                    let mut h = MetricsHistory::default();
                    h.record(m.total_requests);
                    (Some(m), h)
                } else {
                    (None, MetricsHistory::default())
                }
            } else {
                (None, MetricsHistory::default())
            };

            // Preserve existing history and health if we have it
            let mut health = HealthStatus::Unknown;
            if let Some(existing) = self.tunnels.iter().find(|e| e.tunnel.name == tunnel.name) {
                history = existing.metrics_history.clone();
                health = existing.health;
                if let Some(ref m) = metrics {
                    history.record(m.total_requests);
                }
            }

            entries.push(TunnelEntry {
                tunnel,
                status,
                kind: TunnelKind::Managed,
                metrics,
                metrics_history: history,
                health,
                cf_status: None,
            });
        }

        // Append whatever Cloudflare last told us about, from cache. The API
        // call itself runs in the background so it never delays this render.
        entries.extend(self.derive_discovered(&current_account_name, &managed_names, &managed_ids));

        self.tunnels = entries;

        // Ensure selected index is valid
        if self.selected >= self.tunnels.len() && !self.tunnels.is_empty() {
            self.selected = self.tunnels.len() - 1;
        }

        // Load logs for selected tunnel
        self.refresh_logs();

        self.spawn_discovery(force);

        Ok(())
    }

    // Turn cached Cloudflare results into entries for tunnels we aren't already
    // showing: ephemeral ones (ytunnel-* with no state) and everything else,
    // which ytunnel didn't create at all
    fn derive_discovered(
        &self,
        account_name: &str,
        managed_names: &HashSet<String>,
        managed_ids: &HashSet<String>,
    ) -> Vec<TunnelEntry> {
        let Some(cf_tunnels) = self.discovered.get(account_name) else {
            return Vec::new();
        };
        let zones = self
            .current_account()
            .map(|a| a.zones.clone())
            .unwrap_or_default();

        let mut entries = Vec::new();
        for cf_tunnel in cf_tunnels {
            // Skip deleted tunnels and anything already shown as managed
            if cf_tunnel.deleted_at.is_some() || managed_ids.contains(&cf_tunnel.id) {
                continue;
            }

            // Anything without the ytunnel- prefix was created outside of
            // ytunnel, so we have no local config, credentials, or daemon for
            // it. Show it read-only rather than pretending it isn't there.
            let Some(short_name) = cf_tunnel.name.strip_prefix("ytunnel-") else {
                entries.push(TunnelEntry {
                    tunnel: PersistentTunnel {
                        name: cf_tunnel.name.clone(),
                        account_name: account_name.to_string(),
                        target: String::new(),
                        zone_id: String::new(),
                        zone_name: String::new(),
                        hostname: String::new(),
                        tunnel_id: cf_tunnel.id.clone(),
                        enabled: false,
                        auto_start: false,
                        metrics_port: None,
                    },
                    // Cloudflare's own view is the only status we have
                    status: if cf_tunnel.is_connected() {
                        TunnelStatus::Running
                    } else {
                        TunnelStatus::Stopped
                    },
                    kind: TunnelKind::External,
                    metrics: None,
                    metrics_history: MetricsHistory::default(),
                    health: HealthStatus::Unknown,
                    cf_status: Some(cf_tunnel.status_label().to_string()),
                });
                continue;
            };

            // Skip if already managed under its short name
            if managed_names.contains(short_name) {
                continue;
            }

            // This is an ephemeral tunnel - try to read its config file
            let (hostname, target) = parse_ephemeral_config(&cf_tunnel.id)
                .unwrap_or_else(|| (short_name.to_string(), "unknown".to_string()));

            // Try to determine the zone from the hostname
            let (zone_id, zone_name) = if hostname.contains('.') {
                zones
                    .iter()
                    .find(|z| hostname.ends_with(&z.name))
                    .map(|z| (z.id.clone(), z.name.clone()))
                    .unwrap_or_default()
            } else {
                (String::new(), String::new())
            };

            // Check if config file exists (means tunnel is actively running)
            let config_exists = crate::config::config_dir()
                .ok()
                .map(|d| d.join(format!("tunnel-{}.yml", cf_tunnel.id)).exists())
                .unwrap_or(false);

            entries.push(TunnelEntry {
                tunnel: PersistentTunnel {
                    name: short_name.to_string(),
                    account_name: account_name.to_string(),
                    target,
                    zone_id,
                    zone_name,
                    hostname,
                    tunnel_id: cf_tunnel.id.clone(),
                    enabled: false,
                    auto_start: false,
                    metrics_port: None,
                },
                status: if config_exists {
                    TunnelStatus::Running
                } else {
                    TunnelStatus::Stopped
                },
                kind: TunnelKind::Ephemeral,
                metrics: None,
                metrics_history: MetricsHistory::default(),
                health: HealthStatus::Unknown,
                cf_status: None,
            });
        }

        entries
    }

    // Kick off a background query to Cloudflare for the current account unless
    // one is already running or the cached result is still fresh
    fn spawn_discovery(&mut self, force: bool) {
        if self.demo {
            return;
        }

        let Some(acct) = self.current_account().cloned() else {
            return;
        };

        if self.discovery_in_flight.contains(&acct.name) {
            return;
        }

        if !force {
            let fresh = self
                .discovery_at
                .get(&acct.name)
                .map(|t| t.elapsed() < DISCOVERY_TTL)
                .unwrap_or(false);
            if fresh {
                return;
            }
        }

        self.discovery_in_flight.insert(acct.name.clone());
        let tx = self.discovery_tx.clone();

        tokio::spawn(async move {
            let client = cloudflare::Client::new(&acct.api_token);
            let tunnels = client.list_tunnels(&acct.account_id).await;
            // A send failure just means the TUI exited first
            tx.send(DiscoveryResult {
                account_name: acct.name,
                tunnels,
            })
            .ok();
        });
    }

    // Drain any finished background discoveries. Returns true if the tunnel
    // list changed and the UI should redraw.
    pub fn poll_discovery(&mut self) -> bool {
        let mut changed = false;

        while let Ok(result) = self.discovery_rx.try_recv() {
            self.discovery_in_flight.remove(&result.account_name);

            match result.tunnels {
                Ok(tunnels) => {
                    self.discovery_at
                        .insert(result.account_name.clone(), Instant::now());
                    self.discovered.insert(result.account_name, tunnels);
                    changed = true;
                }
                Err(e) => {
                    // Keep any previous result rather than blanking the list
                    self.status_message =
                        Some(format!("Could not reach Cloudflare to list tunnels: {}", e));
                }
            }
        }

        if changed {
            self.rebuild_discovered_entries();
        }

        changed
    }

    // Swap the non-managed entries for freshly derived ones, leaving managed
    // tunnels (and their metrics history) untouched
    fn rebuild_discovered_entries(&mut self) {
        let account_name = self.current_account_name().to_string();
        let selected_name = self
            .tunnels
            .get(self.selected)
            .map(|e| e.tunnel.name.clone());

        self.tunnels.retain(|e| e.kind.is_managed());

        let managed_names: HashSet<String> =
            self.tunnels.iter().map(|e| e.tunnel.name.clone()).collect();
        let managed_ids: HashSet<String> = self
            .tunnels
            .iter()
            .map(|e| e.tunnel.tunnel_id.clone())
            .collect();

        let discovered = self.derive_discovered(&account_name, &managed_names, &managed_ids);
        self.tunnels.extend(discovered);

        // Keep the cursor on whatever the user had selected
        if let Some(name) = selected_name {
            if let Some(pos) = self.tunnels.iter().position(|e| e.tunnel.name == name) {
                self.selected = pos;
            }
        }
        if self.selected >= self.tunnels.len() && !self.tunnels.is_empty() {
            self.selected = self.tunnels.len() - 1;
        }

        self.refresh_logs();
    }

    // Refresh logs for the selected tunnel
    pub fn refresh_logs(&mut self) {
        if self.demo {
            self.refresh_demo_logs();
            return;
        }
        let Some(entry) = self.tunnels.get(self.selected) else {
            return;
        };
        let name = entry.tunnel.name.clone();
        // Ephemeral and external tunnels have no log file; show their details
        // in the panel instead, through a placeholder tail like demo mode does
        let info = match entry.kind {
            TunnelKind::Managed => None,
            TunnelKind::Ephemeral => {
                let has_config =
                    entry.tunnel.target != "unknown" && !entry.tunnel.target.is_empty();
                Some(if has_config {
                    vec![
                        "Ephemeral tunnel (created with `ytunnel run`)".to_string(),
                        String::new(),
                        format!("Hostname: {}", entry.tunnel.hostname),
                        format!("Target:   {}", entry.tunnel.target),
                        if !entry.tunnel.zone_name.is_empty() {
                            format!("Zone:     {}", entry.tunnel.zone_name)
                        } else {
                            "Zone:     (will prompt)".to_string()
                        },
                        String::new(),
                        "Press [m] to import as managed tunnel".to_string(),
                        "Press [d] to delete from Cloudflare".to_string(),
                    ]
                } else {
                    vec![
                        "Ephemeral tunnel (created with `ytunnel run`)".to_string(),
                        String::new(),
                        "Config not found - tunnel may not be running.".to_string(),
                        String::new(),
                        "Press [m] to import (will prompt for target)".to_string(),
                        "Press [d] to delete from Cloudflare".to_string(),
                    ]
                })
            }
            TunnelKind::External => Some(external_detail(entry)),
        };
        if let Some(lines) = info {
            self.log_tails
                .insert(name, crate::tui::log_tail::LogTail::placeholder(lines));
            return;
        }
        if let Ok(path) = entry.tunnel.log_path() {
            self.refresh_file_tail(name, path);
        }
    }

    // Read new lines from a managed tunnel's log file into its tail
    pub(crate) fn refresh_file_tail(&mut self, name: String, path: std::path::PathBuf) {
        // Replace the tail if it isn't reading this file, e.g. a placeholder
        // left from when this tunnel was ephemeral and has just been imported
        let tail = self
            .log_tails
            .entry(name)
            .and_modify(|t| {
                if !t.is_file_tail_for(&path) {
                    *t = crate::tui::log_tail::LogTail::new(path.clone(), LOG_LINES);
                }
            })
            .or_insert_with(|| crate::tui::log_tail::LogTail::new(path.clone(), LOG_LINES));
        let new_lines = tail.refresh();
        // Scrolled up: move the offset by what arrived so the same lines stay
        // in view (the renderer clamps it if they've left the buffer)
        if !self.log_follow {
            self.log_scroll = self.log_scroll.saturating_add(new_lines);
        }
    }

    // Refresh metrics for the selected tunnel
    pub async fn refresh_metrics(&mut self) {
        if self.demo {
            self.refresh_demo_metrics();
            return;
        }
        if let Some(entry) = self.tunnels.get_mut(self.selected) {
            if entry.kind == TunnelKind::Managed && entry.status == TunnelStatus::Running {
                let metrics = TunnelMetrics::fetch(&entry.tunnel.metrics_url()).await;
                if metrics.available {
                    // The selected tunnel gets a connection count every 5
                    // seconds, which catches short reconnects between probes
                    if metrics.ha_connections < HA_NORMAL {
                        self.ha_short_at
                            .insert(entry.tunnel.name.clone(), Instant::now());
                    }
                    entry.metrics_history.record(metrics.total_requests);
                    entry.metrics = Some(metrics);
                } else {
                    entry.metrics = None;
                }
            }
        }
    }

    // Check health of the selected tunnel (h, or selecting an unchecked one)
    pub fn check_health(&mut self) {
        if self.demo {
            return;
        }
        let Some(entry) = self.tunnels.get_mut(self.selected) else {
            return;
        };

        // No hostname means nothing to probe (external tunnels)
        if entry.tunnel.hostname.is_empty() {
            entry.health = HealthStatus::Unknown;
            self.status_message = Some(unmanaged_message(entry, "health check"));
            return;
        }

        if entry.status != TunnelStatus::Running {
            entry.health = HealthStatus::Unknown;
            let name = entry.tunnel.name.clone();
            self.health_fails.remove(&name);
            self.failing_since.remove(&name);
            self.status_message = Some("Tunnel not running".to_string());
            return;
        }

        let target = probe_target(entry);
        self.status_message = Some(format!("Checking health of {}...", target.name));
        self.spawn_health_probes(vec![target], true);
    }

    // Check health of all running tunnels (the 30-second timer)
    pub fn check_all_health(&mut self) {
        if self.demo {
            return;
        }
        let targets: Vec<ProbeTarget> = self
            .tunnels
            .iter()
            .filter(|e| e.status == TunnelStatus::Running && !e.tunnel.hostname.is_empty())
            .map(probe_target)
            .collect();
        self.spawn_health_probes(targets, false);
    }

    // Probe tunnels in the background, all at once, and send the batch back
    // as one round. Awaiting them here would freeze the UI for up to
    // HEALTH_TIMEOUT whenever the network is down.
    fn spawn_health_probes(&mut self, targets: Vec<ProbeTarget>, manual: bool) {
        let targets: Vec<ProbeTarget> = targets
            .into_iter()
            .filter(|t| !self.health_in_flight.contains(&t.name))
            .collect();
        if targets.is_empty() {
            return;
        }

        let client = match reqwest::Client::builder()
            .timeout(HEALTH_TIMEOUT)
            .danger_accept_invalid_certs(true) // In case of self-signed certs
            .build()
        {
            Ok(c) => c,
            Err(_) => return,
        };

        for t in &targets {
            self.health_in_flight.insert(t.name.clone());
        }
        let tx = self.health_tx.clone();

        tokio::spawn(async move {
            let handles: Vec<_> = targets
                .into_iter()
                .map(|t| {
                    let client = client.clone();
                    tokio::spawn(async move {
                        // Read the connection count on both sides of the
                        // probe: a stalled link usually only shows up as a
                        // dropped connection once the probe is under way
                        let ha_before = ha_connections(&t.metrics_url).await;
                        let url = format!("https://{}", t.hostname);
                        let probe = classify_probe(client.head(&url).send().await);
                        let ha_after = ha_connections(&t.metrics_url).await;
                        ProbeResult {
                            name: t.name,
                            probe,
                            ha_before,
                            ha_after,
                            log_quiet: log_quiet_for(t.log_path.as_deref()),
                        }
                    })
                })
                .collect();

            let mut results = Vec::new();
            for handle in handles {
                if let Ok(result) = handle.await {
                    results.push(result);
                }
            }
            // A send failure just means the TUI exited first
            tx.send(HealthRound { results, manual }).ok();
        });
    }

    // Fold in any finished health probes
    pub fn poll_health(&mut self) {
        while let Ok(round) = self.health_rx.try_recv() {
            for result in &round.results {
                self.health_in_flight.remove(&result.name);
            }
            self.apply_health_round(round);
        }
    }

    fn apply_health_round(&mut self, round: HealthRound) {
        let now = Instant::now();
        for r in &round.results {
            if [r.ha_before, r.ha_after]
                .into_iter()
                .flatten()
                .any(|ha| ha < HA_NORMAL)
            {
                self.ha_short_at.insert(r.name.clone(), now);
            }
        }

        // More than half the tunnels getting no response at all points at
        // this machine's network (the probes go out from here too), not at
        // the tunnels. A 5xx doesn't count toward this: it means Cloudflare
        // answered, so the network is fine and the tunnel or origin isn't.
        let no_response = round
            .results
            .iter()
            .filter(|r| matches!(r.probe, Probe::NoResponse(_)))
            .count();
        let offline =
            !round.manual && round.results.len() > 1 && no_response * 2 > round.results.len();

        if offline {
            let mut lines = Vec::new();
            for r in &round.results {
                let verdict = if r.probe.is_ok() {
                    String::new()
                } else {
                    " not counted (most tunnels got no response, this machine may be offline)"
                        .to_string()
                };
                lines.push(health_log_line(r, &verdict));
            }
            self.write_health_log(&lines);

            self.offline_rounds += 1;
            if self.offline_rounds == HEALTH_FAILS_TO_DOWN {
                self.send_system_notification(
                    "Tunnels unreachable",
                    "Most tunnels aren't answering. Check this machine's network connection.",
                );
            }
            self.status_message = Some(
                "⚠ Most tunnels didn't answer. This machine may be offline, rechecking in 30s"
                    .to_string(),
            );
            return;
        }

        if self.offline_rounds >= HEALTH_FAILS_TO_DOWN {
            self.status_message = Some("✓ Tunnels are reachable again".to_string());
            self.send_system_notification("Tunnels reachable", "The tunnels are answering again");
        }
        self.offline_rounds = 0;

        let mut lines = Vec::new();
        for r in round.results {
            if let Some(line) = self.record_probe(&r, round.manual, now) {
                lines.push(line);
            }
            if let Some(line) = self.restart_if_stalled(&r, now) {
                lines.push(line);
            }
        }
        self.write_health_log(&lines);
    }

    // Restart a tunnel whose cloudflared has given up: its probe failed, it
    // has read zero edge connections for STALL_LIMIT, and its log has been
    // silent that long too. Returns the health.log line for a restart.
    fn restart_if_stalled(&mut self, r: &ProbeResult, now: Instant) -> Option<String> {
        let readings: Vec<u64> = [r.ha_before, r.ha_after].into_iter().flatten().collect();
        if readings.iter().any(|&ha| ha > 0) {
            self.ha_zero_since.remove(&r.name);
            return None;
        }
        // A metrics endpoint that didn't answer tells us nothing either way
        if readings.is_empty() {
            return None;
        }
        let zero_for = now.duration_since(*self.ha_zero_since.entry(r.name.clone()).or_insert(now));

        let log_quiet = r.log_quiet.unwrap_or_default();
        let cooling_down = self
            .last_restart
            .get(&r.name)
            .is_some_and(|t| now.duration_since(*t) < RESTART_COOLDOWN);
        if r.probe.is_ok() || zero_for < STALL_LIMIT || log_quiet < STALL_LIMIT || cooling_down {
            return None;
        }

        // Only ytunnel's own daemons can be restarted
        let entry = self.tunnels.iter().find(|e| e.tunnel.name == r.name)?;
        if entry.kind != TunnelKind::Managed {
            return None;
        }
        let account_name = entry.tunnel.account_name.clone();

        self.last_restart.insert(r.name.clone(), now);
        self.ha_zero_since.remove(&r.name);
        if !self.demo {
            tokio::spawn(restart_stalled_tunnel(r.name.clone(), account_name));
        }
        self.status_message = Some(format!(
            "↻ Restarted {}: cloudflared had no connections and had stopped retrying",
            r.name
        ));
        self.send_system_notification(
            &format!("Tunnel Restarted: {}", r.name),
            "cloudflared had lost its connections to Cloudflare and stopped retrying",
        );
        Some(format!(
            "{} restarting cloudflared: no connections for {}s, nothing logged for {}s",
            r.name,
            zero_for.as_secs(),
            log_quiet.as_secs()
        ))
    }

    // Apply one probe result to a tunnel. A success counts at once. A failure
    // marks the tunnel down after HEALTH_FAILS_TO_DOWN counted failures in a
    // row, where failures while cloudflared is reconnecting don't count, or
    // after FAILING_LIMIT of failing either way. Returns the health.log line.
    fn record_probe(&mut self, r: &ProbeResult, manual: bool, now: Instant) -> Option<String> {
        let name = r.name.as_str();
        let reconnecting = self
            .ha_short_at
            .get(name)
            .is_some_and(|t| now.duration_since(*t) < RECONNECT_WINDOW);

        let entry = self.tunnels.iter_mut().find(|e| e.tunnel.name == name)?;
        let old = entry.health;

        let (fails, failing_for) = if r.probe.is_ok() {
            self.health_fails.remove(name);
            self.failing_since.remove(name);
            (0, Duration::ZERO)
        } else {
            let since = *self.failing_since.entry(name.to_string()).or_insert(now);
            let n = self.health_fails.entry(name.to_string()).or_insert(0);
            if !reconnecting {
                *n += 1;
            }
            (*n, now.duration_since(since))
        };

        let new = if r.probe.is_ok() {
            HealthStatus::Healthy
        } else if fails >= HEALTH_FAILS_TO_DOWN || failing_for >= FAILING_LIMIT {
            HealthStatus::Unhealthy
        } else {
            old
        };
        entry.health = new;

        let mut verdict = if r.probe.is_ok() {
            String::new()
        } else if reconnecting {
            format!(
                " not counted (cloudflared reconnecting) {}/{}, failing for {}s",
                fails,
                HEALTH_FAILS_TO_DOWN,
                failing_for.as_secs()
            )
        } else {
            format!(
                " counted {}/{}, failing for {}s",
                fails,
                HEALTH_FAILS_TO_DOWN,
                failing_for.as_secs()
            )
        };
        if manual {
            verdict.push_str(" (manual check)");
        }

        if manual {
            self.status_message = Some(if r.probe.is_ok() {
                format!("✓ {} is healthy", name)
            } else if new == HealthStatus::Unhealthy {
                format!("✗ {} is unreachable ({})", name, r.probe.describe())
            } else if reconnecting {
                format!(
                    "✗ {} didn't answer ({}), but cloudflared is reconnecting, so it isn't counted",
                    name,
                    r.probe.describe()
                )
            } else {
                format!(
                    "✗ {} didn't answer ({}), {} of {} failed checks before it's marked down",
                    name,
                    r.probe.describe(),
                    fails,
                    HEALTH_FAILS_TO_DOWN
                )
            });
        }

        // Notify only on a confirmed change
        match (old, new) {
            (HealthStatus::Healthy, HealthStatus::Unhealthy) => {
                verdict.push_str(" -> DOWN");
                self.status_message = Some(format!("⚠️  Tunnel '{}' is DOWN!", name));
                self.send_system_notification(
                    &format!("Tunnel Down: {}", name),
                    "The tunnel is no longer reachable",
                );
            }
            (HealthStatus::Unhealthy, HealthStatus::Healthy) => {
                verdict.push_str(" -> UP");
                self.status_message = Some(format!("✓ Tunnel '{}' is back UP", name));
                self.send_system_notification(
                    &format!("Tunnel Up: {}", name),
                    "The tunnel is now reachable",
                );
            }
            _ => {}
        }

        Some(health_log_line(r, &verdict))
    }

    // Write lines to health.log, except for demo data
    fn write_health_log(&self, lines: &[String]) {
        if !self.demo {
            append_health_log(lines);
        }
    }

    // Send a system notification
    fn send_system_notification(&self, title: &str, message: &str) {
        use std::process::Command;

        // Demo data (and the tests built on it) never reaches the desktop
        if self.demo {
            return;
        }

        #[cfg(target_os = "macos")]
        {
            // Try terminal-notifier first, fall back to osascript
            let result = Command::new("terminal-notifier")
                .args(["-title", title, "-message", message, "-sound", "default"])
                .spawn();

            if result.is_err() {
                // Fall back to osascript
                let script = format!(
                    r#"display notification "{}" with title "{}""#,
                    message.replace('"', r#"\""#),
                    title.replace('"', r#"\""#)
                );
                Command::new("osascript").args(["-e", &script]).spawn().ok();
            }
        }

        #[cfg(target_os = "linux")]
        {
            // Use notify-send on Linux
            Command::new("notify-send")
                .args([title, message])
                .spawn()
                .ok();
        }
    }

    // Get health status for the selected tunnel
    pub fn selected_health(&self) -> HealthStatus {
        match self.tunnels.get(self.selected) {
            // A first probe still running reads as "checking"
            Some(e)
                if e.health == HealthStatus::Unknown
                    && self.health_in_flight.contains(&e.tunnel.name) =>
            {
                HealthStatus::Checking
            }
            Some(e) => e.health,
            None => HealthStatus::Unknown,
        }
    }

    // Get metrics for the selected tunnel
    pub fn selected_metrics(&self) -> Option<&TunnelMetrics> {
        self.tunnels
            .get(self.selected)
            .and_then(|e| e.metrics.as_ref())
    }

    // Get sparkline for the selected tunnel
    pub fn selected_sparkline(&self) -> String {
        self.tunnels
            .get(self.selected)
            .map(|e| e.metrics_history.sparkline())
            .unwrap_or_default()
    }

    // Get the selected tunnel's details (target and hostname)
    pub fn selected_tunnel_details(&self) -> Option<(&str, &str)> {
        self.tunnels
            .get(self.selected)
            .map(|e| (e.tunnel.target.as_str(), e.tunnel.hostname.as_str()))
    }

    // Move selection up
    pub fn select_previous(&mut self) -> bool {
        if !self.tunnels.is_empty() && self.selected > 0 {
            self.selected -= 1;
            self.log_scroll = 0;
            self.log_follow = true;
            self.refresh_logs();
            return true; // Selection changed
        }
        false
    }

    // Select a tunnel by index (mouse click). Returns true if it changed.
    pub fn select_index(&mut self, index: usize) -> bool {
        if index < self.tunnels.len() && index != self.selected {
            self.selected = index;
            self.log_scroll = 0;
            self.log_follow = true;
            self.refresh_logs();
            return true;
        }
        false
    }

    // Move selection down
    pub fn select_next(&mut self) -> bool {
        if !self.tunnels.is_empty() && self.selected < self.tunnels.len() - 1 {
            self.selected += 1;
            self.log_scroll = 0;
            self.log_follow = true;
            self.refresh_logs();
            return true; // Selection changed
        }
        false
    }

    // Scroll log view up (toward older lines), stopping at the top
    pub fn scroll_logs_up(&mut self, n: usize) {
        let max = self.log_max_scroll.get();
        self.log_scroll = self.log_scroll.min(max).saturating_add(n).min(max);
        self.log_follow = self.log_scroll == 0;
    }

    // Scroll log view down (toward newer lines); reaching the bottom resumes following
    pub fn scroll_logs_down(&mut self, n: usize) {
        self.log_scroll = self
            .log_scroll
            .min(self.log_max_scroll.get())
            .saturating_sub(n);
        if self.log_scroll == 0 {
            self.log_follow = true;
        }
    }

    // A page is the pane's height less one row, so a line of context carries over
    pub fn log_page_size(&self) -> usize {
        self.log_page.get().saturating_sub(1).max(1)
    }

    // Jump to the bottom (newest) line and re-enable auto-follow
    pub fn scroll_logs_bottom(&mut self) {
        self.log_scroll = 0;
        self.log_follow = true;
    }

    // Jump to the top (oldest) line
    pub fn scroll_logs_top(&mut self) {
        self.log_scroll = self.log_max_scroll.get();
        self.log_follow = self.log_scroll == 0;
    }

    // Check if selected tunnel needs a health check (unknown or stale)
    pub fn selected_needs_health_check(&self) -> bool {
        self.tunnels
            .get(self.selected)
            .map(|e| {
                e.status == TunnelStatus::Running
                    && e.health == HealthStatus::Unknown
                    && !e.tunnel.hostname.is_empty()
                    // Never probed: not already running, and no failures
                    // pending that the 30-second timer will follow up on
                    && !self.health_in_flight.contains(&e.tunnel.name)
                    && !self.failing_since.contains_key(&e.tunnel.name)
            })
            .unwrap_or(false)
    }

    // Start the add tunnel flow
    pub fn start_add(&mut self) {
        if self.config.is_none() {
            self.status_message = Some("Run 'ytunnel init' first".to_string());
            return;
        }
        self.input_mode = InputMode::AddName;
        self.input.clear();
        self.new_tunnel_name = None;
        self.new_tunnel_target = None;
        self.zone_selected = 0;
        self.is_importing = false;
    }

    // Start the edit tunnel flow
    pub fn start_edit(&mut self) {
        if self.config.is_none() {
            self.status_message = Some("Run 'ytunnel init' first".to_string());
            return;
        }

        let entry = match self.tunnels.get(self.selected) {
            Some(e) => e,
            None => {
                self.status_message = Some("No tunnel selected".to_string());
                return;
            }
        };

        // Only managed tunnels can be edited
        if !entry.kind.is_managed() {
            self.status_message = Some(unmanaged_message(entry, "edit"));
            return;
        }

        // Store original values for comparison/cleanup
        self.editing_tunnel_name = Some(entry.tunnel.name.clone());
        self.original_zone_id = Some(entry.tunnel.zone_id.clone());
        self.original_hostname = Some(entry.tunnel.hostname.clone());

        // Pre-fill input with current target
        self.input = entry.tunnel.target.clone();

        // Pre-select current zone in zone list
        self.zone_selected = self
            .zones
            .iter()
            .position(|z| z.id == entry.tunnel.zone_id)
            .unwrap_or(0);

        // Store tunnel name and start edit flow
        self.new_tunnel_name = Some(entry.tunnel.name.clone());
        self.input_mode = InputMode::EditTarget;
    }

    // Move to next step in edit flow (target -> zone)
    pub fn next_edit_step(&mut self) {
        if self.input_mode == InputMode::EditTarget && !self.input.is_empty() {
            self.new_tunnel_target = Some(self.input.clone());
            self.input.clear();
            self.input_mode = InputMode::EditZone;
        }
    }

    // Cancel current input
    pub fn cancel_input(&mut self) {
        self.input_mode = InputMode::Normal;
        self.input.clear();
        self.new_tunnel_name = None;
        self.new_tunnel_target = None;
        self.confirm_message = None;
        self.pending_action = None;
        self.editing_tunnel_name = None;
        self.original_zone_id = None;
        self.original_hostname = None;
    }

    // Move to next step in add flow
    pub fn next_add_step(&mut self) {
        match self.input_mode {
            InputMode::AddName => {
                if !self.input.is_empty() {
                    // Check if name already exists
                    if self.tunnels.iter().any(|t| t.tunnel.name == self.input) {
                        self.status_message =
                            Some(format!("Tunnel '{}' already exists", self.input));
                        return;
                    }
                    self.new_tunnel_name = Some(self.input.clone());
                    self.input.clear();
                    self.input_mode = InputMode::AddTarget;
                }
            }
            InputMode::AddTarget if !self.input.is_empty() => {
                self.new_tunnel_target = Some(self.input.clone());
                self.input.clear();
                self.input_mode = InputMode::AddZone;
            }
            _ => {}
        }
    }

    // Select zone in add flow (moves selection or confirms)
    pub fn select_zone_next(&mut self) {
        if !self.zones.is_empty() && self.zone_selected < self.zones.len() - 1 {
            self.zone_selected += 1;
        }
    }

    pub fn select_zone_prev(&mut self) {
        if self.zone_selected > 0 {
            self.zone_selected -= 1;
        }
    }

    // Check if selected tunnel is ephemeral
    pub fn is_selected_ephemeral(&self) -> bool {
        self.selected_kind() == Some(TunnelKind::Ephemeral)
    }

    // Kind of the currently selected tunnel, if there is one
    pub fn selected_kind(&self) -> Option<TunnelKind> {
        self.tunnels.get(self.selected).map(|e| e.kind)
    }

    // Copy the selected tunnel's URL to clipboard
    pub fn copy_url_to_clipboard(&mut self) {
        if let Some(entry) = self.tunnels.get(self.selected) {
            if entry.tunnel.hostname.is_empty() {
                self.status_message = Some(unmanaged_message(entry, "copy a URL for"));
                return;
            }
            let url = format!("https://{}", entry.tunnel.hostname);
            self.status_message = Some(format!("Copying {}...", url));

            // Use pbcopy on macOS
            use std::io::Write;
            use std::process::{Command, Stdio};

            let result = Command::new("pbcopy")
                .stdin(Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    if let Some(mut stdin) = child.stdin.take() {
                        stdin.write_all(url.as_bytes())?;
                    }
                    child.wait()
                });

            match result {
                Ok(status) if status.success() => {
                    self.status_message = Some(format!("Copied: {}", url));
                }
                _ => {
                    self.status_message = Some("Failed to copy to clipboard".to_string());
                }
            }
        } else {
            self.status_message = Some("No tunnel selected".to_string());
        }
    }

    // Open the selected tunnel's URL in browser
    pub fn open_in_browser(&mut self) {
        if let Some(entry) = self.tunnels.get(self.selected) {
            if entry.tunnel.hostname.is_empty() {
                self.status_message = Some(unmanaged_message(entry, "open"));
                return;
            }
            let url = format!("https://{}", entry.tunnel.hostname);
            self.status_message = Some(format!("Opening {}...", url));

            // Use open command on macOS
            use std::process::Command;

            let result = Command::new("open").arg(&url).spawn();

            match result {
                Ok(_) => {
                    self.status_message = Some(format!("Opened: {}", url));
                }
                Err(_) => {
                    self.status_message = Some("Failed to open browser".to_string());
                }
            }
        } else {
            self.status_message = Some("No tunnel selected".to_string());
        }
    }

    // Toggle auto-start on login for the selected tunnel
    pub async fn toggle_auto_start(&mut self) -> Result<()> {
        if let Some(entry) = self.tunnels.get(self.selected) {
            if !entry.kind.is_managed() {
                self.status_message = Some(unmanaged_message(entry, "set auto-start for"));
                return Ok(());
            }

            let name = entry.tunnel.name.clone();
            let new_auto_start = !entry.tunnel.auto_start;

            // Update state
            let mut state = TunnelState::load()?;
            if let Some(t) = state.find_mut(&name) {
                t.auto_start = new_auto_start;
            }
            state.save()?;

            // Reinstall daemon with new config
            let tunnel = state.find(&name).unwrap().clone();
            daemon::install_daemon(&tunnel).await?;

            let status = if new_auto_start { "ON" } else { "OFF" };
            self.status_message = Some(format!("Auto-start {}: {}", status, name));

            // Reload tunnels to reflect change
            self.load_tunnels().await?;
        }
        Ok(())
    }

    // Start import flow for ephemeral tunnel
    // Returns true if import was started (either directly or via dialog)
    pub async fn start_import(&mut self) -> Result<()> {
        if !self.is_selected_ephemeral() {
            // External tunnels can't be imported: there are no local credentials
            // for them, so ytunnel could never run one itself
            self.status_message = match self.selected_kind() {
                Some(TunnelKind::External) => self
                    .tunnels
                    .get(self.selected)
                    .map(|e| unmanaged_message(e, "import")),
                _ => Some("Only ephemeral tunnels can be imported".to_string()),
            };
            return Ok(());
        }
        if self.config.is_none() {
            self.status_message = Some("Run 'ytunnel init' first".to_string());
            return Ok(());
        }

        let entry = match self.tunnels.get(self.selected) {
            Some(e) => e.clone(),
            None => return Ok(()),
        };

        // Check if we have all the info needed for direct import
        let has_target = !entry.tunnel.target.is_empty() && entry.tunnel.target != "unknown";
        let has_zone = !entry.tunnel.zone_id.is_empty();

        if has_target && has_zone {
            // We have everything - import directly
            self.status_message = Some(format!("Importing {}...", entry.tunnel.name));
            self.direct_import(&entry.tunnel).await?;
        } else if has_target {
            // Have target but need zone - go to zone selection
            self.new_tunnel_name = Some(entry.tunnel.name.clone());
            self.new_tunnel_target = Some(entry.tunnel.target.clone());
            self.zone_selected = 0;
            self.is_importing = true;
            self.input_mode = InputMode::AddZone;
        } else {
            // Need target - go to target input
            self.new_tunnel_name = Some(entry.tunnel.name.clone());
            self.new_tunnel_target = None;
            self.zone_selected = 0;
            self.is_importing = true;
            self.input_mode = InputMode::AddTarget;
        }

        Ok(())
    }

    // Directly import an ephemeral tunnel without prompts
    async fn direct_import(&mut self, ephemeral: &PersistentTunnel) -> Result<()> {
        let acct = self
            .current_account()
            .ok_or_else(|| anyhow::anyhow!("No account selected"))?
            .clone();
        let client = cloudflare::Client::new(&acct.api_token);

        // Ensure DNS record exists
        client
            .ensure_dns_record(
                &ephemeral.zone_id,
                &ephemeral.hostname,
                &ephemeral.tunnel_id,
            )
            .await?;

        // Create the managed tunnel entry
        let persistent = PersistentTunnel {
            name: ephemeral.name.clone(),
            account_name: acct.name.clone(),
            target: ephemeral.target.clone(),
            zone_id: ephemeral.zone_id.clone(),
            zone_name: ephemeral.zone_name.clone(),
            hostname: ephemeral.hostname.clone(),
            tunnel_id: ephemeral.tunnel_id.clone(),
            enabled: true,
            auto_start: false,
            metrics_port: None,
        };

        // Write tunnel config for daemon
        write_tunnel_config(&persistent)?;

        // Install daemon
        daemon::install_daemon(&persistent).await?;

        // Save to state
        let mut state = TunnelState::load()?;
        state.add(persistent);
        state.save()?;

        // Note: Don't start daemon yet - the ephemeral tunnel is still running
        // User should stop the ephemeral one first (Ctrl+C) then start via TUI

        self.status_message = Some(format!(
            "Imported '{}'. Stop the running tunnel (Ctrl+C) then start here.",
            ephemeral.name
        ));

        // Reload tunnels
        self.load_tunnels().await?;

        // Select the imported tunnel
        if let Some(pos) = self
            .tunnels
            .iter()
            .position(|t| t.tunnel.name == ephemeral.name)
        {
            self.selected = pos;
            self.refresh_logs();
        }

        Ok(())
    }

    // Request deletion of selected tunnel
    pub fn request_delete(&mut self) {
        if let Some(entry) = self.tunnels.get(self.selected) {
            // Refuse to delete tunnels we didn't create. We don't know their DNS
            // records, and the cloudflared serving them may be live on another
            // machine, so deleting would break traffic and orphan CNAMEs.
            if entry.kind == TunnelKind::External {
                self.status_message = Some(unmanaged_message(entry, "delete"));
                return;
            }

            let msg = if entry.kind == TunnelKind::Ephemeral {
                format!(
                    "Delete ephemeral tunnel '{}'? This will remove it from Cloudflare. (y/n)",
                    entry.tunnel.name
                )
            } else {
                format!(
                    "Delete tunnel '{}'? This will remove the DNS record and tunnel. (y/n)",
                    entry.tunnel.name
                )
            };
            self.confirm_message = Some(msg);
            self.pending_action = Some(PendingAction::Delete(entry.tunnel.name.clone()));
            self.input_mode = InputMode::Confirm;
        }
    }
}

// Run the TUI application
pub async fn run_tui(initial_account: Option<&str>) -> Result<()> {
    // Check if ytunnel is initialized
    if !crate::config::config_path()?.exists() {
        anyhow::bail!(
            "ytunnel is not initialized.\n\n\
             Run `ytunnel init` to set up your Cloudflare API credentials."
        );
    }

    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Mouse capture is on so panes can be clicked and scrolled; Shift+drag
    // (Option+drag in Terminal.app) still selects text natively
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableClickCapture
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Create app and load data
    let mut app = App::new(initial_account);
    if let Err(e) = app.load_tunnels().await {
        // Still show TUI even if load fails
        app.status_message = Some(format!("Error loading tunnels: {}", e));
    }

    // The initial health check runs on the loop's first tick instead of here,
    // so the tunnel list paints before we start probing hostnames

    // Main loop
    let result = run_app(&mut terminal, &mut app).await;

    // Restore terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    result
}

// Run the TUI in demo mode with synthetic data (no config required)
pub async fn run_demo_tui() -> Result<()> {
    // Setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Mouse capture is on so panes can be clicked and scrolled; Shift+drag
    // (Option+drag in Terminal.app) still selects text natively
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableClickCapture
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Create demo app with fake tunnels
    let mut app = App::new_demo();
    app.load_demo_tunnels();

    // Main loop
    let result = run_app(&mut terminal, &mut app).await;

    // Restore terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    result
}

async fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> Result<()> {
    let mut last_metrics_refresh = std::time::Instant::now();
    let mut last_logs_refresh = std::time::Instant::now();
    let metrics_refresh_interval = Duration::from_secs(5);
    let health_check_interval = Duration::from_secs(30);
    let logs_refresh_interval = Duration::from_secs(1);
    // Backdated so the first health check fires immediately after the first draw
    let mut last_health_check = std::time::Instant::now()
        .checked_sub(health_check_interval)
        .unwrap_or_else(std::time::Instant::now);

    loop {
        terminal.draw(|f| ui::render(f, app))?;

        // Fold in any background Cloudflare discovery that finished
        app.poll_discovery();

        // Fold in any background health probes that finished
        app.poll_health();

        // Tick spinner animation
        app.spinner.tick();

        // Refresh metrics periodically (skip if spinner is active to avoid blocking)
        if !app.spinner.is_active() && last_metrics_refresh.elapsed() >= metrics_refresh_interval {
            app.refresh_metrics().await;
            last_metrics_refresh = std::time::Instant::now();
        }

        // Check health of all running tunnels less frequently (skip if spinner is active)
        if !app.spinner.is_active() && last_health_check.elapsed() >= health_check_interval {
            app.check_all_health();
            last_health_check = std::time::Instant::now();
        }

        // Tail the log file for the selected tunnel every second so new lines
        // appear live instead of only on start/stop/import.
        if !app.spinner.is_active() && last_logs_refresh.elapsed() >= logs_refresh_interval {
            app.refresh_logs();
            last_logs_refresh = std::time::Instant::now();
        }

        // Poll for events - use shorter timeout when spinner is active for smooth animation
        let poll_timeout = if app.spinner.is_active() {
            Duration::from_millis(80)
        } else {
            Duration::from_millis(250)
        };

        // Poll for events with timeout for async refresh
        if event::poll(poll_timeout)? {
            let event = event::read()?;

            // Handle paste events (some remote desktop software sends text as paste)
            if let Event::Paste(text) = &event {
                if matches!(
                    app.input_mode,
                    InputMode::AddName | InputMode::AddTarget | InputMode::EditTarget
                ) {
                    app.input.push_str(text);
                }
                continue;
            }

            if let Event::Mouse(mouse) = &event {
                if app.input_mode == InputMode::Normal
                    && handle_mouse(app, *mouse)
                    && !app.demo
                    && app.selected_needs_health_check()
                {
                    app.check_health();
                }
                continue;
            }

            if let Event::Key(key) = event {
                // Handle key press and repeat events (repeat needed for remote desktop)
                // Skip release events
                if key.kind == KeyEventKind::Release {
                    continue;
                }

                // Handle Ctrl+C to quit (before other handlers)
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    app.should_quit = true;
                    continue;
                }

                // Handle Ctrl+Z to suspend
                if key.code == KeyCode::Char('z') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    // Restore terminal before suspending
                    disable_raw_mode()?;
                    execute!(
                        terminal.backend_mut(),
                        LeaveAlternateScreen,
                        DisableBracketedPaste,
                        DisableMouseCapture
                    )?;
                    terminal.show_cursor()?;

                    // Send SIGTSTP to suspend
                    #[cfg(unix)]
                    {
                        unsafe {
                            libc::raise(libc::SIGTSTP);
                        }
                    }

                    // When resumed, restore terminal
                    enable_raw_mode()?;
                    execute!(
                        terminal.backend_mut(),
                        EnterAlternateScreen,
                        EnableBracketedPaste,
                        EnableClickCapture
                    )?;
                    // Force full redraw
                    terminal.clear()?;
                    continue;
                }

                match app.input_mode {
                    InputMode::Normal => match key.code {
                        KeyCode::Char('q') => {
                            app.should_quit = true;
                        }
                        KeyCode::Char('a') => {
                            if !app.demo_guard() {
                                app.start_add();
                            }
                        }
                        KeyCode::Char('e') => {
                            if !app.demo_guard() {
                                app.start_edit();
                            }
                        }
                        KeyCode::Char('s') => {
                            if !app.demo_guard() {
                                if let Some(entry) = app.tunnels.get(app.selected) {
                                    if !entry.kind.is_managed() {
                                        app.status_message =
                                            Some(unmanaged_message(entry, "start"));
                                    } else {
                                        let name = entry.tunnel.name.clone();
                                        let account_name = entry.tunnel.account_name.clone();
                                        let tunnel = entry.tunnel.clone();

                                        app.spinner.start(&format!("Starting {}...", name));

                                        // Create and pin future ONCE
                                        let fut =
                                            start_tunnel_op(name.clone(), account_name, tunnel);
                                        tokio::pin!(fut);

                                        let result: Result<String> = loop {
                                            terminal.draw(|f| ui::render(f, app))?;

                                            // Check for cancel (Ctrl+C or Esc)
                                            if event::poll(Duration::from_millis(10))? {
                                                if let Event::Key(k) = event::read()? {
                                                    if is_cancel_key(&k) {
                                                        break Err(anyhow::anyhow!("Cancelled"));
                                                    }
                                                }
                                            }

                                            tokio::select! {
                                                biased;
                                                res = &mut fut => break res,
                                                _ = tokio::time::sleep(Duration::from_millis(70)) => {
                                                    app.spinner.tick();
                                                }
                                            }
                                        };

                                        app.spinner.stop();
                                        match result {
                                            Ok(name) => {
                                                app.status_message =
                                                    Some(format!("Started {}", name));
                                                app.load_tunnels().await?;
                                            }
                                            Err(e) if e.to_string() == "Cancelled" => {
                                                app.status_message = Some("Cancelled".to_string());
                                            }
                                            Err(e) => {
                                                app.status_message = Some(format!("Error: {}", e));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        KeyCode::Char('S') => {
                            if !app.demo_guard() {
                                if let Some(entry) = app.tunnels.get(app.selected) {
                                    if entry.kind == TunnelKind::Ephemeral {
                                        app.status_message = Some(
                                        "Cannot stop ephemeral tunnel from TUI. Use Ctrl+C in its terminal."
                                            .to_string(),
                                    );
                                    } else if entry.kind == TunnelKind::External {
                                        app.status_message = Some(unmanaged_message(entry, "stop"));
                                    } else {
                                        let name = entry.tunnel.name.clone();
                                        let account_name = entry.tunnel.account_name.clone();

                                        app.spinner.start(&format!("Stopping {}...", name));

                                        let fut = stop_tunnel_op(name.clone(), account_name);
                                        tokio::pin!(fut);

                                        let result: Result<String> = loop {
                                            terminal.draw(|f| ui::render(f, app))?;

                                            if event::poll(Duration::from_millis(10))? {
                                                if let Event::Key(k) = event::read()? {
                                                    if is_cancel_key(&k) {
                                                        break Err(anyhow::anyhow!("Cancelled"));
                                                    }
                                                }
                                            }

                                            tokio::select! {
                                                biased;
                                                res = &mut fut => break res,
                                                _ = tokio::time::sleep(Duration::from_millis(70)) => {
                                                    app.spinner.tick();
                                                }
                                            }
                                        };

                                        app.spinner.stop();
                                        match result {
                                            Ok(name) => {
                                                app.status_message =
                                                    Some(format!("Stopped {}", name));
                                                app.load_tunnels().await?;
                                            }
                                            Err(e) if e.to_string() == "Cancelled" => {
                                                app.status_message = Some("Cancelled".to_string());
                                            }
                                            Err(e) => {
                                                app.status_message = Some(format!("Error: {}", e));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        KeyCode::Char('d') => {
                            if key.modifiers.contains(KeyModifiers::CONTROL) {
                                app.scroll_logs_down(app.log_page_size() / 2 + 1);
                            } else if !app.demo_guard() {
                                app.request_delete();
                            }
                        }
                        KeyCode::Char('m') => {
                            if !app.demo_guard() {
                                if let Err(e) = app.start_import().await {
                                    app.status_message = Some(format!("Error: {}", e));
                                }
                            }
                        }
                        KeyCode::Char('r') => {
                            if app.demo {
                                app.refresh_demo_metrics();
                                app.status_message = Some("Refreshed (demo)".to_string());
                            } else {
                                // Refresh is typically quick, just show status
                                app.status_message = Some("Refreshing...".to_string());
                                terminal.draw(|f| ui::render(f, app))?;

                                // Explicit refresh re-queries Cloudflare too
                                if let Err(e) = app.reload_tunnels().await {
                                    app.status_message = Some(format!("Error: {}", e));
                                } else {
                                    app.status_message = Some("Refreshed".to_string());
                                    if app.selected_needs_health_check() {
                                        app.check_health();
                                    }
                                }
                            }
                        }
                        KeyCode::Char('R') => {
                            if !app.demo_guard() {
                                if let Some(entry) = app.tunnels.get(app.selected) {
                                    if !entry.kind.is_managed() {
                                        app.status_message =
                                            Some(unmanaged_message(entry, "restart"));
                                    } else {
                                        let name = entry.tunnel.name.clone();
                                        let account_name = entry.tunnel.account_name.clone();
                                        let tunnel = entry.tunnel.clone();

                                        app.spinner.start(&format!("Restarting {}...", name));

                                        let fut =
                                            restart_tunnel_op(name.clone(), account_name, tunnel);
                                        tokio::pin!(fut);

                                        let result: Result<String> = loop {
                                            terminal.draw(|f| ui::render(f, app))?;

                                            if event::poll(Duration::from_millis(10))? {
                                                if let Event::Key(k) = event::read()? {
                                                    if is_cancel_key(&k) {
                                                        break Err(anyhow::anyhow!("Cancelled"));
                                                    }
                                                }
                                            }

                                            tokio::select! {
                                                biased;
                                                res = &mut fut => break res,
                                                _ = tokio::time::sleep(Duration::from_millis(70)) => {
                                                    app.spinner.tick();
                                                }
                                            }
                                        };

                                        app.spinner.stop();
                                        match result {
                                            Ok(name) => {
                                                app.status_message =
                                                    Some(format!("Restarted {}", name));
                                                app.load_tunnels().await?;
                                            }
                                            Err(e) if e.to_string() == "Cancelled" => {
                                                app.status_message = Some("Cancelled".to_string());
                                            }
                                            Err(e) => {
                                                app.status_message = Some(format!("Error: {}", e));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        KeyCode::Char('c') => {
                            app.copy_url_to_clipboard();
                        }
                        KeyCode::Char('o') => {
                            if !app.demo_guard() {
                                app.open_in_browser();
                            }
                        }
                        KeyCode::Char('h') => {
                            if !app.demo_guard() {
                                app.check_health();
                            }
                        }
                        KeyCode::Char('A') => {
                            if !app.demo_guard() {
                                if let Err(e) = app.toggle_auto_start().await {
                                    app.status_message = Some(format!("Error: {}", e));
                                }
                            }
                        }
                        KeyCode::Char('?') => {
                            app.input_mode = InputMode::Help;
                        }
                        KeyCode::Tab => {
                            app.focus = match app.focus {
                                Focus::Tunnels => Focus::Logs,
                                Focus::Logs => Focus::Tunnels,
                            };
                        }
                        KeyCode::Up | KeyCode::Char('k') => match app.focus {
                            Focus::Tunnels => {
                                if app.select_previous()
                                    && !app.demo
                                    && app.selected_needs_health_check()
                                {
                                    app.check_health();
                                }
                            }
                            Focus::Logs => {
                                app.scroll_logs_up(1);
                            }
                        },
                        KeyCode::Down | KeyCode::Char('j') => match app.focus {
                            Focus::Tunnels => {
                                if app.select_next()
                                    && !app.demo
                                    && app.selected_needs_health_check()
                                {
                                    app.check_health();
                                }
                            }
                            Focus::Logs => {
                                app.scroll_logs_down(1);
                            }
                        },
                        // Cycle to the next account. The guard is deliberately
                        // side-effecting: demo_guard sets the "actions
                        // disabled" status message when it returns true, and
                        // short-circuiting keeps it evaluated first. Either way
                        // a non-match falls through to `_ => {}`, so the
                        // message still shows and nothing else runs.
                        KeyCode::Char(';') if !app.demo_guard() && app.accounts.len() > 1 => {
                            app.next_account();
                            if let Err(e) = app.load_tunnels().await {
                                app.status_message = Some(format!("Error: {}", e));
                            }
                        }
                        KeyCode::PageUp => app.scroll_logs_up(app.log_page_size()),
                        KeyCode::PageDown => app.scroll_logs_down(app.log_page_size()),
                        KeyCode::Home => app.scroll_logs_top(),
                        KeyCode::End => app.scroll_logs_bottom(),
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            app.scroll_logs_up(app.log_page_size() / 2 + 1);
                        }
                        _ => {}
                    },
                    InputMode::Help => match key.code {
                        KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter => {
                            app.input_mode = InputMode::Normal;
                        }
                        _ => {}
                    },
                    InputMode::AddName | InputMode::AddTarget => match key.code {
                        KeyCode::Esc => {
                            app.cancel_input();
                        }
                        KeyCode::Enter => {
                            app.next_add_step();
                        }
                        KeyCode::Backspace => {
                            app.input.pop();
                        }
                        KeyCode::Char(c) => {
                            app.input.push(c);
                        }
                        _ => {}
                    },
                    InputMode::AddZone => match key.code {
                        KeyCode::Esc => {
                            app.cancel_input();
                        }
                        KeyCode::Enter => {
                            // Extract all data before creating future
                            let name = match app.new_tunnel_name.clone() {
                                Some(n) => n,
                                None => {
                                    app.status_message = Some("No tunnel name".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };
                            let target = match app.new_tunnel_target.clone() {
                                Some(t) => t,
                                None => {
                                    app.status_message = Some("No target URL".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };
                            let zone: config::ZoneConfig = match app.zones.get(app.zone_selected) {
                                Some(z) => z.clone(),
                                None => {
                                    app.status_message = Some("No zone selected".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };
                            let account: Account = match app.current_account() {
                                Some(a) => a.clone(),
                                None => {
                                    app.status_message = Some("No account selected".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };

                            let is_importing = app.is_importing;
                            let msg = if is_importing {
                                format!("Importing {}...", name)
                            } else {
                                format!("Creating {}...", name)
                            };
                            app.spinner.start(&msg);

                            // Get tunnel_id for import (from ephemeral tunnel)
                            let tunnel_id = if is_importing {
                                app.tunnels
                                    .iter()
                                    .find(|e| {
                                        e.tunnel.name == name && e.kind == TunnelKind::Ephemeral
                                    })
                                    .map(|e| e.tunnel.tunnel_id.clone())
                            } else {
                                None
                            };

                            // Create and pin the appropriate future
                            let result: Result<String> = if is_importing {
                                let tid = match tunnel_id {
                                    Some(t) => t,
                                    None => {
                                        app.spinner.stop();
                                        app.status_message =
                                            Some("Ephemeral tunnel not found".to_string());
                                        app.input_mode = InputMode::Normal;
                                        continue;
                                    }
                                };
                                let fut =
                                    import_tunnel_op(name.clone(), target, zone, tid, account);
                                tokio::pin!(fut);

                                loop {
                                    terminal.draw(|f| ui::render(f, app))?;

                                    if event::poll(Duration::from_millis(10))? {
                                        if let Event::Key(k) = event::read()? {
                                            if is_cancel_key(&k) {
                                                break Err(anyhow::anyhow!("Cancelled"));
                                            }
                                        }
                                    }

                                    tokio::select! {
                                        biased;
                                        res = &mut fut => break res,
                                        _ = tokio::time::sleep(Duration::from_millis(70)) => {
                                            app.spinner.tick();
                                        }
                                    }
                                }
                            } else {
                                let fut = create_tunnel_op(name.clone(), target, zone, account);
                                tokio::pin!(fut);

                                loop {
                                    terminal.draw(|f| ui::render(f, app))?;

                                    if event::poll(Duration::from_millis(10))? {
                                        if let Event::Key(k) = event::read()? {
                                            if is_cancel_key(&k) {
                                                break Err(anyhow::anyhow!("Cancelled"));
                                            }
                                        }
                                    }

                                    tokio::select! {
                                        biased;
                                        res = &mut fut => break res.map(|(n, _)| n),
                                        _ = tokio::time::sleep(Duration::from_millis(70)) => {
                                            app.spinner.tick();
                                        }
                                    }
                                }
                            };

                            app.spinner.stop();
                            app.new_tunnel_name = None;
                            app.new_tunnel_target = None;
                            app.input_mode = InputMode::Normal;

                            match result {
                                Ok(name) => {
                                    let action = if is_importing { "Imported" } else { "Created" };
                                    app.status_message =
                                        Some(format!("{} tunnel '{}'", action, name));
                                    app.load_tunnels().await?;
                                    // Select the new tunnel
                                    if let Some(pos) =
                                        app.tunnels.iter().position(|t| t.tunnel.name == name)
                                    {
                                        app.selected = pos;
                                        app.refresh_logs();
                                    }
                                }
                                Err(e) if e.to_string() == "Cancelled" => {
                                    app.status_message = Some("Cancelled".to_string());
                                }
                                Err(e) => {
                                    app.status_message = Some(format!("Error: {}", e));
                                }
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            app.select_zone_prev();
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            app.select_zone_next();
                        }
                        _ => {}
                    },
                    InputMode::EditTarget => match key.code {
                        KeyCode::Esc => {
                            app.cancel_input();
                        }
                        KeyCode::Enter => {
                            app.next_edit_step();
                        }
                        KeyCode::Backspace => {
                            app.input.pop();
                        }
                        KeyCode::Char(c) => {
                            app.input.push(c);
                        }
                        _ => {}
                    },
                    InputMode::EditZone => match key.code {
                        KeyCode::Esc => {
                            app.cancel_input();
                        }
                        KeyCode::Enter => {
                            // Extract all data before creating future
                            let name = match app.editing_tunnel_name.clone() {
                                Some(n) => n,
                                None => {
                                    app.status_message = Some("No tunnel name".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };
                            let new_target = match app.new_tunnel_target.clone() {
                                Some(t) => t,
                                None => {
                                    app.status_message = Some("No target URL".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };
                            let new_zone: config::ZoneConfig =
                                match app.zones.get(app.zone_selected) {
                                    Some(z) => z.clone(),
                                    None => {
                                        app.status_message = Some("No zone selected".to_string());
                                        app.input_mode = InputMode::Normal;
                                        continue;
                                    }
                                };
                            let original_zone_id = match app.original_zone_id.clone() {
                                Some(z) => z,
                                None => {
                                    app.status_message = Some("Missing original zone".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };
                            let original_hostname = match app.original_hostname.clone() {
                                Some(h) => h,
                                None => {
                                    app.status_message =
                                        Some("Missing original hostname".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };
                            let account: Account = match app.current_account() {
                                Some(a) => a.clone(),
                                None => {
                                    app.status_message = Some("No account selected".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };

                            // Find tunnel info
                            let entry = match app.tunnels.iter().find(|e| e.tunnel.name == name) {
                                Some(e) => e,
                                None => {
                                    app.status_message = Some("Tunnel not found".to_string());
                                    app.input_mode = InputMode::Normal;
                                    continue;
                                }
                            };
                            let was_running = entry.status == TunnelStatus::Running;
                            let tunnel_id = entry.tunnel.tunnel_id.clone();

                            app.spinner.start(&format!("Updating {}...", name));

                            let fut = edit_tunnel_op(
                                name.clone(),
                                new_target,
                                new_zone,
                                original_zone_id,
                                original_hostname,
                                tunnel_id,
                                was_running,
                                account,
                            );
                            tokio::pin!(fut);

                            let result: Result<String> = loop {
                                terminal.draw(|f| ui::render(f, app))?;

                                if event::poll(Duration::from_millis(10))? {
                                    if let Event::Key(k) = event::read()? {
                                        if is_cancel_key(&k) {
                                            break Err(anyhow::anyhow!("Cancelled"));
                                        }
                                    }
                                }

                                tokio::select! {
                                    biased;
                                    res = &mut fut => break res,
                                    _ = tokio::time::sleep(Duration::from_millis(70)) => {
                                        app.spinner.tick();
                                    }
                                }
                            };

                            app.spinner.stop();
                            app.editing_tunnel_name = None;
                            app.new_tunnel_target = None;
                            app.original_zone_id = None;
                            app.original_hostname = None;
                            app.input_mode = InputMode::Normal;

                            match result {
                                Ok(name) => {
                                    app.status_message = Some(format!("Tunnel '{}' updated", name));
                                    app.load_tunnels().await?;
                                    // Select the edited tunnel
                                    if let Some(pos) =
                                        app.tunnels.iter().position(|t| t.tunnel.name == name)
                                    {
                                        app.selected = pos;
                                        app.refresh_logs();
                                    }
                                }
                                Err(e) if e.to_string() == "Cancelled" => {
                                    app.status_message = Some("Cancelled".to_string());
                                }
                                Err(e) => {
                                    app.status_message = Some(format!("Error: {}", e));
                                }
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            app.select_zone_prev();
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            app.select_zone_next();
                        }
                        _ => {}
                    },
                    InputMode::Confirm => match key.code {
                        KeyCode::Char('y') | KeyCode::Char('Y') => {
                            if let Some(PendingAction::Delete(name)) = app.pending_action.take() {
                                app.confirm_message = None;
                                app.input_mode = InputMode::Normal;

                                // Extract info from tunnel entry
                                let entry = app.tunnels.iter().find(|e| e.tunnel.name == name);
                                let is_ephemeral = entry
                                    .map(|e| e.kind == TunnelKind::Ephemeral)
                                    .unwrap_or(false);
                                let tunnel_id = entry.map(|e| e.tunnel.tunnel_id.clone());
                                let account_name = entry
                                    .map(|e| e.tunnel.account_name.clone())
                                    .unwrap_or_else(|| app.current_account_name().to_string());
                                let account = app.current_account().cloned();

                                app.spinner.start(&format!("Deleting {}...", name));

                                let fut = delete_tunnel_op(
                                    name.clone(),
                                    account_name,
                                    is_ephemeral,
                                    tunnel_id,
                                    account,
                                );
                                tokio::pin!(fut);

                                let result: Result<String> = loop {
                                    terminal.draw(|f| ui::render(f, app))?;

                                    if event::poll(Duration::from_millis(10))? {
                                        if let Event::Key(k) = event::read()? {
                                            if is_cancel_key(&k) {
                                                break Err(anyhow::anyhow!("Cancelled"));
                                            }
                                        }
                                    }

                                    tokio::select! {
                                        biased;
                                        res = &mut fut => break res,
                                        _ = tokio::time::sleep(Duration::from_millis(70)) => {
                                            app.spinner.tick();
                                        }
                                    }
                                };

                                app.spinner.stop();
                                match result {
                                    Ok(name) => {
                                        app.status_message = Some(format!("Deleted {}", name));
                                        // Deleting removes it from Cloudflare too, so the
                                        // cached listing is stale
                                        app.reload_tunnels().await?;
                                    }
                                    Err(e) if e.to_string() == "Cancelled" => {
                                        app.status_message = Some("Cancelled".to_string());
                                    }
                                    Err(e) => {
                                        app.status_message = Some(format!("Error: {}", e));
                                    }
                                }
                            }
                        }
                        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                            app.cancel_input();
                        }
                        _ => {}
                    },
                }
            }
        }

        if app.should_quit {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::backend::TestBackend;

    // A demo app drawn once at 120x40 so the pane areas are known
    fn drawn_demo() -> App {
        let mut app = App::new_demo();
        app.load_demo_tunnels();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| ui::render(f, &app)).unwrap();
        app
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn click_focuses_the_pane_under_the_pointer() {
        let mut app = drawn_demo();
        let logs = app.logs_area.get();
        let tunnels = app.tunnels_area.get();
        let click = MouseEventKind::Down(MouseButton::Left);

        handle_mouse(&mut app, mouse(click, logs.x + 5, logs.y + 3));
        assert_eq!(app.focus, Focus::Logs);

        // Clicking the tunnel list's border focuses it without changing selection
        handle_mouse(&mut app, mouse(click, tunnels.x + 5, tunnels.y));
        assert_eq!(app.focus, Focus::Tunnels);
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn click_on_a_tunnel_selects_it() {
        let mut app = drawn_demo();
        let tunnels = app.tunnels_area.get();
        let click = MouseEventKind::Down(MouseButton::Left);

        // Third row inside the border is the third tunnel
        assert!(handle_mouse(
            &mut app,
            mouse(click, tunnels.x + 3, tunnels.y + 3)
        ));
        assert_eq!(app.selected, 2);
        // Clicking it again isn't a change
        assert!(!handle_mouse(
            &mut app,
            mouse(click, tunnels.x + 3, tunnels.y + 3)
        ));
        // Empty rows below the last tunnel do nothing
        assert!(!handle_mouse(
            &mut app,
            mouse(click, tunnels.x + 3, tunnels.y + 30)
        ));
        assert_eq!(app.selected, 2);
    }

    #[test]
    fn wheel_scrolls_the_pane_under_the_pointer() {
        let mut app = drawn_demo();
        let tunnels = app.tunnels_area.get();

        assert!(handle_mouse(
            &mut app,
            mouse(MouseEventKind::ScrollDown, tunnels.x + 3, tunnels.y + 3)
        ));
        assert_eq!(app.selected, 1);
        assert!(handle_mouse(
            &mut app,
            mouse(MouseEventKind::ScrollUp, tunnels.x + 3, tunnels.y + 3)
        ));
        assert_eq!(app.selected, 0);
        // Focus doesn't move on scroll
        assert_eq!(app.focus, Focus::Tunnels);
    }

    const OK: Probe = Probe::Ok(200);
    const BAD_GATEWAY: Probe = Probe::ServerError(502);
    const SILENT: Probe = Probe::NoResponse("timeout");

    // A probe result with all of cloudflared's connections up
    fn up(name: &str, probe: Probe) -> ProbeResult {
        with_ha(name, probe, 4, 4)
    }

    fn with_ha(name: &str, probe: Probe, before: u64, after: u64) -> ProbeResult {
        ProbeResult {
            name: name.to_string(),
            probe,
            ha_before: Some(before),
            ha_after: Some(after),
            log_quiet: Some(Duration::ZERO),
        }
    }

    // A failed probe from a cloudflared with no connections that hasn't
    // logged anything for `quiet` seconds
    fn dead(name: &str, quiet: u64) -> ProbeResult {
        ProbeResult {
            log_quiet: Some(Duration::from_secs(quiet)),
            ..with_ha(name, Probe::ServerError(530), 0, 0)
        }
    }

    fn auto(results: Vec<ProbeResult>) -> HealthRound {
        HealthRound {
            results,
            manual: false,
        }
    }

    // A demo app with three running tunnels, all checked healthy once
    fn checked_demo() -> (App, String, String, String) {
        let mut app = drawn_demo();
        let names: Vec<String> = app
            .tunnels
            .iter()
            .filter(|e| e.status == TunnelStatus::Running)
            .take(3)
            .map(|e| e.tunnel.name.clone())
            .collect();
        let (a, b, c) = (names[0].clone(), names[1].clone(), names[2].clone());
        app.apply_health_round(auto(vec![up(&a, OK), up(&b, OK), up(&c, OK)]));
        (app, a, b, c)
    }

    fn health_of(app: &App, name: &str) -> HealthStatus {
        app.tunnels
            .iter()
            .find(|e| e.tunnel.name == name)
            .unwrap()
            .health
    }

    fn ago(secs: u64) -> Instant {
        Instant::now() - Duration::from_secs(secs)
    }

    #[test]
    fn one_failed_probe_does_not_mark_a_tunnel_down() {
        let (mut app, a, b, c) = checked_demo();

        // Two failures stay healthy, the third confirms it
        for _ in 1..HEALTH_FAILS_TO_DOWN {
            app.apply_health_round(auto(vec![up(&a, BAD_GATEWAY), up(&b, OK), up(&c, OK)]));
            assert_eq!(health_of(&app, &a), HealthStatus::Healthy);
        }
        app.apply_health_round(auto(vec![up(&a, BAD_GATEWAY), up(&b, OK), up(&c, OK)]));
        assert_eq!(health_of(&app, &a), HealthStatus::Unhealthy);

        // One success brings it straight back
        app.apply_health_round(auto(vec![up(&a, OK), up(&b, OK), up(&c, OK)]));
        assert_eq!(health_of(&app, &a), HealthStatus::Healthy);
        assert!(!app.health_fails.contains_key(&a));
        assert!(!app.failing_since.contains_key(&a));
    }

    #[test]
    fn a_success_resets_the_failure_count() {
        let (mut app, a, b, c) = checked_demo();

        // fail, fail, ok, fail, fail never reaches three in a row
        for probe in [BAD_GATEWAY, BAD_GATEWAY, OK, BAD_GATEWAY, BAD_GATEWAY] {
            app.apply_health_round(auto(vec![up(&a, probe), up(&b, OK), up(&c, OK)]));
        }
        assert_eq!(health_of(&app, &a), HealthStatus::Healthy);
    }

    #[test]
    fn most_tunnels_not_answering_is_treated_as_this_machine_offline() {
        let (mut app, a, b, c) = checked_demo();

        // Two of three with no response at all: nothing is counted
        for _ in 0..5 {
            app.apply_health_round(auto(vec![up(&a, SILENT), up(&b, SILENT), up(&c, OK)]));
        }
        assert_eq!(health_of(&app, &a), HealthStatus::Healthy);
        assert_eq!(health_of(&app, &b), HealthStatus::Healthy);
        assert!(app.health_fails.is_empty());
        assert_eq!(app.offline_rounds, 5);

        // A 5xx means Cloudflare answered, so the network is fine and these
        // failures belong to the tunnels
        app.apply_health_round(auto(vec![
            up(&a, BAD_GATEWAY),
            up(&b, BAD_GATEWAY),
            up(&c, OK),
        ]));
        assert_eq!(app.offline_rounds, 0);
        assert_eq!(app.health_fails.get(&a), Some(&1));
        assert_eq!(app.health_fails.get(&b), Some(&1));
    }

    #[test]
    fn half_the_tunnels_not_answering_is_not_offline() {
        let (mut app, a, b, _) = checked_demo();
        app.apply_health_round(auto(vec![up(&a, SILENT), up(&b, OK)]));
        assert_eq!(app.offline_rounds, 0);
        assert_eq!(app.health_fails.get(&a), Some(&1));
    }

    #[test]
    fn failures_while_cloudflared_reconnects_are_not_counted() {
        let (mut app, a, b, c) = checked_demo();

        // The connection count dropped during each probe
        for _ in 0..5 {
            app.apply_health_round(auto(vec![
                with_ha(&a, SILENT, 4, 2),
                up(&b, OK),
                up(&c, OK),
            ]));
        }
        assert_eq!(health_of(&app, &a), HealthStatus::Healthy);
        assert_eq!(app.health_fails.get(&a), Some(&0));

        // Still within a minute of the drop: a failure with all connections
        // back up isn't counted either
        app.apply_health_round(auto(vec![up(&a, BAD_GATEWAY), up(&b, OK), up(&c, OK)]));
        assert_eq!(app.health_fails.get(&a), Some(&0));

        // Once the connections have been back for a minute, failures count
        app.ha_short_at.insert(a.clone(), ago(61));
        app.apply_health_round(auto(vec![up(&a, BAD_GATEWAY), up(&b, OK), up(&c, OK)]));
        assert_eq!(app.health_fails.get(&a), Some(&1));
    }

    #[test]
    fn a_short_connection_count_from_the_metrics_panel_counts_as_reconnecting() {
        let (mut app, a, b, c) = checked_demo();
        app.ha_short_at.insert(a.clone(), ago(20));
        app.apply_health_round(auto(vec![up(&a, BAD_GATEWAY), up(&b, OK), up(&c, OK)]));
        assert_eq!(app.health_fails.get(&a), Some(&0));
    }

    #[test]
    fn a_tunnel_failing_for_five_minutes_is_down_even_while_reconnecting() {
        let (mut app, a, b, c) = checked_demo();
        app.apply_health_round(auto(vec![
            with_ha(&a, SILENT, 0, 0),
            up(&b, OK),
            up(&c, OK),
        ]));
        assert_eq!(health_of(&app, &a), HealthStatus::Healthy);

        app.failing_since.insert(a.clone(), ago(301));
        app.apply_health_round(auto(vec![
            with_ha(&a, SILENT, 0, 0),
            up(&b, OK),
            up(&c, OK),
        ]));
        assert_eq!(health_of(&app, &a), HealthStatus::Unhealthy);
    }

    // The pivx outage of 2026-11-12 21:07-21:12 MST: about three minutes of
    // failed probes while its edge connections kept dropping, with the other
    // tunnels mostly answering. 1.1.0 reported it down; it shouldn't be.
    #[test]
    fn a_tunnel_reconnecting_through_a_flaky_network_is_not_reported_down() {
        let (mut app, pivx, b, c) = checked_demo();
        let rounds = [
            with_ha(&pivx, SILENT, 4, 3),
            with_ha(&pivx, SILENT, 3, 3),
            with_ha(&pivx, SILENT, 4, 2),
            with_ha(&pivx, Probe::ServerError(530), 0, 0),
            with_ha(&pivx, Probe::ServerError(530), 0, 4),
            with_ha(&pivx, SILENT, 4, 3),
        ];
        for probe in rounds {
            app.apply_health_round(auto(vec![probe, up(&b, OK), up(&c, OK)]));
            assert_eq!(health_of(&app, &pivx), HealthStatus::Healthy);
        }
        app.apply_health_round(auto(vec![up(&pivx, OK), up(&b, OK), up(&c, OK)]));
        assert!(!app.failing_since.contains_key(&pivx));
    }

    // grav-premium on 2026-11-16 at 01:32 UTC: after a network outage its
    // cloudflared dropped its last connection, stopped retrying and went
    // quiet, and stayed dead until it was restarted by hand
    #[test]
    fn a_cloudflared_that_gave_up_is_restarted() {
        let (mut app, a, b, c) = checked_demo();

        // Zero connections, but only just
        app.apply_health_round(auto(vec![dead(&a, 70), up(&b, OK), up(&c, OK)]));
        assert!(!app.last_restart.contains_key(&a));

        // A minute later with nothing logged: restart it
        app.ha_zero_since.insert(a.clone(), ago(61));
        app.apply_health_round(auto(vec![dead(&a, 100), up(&b, OK), up(&c, OK)]));
        assert!(app.last_restart.contains_key(&a));
        assert!(!app.ha_zero_since.contains_key(&a));
        let message = app.status_message.clone().unwrap();
        assert!(message.contains("Restarted"), "{}", message);

        // Still dead right after: no second restart until the cooldown ends
        app.ha_zero_since.insert(a.clone(), ago(61));
        let first = app.last_restart[&a];
        app.apply_health_round(auto(vec![dead(&a, 100), up(&b, OK), up(&c, OK)]));
        assert_eq!(app.last_restart[&a], first);

        app.last_restart.insert(a.clone(), ago(301));
        app.apply_health_round(auto(vec![dead(&a, 100), up(&b, OK), up(&c, OK)]));
        assert!(app.last_restart[&a] > first);
    }

    #[test]
    fn a_cloudflared_still_retrying_is_left_alone() {
        let (mut app, a, b, c) = checked_demo();
        app.ha_zero_since.insert(a.clone(), ago(120));

        // Zero connections for two minutes, but it logged a retry recently
        app.apply_health_round(auto(vec![dead(&a, 20), up(&b, OK), up(&c, OK)]));
        assert!(!app.last_restart.contains_key(&a));

        // Any connection clears the clock
        app.apply_health_round(auto(vec![
            with_ha(&a, Probe::ServerError(530), 0, 1),
            up(&b, OK),
            up(&c, OK),
        ]));
        assert!(!app.ha_zero_since.contains_key(&a));
    }

    #[test]
    fn unknown_connection_counts_neither_start_nor_clear_the_stall_clock() {
        let (mut app, a, b, c) = checked_demo();
        let unknown = ProbeResult {
            ha_before: None,
            ha_after: None,
            ..dead(&a, 100)
        };
        app.apply_health_round(auto(vec![unknown, up(&b, OK), up(&c, OK)]));
        assert!(!app.ha_zero_since.contains_key(&a));

        app.ha_zero_since.insert(a.clone(), ago(30));
        let unknown = ProbeResult {
            ha_before: None,
            ha_after: None,
            ..dead(&a, 100)
        };
        app.apply_health_round(auto(vec![unknown, up(&b, OK), up(&c, OK)]));
        assert!(app.ha_zero_since.contains_key(&a));
    }

    #[test]
    fn a_tunnel_that_answers_is_never_restarted() {
        let (mut app, a, b, c) = checked_demo();
        app.ha_zero_since.insert(a.clone(), ago(120));
        let answering = ProbeResult {
            probe: OK,
            ..dead(&a, 100)
        };
        app.apply_health_round(auto(vec![answering, up(&b, OK), up(&c, OK)]));
        assert!(!app.last_restart.contains_key(&a));
    }

    #[test]
    fn a_manual_check_reports_a_pending_failure() {
        let (mut app, a, _, _) = checked_demo();
        app.apply_health_round(HealthRound {
            results: vec![up(&a, BAD_GATEWAY)],
            manual: true,
        });
        assert_eq!(health_of(&app, &a), HealthStatus::Healthy);
        let message = app.status_message.clone().unwrap();
        assert!(message.contains("HTTP 502"), "{}", message);
        assert!(message.contains("1 of 3 failed checks"), "{}", message);
    }

    #[test]
    fn utc_timestamps_match_cloudflared() {
        assert_eq!(utc_timestamp_at(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_timestamp_at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_timestamp_at(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(utc_timestamp_at(1_794_543_038), "2026-11-13T04:10:38Z");
    }

    #[test]
    fn health_log_lines_show_the_probe_and_connection_counts() {
        let line = health_log_line(&with_ha("pivx", SILENT, 4, 2), " not counted");
        assert_eq!(line, "pivx fail timeout ha=4->2 not counted");
        let line = health_log_line(
            &ProbeResult {
                name: "rochen".into(),
                probe: OK,
                ha_before: None,
                ha_after: Some(4),
                log_quiet: None,
            },
            "",
        );
        assert_eq!(line, "rochen ok HTTP 200 ha=?->4");
    }
}
