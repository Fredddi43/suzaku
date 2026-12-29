//! Native system tray host availability check (Linux StatusNotifierWatcher).
//!
//! On Linux, creating a StatusNotifierItem (`Tray::new`) can succeed even when no panel or
//! shell extension hosts tray icons (e.g. vanilla GNOME without AppIndicator). Before enabling
//! click-through overlay mode, verify that a StatusNotifier host is actually registered on the
//! session bus so the user always has a visible escape hatch.

/// Returns `true` when the desktop environment reports an active native system tray host.
///
/// - On Windows and macOS, the OS taskbar / menu bar always hosts tray icons (`true`).
/// - On Linux, queries `IsStatusNotifierHostRegistered` on `org.kde.StatusNotifierWatcher`
///   (falling back to `org.freedesktop.StatusNotifierWatcher`) over the session D-Bus.
pub fn status_notifier_host_registered() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_status_notifier_host_registered()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

#[cfg(target_os = "linux")]
fn linux_status_notifier_host_registered() -> bool {
    use std::sync::OnceLock;
    use zbus::{Connection, OwnedVariant};

    static BUS: OnceLock<Connection> = OnceLock::new();

    zbus::block_on(async {
        let bus = match BUS.get() {
            Some(conn) => conn,
            None => match Connection::session().await {
                Ok(conn) => BUS.get_or_init(|| conn),
                Err(_) => return false,
            },
        };
        for service in [
            "org.kde.StatusNotifierWatcher",
            "org.freedesktop.StatusNotifierWatcher",
        ] {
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
}
