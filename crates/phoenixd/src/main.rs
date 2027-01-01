//! `phoenixd` — single-writer local daemon (D7).
//!
//! Serves the HTTP API on a loopback address by default. With LAN access on (`--lan`,
//! `<data_dir>/server.json`, or the tray menu) it binds `0.0.0.0:<port>` and every `/api/*`
//! route requires a bearer token: the persistent `<data_dir>/mobile.token` for the phone, or the
//! per-run `rpc.token` for local clients. `/rpc`, `/rpc/bin`, `/mcp` and `/api/desktop/*` stay
//! local-only even then: loopback peer, loopback `Host` and `rpc.token`, never `mobile.token`. An
//! explicit non-loopback `--listen` address needs `--auth-token`. On loopback the daemon mints a
//! random per-run token (`rpc.token`) that desktop clients must present on `/rpc`, `/rpc/bin`,
//! `/mcp`, `GET /api/server/pairing` and every mutating `/api/*` route, because the port is
//! reachable by any local process.

// Release builds on Windows are GUI-subsystem so launching from Explorer or at login never opens
// a console window; `--help`, `--version` and `--foreground` re-attach to the parent console.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use phoenixd::server::{ServerConfig, ServerControl};
use phoenixd::{http, maintenance, state, tray};
use tracing_subscriber::EnvFilter;

/// Environment variable used when `--auth-token` is not passed (legacy fallback kept).
const AUTH_TOKEN_ENV: &str = "SUZAKUD_AUTH_TOKEN";
const LEGACY_AUTH_TOKEN_ENV: &str = "PHOENIXD_AUTH_TOKEN";

/// File name of the generated per-run bearer token inside the data directory.
const RPC_TOKEN_FILE: &str = "rpc.token";
/// Binds the running daemon's database to its token without publishing either value.
const RPC_LIBRARY_FILE: &str = "rpc.library";

#[derive(Debug, Parser)]
#[command(name = "suzakud", about = "Suzaku background server")]
struct Args {
    /// Path to the SQLite database file (created if missing). Defaults to the per-user data
    /// directory: `%LOCALAPPDATA%\Suzaku\suzaku.db` on Windows,
    /// `~/Library/Application Support/Suzaku/suzaku.db` on macOS, and
    /// `$XDG_DATA_HOME/suzaku/suzaku.db` (or `~/.local/share/suzaku/suzaku.db`) elsewhere. An
    /// existing legacy `Phoenix/phoenix.db` (`phoenix/phoenix.db` on Linux) is used instead when
    /// present, so libraries created before the rebrand keep opening in place.
    #[arg(long)]
    db: Option<PathBuf>,

    /// HTTP listen address. Defaults to `127.0.0.1` and the port from `server.json` (47120).
    #[arg(long)]
    listen: Option<SocketAddr>,

    /// Enable mobile LAN access for this run: bind `0.0.0.0:<port>` and require a bearer token
    /// on all API routes. The tray menu and `server.json` (`lan_enabled`) set it persistently.
    #[arg(long)]
    lan: bool,

    /// Bearer token required on the RPC endpoints. Falls back to `SUZAKUD_AUTH_TOKEN` (or legacy `PHOENIXD_AUTH_TOKEN`).
    #[arg(long)]
    auth_token: Option<String>,

    /// Directory for daemon runtime files such as the generated `rpc.token`.
    /// Defaults to the per-user directory for a portable library, beside other explicit databases.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Do not show the system-tray icon (on Windows the tray is on by default) and skip the
    /// per-user single-instance check. Used by tests and explicit headless runs.
    #[arg(long)]
    no_tray: bool,

    /// Show the Windows system-tray icon automatically whenever Suzaku Desktop is not running or
    /// does not own a visible tray icon, and hide it while Desktop owns the tray. Skips the
    /// per-user single-instance check like `--no-tray`. Used when Suzaku Desktop or `--mcp-stdio`
    /// launches the background server.
    #[arg(long)]
    tray_fallback: bool,

    /// Run attached to the launching terminal: no tray icon, logs go to stderr.
    #[arg(long)]
    foreground: bool,

    /// Run as a standard MCP JSON-RPC 2.0 stdio server (for Claude Desktop, Cursor, Codex, etc.).
    /// Proxies to the running `suzakud` HTTP server, starting it in the background (detached, as
    /// Suzaku Desktop does) when nothing answers, so live Suzaku Desktop control works and the
    /// desktop never finds the library locked by this client. Opens the library DB directly only
    /// when that server cannot be started.
    #[arg(long)]
    mcp_stdio: bool,
}

/// Re-attaches to the launching console so help text and foreground logs are visible even though
/// release builds on Windows are GUI-subsystem. Must run before `Args::parse()`.
/// Deliberately excludes `--mcp-stdio`, which always communicates over redirected pipes.
fn attach_console_if_interactive() {
    if cfg!(windows)
        && std::env::args().skip(1).any(|arg| {
            matches!(
                arg.as_str(),
                "--help" | "-h" | "--version" | "-V" | "--foreground"
            )
        })
    {
        tray::attach_parent_console();
    }
}

/// Per-user default location of the database (see `--db`): `Suzaku/suzaku.db`, the legacy
/// `Phoenix/phoenix.db` when one already exists, or wherever the library was moved to
/// (`phoenix_db::layout::default_db_path`, shared with the desktop and the CLI).
fn default_db_path() -> PathBuf {
    phoenix_db::layout::default_db_path().unwrap_or_else(|| PathBuf::from("suzaku.db"))
}

/// Brings the library's files up to the current layout; see `phoenix_db::layout::prepare`.
fn prepare_layout(db_path: &Path, data_dir: &Path) -> anyhow::Result<phoenix_db::layout::Layout> {
    std::fs::create_dir_all(data_dir)?;
    let user = phoenix_db::layout::user_dir();
    let (layout, report) = phoenix_db::layout::prepare(db_path, user.as_deref(), &mut |line| {
        tracing::info!("{line}")
    })?;
    if let Some(report) = report {
        tracing::info!(
            db = %report.db_path.display(),
            backup = ?report.backup_dir,
            files = report.files_copied,
            bytes = report.bytes_copied,
            "moved the library's data into its suzaku folder"
        );
    }
    Ok(layout)
}

/// Logs to stderr, or to `<data_dir>/suzakud.log` when there is no console to write to.
fn init_logging(log_file: Option<&Path>) -> anyhow::Result<()> {
    let filter = EnvFilter::from_default_env().add_directive("info".parse()?);
    if let Some(path) = log_file {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }
    Ok(())
}

/// Whether this run is the per-user standalone background server (no `--no-tray`, no
/// `--tray-fallback`, no `--foreground`): it takes the single-instance lock, and on Windows shows
/// its tray icon immediately unless Desktop owns the tray.
fn background_mode(no_tray: bool, tray_fallback: bool, foreground: bool) -> bool {
    !no_tray && !tray_fallback && !foreground
}

/// How `suzakud` manages its Windows system-tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayPolicy {
    /// Never show a daemon tray icon (non-Windows, `--no-tray`, or `--foreground`).
    Off,
    /// Show immediately at startup unless Suzaku Desktop already owns a tray icon, and hide while
    /// Desktop owns the tray.
    Immediate,
    /// Start hidden for a short grace window (so a Desktop-spawned daemon never flickers a second
    /// icon), then show automatically whenever Desktop is absent or has no visible tray icon.
    Fallback,
}

fn resolve_tray_policy(no_tray: bool, tray_fallback: bool, foreground: bool) -> TrayPolicy {
    if !cfg!(windows) || no_tray || foreground {
        TrayPolicy::Off
    } else if tray_fallback {
        TrayPolicy::Fallback
    } else {
        TrayPolicy::Immediate
    }
}

/// Whether logs go to `<data_dir>/suzakud.log` instead of stderr: never with `--foreground`;
/// always on Windows (release builds have no console); elsewhere whenever stderr is not a
/// terminal, so a daemon spawned detached with null stdio still leaves a log behind.
fn logs_to_file(foreground: bool, stderr_is_terminal: bool) -> bool {
    !foreground && (cfg!(windows) || !stderr_is_terminal)
}

/// Resolves once `quit` flips to `true` (tray "Quit", or Ctrl-C when running in a terminal).
async fn wait_for_quit(mut quit: tokio::sync::watch::Receiver<bool>) {
    while !*quit.borrow_and_update() {
        if quit.changed().await.is_err() {
            return;
        }
    }
}

/// A library carried to another machine must never carry the owner's
/// server credentials. Preserve per-database isolation for custom servers.
fn default_runtime_dir(
    db: &Path,
    explicit: bool,
    user: Option<PathBuf>,
) -> anyhow::Result<PathBuf> {
    let parent = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let portable = parent
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(phoenix_db::layout::DATA_DIR_NAME))
        && (parent.join(phoenix_db::layout::MANIFEST_FILE).exists()
            || parent.parent().is_some_and(|root| {
                root.join("metadata.json").exists() && root.join("images").is_dir()
            }));
    if portable {
        return user.ok_or_else(|| {
            anyhow::anyhow!("Choose a machine-local --data-dir for the background server.")
        });
    }
    if explicit {
        return Ok(parent.to_path_buf());
    }
    Ok(user.unwrap_or_else(|| parent.to_path_buf()))
}

/// Where MCP reads Settings → MCP & Sync: Suzaku Desktop's settings file in the per-user
/// directory `user`. Never the runtime data dir: an explicit `--db` (or `--data-dir`) moves
/// that elsewhere, while the desktop always saves its settings in the per-user directory.
fn mcp_settings_path(user: Option<PathBuf>) -> Option<PathBuf> {
    user.map(|dir| dir.join(phoenix_db::layout::DESKTOP_SETTINGS_FILE))
}

fn main() -> anyhow::Result<()> {
    attach_console_if_interactive();
    let args = Args::parse();

    let explicit_db = args.db.is_some();
    let mut db_path = args.db.clone().unwrap_or_else(default_db_path);
    let data_dir = match args.data_dir.clone() {
        Some(dir) => dir,
        None => default_runtime_dir(&db_path, explicit_db, phoenix_db::layout::user_dir())?,
    };
    if args.mcp_stdio {
        return run_mcp_stdio(&db_path, &data_dir);
    }

    let background = background_mode(args.no_tray, args.tray_fallback, args.foreground);
    let tray_policy = resolve_tray_policy(args.no_tray, args.tray_fallback, args.foreground);
    // Only one standalone background server per user on every platform; desktop/stdio-spawned
    // servers (`--tray-fallback`/`--no-tray`) and foreground runs rely on `DaemonLocks` + port bind.
    if background && !tray::acquire_single_instance() {
        // Exit quietly when detached (login item, background launch); print a hint in a terminal.
        if std::io::stderr().is_terminal() {
            eprintln!("suzakud: Suzaku Server is already running for this user");
        }
        return Ok(());
    }

    std::fs::create_dir_all(&data_dir)?;

    // Without a console to read them (Windows, or a detached launch with stderr not on a
    // terminal, e.g. the desktop app's null stdio) logs would vanish, so write a log file.
    let log_file = logs_to_file(args.foreground, std::io::stderr().is_terminal())
        .then(|| data_dir.join("suzakud.log"));
    init_logging(log_file.as_deref())?;
    // Does nothing unless the build has a Sentry address, and sends nothing unless the switch in
    // the desktop's settings is on. The per-user directory holds that choice, not `data_dir`.
    phoenix_crash::install(
        phoenix_crash::Component::Daemon,
        phoenix_db::layout::user_dir(),
    );

    // Bring the library's files up to the current layout (data in `<library>/suzaku/`, a pending
    // database move) before the runtime opens the database. Snapshot recovery needs confirmation.
    let layout = match prepare_layout(&db_path, &data_dir) {
        Ok(layout) => layout,
        Err(error) => {
            tracing::error!(%error, "suzakud failed");
            return Err(error);
        }
    };
    db_path = layout.db_path.clone();

    // Build the Tokio runtime explicitly so we can call `shutdown_timeout` on exit — otherwise
    // dropping a `#[tokio::main]` runtime waits indefinitely for any `spawn_blocking` hydration
    // task, leaving the process alive without its tray icon and holding the single-instance mutex.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    // Hold both locks through runtime shutdown so RPC workers can finish their writes.
    let locks = match DaemonLocks::acquire(&db_path, &data_dir) {
        Ok(locks) => locks,
        Err(error) => {
            tracing::error!(%error, "suzakud failed");
            return Err(error);
        }
    };
    // Pin the portable handoff point before touching even staging files.
    // A losing startup must never sweep a live upload owned by the running daemon.
    let _catalog = phoenix_db::writer::shared_lease(&db_path)?;
    phoenixd::api::discard_interrupted_streams(&layout.data_dir);
    let result = rt.block_on(run_daemon(args, db_path, data_dir, layout, tray_policy));
    if let Err(ref error) = result {
        tracing::error!(%error, "suzakud failed");
    }
    rt.shutdown_timeout(Duration::from_secs(5));
    drop(locks);
    result
}

#[derive(Debug)]
struct DataDirLock(std::fs::File);

impl Drop for DataDirLock {
    fn drop(&mut self) {
        // A concurrent Unix spawn can inherit the open file description until exec.
        // Closing our descriptor alone would leave the flock held in that window.
        let _ = self.0.unlock();
    }
}

/// Takes an advisory lock on `<data_dir>/suzakud.lock` without waiting.
fn lock_data_dir(data_dir: &Path) -> anyhow::Result<DataDirLock> {
    let path = data_dir.join("suzakud.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(DataDirLock(file)),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "another suzakud already uses the data dir {}",
            data_dir.display()
        ),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// The server and MCP fallback take the database writer first, then protect `rpc.token`
/// even against a daemon using a different database. Fields drop in reverse acquisition order.
#[derive(Debug)]
struct DaemonLocks {
    _data_dir: DataDirLock,
    _writer: phoenix_db::WriterLock,
}

impl DaemonLocks {
    fn acquire(db_path: &Path, data_dir: &Path) -> anyhow::Result<Self> {
        let writer = phoenix_db::WriterLock::acquire(db_path)?;
        let data_dir = lock_data_dir(data_dir)?;
        Ok(Self {
            _data_dir: data_dir,
            _writer: writer,
        })
    }
}

/// Address to bind for the current LAN setting.
fn bind_addr(base: SocketAddr, lan: bool) -> SocketAddr {
    match (lan, base.ip().is_loopback()) {
        (true, true) => SocketAddr::from(([0, 0, 0, 0], base.port())),
        (false, false) => SocketAddr::from(([127, 0, 0, 1], base.port())),
        _ => base,
    }
}

/// Binds `addr`, retrying briefly while a previous listener on the same port is still closing.
async fn bind_with_retry(
    addr: SocketAddr,
    attempts: u32,
) -> std::io::Result<tokio::net::TcpListener> {
    let mut last = None;
    for attempt in 0..attempts.max(1) {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                last = Some(error);
                if attempt + 1 < attempts {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.expect("at least one attempt"))
}

async fn run_daemon(
    args: Args,
    db_path: PathBuf,
    data_dir: PathBuf,
    layout: phoenix_db::layout::Layout,
    tray_policy: TrayPolicy,
) -> anyhow::Result<()> {
    let explicit_token = args
        .auth_token
        .clone()
        .filter(|token| !token.is_empty())
        .or_else(|| {
            std::env::var(AUTH_TOKEN_ENV)
                .ok()
                .filter(|token| !token.is_empty())
        })
        .or_else(|| {
            std::env::var(LEGACY_AUTH_TOKEN_ENV)
                .ok()
                .filter(|token| !token.is_empty())
        });

    let config = ServerConfig::load(&data_dir);
    let base_listen = args
        .listen
        .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], config.port)));
    // An explicit non-loopback `--listen` is LAN access chosen on the command line.
    let explicit_lan = !base_listen.ip().is_loopback();
    if explicit_lan && explicit_token.is_none() {
        anyhow::bail!(
            "refusing to listen on non-loopback address {base_listen} without --auth-token or {AUTH_TOKEN_ENV}"
        );
    }
    let lan_initial = args.lan || config.lan_enabled || explicit_lan;
    let control = Arc::new(ServerControl::new(
        &data_dir,
        base_listen.port(),
        lan_initial,
    )?);

    // Claim the port before touching the token file or the DB (`main` already holds the
    // database's writer lock): a second phoenixd on the same port exits here without
    // overwriting the running daemon's token.
    let first_addr = bind_addr(base_listen, control.lan_enabled());
    let mut listener = tokio::net::TcpListener::bind(first_addr)
        .await
        .map_err(|e| {
            anyhow::anyhow!("cannot listen on {first_addr} (is suzakud already running?): {e}")
        })?;

    let bearer_token = match explicit_token {
        Some(token) => token,
        None => {
            let token = generate_rpc_token()?;
            let token_path = data_dir.join(RPC_TOKEN_FILE);
            persist_rpc_token(&token_path, &token)?;
            tracing::info!(
                token_file = %token_path.display(),
                "generated a per-run rpc bearer token"
            );
            token
        }
    };

    // Lazy open: SQLite is ready immediately and the in-memory index is only built if an RPC or
    // MCP request needs it, so the library API and `/health` answer at once on huge libraries.
    let mut app_state = state::DaemonState::open_lazy(&db_path)?
        .with_data_dir(&data_dir)
        .with_library_dir(&layout.data_dir);
    // Publish only after opening the prepared database (which may have moved at startup).
    phoenix_core::atomic_fs::write(
        &data_dir.join(RPC_LIBRARY_FILE),
        rpc_library_id(&db_path, &bearer_token)?.as_bytes(),
        phoenix_core::atomic_fs::WriteOptions::CACHE.private(),
    )?;
    if let Some(settings) = mcp_settings_path(phoenix_db::layout::user_dir()) {
        app_state = app_state.with_mcp_settings(settings);
    }

    // A phone batch edit that a crash or kill cut short is rolled back now, in small chunks, not
    // when somebody next edits (see `matching.rs`).
    {
        let state = app_state.clone();
        std::thread::spawn(move || match phoenixd::api::recover_interrupted(&state) {
            Ok(0) => {}
            Ok(batches) => tracing::warn!(batches, "rolled back interrupted batch edits"),
            Err(error) => {
                tracing::warn!(error = %error.message, "could not roll back an interrupted batch edit");
            }
        });
    }

    // Pre-warm the default locked-view mobile directory cache (serialized JSON + pre-compressed
    // gzip) in the background right after the listener is bound, so the very first phone connect
    // answers from RAM in milliseconds instead of waiting on a cold SQLite + JSON pass.
    {
        let state = app_state.clone();
        let _ = std::thread::Builder::new()
            .name("suzakud-dir-warm".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                match phoenixd::api::prewarm_mobile_directory(&state) {
                    Ok(bytes) => tracing::info!(
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        bytes,
                        "pre-warmed mobile directory cache"
                    ),
                    Err(error) => tracing::debug!(
                        error = %error.message,
                        "skipped mobile directory pre-warm"
                    ),
                }
            });
    }

    let (quit_tx, quit_rx) = tokio::sync::watch::channel(false);
    let quit_tx = Arc::new(quit_tx);

    // Housekeeping: 30-day trash auto-purge and 90-day op-log prune (`PHOENIXD_TRASH_RETENTION_DAYS`
    // / `PHOENIXD_OP_LOG_RETENTION_DAYS`, `0` disables), first pass a minute after startup.
    let retention = maintenance::RetentionPolicy::from_env();
    tracing::info!(
        trash_days = retention.trash_days,
        op_log_days = retention.op_log_days,
        tombstone_days = retention.tombstone_days,
        "scheduling retention passes"
    );
    tokio::spawn(maintenance::run_retention_loop(
        app_state.clone(),
        retention,
        maintenance::FIRST_PASS_DELAY,
        maintenance::PASS_INTERVAL,
        quit_rx.clone(),
    ));
    tokio::spawn(maintenance::run_snapshot_loop(
        layout.clone(),
        phoenix_db::layout::SNAPSHOT_CHECK_INTERVAL,
        quit_rx.clone(),
    ));
    tokio::spawn(maintenance::run_backup_loop(
        app_state.clone(),
        phoenix_db::layout::BACKUP_CHECK_INTERVAL,
        quit_rx.clone(),
    ));
    let tray_handle = match tray_policy {
        TrayPolicy::Off => None,
        TrayPolicy::Immediate | TrayPolicy::Fallback => {
            let tray_quit = Arc::clone(&quit_tx);
            let initially_visible = tray_policy == TrayPolicy::Immediate;
            tray::start_with_visibility(
                tray::TrayActions {
                    on_quit: Box::new(move || {
                        let _ = tray_quit.send(true);
                    }),
                    server: Arc::clone(&control),
                },
                initially_visible,
            )
        }
    };
    let tray_handoff_task = tray_handle.as_ref().map(|handle| {
        let vis = handle.visibility();
        let bridge = Arc::clone(&app_state.desktop_bridge);
        let quit_rx = quit_rx.clone();
        let initially_visible = tray_policy == TrayPolicy::Immediate;
        let startup_grace = if tray_policy == TrayPolicy::Fallback {
            Duration::from_secs(3)
        } else {
            Duration::ZERO
        };
        tokio::spawn(async move {
            let mut last_visible = initially_visible;
            if !startup_grace.is_zero() {
                // Pin & enable notification BEFORE checking current state so no transition is missed.
                let notified = bridge.tray_notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !bridge.desktop_owns_tray() {
                    tokio::select! {
                        () = wait_for_quit(quit_rx.clone()) => return,
                        () = notified => {}
                        () = tokio::time::sleep(startup_grace) => {}
                    }
                }
            }
            loop {
                // Enable `tray_notified()` BEFORE reading `desktop_owns_tray()` so transitions
                // between the read and `select!` never get missed.
                let notified = bridge.tray_notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let want_visible = !bridge.desktop_owns_tray();
                if want_visible != last_visible {
                    vis.set_visible(want_visible);
                    last_visible = want_visible;
                }
                tokio::select! {
                    () = wait_for_quit(quit_rx.clone()) => break,
                    () = notified => {}
                    // Fallback tick so a 10 s poll expiry after an unclean Desktop crash still
                    // promotes the daemon tray icon promptly.
                    () = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        })
    });
    if tray_handle.is_none() {
        let ctrl_c_quit = Arc::clone(&quit_tx);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = ctrl_c_quit.send(true);
            }
        });
    }

    // One serving round per listener: a LAN toggle ends the round and the loop rebinds.
    let result = loop {
        let local = listener.local_addr()?;
        let lan_mode = !local.ip().is_loopback();
        if !lan_mode {
            for token in control.all_mobile_tokens() {
                app_state.revoke_token(&token);
            }
        }
        let discover = || {
            let mut result = if_addrs::get_if_addrs()
                .unwrap_or_default()
                .into_iter()
                .filter(|nic| {
                    // Down adapters (an unplugged cable, a disabled switch) have no LAN.
                    !matches!(
                        nic.oper_status,
                        if_addrs::IfOperStatus::Down
                            | if_addrs::IfOperStatus::NotPresent
                            | if_addrs::IfOperStatus::LowerLayerDown
                    ) && discovery_address(local, &nic.name, nic.ip())
                })
                .map(|nic| nic.ip())
                .collect::<Vec<_>>();
            result.sort();
            result
        };
        let publish = |addresses: &[std::net::IpAddr]| {
            service_info(local, &data_dir, &config, addresses).and_then(|info| {
                let daemon = mdns_sd::ServiceDaemon::new().ok()?;
                let name = info.get_fullname().to_owned();
                if let Err(error) = daemon
                    .disable_interface(mdns_sd::IfKind::All)
                    .and_then(|_| {
                        addresses
                            .iter()
                            .try_for_each(|ip| daemon.enable_interface(mdns_sd::IfKind::Addr(*ip)))
                    })
                    .and_then(|_| daemon.register(info))
                {
                    tracing::warn!(%error, "Bonjour unavailable");
                    let _ = daemon.shutdown();
                    return None;
                }
                Some((daemon, name))
            })
        };
        let mut addresses = discover();
        let mut publication = publish(&addresses);
        tracing::info!(
            listen = %local,
            db = %db_path.display(),
            auth = "bearer",
            lan = lan_mode,
            pid = std::process::id(),
            "starting suzakud"
        );
        let router = http::build_router_with_options(
            app_state.clone(),
            http::RouterOptions {
                bearer_token: Some(bearer_token.clone()),
                extra_bearer_tokens: Vec::new(),
                allow_non_loopback_host: lan_mode,
                disable_browser_extensions: config.disable_browser_extensions,
                server: Some(Arc::clone(&control)),
                listen_addr: Some(local),
            },
        );

        // `stop` fires on quit or when the LAN setting changes.
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let watcher = {
            let control = Arc::clone(&control);
            let app_state = app_state.clone();
            let quit_rx = quit_rx.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = wait_for_quit(quit_rx) => {}
                    () = control.wait_changed() => {
                        if !control.lan_enabled() {
                            for token in control.all_mobile_tokens() {
                                app_state.revoke_token(&token);
                            }
                        }
                    }
                }
                let _ = stop_tx.send(true);
            })
        };
        use axum::serve::ListenerExt;
        let serve = axum::serve(
            listener.tap_io(|stream| {
                let keepalive = socket2::TcpKeepalive::new().with_time(Duration::from_secs(45));
                if let Err(error) = socket2::SockRef::from(&*stream).set_tcp_keepalive(&keepalive) {
                    tracing::warn!(%error, "TCP keepalive unavailable");
                }
            }),
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(wait_for_quit(stop_rx.clone()));
        // Graceful shutdown waits for open connections; cap that so "Quit" and a LAN toggle
        // always finish promptly.
        let forced_exit = async {
            wait_for_quit(stop_rx).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        };
        let serve = std::future::IntoFuture::into_future(serve);
        tokio::pin!(serve, forced_exit);
        let served = loop {
            tokio::select! {
                served = &mut serve => break served.map_err(anyhow::Error::from),
                () = &mut forced_exit => {
                    tracing::warn!("graceful shutdown timed out; closing the listener");
                    break Ok(());
                }
                () = tokio::time::sleep(Duration::from_secs(30)), if lan_mode && !config.disable_discovery => {
                    let current=discover();
                    if current!=addresses || publication.is_none() {
                        if let Some((daemon,name))=publication.take() {
                            let _=daemon.unregister(&name);
                            let _=daemon.shutdown();
                        }
                        addresses=current;
                        publication=publish(&addresses);
                    }
                }
            }
        };
        if let Some((daemon, name)) = publication {
            let _ = daemon.unregister(&name);
            let _ = daemon.shutdown();
        }
        watcher.abort();
        if served.is_err() || *quit_rx.borrow() {
            break served;
        }

        // LAN setting changed: rebind. Falling back to loopback keeps the daemon reachable.
        let wanted = bind_addr(base_listen, control.lan_enabled());
        listener = match bind_with_retry(wanted, 20).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::error!(%error, addr = %wanted, "could not rebind; falling back to loopback");
                control.disable_lan_after_failed_rebind();
                let fallback = SocketAddr::from(([127, 0, 0, 1], base_listen.port()));
                match bind_with_retry(fallback, 20).await {
                    Ok(listener) => listener,
                    Err(error) => break Err(error.into()),
                }
            }
        };
    };

    if let Some(task) = tray_handoff_task {
        task.abort();
    }
    if let Some(handle) = tray_handle {
        handle.stop();
    }
    result
}

/// Mints a 256-bit hex bearer token from the OS CSPRNG (`getrandom` on Unix and Windows).
fn generate_rpc_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|err| anyhow::anyhow!("OS CSPRNG failed while generating rpc token: {err}"))?;
    Ok(hex_encode(&bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Writes the token atomically via an exclusively created temp file (`create_new`) in the same
/// directory, then renames it into place and syncs the directory.
///
/// On Unix the file is created with mode `0600`. On Windows POSIX modes do not exist, so the
/// token relies on the per-user ACL of the data directory (`--data-dir` / `--db` parent).
fn persist_rpc_token(path: &Path, token: &str) -> anyhow::Result<()> {
    use phoenix_core::atomic_fs::{self, WriteOptions};
    use std::io::Write;

    atomic_fs::write_with(
        path,
        WriteOptions::DURABLE.private().create_parent(),
        |file| {
            file.write_all(token.as_bytes())?;
            file.write_all(b"\n")
        },
    )?;
    Ok(())
}

/// A stale identity left behind by a previous daemon must never match a new per-run token.
fn rpc_library_id(db_path: &Path, token: &str) -> std::io::Result<blake3::Hash> {
    let path = db_path.canonicalize()?;
    let mut hash = blake3::Hasher::new();
    hash.update(token.as_bytes());
    hash.update(&[0]);
    hash.update(path.as_os_str().as_encoded_bytes());
    Ok(hash.finalize())
}

/// Outcome of attempting to forward one MCP JSON-RPC line to the running loopback `phoenixd`.
enum ForwardOutcome {
    /// Could not establish a TCP connection before sending any bytes — safe to fall back locally.
    DaemonUnreachable,
    /// `phoenixd` received the request and returned a JSON-RPC reply (or `None` for notifications).
    Replied(Option<serde_json::Value>),
    /// `phoenixd` accepted the connection, so the request may already be executing or committed;
    /// NEVER re-run locally — surface an explicit JSON-RPC transport error instead.
    TransportError(String),
}

/// Runs a standard MCP JSON-RPC 2.0 server over stdin/stdout.
///
/// Forwards each JSON-RPC line to the running background server over loopback (so live Suzaku
/// Desktop control tools share the running server's bridge). When nothing answers, it starts the
/// background server itself, detached and the way Suzaku Desktop does (`--tray-fallback --db
/// --data-dir`), waits for it and forwards to it; that server keeps running after the client
/// quits, so Suzaku Desktop finds it instead of being locked out by this process. Only when that
/// server cannot be started does it open `db_path` directly, holding the database writer lock and
/// the data-dir lock for the rest of the session so two writers can never coexist.
fn run_mcp_stdio(db_path: &Path, data_dir: &Path) -> anyhow::Result<()> {
    use std::io::{BufRead, Write};

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let mut fallback: Option<(state::DaemonState, DaemonLocks)> = None;
    let mut server: Option<std::process::Child> = None;

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: serde_json::Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("parse error: {err}") }
                });
                writeln!(out, "{resp}")?;
                out.flush()?;
                continue;
            }
        };

        let reply = match forward_mcp_http_loopback(db_path, data_dir, &req) {
            ForwardOutcome::Replied(resp) => resp,
            ForwardOutcome::TransportError(msg) => mcp_transport_error(&req, msg),
            ForwardOutcome::DaemonUnreachable
                if fallback.is_none()
                    && start_background_server(db_path, data_dir, &mut server)
                        == ServerStart::Ready =>
            {
                match forward_mcp_http_loopback(db_path, data_dir, &req) {
                    ForwardOutcome::Replied(resp) => resp,
                    ForwardOutcome::TransportError(msg) => mcp_transport_error(&req, msg),
                    ForwardOutcome::DaemonUnreachable => mcp_transport_error(
                        &req,
                        "Suzaku's background server stopped right after it started".to_string(),
                    ),
                }
            }
            ForwardOutcome::DaemonUnreachable
                if server
                    .as_mut()
                    .is_some_and(|child| matches!(child.try_wait(), Ok(None))) =>
            {
                // The server this client started is still coming up (a long first-launch
                // migration): opening the database here would race it, so ask the agent to retry.
                mcp_transport_error(
                    &req,
                    "Suzaku's background server is still starting; try again in a moment"
                        .to_string(),
                )
            }
            ForwardOutcome::DaemonUnreachable => {
                let prepared = (fallback.is_none())
                    .then(|| prepare_layout(db_path, data_dir).ok())
                    .flatten();
                let db_path = prepared.as_ref().map_or(db_path, |l| l.db_path.as_path());
                if let Some(layout) = prepared.as_ref()
                    && std::fs::create_dir_all(data_dir).is_ok()
                    && let Ok(locks) = DaemonLocks::acquire(db_path, data_dir)
                    && let Ok(opened) = state::DaemonState::open_lazy(db_path)
                {
                    let library_dir = layout.data_dir.clone();
                    let mut opened = opened
                        .with_data_dir(data_dir.to_path_buf())
                        .with_library_dir(library_dir);
                    if let Some(settings) = mcp_settings_path(phoenix_db::layout::user_dir()) {
                        opened = opened.with_mcp_settings(settings);
                    }
                    fallback = Some((opened, locks));
                }
                match fallback.as_ref() {
                    Some((st, _)) => phoenixd::mcp::handle_mcp_jsonrpc(st, &req),
                    None => req.get("id").cloned().map(|id| {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32000,
                                "message": format!(
                                    "could not connect to suzakud or acquire exclusive lock for {}",
                                    db_path.display()
                                )
                            }
                        })
                    }),
                }
            }
        };

        if let Some(resp) = reply {
            writeln!(out, "{resp}")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// A JSON-RPC transport error reply for `req` (`None` for a notification, which gets no reply).
fn mcp_transport_error(req: &serde_json::Value, message: String) -> Option<serde_json::Value> {
    req.get("id").cloned().map(|id| {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32000, "message": message }
        })
    })
}

/// How long `--mcp-stdio` waits for the background server it started: MCP clients give up on
/// `initialize` after tens of seconds, so stay well inside that.
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one start-up `ping` waits for its reply. The server binds its port before it opens
/// the database, so until it serves, a connection is accepted but not answered; a short read
/// timeout keeps the whole wait close to [`SERVER_START_TIMEOUT`].
const SERVER_PING_TIMEOUT: Duration = Duration::from_secs(2);
/// How long to keep looking for a server after the one this client started has exited: it may
/// have lost the start-up race to another server (Suzaku Desktop's) that is about to answer.
const SERVER_EXIT_GRACE: Duration = Duration::from_secs(3);

/// Outcome of [`start_background_server`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerStart {
    /// A background server answers an authenticated MCP `ping`.
    Ready,
    /// The server is still starting after [`SERVER_START_TIMEOUT`].
    Starting,
    /// It could not be started, or it exited and nothing answers.
    Failed,
}

/// Starts the background server the way Suzaku Desktop does (`--tray-fallback --db --data-dir`,
/// detached, null stdio so nothing reaches the MCP stdout) unless the one this client started is
/// still running, then waits until it answers an authenticated MCP `ping`. A server that loses
/// the start-up race to another one exits on its own (writer lock, data-dir lock or port).
fn start_background_server(
    db_path: &Path,
    data_dir: &Path,
    server: &mut Option<std::process::Child>,
) -> ServerStart {
    let running = server
        .as_mut()
        .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
    if !running {
        *server = None;
        let Ok(exe) = std::env::current_exe() else {
            return ServerStart::Failed;
        };
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--tray-fallback")
            .arg("--db")
            .arg(db_path)
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Its own session (and so its own process group, with no controlling terminal), so a
            // client that stops this stdio server's group or session leaves the background
            // server running for Suzaku Desktop and the next session.
            // SAFETY: `setsid` is async-signal-safe and touches no memory of the parent.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        match spawn_detached(&mut cmd) {
            Ok(child) => {
                eprintln!(
                    "suzakud: started Suzaku's background server (pid {})",
                    child.id()
                );
                *server = Some(child);
            }
            Err(error) => {
                eprintln!("suzakud: could not start Suzaku's background server: {error}");
                return ServerStart::Failed;
            }
        }
    }
    let Some(child) = server.as_mut() else {
        return ServerStart::Failed;
    };
    wait_for_background_server(data_dir, child, SERVER_START_TIMEOUT)
}

/// Spawns `cmd` detached from this stdio server. On Windows, std spawns with handle inheritance
/// on and no handle list, so the child would also inherit this process's own stdio handles: the
/// MCP host's pipes. Holding the host's stdout or stderr write end, the background server would
/// keep the host from ever seeing EOF when it stops or restarts this process. So the std handles
/// are made non-inheritable first (this process never starts anything else that needs them), and
/// the child breaks away from the host's job object when the job allows it.
fn spawn_detached(cmd: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        };
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const ERROR_ACCESS_DENIED: i32 = 5;
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain Win32 calls on this process's own std handles; a null or invalid
            // handle (no console, nothing attached) makes `SetHandleInformation` fail harmlessly.
            unsafe {
                let handle = GetStdHandle(which);
                if !handle.is_null() {
                    let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
        // CREATE_NO_WINDOW, as Suzaku Desktop starts it. Breaking away fails with
        // ERROR_ACCESS_DENIED when the job does not allow it; then start inside the job instead.
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
        match cmd.spawn() {
            Ok(child) => Ok(child),
            Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                cmd.creation_flags(CREATE_NO_WINDOW);
                cmd.spawn()
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(windows))]
    {
        cmd.spawn()
    }
}

/// Polls with an MCP `ping` until a background server answers it with the current `rpc.token`
/// (the server binds its port before it writes the token, so a bare TCP connect is not enough).
fn wait_for_background_server(
    data_dir: &Path,
    child: &mut std::process::Child,
    timeout: Duration,
) -> ServerStart {
    let ping = serde_json::json!({ "jsonrpc": "2.0", "id": 0, "method": "ping" });
    let start = std::time::Instant::now();
    let mut exited_at: Option<std::time::Instant> = None;
    loop {
        if let ForwardOutcome::Replied(Some(_)) =
            forward_mcp_http_loopback_within(data_dir, None, &ping, SERVER_PING_TIMEOUT)
        {
            return ServerStart::Ready;
        }
        let now = std::time::Instant::now();
        if exited_at.is_none() && !matches!(child.try_wait(), Ok(None)) {
            exited_at = Some(now);
        }
        if exited_at.is_some_and(|at| now.duration_since(at) >= SERVER_EXIT_GRACE) {
            return ServerStart::Failed;
        }
        if now.duration_since(start) >= timeout {
            return if exited_at.is_some() {
                ServerStart::Failed
            } else {
                ServerStart::Starting
            };
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Forwards one JSON-RPC request to the running loopback `phoenixd` HTTP `/mcp` endpoint using
/// ONLY the primary per-run `rpc.token` (never `mobile.token`).
fn forward_mcp_http_loopback(
    db_path: &Path,
    data_dir: &Path,
    req: &serde_json::Value,
) -> ForwardOutcome {
    forward_mcp_http_loopback_within(data_dir, Some(db_path), req, Duration::from_secs(60))
}

/// [`forward_mcp_http_loopback`] with a custom read timeout for the reply.
/// Only the internal startup ping can omit the library check. Even if another daemon wins
/// the startup race, the client request goes through the check again before it is sent.
fn forward_mcp_http_loopback_within(
    data_dir: &Path,
    expected_db: Option<&Path>,
    req: &serde_json::Value,
    read_timeout: Duration,
) -> ForwardOutcome {
    use phoenix_protocol::loopback::{
        LoopbackError, LoopbackRequest, connect, read_rpc_token, send_request_on_stream,
    };
    /// Generous cap for unpaged MCP stdio responses (e.g. `phoenix_list_tags` /
    /// `phoenix_list_folders` on very large libraries).
    const MAX_MCP_STDIO_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

    let cfg = ServerConfig::load(data_dir);
    let body = match serde_json::to_vec(req) {
        Ok(b) => b,
        Err(err) => {
            return ForwardOutcome::TransportError(format!("failed to encode MCP request: {err}"));
        }
    };

    // Retry once if the daemon rotated `rpc.token` between reading the file and sending the HTTP
    // request, and tolerate a brief startup window where `suzakud` bound its TCP listener just
    // before writing `rpc.token` / `rpc.library`. Returns `(token, slept)` so callers open a fresh
    // TCP stream if we had to wait.
    let grace = Duration::from_millis(1500).min(read_timeout);
    let read_verified_token = |allow_grace: bool| -> Result<(String, bool), String> {
        let deadline = std::time::Instant::now() + if allow_grace { grace } else { Duration::ZERO };
        let mut slept = false;
        loop {
            let token_opt = read_rpc_token(data_dir);
            if let Some(token) = token_opt {
                if let Some(db_path) = expected_db {
                    let lib_path = data_dir.join(RPC_LIBRARY_FILE);
                    let matches = rpc_library_id(db_path, &token).is_ok_and(|expected| {
                        std::fs::read(&lib_path).is_ok_and(|actual| actual == expected.as_bytes())
                    });
                    if matches {
                        return Ok((token, slept));
                    }
                    // Only wait when the daemon may still be finishing startup (e.g. rpc.library
                    // missing or recently modified alongside rpc.token); fail fast on a steady-state
                    // wrong-library mismatch so we don't stall every request by 1.5 s.
                    let token_fresh = std::fs::metadata(data_dir.join(RPC_TOKEN_FILE))
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age < Duration::from_secs(3));
                    let lib_missing = !lib_path.exists();
                    if (!token_fresh && !lib_missing) || std::time::Instant::now() >= deadline {
                        return Err(
                            "Cannot verify that Suzaku's background server is using the configured \
                             library. Restart the server with the intended library and copy the \
                             MCP config again."
                                .to_string(),
                        );
                    }
                } else {
                    return Ok((token, slept));
                }
            } else if std::time::Instant::now() >= deadline {
                return Err("Could not read Suzaku's rpc.token".to_string());
            }
            slept = true;
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    let mut retried_auth = false;
    loop {
        let stream = match connect(cfg.port, Duration::from_millis(250)) {
            Ok(s) => s,
            Err(_) => return ForwardOutcome::DaemonUnreachable,
        };
        // Allow the grace window on both the initial attempt and the 401 token-rotation retry so a
        // restarting daemon that rotated `rpc.token` before rewriting `rpc.library` still converges.
        let (token, slept) = match read_verified_token(true) {
            Ok(res) => res,
            Err(msg) => return ForwardOutcome::TransportError(msg),
        };
        // If we waited for token/library files to appear, open a fresh socket so we never write to
        // a connection that the previous daemon closed during restart.
        let stream = if slept {
            drop(stream);
            match connect(cfg.port, Duration::from_millis(250)) {
                Ok(s) => s,
                Err(_) => return ForwardOutcome::DaemonUnreachable,
            }
        } else {
            stream
        };
        let resp = match send_request_on_stream(
            stream,
            LoopbackRequest {
                port: cfg.port,
                method: "POST",
                path: "/mcp",
                token: Some(&token),
                body: Some(&body),
                connect_timeout: Duration::from_millis(250),
                read_timeout,
                write_timeout: Duration::from_secs(5),
                max_response_bytes: MAX_MCP_STDIO_RESPONSE_BYTES,
            },
        ) {
            Ok(resp) => resp,
            Err(LoopbackError::Unreachable(_)) => return ForwardOutcome::DaemonUnreachable,
            Err(LoopbackError::Transport(err) | LoopbackError::InvalidResponse(err)) => {
                return ForwardOutcome::TransportError(format!("suzakud /mcp error: {err}"));
            }
        };
        if resp.status == 401 && !retried_auth {
            retried_auth = true;
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        if resp.status == 202 {
            return ForwardOutcome::Replied(None);
        }
        if resp.status != 200 {
            return ForwardOutcome::TransportError(format!(
                "suzakud /mcp returned `{}`",
                resp.status_line
            ));
        }
        if resp.body.is_empty() {
            return ForwardOutcome::Replied(None);
        }
        return match serde_json::from_slice(&resp.body) {
            Ok(parsed) => ForwardOutcome::Replied(Some(parsed)),
            Err(err) => ForwardOutcome::TransportError(format!(
                "invalid JSON MCP reply from suzakud: {err}"
            )),
        };
    }
}

// Unix interface names that are tunnels, VPNs, containers or point-to-point links.
const TUNNEL_PREFIXES: &[&str] = &[
    "utun",
    "tun",
    "tap",
    "wg",
    "tailscale",
    "zerotier",
    "wireguard",
    "vpn",
    "docker",
    "veth",
    "virbr",
    "br-",
    "awdl",
    "ppp",
    "cni",
    "flannel",
    "kube",
    "lxc",
    "lxd",
    "vmnet",
    "vboxnet",
];
// Parts of friendly adapter names that are not the LAN the phone is on: Windows' Hyper-V / WSL
// switches ("vEthernet (WSL)", "vEthernet (Default Switch)"), hypervisor host-only adapters, VPN
// and overlay clients, container networks. Matched anywhere in the name, case-insensitively.
const VIRTUAL_NAMES: &[&str] = &[
    "vethernet",
    "hyper-v",
    "wsl",
    "virtualbox",
    "vboxnet",
    "vmware",
    "vmnet",
    "docker",
    "podman",
    "tailscale",
    "zerotier",
    "wireguard",
    "nordlynx",
    "openvpn",
    "tap-windows",
    "anyconnect",
    "globalprotect",
    "forticlient",
    "hamachi",
    "npcap",
    "teredo",
    "isatap",
    "bluetooth",
    "loopback",
    "pseudo",
    "vpn",
];

// Deliberately advertise no credentials, paths, user names or library metadata.
fn discovery_address(local: SocketAddr, interface: &str, ip: std::net::IpAddr) -> bool {
    let name = interface.to_ascii_lowercase();
    if ip.is_loopback()
        || (!local.ip().is_unspecified() && local.ip() != ip)
        || (local.is_ipv4() && ip.is_ipv6())
        || TUNNEL_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || VIRTUAL_NAMES.iter().any(|part| name.contains(part))
    {
        return false;
    }
    match ip {
        std::net::IpAddr::V4(v) => v.is_private() || v.is_link_local(),
        std::net::IpAddr::V6(v) => v.is_unique_local() || v.is_unicast_link_local(),
    }
}

/// The persistent 12-hex-digit Bonjour host suffix in `<directory>/bonjour-id`, created on first
/// use. The file is written atomically and durably; one that is unreadable as an id (torn by a
/// crash in an older build, or edited by hand) is replaced with a fresh id, because keeping it
/// would turn discovery off for good. `None` only when the file cannot be read or written.
fn bonjour_suffix(directory: &Path) -> Option<String> {
    let id = directory.join("bonjour-id");
    match std::fs::read_to_string(&id) {
        Ok(value) if is_bonjour_suffix(value.trim()) => return Some(value.trim().to_owned()),
        Ok(_) => tracing::warn!(path = %id.display(), "replacing an invalid bonjour-id"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            tracing::warn!(path = %id.display(), "replacing a non-UTF-8 bonjour-id");
        }
        Err(_) => return None,
    }
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).ok()?;
    let value = format!("{:016x}", u64::from_le_bytes(nonce))[..12].to_owned();
    phoenix_core::atomic_fs::write(
        &id,
        value.as_bytes(),
        phoenix_core::atomic_fs::WriteOptions::DURABLE,
    )
    .ok()?;
    Some(value)
}

fn is_bonjour_suffix(value: &str) -> bool {
    value.len() == 12 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn service_info(
    local: SocketAddr,
    directory: &Path,
    config: &ServerConfig,
    addresses: &[std::net::IpAddr],
) -> Option<mdns_sd::ServiceInfo> {
    if config.disable_discovery || addresses.is_empty() || local.ip().is_loopback() {
        return None;
    }
    // A paired phone persists this hostname across reboots and LAN toggles.
    let suffix = bonjour_suffix(directory)?;
    let label = config
        .discovery_name
        .as_deref()
        .map(str::trim)
        .filter(|s| {
            !s.is_empty() && s.len() <= 63 && !s.contains('.') && !s.chars().any(char::is_control)
        })
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Suzaku {suffix}"));
    mdns_sd::ServiceInfo::new(
        "_suzaku._tcp.local.",
        &label,
        &format!("suzaku-{suffix}.local."),
        addresses,
        local.port(),
        None,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::{TrayPolicy, background_mode, default_db_path, logs_to_file, resolve_tray_policy};

    /// A data dir whose `server.json` names a free loopback port, so nothing answers there.
    #[cfg(unix)]
    fn silent_data_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("free port")
            .port();
        std::fs::write(
            dir.path().join("server.json"),
            format!(r#"{{"port":{port}}}"#),
        )
        .expect("server.json");
        dir
    }

    /// A started server that exits with nothing answering is a failure (so `--mcp-stdio` may open
    /// the library itself), reported soon after the exit rather than at the full timeout.
    #[cfg(unix)]
    #[test]
    fn a_server_that_exits_without_answering_failed() {
        use super::{SERVER_EXIT_GRACE, ServerStart, wait_for_background_server};
        let dir = silent_data_dir();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 1"])
            .spawn()
            .expect("spawn sh");
        let started = std::time::Instant::now();
        let outcome =
            wait_for_background_server(dir.path(), &mut child, std::time::Duration::from_secs(60));
        assert_eq!(outcome, ServerStart::Failed);
        assert!(
            started.elapsed() < SERVER_EXIT_GRACE + std::time::Duration::from_secs(20),
            "gave up long before the timeout: {:?}",
            started.elapsed()
        );
    }

    /// A started server that is still running but not answering after the timeout is "starting":
    /// `--mcp-stdio` must not open the library alongside it.
    #[cfg(unix)]
    #[test]
    fn a_server_still_running_after_the_timeout_is_starting() {
        use super::{ServerStart, wait_for_background_server};
        let dir = silent_data_dir();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep");
        let outcome =
            wait_for_background_server(dir.path(), &mut child, std::time::Duration::from_secs(1));
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(outcome, ServerStart::Starting);
    }

    #[test]
    fn only_the_plain_launch_is_the_single_instance_background_server() {
        assert!(
            background_mode(false, false, false),
            "login item / plain launch"
        );
        assert!(
            !background_mode(true, false, false),
            "explicit --no-tray server"
        );
        assert!(
            !background_mode(false, true, false),
            "desktop/stdio-spawned --tray-fallback server"
        );
        assert!(!background_mode(false, false, true), "--foreground run");
    }

    #[test]
    fn tray_policy_matches_platform_and_flags() {
        assert_eq!(resolve_tray_policy(true, false, false), TrayPolicy::Off);
        assert_eq!(resolve_tray_policy(false, false, true), TrayPolicy::Off);
        assert_eq!(resolve_tray_policy(true, true, false), TrayPolicy::Off);
        if cfg!(windows) {
            assert_eq!(
                resolve_tray_policy(false, false, false),
                TrayPolicy::Immediate
            );
            assert_eq!(
                resolve_tray_policy(false, true, false),
                TrayPolicy::Fallback
            );
        } else {
            assert_eq!(resolve_tray_policy(false, false, false), TrayPolicy::Off);
            assert_eq!(resolve_tray_policy(false, true, false), TrayPolicy::Off);
        }
    }

    #[test]
    fn detached_servers_log_to_a_file_on_every_platform() {
        // Spawned with null stdio (the desktop app) or at login: stderr is no terminal.
        assert!(logs_to_file(false, false));
        // `--foreground` always logs to stderr.
        assert!(!logs_to_file(true, false));
        assert!(!logs_to_file(true, true));
        // A plain launch in a terminal keeps stderr except on Windows, whose release builds
        // have no console of their own.
        assert_eq!(logs_to_file(false, true), cfg!(windows));
    }

    #[test]
    fn default_db_path_is_named_for_suzaku_unless_a_legacy_library_exists() {
        let path = default_db_path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        assert!(
            name == "suzaku.db" || (name == "phoenix.db" && path.is_file()),
            "unexpected default database {path:?}"
        );
    }

    use super::lock_data_dir;

    #[test]
    fn a_portable_db_keeps_credentials_in_the_machine_directory() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("Test.library/suzaku");
        let user = temp.path().join("user");
        let db = data.join("suzaku.db");
        std::fs::create_dir_all(&data).unwrap();
        assert_eq!(
            super::default_runtime_dir(&db, true, Some(user.clone())).unwrap(),
            data
        );
        std::fs::write(data.join("library.json"), "{}").unwrap();
        assert_eq!(
            super::default_runtime_dir(&db, true, Some(user.clone())).unwrap(),
            user
        );
        assert!(super::default_runtime_dir(&db, true, None).is_err());
    }

    /// An explicit `--db` puts the runtime dir next to the database, but the MCP policy still
    /// comes from the per-user settings the desktop writes; no per-user dir means no policy file
    /// (and so MCP fails closed).
    #[test]
    fn mcp_settings_come_from_the_user_dir_even_on_explicit_db_launches() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("elsewhere/custom.db");
        let user = temp.path().join("user");
        let runtime = super::default_runtime_dir(&db, true, Some(user.clone())).unwrap();
        assert_eq!(runtime, temp.path().join("elsewhere"));
        let settings = super::mcp_settings_path(Some(user.clone())).unwrap();
        assert_eq!(settings, user.join("desktop_settings.json"));
        assert!(!settings.starts_with(&runtime));
        assert_eq!(super::mcp_settings_path(None), None);
    }

    #[test]
    fn data_dir_lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = lock_data_dir(dir.path()).expect("first lock");
        let err = lock_data_dir(dir.path()).expect_err("second daemon must be refused");
        assert!(
            err.to_string().contains("already uses the data dir"),
            "{err}"
        );
        drop(first);
        lock_data_dir(dir.path()).expect("lock again after release");
    }

    #[cfg(unix)]
    #[test]
    fn data_dir_lock_releases_while_an_inherited_descriptor_is_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = lock_data_dir(dir.path()).expect("first lock");
        // Like a fork before exec, dup keeps the same open file description alive.
        let inherited = first.0.try_clone().expect("duplicate descriptor");
        drop(first);
        let second = lock_data_dir(dir.path()).expect("lock again before exec");
        drop(inherited);
        lock_data_dir(dir.path()).expect_err("the new owner still holds the lock");
        drop(second);
    }

    #[test]
    fn daemon_locks_take_writer_first_and_release_it_on_directory_conflict() {
        use super::DaemonLocks;

        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("first.db");
        let other = dir.path().join("other.db");
        let owner = DaemonLocks::acquire(&db, dir.path()).expect("first daemon");
        let err = DaemonLocks::acquire(&db, dir.path()).expect_err("both locks busy");
        assert!(err.to_string().contains("already writing"), "{err}");
        let err = DaemonLocks::acquire(&other, dir.path()).expect_err("directory busy");
        assert!(
            err.to_string().contains("already uses the data dir"),
            "{err}"
        );
        phoenix_db::WriterLock::acquire(&other).expect("failed startup released its writer");
        drop(owner);
        DaemonLocks::acquire(&db, dir.path()).expect("restart on the same database");
    }

    #[test]
    fn discovery_filters_tunnels_and_honors_names_and_opt_out() {
        use super::{ServerConfig, discovery_address, service_info};
        let dir = tempfile::tempdir().unwrap();
        let addr = ([0, 0, 0, 0], 47120).into();
        let ip = "192.168.1.9".parse().unwrap();
        assert!(discovery_address(addr, "en0", ip));
        assert!(!discovery_address(addr, "utun2", ip));
        for virtual_adapter in [
            "vEthernet (WSL (Hyper-V firewall))",
            "vEthernet (Default Switch)",
            "VirtualBox Host-Only Network",
            "Ethernet 3 (Tailscale)",
            "OpenVPN TAP-Windows6",
            "Cisco AnyConnect Secure Mobility Client",
            "VMware Network Adapter VMnet8",
        ] {
            assert!(
                !discovery_address(addr, virtual_adapter, ip),
                "{virtual_adapter}"
            );
        }
        for lan in ["Ethernet", "Wi-Fi", "Ethernet 2", "en1", "wlan0", "eno1"] {
            assert!(discovery_address(addr, lan, ip), "{lan}");
        }
        assert!(!discovery_address(addr, "eth0", "8.8.8.8".parse().unwrap()));
        assert!(!discovery_address(
            addr,
            "eth0",
            "100.64.0.1".parse().unwrap()
        ));
        assert!(!discovery_address(
            ([192, 168, 1, 10], 47120).into(),
            "en0",
            ip
        ));
        std::fs::write(dir.path().join("bonjour-id"), "abcdef123456\n").unwrap();
        let mut cfg = ServerConfig {
            discovery_name: Some("Studio".into()),
            ..Default::default()
        };
        assert!(service_info(([127, 0, 0, 1], 47120).into(), dir.path(), &cfg, &[ip]).is_none());
        let info = service_info(addr, dir.path(), &cfg, &[ip]).unwrap();
        assert!(info.get_fullname().starts_with("Studio."));
        assert_eq!(info.get_hostname(), "suzaku-abcdef123456.local.");
        assert!(info.get_properties().is_empty());
        cfg.disable_discovery = true;
        assert!(service_info(addr, dir.path(), &cfg, &[ip]).is_none());
    }

    use super::{bonjour_suffix, is_bonjour_suffix};

    #[test]
    fn bonjour_suffix_is_kept_created_once_and_recovered_when_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let id = dir.path().join("bonjour-id");
        let created = bonjour_suffix(dir.path()).expect("created");
        assert!(is_bonjour_suffix(&created));
        assert_eq!(std::fs::read_to_string(&id).unwrap(), created);
        assert_eq!(
            bonjour_suffix(dir.path()).as_deref(),
            Some(created.as_str())
        );
        // A torn (empty) or garbled file no longer disables discovery for good.
        for broken in [&b""[..], b"abc", b"\xff\xfe\x00"] {
            std::fs::write(&id, broken).unwrap();
            let fresh = bonjour_suffix(dir.path()).expect("recovered");
            assert!(is_bonjour_suffix(&fresh));
            assert_eq!(std::fs::read_to_string(&id).unwrap(), fresh);
        }
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("bonjour-id")]);
    }

    #[cfg(unix)]
    #[test]
    fn forward_mcp_reports_unreachable_before_requiring_rpc_token() {
        use super::{ForwardOutcome, forward_mcp_http_loopback_within};
        let dir = silent_data_dir();
        let req = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        let outcome = forward_mcp_http_loopback_within(
            dir.path(),
            None,
            &req,
            std::time::Duration::from_millis(250),
        );
        assert!(matches!(outcome, ForwardOutcome::DaemonUnreachable));
    }
}
