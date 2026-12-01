//! Background child processes (curl, tasklist, reg, ping…) must never flash a
//! console window on Windows — Electron's `windowsHide: true`.

use std::process::Command;

/// `CREATE_NO_WINDOW` from winbase.h.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub trait NoWindow {
    /// Spawn without a console window on Windows; a no-op elsewhere.
    fn no_window(&mut self) -> &mut Self;
}

impl NoWindow for Command {
    fn no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}
