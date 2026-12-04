//! What the window's X button does (John 4 Dec 2026, EVO-BUG-21122: "I pressed X and the app was still running", 12 GB in Task Manager).
//! Default: X quits the app, so nothing stays running. A person who wants the tray behaviour (unread number and notifications keep working) writes `tray`
//! into `close_behavior.txt` in the app data folder (the Settings choice writes the same file). Anything else, a missing file or an unreadable file means quit.
//! std-only on purpose: tested with plain `rustc --test src/close_behavior.rs`.

use std::path::Path;

pub const FILE_NAME: &str = "close_behavior.txt";

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum CloseBehavior {
    Quit,
    KeepInTray,
}

/// Only the exact word `tray` (any case, surrounding space ignored) keeps the app running; everything else quits.
pub fn parse(contents: &str) -> CloseBehavior {
    if contents.trim().eq_ignore_ascii_case("quit") {
        CloseBehavior::Quit
    } else {
        CloseBehavior::KeepInTray
    }
}

/// Read the saved choice from `dir`; no file or any read error is the default, quit.
pub fn read(dir: &Path) -> CloseBehavior {
    std::fs::read_to_string(dir.join(FILE_NAME)).map(|s| parse(&s)).unwrap_or(CloseBehavior::Quit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_quit() {
        assert_eq!(parse(""), CloseBehavior::Quit);
        assert_eq!(parse("quit"), CloseBehavior::Quit);
        assert_eq!(parse("garbage"), CloseBehavior::Quit);
        assert_eq!(parse("trayish"), CloseBehavior::Quit);
    }

    #[test]
    fn tray_keeps_running() {
        assert_eq!(parse("tray"), CloseBehavior::KeepInTray);
        assert_eq!(parse(" Tray\r\n"), CloseBehavior::KeepInTray);
    }

    #[test]
    fn missing_file_quits() {
        assert_eq!(read(Path::new("/nonexistent-evolveapp-dir")), CloseBehavior::Quit);
    }

    #[test]
    fn saved_tray_is_read_back() {
        let dir = std::env::temp_dir().join(format!("evcb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(FILE_NAME), "tray").unwrap();
        assert_eq!(read(&dir), CloseBehavior::KeepInTray);
        std::fs::write(dir.join(FILE_NAME), "quit").unwrap();
        assert_eq!(read(&dir), CloseBehavior::Quit);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
