//! Plays sound, through WASAPI.

use crate::speech::Sound;
use anyhow::{anyhow, Result};
use std::time::Duration;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

/// Plays it on the system's default output and returns when it is over, or soon after `still` says no.
pub fn play(sound: &Sound, still: &dyn Fn() -> bool) -> Result<()> {
    unsafe { render(sound, still) }.map_err(|e| anyhow!("The sound could not be played: {}", e.message()))
}

unsafe fn render(sound: &Sound, still: &dyn Fn() -> bool) -> windows::core::Result<()> {
    let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let client: IAudioClient = devices.GetDefaultAudioEndpoint(eRender, eConsole)?.Activate(CLSCTX_ALL, None)?;
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: 1,
        nSamplesPerSec: sound.rate,
        nAvgBytesPerSec: sound.rate * 4,
        nBlockAlign: 4,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    // A fifth of a second of room, in units of 100 nanoseconds. Windows converts to what the device wants.
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 2_000_000, 0, &format, None)?;
    let room = client.GetBufferSize()? as usize;
    let out: IAudioRenderClient = client.GetService()?;
    let mut rest = &sound.samples[..];
    let mut started = false;
    while still() {
        let waiting = client.GetCurrentPadding()? as usize;
        if rest.is_empty() && waiting == 0 {
            break;
        }
        let n = rest.len().min(room - waiting);
        if n > 0 {
            let to = out.GetBuffer(n as u32)? as *mut f32;
            std::ptr::copy_nonoverlapping(rest.as_ptr(), to, n);
            out.ReleaseBuffer(n as u32, 0)?;
            rest = &rest[n..];
        }
        if !started {
            client.Start()?;
            started = true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if started { client.Stop() } else { Ok(()) }
}
