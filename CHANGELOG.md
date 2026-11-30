## Changelog

### v1.1.2

- **Restart a cloudflared that gave up** - After a long run of failed reconnects, cloudflared can stop retrying: the process stays alive with no connections to Cloudflare and nothing more in its log, so the tunnel stays dead (with a green dot in the list) until it's restarted by hand. ytunnel now restarts it when its health check fails, it has had no edge connections for a minute, and its log has been silent for a minute, since a cloudflared that's still retrying logs every attempt. Each restart sends a "Tunnel Restarted" notification and is written to `health.log`, and the same tunnel is restarted at most once every 5 minutes

### v1.1.1

- **No down notifications while cloudflared is reconnecting** - 1.1.0 still reported a tunnel down when the network stayed unsettled for a few minutes: the tunnels lost their Cloudflare connections at different moments, some kept answering, so nothing looked like a full outage, and a tunnel that was reconnecting for 80 seconds hit 3 failed checks. A failed check no longer counts while that tunnel's cloudflared has been short of its usual 4 edge connections at any point in the last minute, since it's already reconnecting. The count is read just before and just after each probe, and every 5 seconds for the selected tunnel. A tunnel that keeps failing for 5 minutes is reported down regardless, so one that can't reconnect at all is still caught
- **Offline detection covers partial outages** - This machine is treated as offline when more than half the tunnels get no response at all in the same check, not only when every one fails. A 5xx response doesn't count toward this, since it means Cloudflare answered and the problem is the tunnel or its origin
- **`health.log`** - Every health check is written to `health.log` in the ytunnel config folder: one line per tunnel with the result (HTTP status, timeout or connection failure), cloudflared's connection count before and after the probe, and whether a failure counted toward marking it down. Timestamps are UTC to match the tunnel logs. Rotates to `health.log.1` at 1 MB
- **Clearer manual checks** - `h` now says why a check failed (HTTP status, timeout or no connection) and whether the failure was counted

### v1.1.0

- **Fewer false down/up notifications** - A tunnel was marked down, with a notification, the first time a single health probe failed, so any short Wi-Fi or DNS drop on this machine produced a "Tunnel Down" and a "Tunnel Up" for every tunnel. A tunnel is now marked down only after 3 failed checks in a row (about 90 seconds), and one successful check clears it. The probe timeout is 10 seconds instead of 5
- **Offline detection** - When every tunnel fails the same check, the problem is this machine's network, not the tunnels. ytunnel now leaves the tunnels' state alone, shows that the machine may be offline, and sends one notification if it lasts through 3 checks, plus one when the tunnels answer again
- **Health checks don't freeze the UI** - Probes run in the background, so a check during an outage no longer locks the TUI for the length of the timeout
- **Live log tail** - The log panel reads new lines from the log file every second, instead of only after start, stop or import
- **Scrollable log panel** - `Tab` moves focus to the logs; then `PgUp`/`PgDn`, `Ctrl+U`/`Ctrl+D`, `Home`/`End` and the mouse wheel scroll through the last 5000 lines. The panel follows new lines until you scroll up, and stays put while you read. Long lines wrap without pushing the newest line out of view, and large log files open instantly because only the end is read
- **Mouse support** - Click a pane to focus it and click a tunnel to select it. The mouse wheel scrolls whichever pane is under the pointer: the logs, or the tunnel selection. Mouse movement isn't reported, so it costs nothing. To select text, hold `Shift` while dragging (`Option` in Terminal.app)
- **Log colours** - Debug lines are white instead of grey, and HTTP response lines are coloured by status class (2xx green, 3xx cyan, 4xx yellow, 5xx magenta)
- **Brighter help bar** - The key hints at the bottom are white instead of dark grey

### v1.0.0

- **`ytunnel doctor`** - New command that reports leftovers: DNS records still pointing at deleted tunnels, and local state entries whose Cloudflare tunnel is gone. `--fix` removes them (with a prompt), `--all` checks every configured account
- **Fix DNS records surviving tunnel deletion** - Deleting an ephemeral tunnel, from the TUI or via `ytunnel delete`, removed the tunnel but left its CNAME behind. `ytunnel run` creates a DNS record, so any run that was killed rather than stopped cleanly left one stranded
- **Match DNS records by tunnel, not by hostname** - Cleanup now finds records by what they point at (`<tunnel-id>.cfargotunnel.com`) instead of a hostname remembered in local state. This works when the local config is gone, when the zone has changed, and when state has drifted
- **Report DNS cleanup honestly** - `ytunnel delete` printed `✓ Deleted DNS record` whether or not the delete succeeded, and the TUI swallowed the error entirely. Failures are now reported, and deletion stops rather than orphaning the record

### v0.9.0

- **Show tunnels ytunnel didn't create** - `ytunnel list` and the TUI now query Cloudflare and list every tunnel on the account, not just the ones in local state. Tunnels created in the dashboard, by hand with `cloudflared`, or running on another machine appear marked `[not managed by ytunnel]` instead of being silently omitted
- **Cloudflare-reported status for unmanaged tunnels** - Shows `healthy` / `degraded` / `down` / `inactive` straight from the API, since there's no local process to inspect
- **Clearer refusals** - Start, stop, restart, edit, auto-start, import, and delete now explain why they don't apply to an unmanaged tunnel instead of silently doing nothing
- **Fix `list` reporting an empty account** - It printed "No tunnels configured" for accounts that had tunnels, as long as ytunnel hadn't created them
- **Background tunnel discovery** - The TUI draws local tunnels immediately and folds in the Cloudflare listing when it arrives, so the API call never delays startup. Results are cached for 60 seconds; `r` forces a re-query
- **Concurrent health checks** - Health probes now run in parallel instead of one tunnel at a time, and the first check happens after the initial render rather than before it

### v0.8.0

- **Self-update** (`ytunnel update`) — checks GitHub Releases for the latest version and replaces the binary in-place. Detects Homebrew and cargo installs and suggests the appropriate upgrade command instead
- **Update check** (`ytunnel update --check`) — just prints whether a newer version is available, without installing
- **Automatic update notifications** — after CLI commands, ytunnel checks a local cache (refreshed every 24 hours in the background) and prints a one-liner hint to stderr when a newer version is available

### v0.7.1

- **Static Linux binaries** - Linux releases now use musl instead of glibc, producing fully static binaries that run on any Linux distro regardless of glibc version (fixes Raspberry Pi OS compatibility)

### v0.7.0

- **Auto-repair DNS on start** - `start` and `restart` now ensure the CNAME DNS record exists, automatically recreating it if manually deleted

### v0.6.0

- **Tunnel details panel** - New fixed-height panel above logs shows destination URL and public hostname
- **Fix DNS cleanup on delete** - CNAME records are now properly deleted when removing a tunnel
- **Compact metrics panel** - Reduced metrics section height for better log visibility

### v0.5.0

- **Edit tunnel** - Press `e` in TUI to edit a tunnel's target URL or zone/domain without recreating it
- **Animated spinner** - Braille dots spinner animation during async operations (create, start, stop, restart, delete)
- **Cancel operations** - Press `Esc` or `Ctrl+C` to cancel in-progress operations
- **Ctrl+C to quit** - Standard terminal behavior, exits the TUI cleanly
- **Ctrl+Z to suspend** - Suspend the app and resume with `fg`

### v0.4.0

- **Multi-account support** - Manage tunnels across multiple Cloudflare accounts with different API tokens
  - `ytunnel init` now prompts for account name and supports adding additional accounts
  - `ytunnel account list/select/remove/default` commands for account management
  - `--account` flag on all commands to override the default account
  - Press `;` in TUI to cycle through accounts
- **Ephemeral tunnel cleanup** - `ytunnel run` now automatically cleans up DNS records and tunnels on Ctrl+C
- **Text selection in TUI** - Removed mouse capture to allow selecting and copying log text

### v0.3.3

- **Updated dependencies** - ratatui 0.30, crossterm 0.29

### v0.3.2

- **Fix init check** - TUI now properly exits with message if `ytunnel init` hasn't been run

### v0.3.1

- **Homebrew tap support** - Install via `brew install yetidevworks/ytunnel/ytunnel`

### v0.3.0

- **Health indicators in tunnel list** - Show red ⚠ warning next to unhealthy tunnels
- **Check all tunnels health** - Periodic health checks now run for all running tunnels, not just selected

### v0.2.0

- **Remote desktop support** - Fixed TUI input issues when using remote desktop/screen sharing (supports key repeat events and paste input)
- **Fixed add tunnel modal** - Input text now renders correctly in the add tunnel dialog
- **Reset command** - Added `ytunnel reset` to remove all configuration and start fresh
- **Init protection** - Prevents accidental re-initialization if already configured

### v0.1.0

- Initial release with TUI dashboard, persistent tunnels, ephemeral mode, and live metrics