//! "Shut down" in the launcher: a full shutdown, the clean way out of
//! Windows that isn't Reboot to Linux. Without it, leaving Windows for the
//! night meant the power button, and a Windows that stops without shutting
//! down leaves its NTFS log for itself to replay, which `dfnstrate update`
//! then refuses to write under (saturn, 2026-12-05).
//!
//! The Linux install is released inside WSL first, as reboot-to-linux.ps1
//! does before its reboot: shutting down kills WSL's VM with the install
//! mounted read-write, losing what Windows wrote to it in the last 30 s.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::log;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `dfn release` asks whatever uses the install to quit and waits for it;
/// one that won't still mustn't keep Windows from shutting down.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(60);

pub fn shut_down() {
    // Off the UI thread: releasing can take seconds.
    std::thread::spawn(|| {
        // The store WSL, as reboot-to-linux.ps1 runs it. System32's wsl.exe
        // is a stub that offers to install WSL where it isn't.
        let wsl = std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join(r"WSL\wsl.exe")).filter(|p| p.exists());
        if let Some(wsl) = wsl {
            run(Command::new(&wsl).args(["-d", "defenestrate", "-u", "root", "--cd", "/", "--exec", "/defenestrate/dfn", "release"]), "dfn release");
            run(Command::new(&wsl).arg("--shutdown"), "wsl --shutdown");
        }
        // /s, not /s /hybrid: a full shutdown whatever HiberbootEnabled says.
        log("shutting down");
        run(Command::new("shutdown.exe").args(["/s", "/t", "0"]), "shutdown");
    });
}

fn run(cmd: &mut Command, what: &str) {
    let child = cmd.creation_flags(CREATE_NO_WINDOW).env("WSL_UTF8", "1").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return log(&format!("{what}: couldn't start: {e}")),
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return log(&format!("{what}: {status}")),
            Ok(None) if start.elapsed() < RELEASE_TIMEOUT => std::thread::sleep(Duration::from_millis(100)),
            Ok(None) => {
                let _ = child.kill();
                return log(&format!("{what}: still running after {} s; going on without it", RELEASE_TIMEOUT.as_secs()));
            }
            Err(e) => return log(&format!("{what}: {e}")),
        }
    }
}
