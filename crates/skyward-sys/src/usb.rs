//! The functions the USB port offers, which init sets up as
//! `sys.usb.config` asks. While the recovery waits the port rests: it
//! offers adb while adb is on, and files over MTP while file transfer is
//! on, each whatever the other does, and nothing with both off.

use crate::{prop, set_prop, wait_prop};
use anyhow::{ensure, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static ADB: AtomicBool = AtomicBool::new(true);
static MTP: AtomicBool = AtomicBool::new(false);

/// What the port offers while nothing else has it.
pub fn resting() -> &'static str {
    rest(ADB.load(Ordering::Relaxed), MTP.load(Ordering::Relaxed))
}

/// What a port at rest offers with `adb` and file transfer each on or off.
fn rest(adb: bool, mtp: bool) -> &'static str {
    match (adb, mtp) {
        (true, true) => "mtp,adb",
        (true, false) => "adb",
        (false, true) => "mtp",
        (false, false) => "none",
    }
}

/// Whether a port offering `config` offers MTP.
pub fn offers_mtp(config: &str) -> bool {
    config.split(',').any(|function| function == "mtp")
}

/// Whether the port offers adb while it rests.
pub fn set_adb(on: bool) {
    ADB.store(on, Ordering::Relaxed);
}

/// Whether the port offers MTP while it rests: from when its function has
/// its descriptors until it goes.
pub fn set_mtp(on: bool) {
    MTP.store(on, Ordering::Relaxed);
}

/// Ask init for `config` and wait until it is in place. Going to "none"
/// also waits for adbd to be gone, so its function is free.
pub fn set(config: &str, timeout: Duration) -> Result<()> {
    set_prop("sys.usb.config", config)?;
    if let Err(e) = wait_prop("sys.usb.state", config, timeout) {
        // The port goes to what was asked of it only once every program
        // behind the functions has said it is ready; which of them has not
        // is what the phone cannot say for itself.
        let said = ["sys.usb.state", "sys.usb.ffs.ready", "sys.usb.ffs.mtp.ready", "init.svc.adbd"]
            .map(|name| format!("{name}={:?}", prop(name)))
            .join(" ");
        let _ = crate::kmsg(&format!("{config} was asked of the port, and after {} ms: {said}", timeout.as_millis()));
        return Err(e);
    }
    if config == "none" {
        let start = Instant::now();
        while !matches!(prop("init.svc.adbd").as_deref(), None | Some("stopped")) {
            ensure!(start.elapsed() < timeout, "adbd still runs {} ms after the port went to none", timeout.as_millis());
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

/// Hand the port to `config` through "none", which stops the programs
/// serving it and takes every function off; init then sets the port up
/// once the programs behind the new configuration are ready. A port that
/// holds nothing already is not asked for "none" again: init would run its
/// rule for "none" once more, after `config` is asked for, and the rule's
/// last line writes whatever is asked for then as the port's state, before
/// the port is set up.
pub fn switch(config: &str, timeout: Duration) -> Result<()> {
    // File transfer comes and goes beside adb, and adbd need not be stopped
    // for it: a port that already runs adb takes the second function on as
    // it is, and gives it up the same way. Going through "none" would stop
    // adbd and start it again, and a recovery whose ramdisk carries the
    // phone's own libraries keeps that from being a thing to do for a
    // function that comes and goes.
    if matches!((prop("sys.usb.state").as_deref(), config), (Some("adb"), "mtp,adb" | "sideload") | (Some("mtp,adb" | "sideload"), "adb")) {
        return set(config, timeout);
    }
    let holds_nothing = [prop("sys.usb.config"), prop("sys.usb.state")].iter().all(|held| held.as_deref() == Some("none"));
    if !holds_nothing {
        set("none", timeout)?;
    }
    if config == "none" {
        return Ok(());
    }
    match set(config, timeout) {
        Ok(()) => Ok(()),
        Err(e) => {
            // A port left at nothing has no adb either, so the phone cannot
            // be reached to say why it is that way; adb alone is asked for
            // again when adb was on, and the reason is still the caller's to say.
            // Asking for adb itself needs no second wait: init either starts
            // adbd or it does not, and a second five-second wait here is what
            // made turning adb on hold the pages.
            if ADB.load(Ordering::Relaxed) && config != "adb" {
                let _ = set_prop("sys.usb.config", "adb");
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_at_rest_offers_what_each_switch_says_whatever_the_other_does() {
        assert_eq!(rest(true, false), "adb");
        assert_eq!(rest(true, true), "mtp,adb");
        assert_eq!(rest(false, true), "mtp", "file transfer goes on with adb off");
        assert_eq!(rest(false, false), "none", "and with both off the port offers nothing");
    }

    #[test]
    fn a_configuration_tells_whether_it_offers_mtp() {
        assert!(offers_mtp("mtp,adb") && offers_mtp("mtp"));
        assert!(!offers_mtp("adb") && !offers_mtp("none") && !offers_mtp("sideload") && !offers_mtp("fastboot"));
    }
}
