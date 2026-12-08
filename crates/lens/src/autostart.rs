//! `lens autostart on|off|status`: a per-user LaunchAgent that opens Lens.app at login, the same
//! way `lens start` does (`open -g Lens.app --args daemon`). RunAtLoad only, no KeepAlive: when
//! the person quits Lens from the menu bar it stays quit until the next login.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const LABEL: &str = "local.lens.autostart";

fn plist_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The LaunchAgent for an app bundle at `app`.
pub fn plist(app: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/bin/open</string>
    <string>-g</string>
    <string>{}</string>
    <string>--args</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
</dict>
</plist>
"#,
        xml_escape(&app.display().to_string())
    )
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn run(action: &str) -> ExitCode {
    let Some(path) = plist_path() else {
        eprintln!("HOME is not set");
        return ExitCode::FAILURE;
    };
    let domain = format!("gui/{}", uid());
    match action {
        "status" => {
            let loaded = Command::new("launchctl").args(["print", &format!("{domain}/{LABEL}")])
                .output().map(|o| o.status.success()).unwrap_or(false);
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let app = text.lines().map(str::trim).find(|l| l.ends_with(".app</string>")).unwrap_or("?");
                    println!("autostart on: {} ({}), opens {}", path.display(),
                             if loaded { "registered with launchd" } else { "registers at next login" },
                             app.trim_start_matches("<string>").trim_end_matches("</string>"));
                }
                Err(_) => println!("autostart off"),
            }
            ExitCode::SUCCESS
        }
        "on" => {
            let Some(app) = std::env::var_os("LENS_APP").map(PathBuf::from).or_else(crate::daemon::bundle_path) else {
                eprintln!("Run this from the app bundle: build/Lens.app/Contents/MacOS/lens autostart on");
                return ExitCode::FAILURE;
            };
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Err(e) = std::fs::write(&path, plist(&app)) {
                eprintln!("cannot write {}: {e}", path.display());
                return ExitCode::FAILURE;
            }
            // Register now so `status` can confirm it; with Lens already running this only re-opens
            // the running app in the background, which does nothing.
            let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{LABEL}")]).output();
            let ok = Command::new("launchctl").args(["bootstrap", &domain]).arg(&path).status().map(|s| s.success()).unwrap_or(false);
            println!("autostart on: Lens opens at login ({}){}", app.display(),
                     if ok { "" } else { "; launchd registers it at next login" });
            ExitCode::SUCCESS
        }
        "off" => {
            let _ = Command::new("launchctl").args(["bootout", &format!("{domain}/{LABEL}")]).output();
            let _ = std::fs::remove_file(&path);
            println!("autostart off");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown action '{other}': use on, off or status");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn plist_opens_the_bundle_in_the_background_without_keepalive() {
        let p = super::plist(std::path::Path::new("/Users/x/R&D/Lens.app"));
        assert!(p.contains("<string>/Users/x/R&amp;D/Lens.app</string>"));
        assert!(p.contains("<string>-g</string>") && p.contains("<string>daemon</string>"));
        assert!(p.contains("RunAtLoad") && !p.contains("KeepAlive"));
    }
}
