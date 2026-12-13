//! Play/pause, next and previous go to whatever is playing, as MPRIS does
//! on Linux. On Windows explorer does this: a media key no window handles
//! becomes WM_APPCOMMAND, DefWindowProc passes it to the shell hook as
//! HSHELL_APPCOMMAND, and explorer hands it to the media session
//! (GlobalSystemMediaTransportControls, GSMTC). With this shell instead of
//! explorer nobody did, so the headset's button and the keyboard's play
//! keys did nothing (saturn 2026-12-12, Firefox the only session). The
//! shell takes the shell hook's appcommands (main.rs) and configured
//! System(PlayPause/PlayNext/PlayPrev) shortcuts (keys.rs) and sends them to
//! GSMTC's current session itself. Re-injecting the key with SendInput, as
//! those shortcuts did, only went round the same dead end again.

/// What a media key asks of the player. A play key maps only to this, never
/// to a virtual key, so none can fall back to SendInput.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Previous,
}

/// Where a request came from, for the log: the appcommand's device bits,
/// a configured shortcut, or a panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Shortcut,
    /// A panel's media controls.
    Panel,
    Key,
    Mouse,
    Oem,
}

// winuser.h's APPCOMMAND_* and FAPPCOMMAND_*: the pure half builds off
// Windows too, so its tests run on the build machine.
const APPCOMMAND_MEDIA_NEXTTRACK: u16 = 11;
const APPCOMMAND_MEDIA_PREVIOUSTRACK: u16 = 12;
const APPCOMMAND_MEDIA_STOP: u16 = 13;
const APPCOMMAND_MEDIA_PLAY_PAUSE: u16 = 14;
const APPCOMMAND_MEDIA_PLAY: u16 = 46;
const APPCOMMAND_MEDIA_PAUSE: u16 = 47;
const FAPPCOMMAND_MASK: u16 = 0xF000;
const FAPPCOMMAND_MOUSE: u16 = 0x8000;
const FAPPCOMMAND_OEM: u16 = 0x1000;

/// The transport an HSHELL_APPCOMMAND's lparam asks for, and from which
/// device (GET_APPCOMMAND_LPARAM, GET_DEVICE_LPARAM). Volume and the rest
/// are None: those still work without explorer.
pub fn from_appcommand(lparam: isize) -> Option<(Transport, Source)> {
    let high = (lparam as usize >> 16) as u16;
    let transport = match high & !FAPPCOMMAND_MASK {
        APPCOMMAND_MEDIA_PLAY_PAUSE => Transport::PlayPause,
        APPCOMMAND_MEDIA_PLAY => Transport::Play,
        APPCOMMAND_MEDIA_PAUSE => Transport::Pause,
        APPCOMMAND_MEDIA_STOP => Transport::Stop,
        APPCOMMAND_MEDIA_NEXTTRACK => Transport::Next,
        APPCOMMAND_MEDIA_PREVIOUSTRACK => Transport::Previous,
        _ => return None,
    };
    let source = match high & FAPPCOMMAND_MASK {
        FAPPCOMMAND_MOUSE => Source::Mouse,
        FAPPCOMMAND_OEM => Source::Oem,
        _ => Source::Key,
    };
    Some((transport, source))
}

#[cfg(windows)]
pub use player::send;

#[cfg(windows)]
mod player {
    use std::sync::OnceLock;
    use std::sync::mpsc::{Sender, channel};

    use windows::Media::Control::{GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager};
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    use super::{Source, Transport};
    use crate::log;

    static WORKER: OnceLock<Sender<(Transport, Source)>> = OnceLock::new();

    /// Sends `t` to GSMTC's current session, on a thread of its own: the
    /// session manager is a WinRT async call that can take a while, and the
    /// shell's GUI thread runs the keyboard hook's actions and the tiling.
    pub fn send(t: Transport, source: Source) {
        let worker = WORKER.get_or_init(|| {
            let (tx, rx) = channel::<(Transport, Source)>();
            std::thread::spawn(move || {
                // WinRT's own apartment: blocking on an async operation from
                // a single-threaded one isn't allowed.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let mut manager: Option<Manager> = None;
                for (t, source) in rx {
                    if manager.is_none() {
                        match Manager::RequestAsync().and_then(|op| op.join()) {
                            Ok(m) => manager = Some(m),
                            Err(e) => {
                                log(&format!("media {t:?} ({source:?}): no session manager: {e}"));
                                continue;
                            }
                        }
                    }
                    let Some(m) = &manager else { continue };
                    log(&format!("media {t:?} ({source:?}): {}", deliver(m, t)));
                }
            });
            tx
        });
        let _ = worker.send((t, source));
    }

    /// What happened, for the log line: which app's session, and whether it
    /// took the request.
    fn deliver(m: &Manager, t: Transport) -> String {
        // GSMTC's own pick of the sessions, the one explorer's flyout shows.
        let session = match m.GetCurrentSession() {
            Ok(s) => s,
            Err(_) => return "nothing is playing".into(),
        };
        let app = session.SourceAppUserModelId().map(|id| id.to_string()).unwrap_or_else(|_| "?".into());
        match request(&session, t) {
            Ok(true) => format!("sent to {app}"),
            Ok(false) => format!("{app} refused it"),
            Err(e) => format!("sending to {app} failed: {e}"),
        }
    }

    /// Whether the session took it.
    fn request(s: &Session, t: Transport) -> windows::core::Result<bool> {
        match t {
            Transport::PlayPause => s.TryTogglePlayPauseAsync()?.join(),
            Transport::Play => s.TryPlayAsync()?.join(),
            Transport::Pause => s.TryPauseAsync()?.join(),
            Transport::Stop => s.TryStopAsync()?.join(),
            Transport::Next => s.TrySkipNextAsync()?.join(),
            Transport::Previous => s.TrySkipPreviousAsync()?.join(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lparam(command: u16, device: u16) -> isize {
        (((command | device) as usize) << 16 | 0x1234) as isize
    }

    #[test]
    fn media_appcommands_map_to_transports() {
        assert_eq!(from_appcommand(lparam(14, 0)), Some((Transport::PlayPause, Source::Key)));
        assert_eq!(from_appcommand(lparam(46, 0)), Some((Transport::Play, Source::Key)));
        assert_eq!(from_appcommand(lparam(47, 0)), Some((Transport::Pause, Source::Key)));
        assert_eq!(from_appcommand(lparam(13, 0)), Some((Transport::Stop, Source::Key)));
        assert_eq!(from_appcommand(lparam(11, 0)), Some((Transport::Next, Source::Key)));
        assert_eq!(from_appcommand(lparam(12, 0)), Some((Transport::Previous, Source::Key)));
    }

    #[test]
    fn device_bits_are_the_source_not_the_command() {
        assert_eq!(from_appcommand(lparam(14, 0x8000)), Some((Transport::PlayPause, Source::Mouse)));
        assert_eq!(from_appcommand(lparam(11, 0x1000)), Some((Transport::Next, Source::Oem)));
    }

    #[test]
    fn other_appcommands_are_left_alone() {
        // APPCOMMAND_VOLUME_MUTE, _DOWN, _UP and BROWSER_BACKWARD.
        for c in [8, 9, 10, 1] {
            assert_eq!(from_appcommand(lparam(c, 0)), None);
        }
    }
}
