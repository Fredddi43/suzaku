//! Native system tray host availability check (Linux StatusNotifierWatcher).
//!
//! On Linux, creating a StatusNotifierItem (`Tray::new`) can succeed even when no panel or
//! shell extension hosts tray icons (e.g. vanilla GNOME without AppIndicator). Before enabling
//! click-through overlay mode, verify that a StatusNotifier host is actually registered on the
//! session bus so the user always has a visible escape hatch.
//!
//! Every D-Bus probe is strictly bounded to [`TRAY_HOST_TIMEOUT`] (500 ms) across both
//! connection setup and `IsStatusNotifierHostRegistered` replies so a hung watcher or session
//! bus can never stall the caller.

use std::sync::mpsc;
use std::time::Duration;

/// Strict wall-clock timeout covering session bus setup and StatusNotifierWatcher queries.
pub const TRAY_HOST_TIMEOUT: Duration = Duration::from_millis(500);

/// Runs `probe` on a short-lived worker thread with an absolute wall-clock `timeout`, returning
/// `false` on timeout, panic, or thread-spawn failure.
pub fn run_with_timeout(timeout: Duration, probe: impl FnOnce() -> bool + Send + 'static) -> bool {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("suzaku-tray-host-dbus".into())
        .spawn(move || {
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(probe)).unwrap_or(false);
            let _ = tx.send(ok);
        });
    if spawned.is_err() {
        return false;
    }
    rx.recv_timeout(timeout).unwrap_or(false)
}

/// Returns `true` when the desktop environment reports an active native system tray host.
///
/// - On Windows and macOS, the OS taskbar / menu bar always hosts tray icons (`true`).
/// - On Linux, queries `IsStatusNotifierHostRegistered` on `org.kde.StatusNotifierWatcher`
///   (falling back to `org.freedesktop.StatusNotifierWatcher`) over the session D-Bus within
///   [`TRAY_HOST_TIMEOUT`]. Any timeout or error returns `false`.
pub fn status_notifier_host_registered() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_status_notifier_host_registered(TRAY_HOST_TIMEOUT)
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[cfg(target_os = "linux")]
fn linux_status_notifier_host_registered(timeout: Duration) -> bool {
    use std::sync::OnceLock;
    use std::time::Instant;
    use zbus::{Connection, OwnedVariant, connection::Builder};

    static BUS: OnceLock<Connection> = OnceLock::new();

    run_with_timeout(timeout, move || {
        let deadline = Instant::now() + timeout;
        zbus::block_on(async move {
            let bus = match BUS.get() {
                Some(conn) => conn,
                None => {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    // Configure the process-wide bus with the full `TRAY_HOST_TIMEOUT` so a slow
                    // initial probe never permanently freezes a tiny method timeout for later calls.
                    let Ok(conn) = Builder::session()
                        .method_timeout(TRAY_HOST_TIMEOUT)
                        .build()
                        .await
                    else {
                        return false;
                    };
                    BUS.get_or_init(|| conn)
                }
            };
            for service in [
                "org.kde.StatusNotifierWatcher",
                "org.freedesktop.StatusNotifierWatcher",
            ] {
                if Instant::now() >= deadline {
                    return false;
                }
                let reply = bus
                    .call_method(
                        Some(service),
                        "/StatusNotifierWatcher",
                        Some("org.freedesktop.DBus.Properties"),
                        "Get",
                        &(service, "IsStatusNotifierHostRegistered"),
                    )
                    .await;
                if let Ok(msg) = reply
                    && let Ok(val) = msg.body().deserialize::<OwnedVariant>()
                    && bool::try_from(val) == Ok(true)
                {
                    return true;
                }
            }
            false
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn run_with_timeout_returns_false_quickly_when_probe_hangs() {
        let started = Instant::now();
        let ok = run_with_timeout(Duration::from_millis(80), || {
            std::thread::sleep(Duration::from_secs(5));
            true
        });
        assert!(!ok, "a hung probe must time out as false (no host)");
        assert!(
            started.elapsed() < Duration::from_millis(450),
            "timeout must return quickly, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn run_with_timeout_handles_success_and_panic() {
        assert!(run_with_timeout(Duration::from_millis(200), || true));
        assert!(!run_with_timeout(Duration::from_millis(200), || false));
        assert!(!run_with_timeout(Duration::from_millis(200), || {
            panic!("simulated probe panic")
        }));
    }
}
