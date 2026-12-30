//! caption-overlay — a transparent, always-on-top window that live-captions
//! (and optionally translates to English) whatever audio your PC is playing,
//! using Whisper running locally.

mod audio;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};

use eframe::egui;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

/// Process audio in ~2 s windows — shorter means captions appear sooner.
const CHUNK_SECONDS: usize = 2;
/// Hard cap on retained caption lines (the UI shows at most `max_lines`).
const MAX_LINES_KEEP: usize = 5;

#[derive(Clone)]
struct Line {
    text: String,
    born: std::time::Instant,
}

#[derive(Default)]
struct State {
    lines: VecDeque<Line>,
    status: String,
}

// ---------------------------------------------------------------------------
// Settings — persisted to %APPDATA%\caption-overlay\settings.txt

/// System fonts offered in the settings panel (files in C:\Windows\Fonts).
const FONT_CHOICES: [&str; 14] = [
    "Segoe UI",
    "Arial",
    "Verdana",
    "Tahoma",
    "Consolas",
    "Courier New",
    "Georgia",
    "Times New Roman",
    "Trebuchet MS",
    "Calibri",
    "Candara",
    "Impact",
    "Comic Sans MS",
    "Bahnschrift",
];

fn font_file(name: &str) -> PathBuf {
    let file = match name {
        "Segoe UI" => "segoeui.ttf",
        "Arial" => "arial.ttf",
        "Verdana" => "verdana.ttf",
        "Tahoma" => "tahoma.ttf",
        "Consolas" => "consola.ttf",
        "Courier New" => "cour.ttf",
        "Georgia" => "georgia.ttf",
        "Times New Roman" => "times.ttf",
        "Trebuchet MS" => "trebuc.ttf",
        "Calibri" => "calibri.ttf",
        "Candara" => "candara.ttf",
        "Impact" => "impact.ttf",
        "Comic Sans MS" => "comici.ttf",
        "Bahnschrift" => "bahnschrift.ttf",
        _ => "",
    };
    PathBuf::from(r"C:\Windows\Fonts").join(file)
}

#[derive(Clone, PartialEq)]
struct Settings {
    /// Chosen system font; "" = egui's built-in default.
    font: String,
    font_size: f32,
    /// How many caption lines are shown at once.
    max_lines: usize,
    /// How long captions stay on screen, in seconds.
    ttl_secs: u64,
    /// Whisper model key: "tiny" | "base" | "small" (see `MODELS`).
    model: String,
    always_on_top: bool,
    /// Native window title bar + borders. Off by default for a clean overlay.
    title_bar: bool,
    /// Reveal the hidden console window with live STT/audio diagnostics.
    debug: bool,
    show_status: bool,
    /// Mouse clicks pass straight through the overlay to whatever is behind.
    click_through: bool,
    /// Opacity (alpha 0-255) of the window background rectangle. Caption
    /// text is painted on top at its own opacity, so this never fades text.
    bg_alpha: u8,
    win_w: f32,
    win_h: f32,
    /// Size of the caption text box nested inside the program window.
    cap_w: f32,
    cap_h: f32,
    /// Vertical offset of the caption box from the window centre, in px
    /// (negative = up). Moved in 5 px steps by the settings slider and
    /// clamped so the box can never leave the window.
    cap_off_y: i32,
    /// Last position chosen in settings; None = let the OS decide.
    win_x: Option<f32>,
    win_y: Option<f32>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            font: String::new(),
            font_size: 24.0,
            max_lines: 3,
            ttl_secs: 5,
            model: "tiny_en".to_string(),
            always_on_top: true,
            title_bar: false,
            debug: false,
            show_status: true,
            click_through: false,
            // 180 matches the old eframe default clear, so existing setups
            // look exactly as before until the slider is moved.
            bg_alpha: 180,
            win_w: 860.0,
            win_h: 240.0,
            cap_w: 840.0,
            cap_h: 220.0,
            cap_off_y: 0,
            win_x: None,
            win_y: None,
        }
    }
}

fn settings_path() -> PathBuf {
    let mut p = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    p.push("caption-overlay");
    p.push("settings.txt");
    p
}

fn load_settings() -> Settings {
    let mut s = Settings::default();
    let Ok(text) = std::fs::read_to_string(settings_path()) else {
        return s;
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "font" => s.font = v.to_string(),
            "font_size" => s.font_size = v.parse().unwrap_or(s.font_size).clamp(12.0, 72.0),
            "max_lines" => s.max_lines = v.parse().unwrap_or(s.max_lines).clamp(1, 5),
            "ttl_secs" => s.ttl_secs = v.parse().unwrap_or(s.ttl_secs).clamp(2, 30),
            "model" => {
                let v = v.to_lowercase();
                if MODELS.iter().any(|(k, _, _, _)| *k == v) {
                    s.model = v;
                }
            }
            "always_on_top" => s.always_on_top = v == "1",
            "title_bar" => s.title_bar = v == "1",
            "debug" => s.debug = v == "1",
            "show_status" => s.show_status = v == "1",
            "click_through" => s.click_through = v == "1",
            "bg_alpha" => s.bg_alpha = v.parse().unwrap_or(s.bg_alpha).clamp(0, 255),
            "win_w" => s.win_w = v.parse().unwrap_or(s.win_w).clamp(320.0, 2560.0),
            "win_h" => s.win_h = v.parse().unwrap_or(s.win_h).clamp(120.0, 1440.0),
            "cap_w" => s.cap_w = v.parse().unwrap_or(s.cap_w).clamp(240.0, 2560.0),
            "cap_h" => s.cap_h = v.parse().unwrap_or(s.cap_h).clamp(80.0, 1440.0),
            "cap_off_y" => s.cap_off_y = v.parse().unwrap_or(s.cap_off_y).clamp(-720, 720),
            "win_x" => s.win_x = v.parse().ok().filter(|x| *x >= 0.0),
            "win_y" => s.win_y = v.parse().ok().filter(|y| *y >= 0.0),
            _ => {}
        }
    }
    s
}

fn save_settings(s: &Settings) {
    let text = format!(
        "font={}\nfont_size={}\nmax_lines={}\nttl_secs={}\nmodel={}\nalways_on_top={}\ntitle_bar={}\nshow_status={}\nclick_through={}\nbg_alpha={}\nwin_w={}\nwin_h={}\ncap_w={}\ncap_h={}\ncap_off_y={}\nwin_x={}\nwin_y={}\ndebug={}\n",
        s.font,
        s.font_size,
        s.max_lines,
        s.ttl_secs,
        s.model,
        s.always_on_top as u8,
        s.title_bar as u8,
        s.show_status as u8,
        s.click_through as u8,
        s.bg_alpha,
        s.win_w,
        s.win_h,
        s.cap_w,
        s.cap_h,
        s.cap_off_y,
        s.win_x.unwrap_or(-1.0),
        s.win_y.unwrap_or(-1.0),
        s.debug as u8,
    );
    let path = settings_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, text) {
        eprintln!("[settings] could not save: {e}");
    }
}

/// Register the chosen system font with egui ("" = built-in default).
fn apply_font(ctx: &egui::Context, name: &str) {
    let mut defs = egui::FontDefinitions::default();
    if !name.is_empty() {
        let path = font_file(name);
        match std::fs::read(&path) {
            Ok(bytes) => {
                defs.font_data.insert(name.to_owned(), egui::FontData::from_owned(bytes));
                if let Some(family) = defs.families.get_mut(&egui::FontFamily::Proportional) {
                    family.insert(0, name.to_owned());
                }
            }
            Err(e) => eprintln!(
                "[settings] could not load font '{name}' from {}: {e}",
                path.display()
            ),
        }
    }
    ctx.set_fonts(defs);
}

/// Whisper models offered in the settings dropdown:
/// (settings key, file name under models/, dropdown label, hover blurb).
/// The `*_en` variants are English-only: they can't transcribe or translate
/// from other languages.
const MODELS: [(&str, &str, &str, &str); 6] = [
    (
        "tiny",
        "ggml-tiny.bin",
        "Tiny (fastest)",
        "75 MB — fastest and lightest.\n\
         + Lowest latency, barely any CPU use.\n\
         − Least accurate: drops words; weak on accents, noise and jargon.",
    ),
    (
        "tiny_en",
        "ggml-tiny.en.bin",
        "Tiny EN (fastest)",
        "75 MB — fastest, tuned for English.\n\
         + Snappiest of all; a little sharper than Tiny on English.\n\
         − English-only: can't handle (or translate) other languages.",
    ),
    (
        "base",
        "ggml-base.bin",
        "Base (balanced)",
        "142 MB — the balanced middle ground.\n\
         + Good accuracy on clear speech at a good speed.\n\
         − Stumbles on heavy accents, background noise or jargon.",
    ),
    (
        "base_en",
        "ggml-base.en.bin",
        "Base EN (balanced)",
        "142 MB — balanced, tuned for English.\n\
         + Good accuracy on clear English speech, at a good speed.\n\
         − English-only: can't handle (or translate) other languages.",
    ),
    (
        "small",
        "ggml-small.bin",
        "Small (most accurate)",
        "466 MB — most accurate of the three.\n\
         + Much better with accents, noise and unusual words.\n\
         − Slower: captions lag a little longer while it thinks.",
    ),
    (
        "small_en",
        "ggml-small.en.bin",
        "Small EN (most accurate)",
        "466 MB — most accurate, tuned for English.\n\
         + Best with accents, noise and unusual English words.\n\
         − English-only; slower, so captions lag a little longer.",
    ),
];

/// File system path for a model key (relative; `resolve_model` finds it).
fn model_path_for(key: &str) -> PathBuf {
    let file = MODELS
        .iter()
        .find(|(k, _, _, _)| *k == key)
        .map(|(_, f, _, _)| *f)
        .unwrap_or("ggml-base.bin");
    PathBuf::from("models").join(file)
}

fn main() -> eframe::Result {
    // ---- CLI ----
    let args: Vec<String> = std::env::args().collect();
    let mut cli_model: Option<PathBuf> = None;
    let mut translate = false;
    let mut dump: Option<PathBuf> = None;
    let mut selftest: Option<PathBuf> = None;
    let mut i = 1; // skip argv[0] (the executable path)
    while i < args.len() {
        match args[i].as_str() {
            "--model" if i + 1 < args.len() => {
                cli_model = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--translate" => translate = true,
            "--dump" if i + 1 < args.len() => {
                dump = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--selftest" if i + 1 < args.len() => {
                selftest = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--help" | "-h" => {
                println!("caption-overlay [--model <ggml model.bin>] [--translate]\n");
                println!("  --model      path to a whisper ggml model (default: the model chosen in settings)");
                println!("  --translate  translate any language into English captions");
                println!("  --dump       <path.wav>  debug: write captured audio windows to wav files");
                println!("  --selftest   <path.wav>  debug: transcribe a wav with several param sets and exit");
                return Ok(());
            }
            other => eprintln!("ignoring unknown argument: {other}"),
        }
        i += 1;
    }

    // ---- Console window ----
    // The overlay normally runs without a visible terminal; the Debug
    // toggle in settings (persisted) reveals it. Only hide a console this
    // process owns outright — never a terminal it was started from.
    if selftest.is_none() && !load_settings().debug && console_is_own() {
        set_console_visible(false);
    }

    // ---- Debug: self-test transcription on a wav file ----
    if let Some(wav) = selftest {
        let m = cli_model
            .clone()
            .unwrap_or_else(|| model_path_for(&load_settings().model));
        let model = resolve_model(&m);
        selftest_transcribe(&model, &wav);
        return Ok(());
    }

    // ---- Shared state between threads ----
    let state = Arc::new(Mutex::new(State::default()));
    let translate_flag = Arc::new(AtomicBool::new(translate));
    // The settings dropdown drops a new model path here; the STT worker
    // picks it up between audio chunks and swaps its Whisper context.
    let model_slot: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    // Translation needs a multilingual model, so starting in translate mode
    // (--translate) begins on Small and remembers the saved model to restore
    // when translation is switched off — same as the Translate checkbox.
    let saved_model = load_settings().model.clone();
    let mut pre_translate_model = None;
    let mut startup_key = saved_model;
    if translate && cli_model.is_none() {
        pre_translate_model = Some(startup_key.clone());
        startup_key = "small".to_string();
    }
    // --model on the command line wins; otherwise use the saved choice.
    let m = cli_model.unwrap_or_else(|| model_path_for(&startup_key));
    let model = resolve_model(&m);

    // Audio capture thread -> chunks of 16 kHz mono f32.
    let (tx, rx): (std::sync::mpsc::Sender<Vec<f32>>, Receiver<Vec<f32>>) = channel();
    audio::spawn_capture(tx);

    // Speech-to-text thread.
    {
        let state = state.clone();
        let flag = translate_flag.clone();
        let slot = model_slot.clone();
        std::thread::spawn(move || stt_worker(model, rx, state, flag, slot, dump));
    }

    // ---- Overlay window (size from persisted settings) ----
    let settings = load_settings();
    let mut viewport = egui::ViewportBuilder::default()
        .with_transparent(true)
        .with_decorations(settings.title_bar)
        .with_inner_size([settings.win_w, settings.win_h]);
    if settings.always_on_top {
        viewport = viewport.with_always_on_top();
    }
    // Always start at the top-left corner of the primary screen, whatever
    // position the window was dragged to last time.
    viewport = viewport.with_position((0.0, 0.0));
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let app = CaptionApp {
        state,
        translate_flag,
        model_slot,
        pre_translate_model,
        sent_size: (settings.win_w, settings.win_h),
        settings,
        show_settings: false,
        dirty: false,
        last_save: std::time::Instant::now(),
        sent_aot: None,
        sent_decorations: None,
        sent_passthrough: None,
        sent_debug: None,
        applied_font: String::new(),
        win_pos: egui::pos2(0.0, 0.0),
        pre_open_pos: None,
        last_snap: None,
        block_h: 0.0,
        pos_dragging: false,
        drag_pos: None,
    };
    eframe::run_native(
        "Live Captions",
        options,
        Box::new(move |_cc| Ok(Box::new(app))),
    )
}

fn make_params(translate: bool) -> FullParams<'static, 'static> {
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    // One thread per physical core (logical/2): faster than fewer threads
    // (measured: 12t ≈ 0.97 s vs 8t ≈ 1.10 s per 4 s window) while leaving
    // the SMT siblings free so the rest of the PC stays responsive.
    let threads = std::thread::available_parallelism()
        .map(|n| ((n.get() as i32) / 2).clamp(2, 12))
        .unwrap_or(4);
    params.set_n_threads(threads);
    params.set_translate(translate);
    // NOTE: do NOT set_detect_language(true) — in whisper.cpp that means
    // "detect the language and return WITHOUT transcribing". Language
    // auto-detection happens automatically because no language is forced.
    params.set_no_timestamps(true);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_special(false);
    params.set_print_timestamps(false);
    params.set_single_segment(true);
    params
}



/// Whisper worker: consumes audio chunks and pushes caption lines into state.
fn stt_worker(
    model: PathBuf,
    rx: Receiver<Vec<f32>>,
    state: Arc<Mutex<State>>,
    translate: Arc<AtomicBool>,
    model_slot: Arc<Mutex<Option<PathBuf>>>,
    dump: Option<PathBuf>,
) {
    let mut model_path = model;
    let mut ctx = match WhisperContext::new_with_params(
        &model_path.to_string_lossy(),
        WhisperContextParameters::default(),
    ) {
        Ok(c) => c,
        Err(e) => {
            // A missing file is the common case for a copied-out exe: say
            // exactly where the models folder is expected.
            let msg = if !model_path.exists() {
                format!(
                    "Model not found: {} — put it in a 'models' folder next to caption-overlay.exe (see the README to download it).",
                    model_path
                        .file_name()
                        .unwrap_or_else(|| model_path.as_os_str())
                        .to_string_lossy()
                )
            } else {
                format!("Could not load model '{}': {e}", model_path.display())
            };
            eprintln!("[stt] {msg}");
            set_status(&state, msg);
            return;
        }
    };
    let mut stt = match ctx.create_state() {
        Ok(s) => s,
        Err(e) => {
            set_status(&state, format!("Could not create Whisper state: {e}"));
            return;
        }
    };

    let mut current_translate = translate.load(Ordering::Relaxed);
    set_status(
        &state,
        if current_translate {
            "Translating → English…".into()
        } else {
            "Listening…".into()
        },
    );

    let chunk_len = audio::TARGET_RATE as usize * CHUNK_SECONDS;
    let min_flush_len = audio::TARGET_RATE as usize; // ≥1 s before an early flush
    let mut buf: Vec<f32> = Vec::with_capacity(chunk_len);
    let mut chunks: u64 = 0;
    let mut silent_run = 0u32;
    let mut start: Option<std::time::Instant> = None;
    let mut audio_secs = 0.0f64;

    while let Ok(chunk) = rx.recv() {
        // A model change from the settings dropdown: swap the Whisper
        // context. Checked between chunks, so the swap costs at most one
        // 0.2 s chunk of delay; audio arriving while the new model loads
        // is handled by the backlog valve below.
        if let Some(new_path) = model_slot.lock().unwrap().take() {
            if new_path != model_path {
                eprintln!("[stt] switching model to {}", new_path.display());
                set_status(&state, format!("Loading model '{}'…", new_path.display()));
                let loaded = WhisperContext::new_with_params(
                    &new_path.to_string_lossy(),
                    WhisperContextParameters::default(),
                )
                .and_then(|c| c.create_state().map(|s| (c, s)));
                match loaded {
                    Ok((new_ctx, new_stt)) => {
                        // The state points into its context, so free the
                        // old pair state-first.
                        drop(stt);
                        drop(ctx);
                        ctx = new_ctx;
                        stt = new_stt;
                        model_path = new_path;
                        eprintln!("[stt] model switched: {}", model_path.display());
                        set_status(
                            &state,
                            if translate.load(Ordering::Relaxed) {
                                "Translating → English…".into()
                            } else {
                                "Listening…".into()
                            },
                        );
                    }
                    Err(e) => {
                        eprintln!("[stt] model switch failed: {e}");
                        set_status(
                            &state,
                            format!(
                                "Could not load '{}': {e} — keeping current model",
                                new_path.display()
                            ),
                        );
                    }
                }
            }
        }

        chunks += 1;
        let now = std::time::Instant::now();
        let t0 = *start.get_or_insert(now);
        let chunk_secs = chunk.len() as f64 / audio::TARGET_RATE as f64;
        audio_secs += chunk_secs;
        if chunks == 1 {
            eprintln!("[stt] first audio chunk received");
        }
        // Backlog valve: if transcription can't keep up with real time the
        // queue grows forever and captions drift further behind. Drop the
        // stale backlog so the overlay stays roughly live.
        let backlog = now.duration_since(t0).as_secs_f64() - audio_secs;
        if backlog > 6.0 {
            let mut dropped = 0usize;
            while rx.try_recv().is_ok() {
                dropped += 1;
            }
            audio_secs += dropped as f64 * chunk_secs;
            eprintln!(
                "[stt] behind by {:.1} s — dropped {} stale chunks to catch up",
                backlog, dropped
            );
        }
        // Pick up runtime toggle changes.
        let t = translate.load(Ordering::Relaxed);
        if t != current_translate {
            current_translate = t;
        }

        let chunk_peak = chunk.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        silent_run = if chunk_peak <= 0.01 { silent_run + 1 } else { 0 };
        buf.extend_from_slice(&chunk);

        let full = buf.len() >= chunk_len;
        // Early flush: the speaker paused — transcribe what we already have
        // instead of waiting for the window to fill. Same audio, less waiting.
        // Only flush when the buffer actually holds ≥1 s of speech, so a
        // quiet tail doesn't get transcribed alone (no hallucinated words).
        let flushed = !full
            && silent_run >= 2
            && buf.len() >= min_flush_len
            && buf.iter().filter(|v| v.abs() > 0.02).count() >= audio::TARGET_RATE as usize;
        if !full && !flushed {
            continue;
        }

        let mode = if current_translate {
            "Translating → English"
        } else {
            "Listening"
        };

        // Skip pure-silence windows (nothing playing).
        let peak = buf.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let window = std::mem::take(&mut buf);
        if peak <= 0.01 {
            set_status(&state, format!("{mode}… (silence — play some audio)"));
            continue;
        }

        let flush_tag = if flushed { ", early flush on pause" } else { "" };
        eprintln!("[stt] window ready: {chunks} chunks, peak={peak:.4}{flush_tag} — transcribing…");
        set_status(&state, format!("{mode}… (peak {peak:.2}, transcribing…)"));

        // Debug: dump the window to a wav file.
        if let Some(base) = &dump {
            static DUMP_N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = DUMP_N.fetch_add(1, Ordering::Relaxed);
            let p = base.with_file_name(format!(
                "{}-{}.wav",
                base.file_stem().unwrap_or_default().to_string_lossy(),
                n
            ));
            match write_wav16(&p, &window, audio::TARGET_RATE) {
                Ok(_) => eprintln!("[stt] dumped window to {}", p.display()),
                Err(e) => eprintln!("[stt] dump failed: {e}"),
            }
        }

        let params = make_params(current_translate);
        let t_transcribe = std::time::Instant::now();
        match stt.full(params, &window) {
            Ok(_) => {
                let took = t_transcribe.elapsed().as_secs_f64();
                let n = stt.full_n_segments();
                let mut texts = Vec::new();
                for i in 0..n {
                    if let Some(seg) = stt.get_segment(i) {
                        if let Ok(text) = seg.to_str_lossy() {
                            let text = text.trim().to_string();
                            // Drop whisper's special audio tags ([BLANK_AUDIO],
                            // [MUSIC], …) — they are not captions.
                            if !text.is_empty() && !text.starts_with('[') {
                                texts.push(text);
                            }
                        }
                    }
                }
                eprintln!(
                    "[stt] segments: {n} in {took:.2}s (window {CHUNK_SECONDS}s), texts: {texts:?}"
                );
                if !texts.is_empty() {
                    let mut s = state.lock().unwrap();
                    for text in texts {
                        s.lines.push_back(Line {
                            text,
                            born: std::time::Instant::now(),
                        });
                        while s.lines.len() > MAX_LINES_KEEP {
                            s.lines.pop_front();
                        }
                    }
                }
                set_status(&state, format!("{mode}…"));
            }
            Err(e) => set_status(&state, format!("Transcription error: {e}")),
        }
    }
    eprintln!("[stt] audio channel closed, worker exiting");
}

/// Resolve a model path for a portable release: a `models\` folder next to
/// the executable wins, so the app finds its models no matter what the
/// current working directory is (double-click, shortcut, Start-Process...).
/// The cwd-relative path is only a fallback for development runs.
fn resolve_model(p: &std::path::Path) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(p);
            if candidate.exists() {
                return candidate;
            }
            // Also check a models\ folder next to the exe.
            let candidate2 = dir.join("models").join(
                p.file_name().unwrap_or_else(|| std::ffi::OsStr::new("ggml-base.bin")),
            );
            if candidate2.exists() {
                return candidate2;
            }
        }
    }
    p.to_path_buf()
}

fn set_status(state: &Arc<Mutex<State>>, s: String) {
    state.lock().unwrap().status = s;
}

/// Write 16-bit PCM mono WAV (debug aid).
fn write_wav16(path: &std::path::Path, samples: &[f32], rate: u32) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let datasz = (samples.len() * 2) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + datasz).to_le_bytes())?;
    f.write_all(b"WAVE")?;
    f.write_all(b"fmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&1u16.to_le_bytes())?; // mono
    f.write_all(&rate.to_le_bytes())?;
    f.write_all(&(rate * 2).to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?; // block align
    f.write_all(&16u16.to_le_bytes())?; // bits
    f.write_all(b"data")?;
    f.write_all(&datasz.to_le_bytes())?;
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        f.write_all(&v.to_le_bytes())?;
    }
    f.flush()
}

/// Read a 16-bit PCM WAV, downmix to mono and resample to 16 kHz (debug aid).
fn read_wav16(path: &std::path::Path) -> std::io::Result<Vec<f32>> {
    let data = std::fs::read(path)?;
    if data.len() < 44 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a RIFF/WAVE file",
        ));
    }
    let mut pos = 12usize;
    let mut rate = 16000u32;
    let mut channels = 1u16;
    let mut bits = 16u16;
    let mut pcm: &[u8] = &[];
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let sz =
            u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap()) as usize;
        match id {
            b"fmt " if sz >= 16 => {
                channels = u16::from_le_bytes(data[pos + 10..pos + 12].try_into().unwrap());
                rate = u32::from_le_bytes(data[pos + 12..pos + 16].try_into().unwrap());
                bits = u16::from_le_bytes(data[pos + 22..pos + 24].try_into().unwrap());
            }
            b"data" => {
                let end = (pos + 8 + sz).min(data.len());
                pcm = &data[pos + 8..end];
            }
            _ => {}
        }
        pos += 8 + sz + (sz & 1);
    }
    if bits != 16 || pcm.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "only 16-bit PCM wav files are supported",
        ));
    }
    let s16: Vec<i16> = pcm
        .chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect();
    // Downmix to mono.
    let ch = channels as usize;
    let mono: Vec<f32> = s16
        .chunks(ch)
        .map(|c| c.iter().map(|&v| v as f32 / 32768.0).sum::<f32>() / c.len() as f32)
        .collect();
    // Linear-resample to 16 kHz if needed.
    if rate == 16000 {
        return Ok(mono);
    }
    let step = rate as f64 / 16000.0;
    let mut out = Vec::with_capacity((mono.len() as f64 / step) as usize + 1);
    let mut p = 0.0f64;
    while (p as usize) + 1 < mono.len() {
        let i0 = p as usize;
        let f = (p - i0 as f64) as f32;
        out.push(mono[i0] * (1.0 - f) + mono[i0 + 1] * f);
        p += step;
    }
    Ok(out)
}

/// Debug: transcribe a wav with several parameter sets and print the results.
fn selftest_transcribe(model: &std::path::Path, wav: &std::path::Path) {
    // Surface whisper.cpp's internal logs.
    unsafe extern "C" fn log_cb(
        _level: std::ffi::c_int,
        text: *const std::ffi::c_char,
        _ud: *mut std::ffi::c_void,
    ) {
        if !text.is_null() {
            eprintln!(
                "[whisper.cpp] {}",
                std::ffi::CStr::from_ptr(text).to_string_lossy().trim()
            );
        }
    }
    unsafe { whisper_rs::set_log_callback(Some(log_cb), std::ptr::null_mut()) };

    let samples = match read_wav16(wav) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[selftest] could not read wav: {e}");
            std::process::exit(1);
        }
    };
    let peak = samples.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    println!(
        "[selftest] whisper.cpp {} | {} samples (~{:.1}s @ 16 kHz), peak={peak:.4}",
        whisper_rs::get_whisper_version(),
        samples.len(),
        samples.len() as f64 / 16000.0
    );
    let ctx = WhisperContext::new_with_params(
        &model.to_string_lossy(),
        WhisperContextParameters::default(),
    )
    .expect("could not load model");
    let mut stt = ctx.create_state().expect("could not create state");

    // Thread-count sweep: per-window transcription is dominated by a fixed
    // cost, so find the thread count that minimises it without starving the
    // rest of the PC.
    let variants: Vec<(&str, FullParams<'static, 'static>)> = vec![
        ("threads=2 ", {
            let mut p = make_params(false);
            p.set_n_threads(2);
            p
        }),
        ("threads=4 ", {
            let mut p = make_params(false);
            p.set_n_threads(4);
            p
        }),
        ("threads=6 ", {
            let mut p = make_params(false);
            p.set_n_threads(6);
            p
        }),
        ("threads=8 ", make_params(false)),
        ("threads=12", {
            let mut p = make_params(false);
            p.set_n_threads(12);
            p
        }),
    ];

    for (name, params) in variants {
        let t = std::time::Instant::now();
        match stt.full(params, &samples) {
            Ok(_) => {
                let took = t.elapsed().as_secs_f64();
                let n = stt.full_n_segments();
                let mut texts = Vec::new();
                for i in 0..n {
                    if let Some(seg) = stt.get_segment(i) {
                        if let Ok(t) = seg.to_str_lossy() {
                            texts.push(t.trim().to_string());
                        }
                    }
                }
                println!("[{name}] {took:.2}s segments={n} texts={texts:?}");
            }
            Err(e) => println!("[{name}] ERROR: {e}"),
        }
    }
}

// ---------------------------------------------------------------------------
// UI

/// Horizontal screen position for the snap buttons.
#[derive(Clone, Copy, PartialEq)]
enum SnapWhere {
    Left,
    Center,
    Right,
    Top,
    Bottom,
}

/// Where the window's top-left corner should go to snap it onto an edge of
/// the screen; the other axis keeps its position (both clamped on-screen).
fn snap_pos(
    screen: egui::Rect,
    win: egui::Pos2,
    size: (f32, f32),
    where_: SnapWhere,
) -> egui::Pos2 {
    let (w, h) = size;
    let (x, y) = match where_ {
        SnapWhere::Left => (screen.min.x, win.y),
        SnapWhere::Center => (screen.center().x - w / 2.0, win.y),
        SnapWhere::Right => (screen.max.x - w, win.y),
        SnapWhere::Top => (win.x, screen.min.y),
        SnapWhere::Bottom => (win.x, screen.max.y - h),
    };
    let x = x.clamp(screen.min.x, (screen.max.x - w).max(screen.min.x));
    let y = y.clamp(screen.min.y, (screen.max.y - h).max(screen.min.y));
    egui::pos2(x, y)
}

/// Real screen bounds in the same coordinate space as `outer_rect` (egui
/// points). `ctx.screen_rect()` is only the app window's own size under
/// eframe, so ask Windows: SM_XVIRTUALSCREEN=76, SM_YVIRTUALSCREEN=77,
/// SM_CXVIRTUALSCREEN=78, SM_CYVIRTUALSCREEN=79 (physical pixels).
fn console_is_own() -> bool {
    unsafe extern "system" {
        fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
    }
    let mut list = [0u32; 4];
    let n = unsafe { GetConsoleProcessList(list.as_mut_ptr(), list.len() as u32) };
    n == 1
}

/// Show (SW_SHOWNOACTIVATE = 4) or hide (SW_HIDE = 0) the console window.
fn set_console_visible(visible: bool) {
    unsafe extern "system" {
        fn GetConsoleWindow() -> isize;
        fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    }
    let hwnd = unsafe { GetConsoleWindow() };
    if hwnd != 0 {
        unsafe {
            ShowWindow(hwnd, if visible { 4 } else { 0 });
        }
    }
}

fn screen_rect_points(ctx: &egui::Context) -> egui::Rect {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetSystemMetrics(index: i32) -> i32;
    }
    let x = unsafe { GetSystemMetrics(76) } as f32;
    let y = unsafe { GetSystemMetrics(77) } as f32;
    let w = unsafe { GetSystemMetrics(78) } as f32;
    let h = unsafe { GetSystemMetrics(79) } as f32;
    egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(w, h)) / ctx.pixels_per_point()
}

struct CaptionApp {
    state: Arc<Mutex<State>>,
    translate_flag: Arc<AtomicBool>,
    /// New model path requested from the settings dropdown; the STT worker
    /// takes it and reloads its Whisper context.
    model_slot: Arc<Mutex<Option<PathBuf>>>,
    /// The model key to restore when Translate → English is switched off.
    /// Set while translation auto-switches to the multilingual Small model.
    pre_translate_model: Option<String>,
    settings: Settings,
    show_settings: bool,
    /// Settings changed since the last save to disk.
    dirty: bool,
    last_save: std::time::Instant,
    /// OS window size most recently requested (tracks grow/restore transitions).
    sent_size: (f32, f32),
    sent_aot: Option<bool>,
    sent_decorations: Option<bool>,
    sent_passthrough: Option<bool>,
    /// Whether the debug console's visibility was already applied.
    sent_debug: Option<bool>,
    applied_font: String,
    /// Live mirror of the OS window position (top-left corner, screen coords).
    win_pos: egui::Pos2,
    /// Position before the settings panel grew the window, for restoring.
    pre_open_pos: Option<egui::Pos2>,
    /// True while a drag (surface or X/Y field) is in progress; freezes the
    /// position mirror so the dragged value isn't fought by stale OS data.
    pos_dragging: bool,
    /// Window position accumulated during a surface drag.
    drag_pos: Option<egui::Pos2>,
    /// Snap chosen while the settings panel was open; re-applied with the
    /// restored (smaller) window size when the panel closes.
    last_snap: Option<SnapWhere>,
    /// Height of the caption block from the previous frame, used to centre
    /// it vertically in the window.
    block_h: f32,
}

impl eframe::App for CaptionApp {
    /// Clear the window to fully transparent every frame. The app paints its
    /// own background rectangle (opacity from the `Window background`
    /// slider), so fading the window never fades the caption text.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // The caption data comes from a background thread, which egui does
        // not know about — ask for a repaint a few times per second so new
        // captions actually appear without user interaction.
        ctx.request_repaint_after(std::time::Duration::from_millis(100));

        ctx.set_visuals(egui::Visuals::dark());

        let screen = ctx.screen_rect();
        // The real screen: `screen` above is only the app window's own size
        // under eframe, but window positions (outer_rect) live in screen
        // space — snapping and the settings-open nudge need that space.
        let desktop = screen_rect_points(ctx);

        // Rebuild the font atlas only when the chosen font actually changes.
        if self.applied_font != self.settings.font {
            self.applied_font = self.settings.font.clone();
            apply_font(ctx, &self.applied_font);
        }

        // Always-on-top toggle (applied on change; the startup state comes
        // from the viewport builder).
        if self.sent_aot != Some(self.settings.always_on_top) {
            self.sent_aot = Some(self.settings.always_on_top);
            let level = if self.settings.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
        }

        // Title bar toggle — egui-winit applies it live to the OS window.
        if self.sent_decorations != Some(self.settings.title_bar) {
            self.sent_decorations = Some(self.settings.title_bar);
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(self.settings.title_bar));
        }

        // Debug console toggle — reveal or hide the terminal window.
        if self.sent_debug != Some(self.settings.debug) {
            self.sent_debug = Some(self.settings.debug);
            set_console_visible(self.settings.debug);
            if self.settings.debug {
                eprintln!("[debug] console shown — live STT/audio diagnostics follow");
            }
        }

        // Click-through toggle. The C key also works while the overlay
        // ignores mouse input (Alt+Tab to it first), so it can always be
        // turned back off. S toggles the settings panel, which
        // click-through never applies to.
        if ctx.input(|i| i.key_pressed(egui::Key::C)) {
            self.settings.click_through = !self.settings.click_through;
            self.dirty = true;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::S)) {
            self.show_settings = !self.show_settings;
        }
        // Click-through pauses while the settings panel is open, so the
        // panel stays fully clickable.
        let passthrough = self.settings.click_through && !self.show_settings;
        if self.sent_passthrough != Some(passthrough) {
            self.sent_passthrough = Some(passthrough);
            ctx.send_viewport_cmd(egui::ViewportCommand::MousePassthrough(passthrough));
        }

        let s = self.settings.clone();

        // Snapshot the shared state (cheap: a few strings).
        let snap = {
            let st = self.state.lock().unwrap();
            (
                st.lines
                    .iter()
                    .filter(|l| l.born.elapsed().as_secs() < s.ttl_secs)
                    .cloned()
                    .collect::<Vec<_>>(),
                st.status.clone(),
            )
        };

        let mut close = false;
        let mut toggle = self.translate_flag.load(Ordering::Relaxed);
        let mut show_settings = self.show_settings;

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                // Window background: this rectangle alone follows the
                // transparency slider. Caption text is painted on top at its
                // own opacity, so the text is never affected by it.
                if s.bg_alpha > 0 {
                    ui.painter().rect_filled(
                        ui.min_rect(),
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(12, 12, 12, s.bg_alpha),
                    );
                }

                // Drag anywhere on the overlay to move the whole window: the
                // caption text itself isn't interactive, so drags over it (and
                // over empty space) reach this surface.
                let drag = ui.interact(
                    ui.min_rect(),
                    ui.id().with("overlay_drag"),
                    egui::Sense::drag(),
                );
                if drag.drag_started() {
                    self.drag_pos = Some(self.win_pos);
                }
                if let Some(p) = &mut self.drag_pos {
                    *p += drag.drag_delta();
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(*p));
                    self.win_pos = *p;
                }
                if drag.drag_stopped() {
                    self.drag_pos = None;
                    self.settings.win_x = Some(self.win_pos.x);
                    self.settings.win_y = Some(self.win_pos.y);
                    self.dirty = true;
                    // A manual move wins over anything the panel would
                    // restore or re-snap on close.
                    self.pre_open_pos = None;
                    self.last_snap = None;
                }
                self.pos_dragging = drag.drag_started() || drag.dragged();

                // Frameless, title-bar-less: just the widgets floating on the
                // desktop, no translucent rectangle around them.
                let mut win = egui::Window::new("Live captions")
                    .id(egui::Id::new("captions"))
                    .frame(egui::Frame::none())
                    .title_bar(false)
                    .resizable(false)
                    // Always re-centred below, so dragging it would only fight
                    // the centring; drags over it move the main window instead.
                    .movable(false)
                    .collapsible(false)
                    .fixed_size([s.cap_w, s.cap_h]);

                // Keep the caption box centred inside the main window, plus
                // the vertical offset from settings (moved in 5 px steps by
                // the slider). The position is re-applied every frame, so it
                // stays put when the caption box or the window is resized.
                // The offset is clamped so the box can never leave the
                // window — anything outside the window isn't visible.
                let half_slack = ((screen.height() - s.cap_h) / 2.0).max(0.0);
                win = win.current_pos(egui::pos2(
                    ((screen.width() - s.cap_w) / 2.0).max(0.0),
                    (half_slack + s.cap_off_y as f32).clamp(0.0, half_slack * 2.0),
                ));

                win.show(ui.ctx(), |ui| {
                    // Content-space Y of the window top, used below to centre
                    // the caption block over the full window height.
                    let content_top = ui.cursor().min.y;

                    // Header row: mode toggle + settings + close button.
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut toggle, "Translate → English").changed() {
                            self.translate_flag.store(toggle, Ordering::Relaxed);
                            // Translation needs a multilingual model: jump to
                            // Small on enable, and back to the user's own
                            // model when they switch translation off.
                            if toggle {
                                if self.pre_translate_model.is_none() {
                                    self.pre_translate_model =
                                        Some(self.settings.model.clone());
                                }
                                self.settings.model = "small".to_string();
                                *self.model_slot.lock().unwrap() =
                                    Some(resolve_model(&model_path_for("small")));
                            } else if let Some(prev) = self.pre_translate_model.take() {
                                self.settings.model = prev.clone();
                                *self.model_slot.lock().unwrap() =
                                    Some(resolve_model(&model_path_for(&prev)));
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("✕").clicked() {
                                close = true;
                            }
                            if ui.button("⚙").on_hover_text("Settings").clicked() {
                                show_settings = !show_settings;
                            }
                        });
                    });
                    ui.add_space(6.0);

                    // Captions: newest at the bottom, older lines faded,
                    // centred in the middle of the window.
                    let shown = snap.0.len().min(s.max_lines);
                    let first = snap.0.len() - shown;

                    // Centre the caption block over the FULL window height so
                    // the text sits at the middle of the main window — the
                    // header row would otherwise push it below centre. The
                    // block height comes from the previous frame; captions
                    // change slowly, so a single frame of lag is invisible.
                    let header_h = ui.cursor().min.y - content_top;
                    ui.add_space((((s.cap_h - self.block_h) / 2.0) - header_h).max(0.0));
                    let block_top = ui.cursor().min.y;

                    ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                        for (i, line) in snap.0.iter().enumerate().skip(first) {
                            let newest = i + 1 == snap.0.len();
                            let alpha = if newest { 255 } else { 120 };
                            let size = if newest {
                                s.font_size
                            } else {
                                (s.font_size * 0.62).max(11.0)
                            };
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&line.text)
                                        .size(size)
                                        .color(egui::Color32::from_white_alpha(alpha)),
                                )
                                .wrap(),
                            );
                            ui.add_space(6.0);
                        }

                        if shown == 0 {
                            ui.colored_label(egui::Color32::GRAY, "Waiting for speech…");
                        }

                        if s.show_status {
                            ui.add_space(2.0);
                            let mut status = snap.1.clone();
                            if s.click_through {
                                status.push_str(" · click-through ON (C: off · S: settings)");
                            }
                            ui.colored_label(egui::Color32::DARK_GRAY, status);
                        }
                    });
                    self.block_h = ui.cursor().min.y - block_top;
                });
            });

        // Live mirror of the OS window position (unless a drag is in
        // progress), so the X/Y fields follow manual moves.
        if !self.pos_dragging {
            if let Some(rect) = ctx.input(|i| i.viewport().outer_rect) {
                self.win_pos = rect.min;
            }
        }

        // ---- Settings panel ------------------------------------------------
        if show_settings {
            let mut s = self.settings.clone();
            let mut open = true;

            egui::Window::new("Settings")
                .id(egui::Id::new("settings"))
                .open(&mut open)
                .resizable(false)
                .collapsible(false)
                .default_pos(egui::pos2((self.sent_size.0 - 372.0).max(8.0), 10.0))
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(500.0)
                        .show(ui, |ui| {
                            ui.set_width(352.0);

                            ui.strong("Window");
                            ui.add_space(2.0);
                            ui.checkbox(&mut s.always_on_top, "Always on top");
                            ui.checkbox(&mut s.title_bar, "Title bar").on_hover_text(
                                "Show the native window title bar and borders.\nOff (default) keeps the clean borderless overlay.",
                            );
                            ui.checkbox(&mut s.click_through, "Click-through (or press C)");
                            ui.colored_label(
                                egui::Color32::GRAY,
                                "Pauses while this panel is open; S toggles it",
                            );
                            ui.add(
                                egui::Slider::new(&mut s.bg_alpha, 0..=255)
                                    .text("Window background"),
                            );
                            ui.colored_label(
                                egui::Color32::GRAY,
                                "Fades the window only — caption text stays fully opaque (0 = see-through)",
                            );
                            ui.horizontal(|ui| {
                                let mut px = self.win_pos.x;
                                let mut py = self.win_pos.y;
                                let mut moved = false;
                                let rx = ui.add(
                                    egui::DragValue::new(&mut px).speed(10.0).prefix("X "),
                                );
                                let ry = ui.add(
                                    egui::DragValue::new(&mut py).speed(10.0).prefix("Y "),
                                );
                                self.pos_dragging |= rx.dragged() || ry.dragged();
                                if rx.changed() || ry.changed() {
                                    moved = true;
                                }
                                if moved {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(
                                        egui::pos2(px, py),
                                    ));
                                    s.win_x = Some(px);
                                    s.win_y = Some(py);
                                    self.pre_open_pos = None;
                                    self.last_snap = None;
                                }
                            });
                            let mut snap = None;
                            ui.horizontal(|ui| {
                                ui.label("Snap to:");
                                if ui.button("Left").clicked() {
                                    snap = Some(SnapWhere::Left);
                                }
                                if ui.button("Center").clicked() {
                                    snap = Some(SnapWhere::Center);
                                }
                                if ui.button("Right").clicked() {
                                    snap = Some(SnapWhere::Right);
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.add_space(54.0);
                                if ui.button("Top").clicked() {
                                    snap = Some(SnapWhere::Top);
                                }
                                if ui.button("Bottom").clicked() {
                                    snap = Some(SnapWhere::Bottom);
                                }
                            });
                            if let Some(w) = snap {
                                let p = snap_pos(desktop, self.win_pos, self.sent_size, w);
                                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(p));
                                self.win_pos = p;
                                self.drag_pos = None;
                                s.win_x = Some(p.x);
                                s.win_y = Some(p.y);
                                self.last_snap = Some(w);
                            }
                            if ui
                                .add(egui::Slider::new(&mut s.win_w, 420.0..=2560.0).text("Width"))
                                .changed()
                            {
                                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                                    egui::vec2(s.win_w, s.win_h),
                                ));
                                self.sent_size = (s.win_w, s.win_h);
                            }
                            if ui
                                .add(egui::Slider::new(&mut s.win_h, 200.0..=1440.0).text("Height"))
                                .changed()
                            {
                                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                                    egui::vec2(s.win_w, s.win_h),
                                ));
                                self.sent_size = (s.win_w, s.win_h);
                            }

                            ui.add_space(6.0);
                            ui.strong("Caption box");
                            ui.add_space(2.0);
                            ui.label("The text area nested inside the program window");
                            let mut box_changed = false;
                            if ui
                                .add(
                                    egui::Slider::new(&mut s.cap_w, 240.0..=2560.0)
                                        .text("Box width"),
                                )
                                .changed()
                            {
                                box_changed = true;
                            }
                            if ui
                                .add(
                                    egui::Slider::new(&mut s.cap_h, 80.0..=1440.0)
                                        .text("Box height"),
                                )
                                .changed()
                            {
                                box_changed = true;
                            }
                            if box_changed {
                                // The caption box can't be bigger than the program
                                // window containing it — grow the window if needed.
                                let w = self.sent_size.0.max(s.cap_w + 20.0);
                                let h = self.sent_size.1.max(s.cap_h + 20.0);
                                if (w, h) != self.sent_size {
                                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
                                        egui::vec2(w, h),
                                    ));
                                    self.sent_size = (w, h);
                                    s.win_w = w;
                                    s.win_h = h;
                                }
                            }

                            ui.add_space(6.0);
                            // How far the box can travel: half the free
                            // vertical space in the main window, rounded down
                            // to whole 5 px steps, so the box can never be
                            // pushed outside the window.
                            let slack = (self.sent_size.1 - s.cap_h).max(0.0);
                            let half = ((slack / 2.0) as i32 / 5) * 5;
                            ui.add(
                                egui::Slider::new(&mut s.cap_off_y, -half..=half)
                                    .text("Up / down")
                                    .step_by(5.0),
                            )
                            .on_hover_text(
                                "Nudge the caption box up (−) or down (+) inside the \
                                 main window, 5 px at a time. The box can't leave the \
                                 window — make the window taller for more room.",
                            );

                            ui.add_space(8.0);
                            ui.strong("Text");
                            ui.add_space(2.0);
                            ui.horizontal(|ui| {
                                ui.label("Font");
                                let label = if s.font.is_empty() {
                                    "Default".to_string()
                                } else {
                                    s.font.clone()
                                };
                                egui::ComboBox::from_id_salt("settings_font")
                                    .selected_text(label)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut s.font, String::new(), "Default");
                                        for f in FONT_CHOICES {
                                            ui.selectable_value(&mut s.font, f.to_string(), f);
                                        }
                                    });
                            });
                            ui.add(egui::Slider::new(&mut s.font_size, 12.0..=72.0).text("Size"));

                            ui.add_space(8.0);
                            ui.strong("Captions");
                            ui.add_space(2.0);
                            ui.add(egui::Slider::new(&mut s.max_lines, 1..=5).text("Lines shown"));
                            ui.add(
                                egui::Slider::new(&mut s.ttl_secs, 2..=30).text("Seconds on screen"),
                            );
                            ui.checkbox(&mut s.show_status, "Show status line");

                            ui.add_space(8.0);
                            ui.strong("Speech model");
                            ui.add_space(2.0);
                            let old_model = s.model.clone();
                            let label = MODELS
                                .iter()
                                .find(|(k, _, _, _)| *k == s.model)
                                .map(|(_, _, l, _)| *l)
                                .unwrap_or("Base (balanced)");
                            let resp = egui::ComboBox::from_id_salt("settings_model")
                                .selected_text(label)
                                .show_ui(ui, |ui| {
                                    for (key, _, l, _) in MODELS.iter() {
                                        ui.selectable_value(&mut s.model, key.to_string(), *l);
                                    }
                                });
                            // Hover the dropdown for the current model's trade-offs.
                            resp.response.on_hover_ui(|ui| {
                                if let Some((_, _, _, blurb)) =
                                    MODELS.iter().find(|(k, _, _, _)| *k == s.model)
                                {
                                    for line in blurb.lines() {
                                        ui.label(line);
                                    }
                                }
                            });
                            if s.model != old_model {
                                // Tell the STT worker to load the new model.
                                *self.model_slot.lock().unwrap() =
                                    Some(resolve_model(&model_path_for(&s.model)));
                                // An explicit dropdown choice outranks the
                                // model remembered by the translate auto-switch.
                                self.pre_translate_model = Some(s.model.clone());
                            }

                            ui.add_space(8.0);
                            if ui.button("Reset to defaults").clicked() {
                                s = Settings::default();
                            }

                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(4.0);
                            ui.strong("Debug");
                            ui.checkbox(&mut s.debug, "Show debug console").on_hover_text(
                                "Reveals the hidden terminal window with live\nSTT/audio diagnostics. Hidden by default.",
                            );
                        });
                });

            if !open {
                show_settings = false;
            }
            if s != self.settings {
                self.settings = s;
                self.dirty = true;
            }
        }

        // Grow the OS window while the settings panel is open (so the panel
        // fits), and restore the previous size/position when it closes.
        if show_settings && !self.show_settings {
            let w = self.sent_size.0.max(700.0);
            let h = self.sent_size.1.max(560.0);
            self.pre_open_pos = Some(self.win_pos);
            self.sent_size = (w, h);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(w, h)));
            // Nudge the window if the extra space would fall off-screen.
            // (Session-only: the saved position is restored when the panel
            // closes, so don't overwrite the persisted values here.)
            let x = self.win_pos.x.min((desktop.width() - w).max(0.0));
            let y = self.win_pos.y.min((desktop.height() - h).max(0.0));
            if x != self.win_pos.x || y != self.win_pos.y {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
            }
        } else if !show_settings && self.show_settings {
            self.sent_size = (s.win_w, s.win_h);
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(s.win_w, s.win_h)));
            if let Some(w) = self.last_snap.take() {
                // Re-fit the snap for the restored (smaller) window size,
                // so e.g. "Bottom" really sits at the screen's bottom edge.
                let p = snap_pos(desktop, self.win_pos, (s.win_w, s.win_h), w);
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(p));
                self.win_pos = p;
                self.settings.win_x = Some(p.x);
                self.settings.win_y = Some(p.y);
                self.dirty = true;
            } else if let Some(p) = self.pre_open_pos.take() {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(p));
            }
        }
        let just_closed = self.show_settings && !show_settings;
        self.show_settings = show_settings;

        // Persist settings: debounced while dragging sliders, immediate when
        // the panel closes.
        if self.dirty
            && (just_closed
                || self.last_save.elapsed() >= std::time::Duration::from_millis(700))
        {
            save_settings(&self.settings);
            self.dirty = false;
            self.last_save = std::time::Instant::now();
        }

        if close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}