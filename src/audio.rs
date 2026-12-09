//! Microphone capture and voice activity detection.
//!
//! The capture callback only mixes to mono and hands samples to a worker thread, which resamples
//! to 16 kHz and cuts the stream into utterances with an energy detector that adapts to the
//! room's noise floor.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, sync_channel};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

pub const RATE: u32 = 16_000;
const FRAME: usize = (RATE as usize) / 50; // 20 ms

/// Switches the UI thread flips to steer the capture worker.
#[derive(Default)]
pub struct Control {
    /// Set while the app speaks, so the microphone doesn't hear it.
    pub muted: AtomicBool,
    /// Push-to-talk mode: no voice detection, the held audio is the utterance.
    pub push: AtomicBool,
    /// The push-to-talk key is down (or a dictation records): keep everything heard.
    pub holding: AtomicBool,
    /// What to do with what was held, taken by the worker on its next pass.
    pub flush: Mutex<Option<Flush>>,
    /// A dictation records or transcribes: the app holds its speech, which would mute the mic.
    pub dictating: AtomicBool,
}

/// Where the held audio goes. It travels with the flush, so a later change of mode or a newer
/// capture can't turn a dictation into a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flush {
    Request,
    /// The composer's dictation with this capture number.
    Dictation(u64),
    Discard,
}

pub enum AudioEvent {
    Level(f32),
    Speaking(bool),
    Utterance(Vec<f32>),
    /// A finished dictation and its capture number; empty when nothing was said, so the composer
    /// still stops waiting.
    Dictation(u64, Vec<f32>),
}

/// Energy-based voice activity detector over 20 ms frames at 16 kHz.
pub struct Vad {
    noise: f32,
    loud_frames: u32,
    quiet_ms: u32,
    speech_ms: u32,
    speaking: bool,
    calibration_frames: u32,
    preroll: VecDeque<f32>,
    utterance: Vec<f32>,
}

impl Default for Vad {
    fn default() -> Self {
        Self {
            noise: 0.005,
            loud_frames: 0,
            quiet_ms: 0,
            speech_ms: 0,
            speaking: false,
            calibration_frames: 0,
            preroll: VecDeque::new(),
            utterance: Vec::new(),
        }
    }
}

pub enum VadStep {
    Nothing,
    Started,
    Ended(Vec<f32>),
    Discarded,
}

impl Vad {
    const START_FRAMES: u32 = 3;
    /// A breath mid-sentence lasts well past half a second; ending there cut people off.
    const END_SILENCE_MS: u32 = 1300;
    const MIN_SPEECH_MS: u32 = 300;
    /// Nothing anyone says to a browser lasts this long: it's a fan or music, so learn it as noise.
    const MAX_MS: u32 = 15_000;
    const CALIBRATION_FRAMES: u32 = 25;
    const PREROLL: usize = (RATE as usize) * 3 / 10;

    pub fn rms(frame: &[f32]) -> f32 {
        (frame.iter().map(|s| s * s).sum::<f32>() / frame.len().max(1) as f32).sqrt()
    }

    pub fn push(&mut self, frame: &[f32]) -> VadStep {
        let rms = Self::rms(frame);
        if self.calibration_frames < Self::CALIBRATION_FRAMES {
            self.calibration_frames += 1;
            self.noise = if self.calibration_frames == 1 { rms } else { self.noise * 0.8 + rms * 0.2 };
            return VadStep::Nothing;
        }
        let threshold = (self.noise * 3.0).max(0.012);
        let loud = rms > threshold;
        if !self.speaking {
            // The floor follows the room: quickly when it gets quieter, slowly when it gets louder.
            let rate = if rms < self.noise { 0.1 } else { 0.005 };
            self.noise += (rms - self.noise) * rate;
            self.preroll.extend(frame);
            while self.preroll.len() > Self::PREROLL {
                self.preroll.pop_front();
            }
            self.loud_frames = if loud { self.loud_frames + 1 } else { 0 };
            if self.loud_frames >= Self::START_FRAMES {
                self.speaking = true;
                self.utterance = self.preroll.drain(..).collect();
                self.quiet_ms = 0;
                self.speech_ms = self.loud_frames * 20;
                return VadStep::Started;
            }
            return VadStep::Nothing;
        }
        self.utterance.extend_from_slice(frame);
        if loud {
            self.quiet_ms = 0;
            self.speech_ms += 20;
        } else {
            self.quiet_ms += 20;
        }
        let total_ms = (self.utterance.len() as u32) * 1000 / RATE;
        if total_ms >= Self::MAX_MS {
            self.speaking = false;
            self.loud_frames = 0;
            self.noise = Self::rms(&self.utterance);
            self.utterance.clear();
            return VadStep::Discarded;
        }
        if self.quiet_ms >= Self::END_SILENCE_MS {
            self.speaking = false;
            self.loud_frames = 0;
            let utterance = std::mem::take(&mut self.utterance);
            return if self.speech_ms >= Self::MIN_SPEECH_MS {
                VadStep::Ended(utterance)
            } else {
                VadStep::Discarded
            };
        }
        VadStep::Nothing
    }

    /// Drops a half-heard utterance (push-to-talk or a dictation took over the mic).
    fn abort(&mut self) -> bool {
        self.loud_frames = 0;
        self.utterance.clear();
        self.preroll.clear();
        std::mem::take(&mut self.speaking)
    }
}

/// Linear resampler from the device rate to 16 kHz.
struct Resampler {
    step: f64,
    pos: f64,
    last: f32,
}

impl Resampler {
    fn new(from: u32) -> Self {
        Self { step: from as f64 / RATE as f64, pos: 0.0, last: 0.0 }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        while self.pos < input.len() as f64 {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            let a = if i == 0 { self.last } else { input[i - 1] };
            let b = input[i];
            out.push(a + (b - a) * frac);
            self.pos += self.step;
        }
        self.pos -= input.len() as f64;
        if let Some(&l) = input.last() {
            self.last = l;
        }
    }
}

/// Starts listening on the default microphone. The returned stream must be kept alive.
/// `control` mutes the input while the app talks and switches to push-to-talk.
pub fn start(events: Sender<AudioEvent>, control: Arc<Control>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or("no microphone found")?;
    let config = device.default_input_config().map_err(|e| e.to_string())?;
    let channels = config.channels() as usize;
    let rate = config.sample_rate();
    let (tx, rx) = sync_channel::<Vec<f32>>(64);

    std::thread::spawn(move || {
        let mut resampler = Resampler::new(rate);
        let mut vad = Vad::default();
        let mut pending: Vec<f32> = Vec::new();
        let mut held: Vec<f32> = Vec::new();
        let mut level_peak = 0.0f32;
        let mut frames = 0u32;
        loop {
            // A timeout, so a release is flushed even after the stream has been paused.
            let chunk = match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            // Muted, the input is dropped, but a release still flushes below.
            let muted = control.muted.load(Ordering::Relaxed);
            if muted {
                pending.clear();
            }
            if let Some(chunk) = chunk.filter(|_| !muted) {
                resampler.process(&chunk, &mut pending);
                let push = control.push.load(Ordering::Relaxed);
                let holding = control.holding.load(Ordering::Relaxed);
                let mut start = 0;
                while pending.len() - start >= FRAME {
                    let frame = &pending[start..start + FRAME];
                    start += FRAME;
                    level_peak = level_peak.max(Vad::rms(frame));
                    frames += 1;
                    if frames % 5 == 0 {
                        let _ = events.send(AudioEvent::Level(level_peak));
                        level_peak = 0.0;
                    }
                    if push {
                        if vad.abort() {
                            let _ = events.send(AudioEvent::Speaking(false));
                        }
                        if holding {
                            held.extend_from_slice(frame);
                        }
                        continue;
                    }
                    match vad.push(frame) {
                        VadStep::Started => drop(events.send(AudioEvent::Speaking(true))),
                        VadStep::Discarded => drop(events.send(AudioEvent::Speaking(false))),
                        VadStep::Ended(u) => {
                            let _ = events.send(AudioEvent::Speaking(false));
                            let _ = events.send(AudioEvent::Utterance(u));
                        }
                        VadStep::Nothing => {}
                    }
                }
                pending.drain(..start);
            }
            let flush = control.flush.lock().unwrap().take();
            if let Some(flush) = flush {
                let utterance = std::mem::take(&mut held);
                // A tap without words is not a request.
                let words = utterance.len() >= RATE as usize * 3 / 10 && Vad::rms(&utterance) > 0.004;
                match flush {
                    Flush::Request if words => drop(events.send(AudioEvent::Utterance(utterance))),
                    Flush::Dictation(id) => drop(events.send(AudioEvent::Dictation(id, if words { utterance } else { Vec::new() }))),
                    _ => {}
                }
            }
        }
    });

    let err_fn = |e: cpal::Error| eprintln!("microphone error: {e}");
    macro_rules! build {
        ($t:ty) => {
            device.build_input_stream(
                config.clone().into(),
                move |data: &[$t], _: &_| {
                    let mono = data
                        .chunks(channels)
                        .map(|c| c.iter().map(|&s| cpal::Sample::to_sample::<f32>(s)).sum::<f32>() / channels as f32)
                        .collect();
                    let _ = tx.try_send(mono);
                },
                err_fn,
                None,
            )
        };
    }
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => build!(f32),
        cpal::SampleFormat::I16 => build!(i16),
        cpal::SampleFormat::I32 => build!(i32),
        cpal::SampleFormat::U16 => build!(u16),
        other => return Err(format!("unsupported microphone format {other:?}")),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

/// 16-bit PCM WAV at 16 kHz mono.
pub fn wav(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    out
}

/// Reads a 16 kHz mono 16-bit WAV (the format `wav` writes), for the `--simulate` test mode.
pub fn read_wav(bytes: &[u8]) -> Result<Vec<f32>, String> {
    let data = bytes.windows(4).position(|w| w == b"data").ok_or("no data chunk")? + 8;
    Ok(bytes[data..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ms: usize, amp: f32) -> Vec<f32> {
        (0..RATE as usize * ms / 1000).map(|i| (i as f32 * 0.05).sin() * amp).collect()
    }

    fn run(vad: &mut Vad, audio: &[f32]) -> Vec<usize> {
        audio
            .chunks_exact(FRAME)
            .filter_map(|f| match vad.push(f) {
                VadStep::Ended(u) => Some(u.len()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn speech_between_silences_becomes_one_utterance() {
        let mut vad = Vad::default();
        let audio = [tone(500, 0.001), tone(1200, 0.3), tone(2000, 0.001)].concat();
        let cuts = run(&mut vad, &audio);
        assert_eq!(cuts.len(), 1);
        // Includes the pre-roll and trailing silence, never the whole recording.
        let ms = cuts[0] * 1000 / RATE as usize;
        assert!((1200..3000).contains(&ms), "{ms} ms");
    }

    #[test]
    fn a_breath_mid_sentence_does_not_end_the_request() {
        let mut vad = Vad::default();
        let audio = [tone(500, 0.001), tone(1200, 0.3), tone(900, 0.001), tone(1200, 0.3), tone(2000, 0.001)].concat();
        let cuts = run(&mut vad, &audio);
        assert_eq!(cuts.len(), 1, "both halves are one request");
        assert!(cuts[0] * 1000 / RATE as usize >= 3300);
    }

    #[test]
    fn a_click_is_not_an_utterance() {
        let mut vad = Vad::default();
        let audio = [tone(500, 0.001), tone(80, 0.5), tone(1000, 0.001)].concat();
        assert!(run(&mut vad, &audio).is_empty());
    }

    #[test]
    fn steady_background_noise_never_triggers() {
        let mut vad = Vad::default();
        assert!(run(&mut vad, &tone(5000, 0.05)).is_empty());
    }

    #[test]
    fn noise_that_starts_mid_session_is_learned_and_then_ignored() {
        let mut vad = Vad::default();
        let audio = [tone(1000, 0.001), tone(40_000, 0.05)].concat();
        let mut ended = 0;
        let mut discarded = 0;
        for f in audio.chunks_exact(FRAME) {
            match vad.push(f) {
                VadStep::Ended(_) => ended += 1,
                VadStep::Discarded => discarded += 1,
                _ => {}
            }
        }
        assert_eq!((ended, discarded), (0, 1));
    }

    #[test]
    fn wav_round_trips() {
        let s = tone(100, 0.5);
        let back = read_wav(&wav(&s)).unwrap();
        assert_eq!(back.len(), s.len());
        assert!((back[10] - s[10]).abs() < 0.001);
    }
}
