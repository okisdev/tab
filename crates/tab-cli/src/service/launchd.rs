use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;

use crate::service::templates;

pub const LABEL: &str = "com.okisdev.tab.daemon";

/// Label written by releases before the reverse-DNS rename. Cleaned up on
/// install and uninstall so the old agent doesn't keep respawning a daemon
/// that loses the single-instance lock to the new one.
const OLD_LABEL: &str = "com.tab.daemon";

pub fn plist_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(format!("Library/LaunchAgents/{LABEL}.plist"))
}

fn old_plist_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(format!("Library/LaunchAgents/{OLD_LABEL}.plist"))
}

fn gui_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

/// `launchctl bootstrap` with a fallback to the legacy `load -w` for older
/// systems. Returns whether either succeeded.
fn launchctl_load(plist: &Path) -> bool {
    let bootstrap = Command::new("launchctl")
        .arg("bootstrap")
        .arg(gui_domain())
        .arg(plist)
        .output();
    if matches!(&bootstrap, Ok(o) if o.status.success()) {
        return true;
    }
    let legacy = Command::new("launchctl")
        .args(["load", "-w"])
        .arg(plist)
        .output();
    matches!(&legacy, Ok(o) if o.status.success())
}

/// `launchctl bootout` with a fallback to the legacy `unload -w`.
fn launchctl_unload(label: &str, plist: &Path) -> bool {
    let bootout = Command::new("launchctl")
        .arg("bootout")
        .arg(format!("{}/{label}", gui_domain()))
        .output();
    if matches!(&bootout, Ok(o) if o.status.success()) {
        return true;
    }
    let legacy = Command::new("launchctl")
        .args(["unload", "-w"])
        .arg(plist)
        .output();
    matches!(&legacy, Ok(o) if o.status.success())
}

fn remove_old_label() {
    let plist = old_plist_path();
    if plist.exists() {
        launchctl_unload(OLD_LABEL, &plist);
        let _ = std::fs::remove_file(&plist);
        println!("removed legacy agent {OLD_LABEL}");
    }
}

pub fn install(daemon_bin: &Path) -> Result<()> {
    let logs = tab_core::paths::log_dir();
    std::fs::create_dir_all(&logs)?;

    let plist = plist_path();
    if let Some(parent) = plist.parent() {
        std::fs::create_dir_all(parent)?;
    }

    remove_old_label();
    if plist.exists() {
        launchctl_unload(LABEL, &plist);
    }

    std::fs::write(&plist, templates::launchd_plist(LABEL, daemon_bin, &logs))?;
    println!("wrote {}", plist.display());

    if !launchctl_load(&plist) {
        anyhow::bail!(
            "launchctl could not load {}; run `launchctl bootstrap {} {}` manually",
            plist.display(),
            gui_domain(),
            plist.display()
        );
    }
    println!("tab-daemon loaded via launchd");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    remove_old_label();
    let plist = plist_path();
    if plist.exists() {
        if launchctl_unload(LABEL, &plist) {
            println!("tab-daemon unloaded from launchd");
        } else {
            eprintln!("warning: launchctl could not stop {LABEL}; the daemon may still be running until logout");
        }
        std::fs::remove_file(&plist)?;
        println!("removed {}", plist.display());
    } else {
        println!("launchd plist not found (not installed)");
    }
    Ok(())
}

pub fn status() -> Result<()> {
    let plist = plist_path();
    if plist.exists() {
        println!("launchd  : installed ({})", plist.display());
    } else {
        println!("launchd  : not installed");
    }
    Ok(())
}
