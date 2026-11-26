//! Freedesktop integration: notifications over D-Bus, and starting at login through an
//! XDG autostart entry.

use std::{
  fs,
  path::{Path, PathBuf},
  sync::Mutex,
  time::Duration,
};

use anyhow::Context;
use dbus::{
  arg::{PropMap, Variant},
  blocking::Connection,
};

const APP_ID: &str = "globalprotect-openconnect-tray";

/// Shows a desktop notification, replacing the previous one so a drop and the reconnect
/// that follows read as one updating message. Runs on its own thread; failures only log.
pub fn notify(summary: &str, body: &str) {
  /// The id of the last notification shown; the lock also keeps them in order.
  static LAST_ID: Mutex<u32> = Mutex::new(0);
  let (summary, body) = (summary.to_owned(), body.to_owned());
  std::thread::spawn(move || {
    let mut last_id = LAST_ID.lock().unwrap_or_else(|e| e.into_inner());
    match send_notification(*last_id, &summary, &body) {
      Ok(id) => *last_id = id,
      Err(err) => log::warn!("Cannot show a notification: {err}"),
    }
  });
}

fn send_notification(replaces_id: u32, summary: &str, body: &str) -> Result<u32, dbus::Error> {
  let conn = Connection::new_session()?;
  let proxy = conn.with_proxy(
    "org.freedesktop.Notifications",
    "/org/freedesktop/Notifications",
    Duration::from_secs(2),
  );
  let mut hints = PropMap::new();
  // Lets the desktop group these under the app and apply its notification settings.
  hints.insert("desktop-entry".into(), Variant(Box::new(APP_ID.to_string())));
  let (id,): (u32,) = proxy.method_call(
    "org.freedesktop.Notifications",
    "Notify",
    (
      "GlobalProtect",
      replaces_id,
      APP_ID,
      summary,
      body,
      Vec::<&str>::new(),
      hints,
      -1i32,
    ),
  )?;
  Ok(id)
}

/// Starts the tray at login, minimized, through `<config>/autostart/<app>.desktop`.
pub struct Autostart {
  path: PathBuf,
}

impl Autostart {
  /// `config_dir` is the user's XDG config directory (`~/.config`).
  pub fn new(config_dir: &Path) -> Self {
    Self {
      path: config_dir.join("autostart").join(format!("{APP_ID}.desktop")),
    }
  }

  pub fn enabled(&self) -> bool {
    self.path.is_file()
  }

  pub fn set(&self, enabled: bool) -> anyhow::Result<()> {
    if !enabled {
      return match fs::remove_file(&self.path) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
          Err(err).with_context(|| format!("Cannot remove {}", self.path.display()))
        }
        _ => Ok(()),
      };
    }
    if let Some(dir) = self.path.parent() {
      fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
    }
    // The packaged command, not this executable's path, so it survives upgrades.
    let entry = format!(
      "[Desktop Entry]\n\
       Type=Application\n\
       Name=GlobalProtect Tray\n\
       Comment=Start the GlobalProtect VPN tray at login\n\
       Exec={APP_ID} --minimized\n\
       Icon={APP_ID}\n\
       Terminal=false\n\
       X-GNOME-Autostart-enabled=true\n"
    );
    fs::write(&self.path, entry).with_context(|| format!("Cannot write {}", self.path.display()))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn autostart_entry_is_written_and_removed() {
    let dir = std::env::temp_dir().join(format!("gp-tray-autostart-{}", std::process::id()));
    let autostart = Autostart::new(&dir);
    assert!(!autostart.enabled());
    autostart.set(false).unwrap();

    autostart.set(true).unwrap();
    assert!(autostart.enabled());
    let entry = fs::read_to_string(dir.join("autostart/globalprotect-openconnect-tray.desktop")).unwrap();
    assert!(entry.starts_with("[Desktop Entry]\n"));
    assert!(entry.contains("\nExec=globalprotect-openconnect-tray --minimized\n"));

    autostart.set(false).unwrap();
    assert!(!autostart.enabled());
    let _ = fs::remove_dir_all(dir);
  }
}
