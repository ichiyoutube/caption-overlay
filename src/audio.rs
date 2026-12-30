//! WASAPI loopback capture: records whatever audio the PC is playing
//! (default render endpoint) and resamples it to 16 kHz mono f32 for Whisper.

use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoInitializeEx, COINIT_MULTITHREADED};

pub const TARGET_RATE: u32 = 16_000;

/// Raw sample format of the shared mix (loopback) stream.
#[derive(Clone, Copy)]
enum SampleFormat {
    F32,
    S16,
    S32,
}

struct MixFormat {
    channels: usize,
    rate: u32,
    format: SampleFormat,
}

/// Spawn the capture thread. It sends 16 kHz mono float chunks over `tx`.
pub fn spawn_capture(tx: Sender<Vec<f32>>) {
    thread::spawn(move || {
        // Each thread that uses COM needs its own initialization.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        loop {
            match capture_once(&tx) {
                // capture_once returns Ok only when the channel is closed
                // (app shutting down) — stop the thread.
                Ok(()) => break,
                Err(e) => {
                    eprintln!("[audio] capture error: {e} — retrying in 2s");
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
    });
}

fn capture_once(tx: &Sender<Vec<f32>>) -> Result<(), String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("create enumerator: {e}"))?;

        // Diagnostics: how many active render devices are there?
        match enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
            Ok(collection) => {
                let count = collection.GetCount().unwrap_or(0);
                eprintln!("[audio] active render devices: {count}");
            }
            Err(e) => eprintln!("[audio] enumerate devices failed: {e}"),
        }

        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("get default device: {e}"))?;

        // Try Initialize variants; log each outcome. Re-activate a fresh
        // client for each attempt (Initialize is a one-shot per client).
        struct Variant {
            loopback: bool,
            dur: i64,
            use_mix: bool,
        }
        let variants = [
            // Explicit buffer first: with dur=0 this engine hands out a tiny
            // buffer and discards most data between polls (~27% delivery!).
            Variant { loopback: true, dur: 2_000_000, use_mix: true }, // 200 ms
            Variant { loopback: true, dur: 500_000, use_mix: true },   // 50 ms
            // Known-good fallbacks on this machine (mix format required).
            Variant { loopback: true, dur: 0, use_mix: true },
            Variant { loopback: true, dur: 0, use_mix: false },
        ];

        let mut ready: Option<(IAudioClient, IAudioCaptureClient, MixFormat)> = None;
        for v in variants {
            let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[audio] activate failed: {e}");
                    continue;
                }
            };
            let mix = match client.GetMixFormat() {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("[audio] get mix format failed: {e}");
                    continue;
                }
            };
            let info = MixFormat {
                channels: (*mix).nChannels as usize,
                rate: (*mix).nSamplesPerSec,
                format: detect_format(mix),
            };
            // Diagnostics: full format fields + subtype GUID.
            // (WAVEFORMATEX is packed — copy fields out before formatting.)
            let (f_tag, f_ch, f_rate, f_bits, f_cbsize, f_align) = (
                (*mix).wFormatTag,
                (*mix).nChannels,
                (*mix).nSamplesPerSec,
                (*mix).wBitsPerSample,
                (*mix).cbSize,
                (*mix).nBlockAlign,
            );
            eprintln!(
                "[audio] mix detail: tag={f_tag:#x} ch={f_ch} rate={f_rate} bits={f_bits} cbSize={f_cbsize} blockAlign={f_align}"
            );
            if (*mix).wFormatTag == 0xFFFE && (*mix).cbSize >= 22 {
                let guid = (mix as *const u8).add(24);
                let bytes = std::slice::from_raw_parts(guid, 16);
                eprintln!("[audio] subformat guid bytes: {:02x?}", bytes);
            }
            let flags = if v.loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
            let fmt_arg = if v.use_mix { mix } else { std::ptr::null() };
            let res = client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, v.dur, 0, fmt_arg, None);
            windows::Win32::System::Com::CoTaskMemFree(Some(mix as *const _));
            let desc = format!(
                "loopback={} dur={} fmt={}",
                v.loopback,
                v.dur,
                if v.use_mix { "mix" } else { "null" }
            );
            match res {
                Ok(()) => {
                    eprintln!("[audio] Initialize OK ({desc})");
                    let capture: IAudioCaptureClient = match client.GetService() {
                        Ok(c) => c,
                        Err(e) => {
                            eprintln!("[audio] get capture service failed ({desc}): {e}");
                            let _ = client.Stop();
                            continue;
                        }
                    };
                    if let Err(e) = client.Start() {
                        eprintln!("[audio] start failed ({desc}): {e}");
                        let _ = client.Stop();
                        continue;
                    }
                    eprintln!("[audio] capture started");
                    ready = Some((client, capture, info));
                    break;
                }
                Err(e) => eprintln!("[audio] Initialize failed ({desc}): {e}"),
            }
        }

        let (client, capture, info) = match ready {
            Some(x) => x,
            None => return Err("could not initialize any audio client variant".to_string()),
        };
        eprintln!(
            "[audio] mix format: {} ch @ {} Hz",
            info.channels, info.rate
        );

        let mut resampler = Resampler::new(info.rate, info.channels, info.format);
        let mut pending: Vec<f32> = Vec::new();
        let chunk_len = TARGET_RATE as usize / 5; // 0.2 s — finer chunks cut
        // the capture→transcribe quantization delay

        // Diagnostics: measure the real input frame rate.
        let mut frame_total: u64 = 0;
        let mut pkt_count: u64 = 0;
        let mut silent_pkts: u64 = 0;
        let mut disc_pkts: u64 = 0;
        let mut pos_base: u64 = 0;
        let mut rate_start = std::time::Instant::now();

        loop {
            thread::sleep(Duration::from_millis(20));

            loop {
                let packet = capture
                    .GetNextPacketSize()
                    .map_err(|e| format!("get packet size: {e}"))?;
                if packet == 0 {
                    break;
                }

                let mut data: *mut u8 = std::ptr::null_mut();
                let mut avail = 0u32;
                let mut flags = 0u32;
                let mut dev_pos = 0u64;
                capture
                    .GetBuffer(&mut data, &mut avail, &mut flags, Some(&mut dev_pos), None)
                    .map_err(|e| format!("get buffer: {e}"))?;

                let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                if (flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0 {
                    disc_pkts += 1;
                }
                if silent || data.is_null() {
                    silent_pkts += 1;
                    resampler.push_silence(avail as usize);
                } else {
                    resampler.push_raw(data, avail as usize);
                }
                capture
                    .ReleaseBuffer(packet)
                    .map_err(|e| format!("release buffer: {e}"))?;

                frame_total += avail as u64;
                let elapsed = rate_start.elapsed().as_secs_f64();
                pkt_count += 1;
                if elapsed >= 5.0 {
                    let pos_rate = (dev_pos - pos_base) as f64 / elapsed;
                    eprintln!(
                        "[audio] measured: {:.0} frames/s in {} pkts ({:.0} frames/pkt); silent={} disc={}; device-pos advance: {:.0} frames/s",
                        frame_total as f64 / elapsed,
                        pkt_count,
                        frame_total as f64 / pkt_count.max(1) as f64,
                        silent_pkts,
                        disc_pkts,
                        pos_rate
                    );
                    frame_total = 0;
                    pkt_count = 0;
                    silent_pkts = 0;
                    disc_pkts = 0;
                    pos_base = dev_pos;
                    rate_start = std::time::Instant::now();
                }

                pending.extend(resampler.drain());
                while pending.len() >= chunk_len {
                    let chunk: Vec<f32> = pending.drain(..chunk_len).collect();
                    if tx.send(chunk).is_err() {
                        let _ = client.Stop();
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Determine whether the mix format is float / 16-bit / 32-bit PCM,
/// unwrapping WAVEFORMATEXTENSIBLE when needed.
unsafe fn detect_format(mix: *const WAVEFORMATEX) -> SampleFormat {
    let tag = (*mix).wFormatTag;
    if tag == 0xFFFE && (*mix).cbSize >= 22 {
        // WAVEFORMATEXTENSIBLE layout: WAVEFORMATEX (18 bytes) +
        // wValidBitsPerSample (2) + dwChannelMask (4) = SubFormat GUID at
        // offset 24. Its Data1: 1 = PCM, 3 = IEEE float.
        return match data1_at(mix, 24) {
            3 => SampleFormat::F32,
            _ => SampleFormat::S32,
        };
    }
    if tag == 3 {
        SampleFormat::F32
    } else if (*mix).wBitsPerSample == 16 {
        SampleFormat::S16
    } else {
        SampleFormat::S32
    }
}

unsafe fn data1_at(ptr: *const WAVEFORMATEX, offset: usize) -> u32 {
    let bytes = (ptr as *const u8).add(offset);
    u32::from_ne_bytes([*bytes, *bytes.add(1), *bytes.add(2), *bytes.add(3)])
}

/// Converts interleaved samples to 16 kHz mono f32 on the fly.
struct Resampler {
    step: f64,
    channels: usize,
    format: SampleFormat,
    out: Vec<f32>,
    /// Last mono sample carried over from the previous chunk.
    carry: f32,
    have_carry: bool,
    /// Fractional position (relative to `carry`) of the next output sample.
    frac: f64,
}

impl Resampler {
    fn new(rate: u32, channels: usize, format: SampleFormat) -> Self {
        Self {
            step: rate as f64 / TARGET_RATE as f64,
            channels,
            format,
            out: Vec::new(),
            carry: 0.0,
            have_carry: false,
            frac: 0.0,
        }
    }

    fn push_silence(&mut self, frames: usize) {
        let zeros = vec![0.0f32; frames * self.channels];
        self.push_f32(&zeros);
    }

    unsafe fn push_raw(&mut self, data: *mut u8, frames: usize) {
        match self.format {
            SampleFormat::F32 => {
                let s = std::slice::from_raw_parts(data as *const f32, frames * self.channels);
                self.push_f32(s);
            }
            SampleFormat::S16 => {
                let s = std::slice::from_raw_parts(data as *const u16, frames * self.channels);
                let f: Vec<f32> = s.iter().map(|&v| v as f32 / 32768.0).collect();
                self.push_f32(&f);
            }
            SampleFormat::S32 => {
                let s = std::slice::from_raw_parts(data as *const i32, frames * self.channels);
                let f: Vec<f32> = s.iter().map(|&v| v as f32 / 2147483648.0).collect();
                self.push_f32(&f);
            }
        }
    }

    fn push_f32(&mut self, samples: &[f32]) {
        // Downmix to mono.
        let mono: Vec<f32> = samples
            .chunks(self.channels.max(1))
            .map(|c| c.iter().sum::<f32>() / c.len().max(1) as f32)
            .collect();
        if mono.is_empty() && !self.have_carry {
            return;
        }

        // Prepend the carried-over sample so interpolation is seamless.
        let mut input: Vec<f32> = Vec::with_capacity(mono.len() + 1);
        if self.have_carry {
            input.push(self.carry);
        }
        input.extend_from_slice(&mono);

        let mut p = self.frac;
        while (p as usize) + 1 < input.len() {
            let i0 = p as usize;
            let f = (p - i0 as f64) as f32;
            self.out.push(input[i0] * (1.0 - f) + input[i0 + 1] * f);
            p += self.step;
        }

        // Keep the last sample + remainder for the next chunk.
        self.carry = input[input.len() - 1];
        self.have_carry = true;
        self.frac = p - (input.len() - 1) as f64;
    }

    /// Take all fully converted samples produced so far.
    fn drain(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.out)
    }
}