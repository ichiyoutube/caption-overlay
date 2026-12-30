# caption-overlay

A small Rust app that shows live captions for whatever audio your PC is playing
(videos, calls, music with vocals…), in a transparent always-on-top window you
can drag anywhere. Optionally translates any language into English.

Everything runs locally — no cloud services.

## How it works

1. **Capture** — WASAPI loopback records the default playback device
   (`src/audio.rs`), downmixes to mono and resamples to 16 kHz.
2. **Transcribe** — [whisper.cpp](https://github.com/ggerganov/whisper.cpp) via
   the `whisper-rs` crate transcribes audio as it arrives. Whisper's *translate*
   task converts any input language into English.
3. **Overlay** — an `egui`/`eframe` window: transparent, borderless,
   always-on-top, draggable by its title bar, closed with the ✕ button.

## Requirements

- Windows 10/11
- Rust toolchain (already installed here: rustup + MSVC)
- A Whisper GGML model file (one-time download, ~148 MB)

## Get the model

The app runs on Whisper GGML models in `models\`. They're large binaries, so
they aren't part of the repo — download them once (the default **tiny.en** is
only 75 MB):
`ggml-tiny.bin` / `ggml-tiny.en.bin` (75 MB, fastest — **tiny.en is the
default**), `ggml-base.bin` / `ggml-base.en.bin` (142 MB, balanced) and
`ggml-small.bin` / `ggml-small.en.bin` (466 MB, most accurate). The `.en`
variants are tuned for English speech but are English-only — they can't
transcribe or translate from other languages. Pick one live in
Settings → **Speech model**, or drop any other `ggml-*.bin` into `models\`
and use `--model`:

- <https://huggingface.co/ggerganov/whisper.cpp> — pick any `ggml-*.bin`
  (multilingual models translate *from* other languages; `*.en` models
  are English-only and cannot).

## Run

```powershell
cd caption-overlay
cargo run --release
```

Or run the built binary directly:

```powershell
.\target\release\caption-overlay.exe
```

### Options

| Flag            | Meaning                                            |
|-----------------|----------------------------------------------------|
| `--model <p>`   | Path to a GGML model (default: the model chosen in settings) |
| `--translate`   | Start in translate-to-English mode                 |
| `--dump <p.wav>`| Debug: write each captured audio window to a WAV   |
| `--selftest <p.wav>` | Debug: transcribe a WAV file with several parameter sets and exit |

The **Translate → English** checkbox in the window toggles translation live.
Translation needs a multilingual model, so enabling it automatically switches
to **Small** (the `.en` models are English-only and can't translate); disabling
it switches back to the model you had selected.

### Settings

Click the **⚙** button in the caption window to open the settings panel:

- **Window** — always-on-top toggle, title bar toggle (off by default — turn
  it on for a native title bar and borders), click-through toggle (or press
  **C**), snap-to buttons (Left / Center / Right / Top / Bottom), exact X/Y
  position fields, width/height sliders, and a **Window background** slider
  that fades the window's background (0 = fully see-through). The slider never
  changes the caption text's opacity — text is always drawn on top, fully
  opaque. (You can also just drag the overlay from anywhere.)
- **Text** — font (any installed Windows font) and caption size.
- **Captions** — how many lines are shown, how long each caption stays on
  screen (default 5 s), and the status line. Caption text is centred —
  horizontally and in the middle of the window.
- **Caption box** — width/height of the text box nested inside the program
  window; captions wrap at the box width. The box — and the caption text
  inside it — stays centred in the main window, and the program window grows
  automatically if the box gets bigger than it. An **Up / down** slider
  nudges the box vertically inside the window in 5 px steps (make the window
  taller for more travel; the box can never be pushed outside the window).
  The box can't be dragged on its own; dragging anywhere over it moves the
  whole main window.
- **Speech model** — dropdown to switch between Whisper **Tiny**, **Base**
  and **Small**, each with an English-only **EN** variant (default:
  **Tiny EN**). Hover the dropdown for each model's trade-offs. The swap
  happens in the background: captions keep flowing on the old model for the
  second or two the new one takes to load. The choice is saved with your
  other settings.
- **Debug** — at the bottom of the panel: **Show debug console** reveals the
  terminal window (hidden by default) with live STT/audio diagnostics. The
  choice is saved with your other settings. Running the app from a terminal
  always keeps that terminal visible.

Everything applies live, and settings are saved to
`%APPDATA%\caption-overlay\settings.txt` so they survive restarts. The OS
window temporarily grows while the panel is open, then goes back to normal.

## Tips

- Tiny EN is fast on CPU; if captions lag behind, it is catching up.
  Switch to **Small EN** in Settings → Speech model for accuracy.
- Captions appear a second or two after speech — that's the model's window.
- Drag the overlay from anywhere — grab the caption text or an empty part of
  the window and move it. It stays on top of other apps, including
  fullscreen-borderless games. On every start the window snaps back to the
  top-left corner of the screen.
- The default font covers Latin scripts; pick another font in Settings if you
  need different glyphs (for CJK or other scripts you'd need to bundle a
  Unicode font).
- **Click-through** makes the overlay ignore mouse clicks, so you can click
  apps behind it. It never applies to the settings menu — the panel pauses
  click-through automatically while it's open. Press **C** to toggle
  click-through, **S** to toggle the settings panel (Alt+Tab to the overlay
  first if it isn't focused). A hint stays visible in the status line while
  click-through is on.
- **Snap to: Left / Center / Right / Top / Bottom** moves the overlay to that
  edge of the screen in one click, keeping its position on the other axis.

## Troubleshooting

- **Captions are garbled / words missing**: the loopback stream needs a real
  buffer budget — this app requests a 200 ms buffer up front. With the engine
  default (`dur=0`) some audio engines hand out a tiny buffer and silently
  discard ~70% of the audio between polls. If you see that again, stderr logs
  print `measured: N frames/s` every 5 s — it should match the mix format rate
  (e.g. 48000).
- **No captions at all**: check stderr for `[audio]`/`[stt]` lines. Pure silence
  is skipped on purpose ("silence — play some audio").
- **Captions lag further and further behind / PC stutters**: Whisper must keep
  up with real time — the log line `segments: N in X.XXs (window 2s)` should
  show well under 2 s. If it's slower, whisper.cpp was probably compiled
  without `/O2` (check `CMakeCache.txt` under `target\release\build\`); delete
  that build folder and rebuild. The app also runs Whisper on one thread per
  physical core (leaving SMT siblings free for the rest of the PC) and drops
  stale audio if it ever falls >6 s behind.
- Debug aids: `--dump out.wav` writes every captured window so you can inspect
  what was heard; `--selftest file.wav` transcribes a file without capturing.