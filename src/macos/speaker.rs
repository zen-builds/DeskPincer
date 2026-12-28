//! Plays sound, with the player that comes with macOS.

use crate::speech::{Scrap, Sound};
use anyhow::{bail, Result};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Plays it on the system's default output and returns when it is over, or soon after `still` says no.
pub fn play(sound: &Sound, still: &dyn Fn() -> bool) -> Result<()> {
    let file = Scrap::new();
    std::fs::write(&file.0, crate::voice::wav(&sound.samples, sound.rate as usize))?;
    let mut player = Command::new("/usr/bin/afplay").arg(&file.0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    loop {
        if let Some(status) = player.try_wait()? {
            if !status.success() {
                bail!("The sound could not be played.");
            }
            return Ok(());
        }
        if !still() {
            let _ = player.kill();
            let _ = player.wait();
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
