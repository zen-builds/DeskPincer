//! Kokoro, the voice that comes with DeskPincer. It runs on the processor, inside this program, through the
//! library of sherpa-onnx. Both are downloaded once, when the user chooses the voice.

use crate::process;
use crate::speech::Sound;
use crate::voice::{self, Download};
use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_void, CString};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null;
use std::sync::OnceLock;
use windows::core::{s, HSTRING, PCSTR};
use windows::Win32::Storage::FileSystem::GetShortPathNameW;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH};

/// Version 2 no longer sounds out words it does not know: it leaves out names and numbers.
/// The structures below are those of exactly this version.
const ENGINE: Download = if cfg!(target_arch = "aarch64") {
    Download {
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/v1.13.8/sherpa-onnx-v1.13.8-win-arm64-shared-MT-Release.tar.bz2",
        bytes: 23_341_583,
        sha256: "455ea18dc44aea188b4f7976037dea3d77e3f8d7afe0760f34244a7a0db53c4c",
    }
} else {
    Download {
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/v1.13.8/sherpa-onnx-v1.13.8-win-x64-shared-MT-Release.tar.bz2",
        bytes: 24_805_859,
        sha256: "6dffdc715a4465b989446a6105265d2cb345e7101591a17d35534b6758f6e8df",
    }
};
/// The compressed model is a third of the size, but takes four times as long.
const MODEL: Download = Download {
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-en-v0_19.tar.bz2",
    bytes: 319_625_534,
    sha256: "912804855a04745fa77a30be545b3f9a5d15c4d66db00b88cbcd4921df605ac7",
};

/// In the order in which the model numbers them.
pub const VOICES: [&str; 11] = [
    "American woman", "Bella (American)", "Nicole (American, whispers)", "Sarah (American)", "Sky (American)", "Adam (American)", "Michael (American)",
    "Emma (British)", "Isabella (British)", "George (British)", "Lewis (British)",
];

fn engine_folder() -> Result<PathBuf> {
    Ok(voice::folder()?.join("sherpa-onnx-1.13.8"))
}

fn model_folder() -> Result<PathBuf> {
    Ok(voice::folder()?.join("kokoro-en-0.19"))
}

/// The archives hold a single folder.
fn inner(folder: &Path) -> Option<PathBuf> {
    std::fs::read_dir(folder).ok()?.flatten().map(|e| e.path()).find(|p| p.is_dir())
}

fn parts() -> Option<(PathBuf, PathBuf)> {
    let engine = inner(&engine_folder().ok()?)?.join("lib");
    let model = inner(&model_folder().ok()?)?;
    (engine.join("sherpa-onnx-c-api.dll").is_file() && model.join("model.onnx").is_file()).then_some((engine, model))
}

pub fn installed() -> bool {
    parts().is_some()
}

pub fn install(progress: impl Fn(u64)) -> Result<()> {
    for (from, folder) in [(&ENGINE, engine_folder()?), (&MODEL, model_folder()?)] {
        if inner(&folder).is_none() {
            process::install(from, &folder, &progress)?;
        }
    }
    if installed() { Ok(()) } else { bail!("The voice arrived incomplete. Delete the “voice” folder in the settings folder and choose the voice again.") }
}

type Text = *const c_char;

#[repr(C)]
struct Vits { model: Text, lexicon: Text, tokens: Text, data_dir: Text, scales: [f32; 3], dict_dir: Text }
#[repr(C)]
struct Matcha { files: [Text; 5], scales: [f32; 2], dict_dir: Text }
#[repr(C)]
struct KokoroFiles { model: Text, voices: Text, tokens: Text, data_dir: Text, length_scale: f32, dict_dir: Text, lexicon: Text, lang: Text }
#[repr(C)]
struct Kitten { files: [Text; 4], length_scale: f32 }
#[repr(C)]
struct Zipvoice { files: [Text; 6], scales: [f32; 4] }
#[repr(C)]
struct Pocket { files: [Text; 7], cache: i32 }
#[repr(C)]
struct Supertonic { files: [Text; 7] }
#[repr(C)]
struct Config {
    vits: Vits,
    num_threads: i32,
    debug: i32,
    provider: Text,
    matcha: Matcha,
    kokoro: KokoroFiles,
    kitten: Kitten,
    zipvoice: Zipvoice,
    pocket: Pocket,
    supertonic: Supertonic,
    rule_fsts: Text,
    max_num_sentences: i32,
    rule_fars: Text,
    silence_scale: f32,
}
#[repr(C)]
struct Audio { samples: *const f32, n: i32, rate: i32 }

struct Library {
    create: unsafe extern "C" fn(*const Config) -> *const c_void,
    destroy: unsafe extern "C" fn(*const c_void),
    generate: unsafe extern "C" fn(*const c_void, Text, i32, f32) -> *const Audio,
    free: unsafe extern "C" fn(*const Audio),
}

/// Loaded at most once and never let go: its threads would not survive that.
fn library(folder: &Path) -> Result<&'static Library> {
    static LIBRARY: OnceLock<Library> = OnceLock::new();
    if let Some(l) = LIBRARY.get() {
        return Ok(l);
    }
    unsafe {
        let load = |name: &str| LoadLibraryExW(&HSTRING::from(folder.join(name).as_os_str()), None, LOAD_WITH_ALTERED_SEARCH_PATH);
        // First by its full path: Windows has an older one of the same name, which would be found otherwise.
        load("onnxruntime.dll")?;
        let own = load("sherpa-onnx-c-api.dll")?;
        let find = |name: PCSTR| GetProcAddress(own, name).ok_or_else(|| anyhow!("The voice's library is not the expected one."));
        // The types are those in its c-api.h.
        let found = Library {
            create: std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(find(s!("SherpaOnnxCreateOfflineTts"))?),
            destroy: std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(find(s!("SherpaOnnxDestroyOfflineTts"))?),
            generate: std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(find(s!("SherpaOnnxOfflineTtsGenerate"))?),
            free: std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(find(s!("SherpaOnnxDestroyOfflineTtsGeneratedAudio"))?),
        };
        Ok(LIBRARY.get_or_init(|| found))
    }
}

/// The library opens files by names in the system's old character set. The short name has no other characters.
fn plain(path: &Path) -> Result<CString> {
    let mut path = path.to_path_buf();
    if !path.to_string_lossy().is_ascii() {
        let long: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut short = vec![0u16; 1024];
        let n = unsafe { GetShortPathNameW(windows::core::PCWSTR(long.as_ptr()), Some(&mut short)) } as usize;
        path = String::from_utf16_lossy(short.get(..n).unwrap_or_default()).into();
    }
    let text = path.to_string_lossy();
    if text.is_empty() || !text.is_ascii() {
        bail!("This voice cannot be used from a folder with special letters in its name.");
    }
    Ok(CString::new(text.as_bytes())?)
}

/// The loaded voice.
pub struct Kokoro {
    library: &'static Library,
    tts: *const c_void,
}
// Used by one thread at a time.
unsafe impl Send for Kokoro {}

impl Kokoro {
    pub fn load() -> Result<Self> {
        let (engine, model) = parts().ok_or_else(|| anyhow!("Choose the voice again under Voice in the control panel to download it."))?;
        let library = library(&engine)?;
        let [file, voices, tokens, sounds] = ["model.onnx", "voices.bin", "tokens.txt", "espeak-ng-data"].map(|n| plain(&model.join(n)));
        let (file, voices, tokens, sounds) = (file?, voices?, tokens?, sounds?);
        // More threads than this hardly help, and the rest of the computer needs some.
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get() / 2).clamp(2, 8);
        // Everything it does not need stays empty.
        let mut c: Config = unsafe { std::mem::zeroed() };
        c.num_threads = threads as i32;
        c.provider = c"cpu".as_ptr();
        c.kokoro = KokoroFiles { model: file.as_ptr(), voices: voices.as_ptr(), tokens: tokens.as_ptr(), data_dir: sounds.as_ptr(), length_scale: 1.0, dict_dir: null(), lexicon: null(), lang: null() };
        c.max_num_sentences = 1;
        c.silence_scale = 0.2;
        let tts = unsafe { (library.create)(&c) };
        if tts.is_null() {
            bail!("The voice could not be loaded.");
        }
        Ok(Kokoro { library, tts })
    }

    pub fn say(&self, text: &str, voice: usize) -> Result<Sound> {
        let text = CString::new(text.replace('\0', ""))?;
        unsafe {
            let audio = (self.library.generate)(self.tts, text.as_ptr(), voice.min(VOICES.len() - 1) as i32, 1.0);
            let Some(a) = audio.as_ref() else { bail!("The voice could not say that.") };
            let samples = if a.samples.is_null() { vec![] } else { std::slice::from_raw_parts(a.samples, a.n.max(0) as usize).to_vec() };
            let rate = a.rate.max(1) as u32;
            (self.library.free)(audio);
            Ok(Sound { samples, rate })
        }
    }
}

impl Drop for Kokoro {
    fn drop(&mut self) {
        unsafe { (self.library.destroy)(self.tts) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As a C compiler lays out version 1.13.8 of its c-api.h on 64-bit Windows.
    #[test]
    fn the_structures_match_the_library() {
        assert_eq!((size_of::<Vits>(), size_of::<Matcha>(), size_of::<KokoroFiles>(), size_of::<Kitten>()), (56, 56, 64, 40));
        assert_eq!((size_of::<Zipvoice>(), size_of::<Pocket>(), size_of::<Supertonic>()), (64, 64, 56));
        assert_eq!((std::mem::offset_of!(Config, kokoro), std::mem::offset_of!(Config, rule_fsts), size_of::<Config>()), (128, 416, 448));
    }

    /// Downloads the voice if it is not there yet (344 MB): cargo test -- --ignored kokoro
    #[test]
    #[ignore]
    fn kokoro_speaks_names_and_numbers() {
        install(|_| {}).unwrap();
        let begun = std::time::Instant::now();
        let kokoro = Kokoro::load().unwrap();
        println!("loaded in {} ms", begun.elapsed().as_millis());
        for text in ["Done.", "I filled in the booking form for Priya and left it unsaved.", "The unpaid invoices come to $7,725.60.", "The café costs £12, it's open."] {
            let begun = std::time::Instant::now();
            let sound = kokoro.say(text, 0).unwrap();
            let seconds = sound.samples.len() as f64 / sound.rate as f64;
            println!("{} ms for {seconds:.1} s: {text}", begun.elapsed().as_millis());
            assert!(seconds > text.len() as f64 / 40.0, "something was left out");
            if let Ok(folder) = std::env::var("SPEECH_OUT") {
                std::fs::write(Path::new(&folder).join(format!("{}.wav", text.len())), voice::wav(&sound.samples, sound.rate as usize)).unwrap();
            }
        }
    }
}
