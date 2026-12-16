//! The microphone and the speaker for voice (step 6b), and the conversion between the
//! devices' formats and the Realtime API's: 16-bit PCM, mono, 24 kHz.
//!
//! - The microphone is open only while the push-to-talk key is held. Its samples are
//!   mixed to mono, resampled to 24 kHz and handed on; nothing is written to disk.
//! - The speaker plays the answer from a queue, resampled to the device's rate. `stop`
//!   empties the queue (barge-in).
//! - The devices are the system defaults, through `cpal` (WASAPI on Windows, ALSA on
//!   Linux). Tests use a WAV file instead of a microphone and a fake output device, with
//!   the same conversion.
//!
//! Resampling is linear interpolation, without a low-pass filter: enough for speech to a
//! speech model, and no dependency.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::realtime::Input;
use crate::voice::SAMPLE_RATE;

/// A device stream; dropping it closes the device. Held by the voice thread only.
pub type Stream = Box<dyn Any>;

/// Opens the microphone: from then on its samples go to `sink` as `Input::Audio`, mono
/// at `SAMPLE_RATE`, until the returned stream is dropped.
pub trait Microphone: Send {
    fn open(&mut self, sink: Sender<Input>) -> Result<Stream, String>;
}

/// Opens the speaker, which plays what `queue` holds until the stream is dropped.
pub trait Speaker: Send {
    fn open(&mut self, queue: Arc<Playback>) -> Result<Stream, String>;
}

/// Linear resampling of a stream that arrives in pieces. Outputs that fall after a
/// piece's last sample wait for the next piece: at the end of a stream up to `to / from`
/// samples (a fraction of a millisecond) are not produced.
pub struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// The last sample of the previous piece, and where the next output falls after it.
    prev: Option<f32>,
    t: f64,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self {
            step: f64::from(from) / f64::from(to.max(1)),
            prev: None,
            t: 0.0,
        }
    }

    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let input = match self.prev {
            Some(_) => input,
            None => {
                let Some((&first, rest)) = input.split_first() else {
                    return;
                };
                self.prev = Some(first);
                self.t = 0.0;
                out.push(first);
                self.t += self.step;
                rest
            }
        };
        let Some(prev) = self.prev else { return };
        // Position 0 is `prev`, position i is input[i - 1].
        let at = |i: usize| if i == 0 { prev } else { input[i - 1] };
        let n = input.len();
        while self.t + 1.0 <= n as f64 {
            let i = self.t as usize;
            let f = (self.t - i as f64) as f32;
            out.push(at(i) * (1.0 - f) + at(i + 1) * f);
            self.t += self.step;
        }
        if let Some(&last) = input.last() {
            self.t -= n as f64;
            self.prev = Some(last);
        }
    }
}

fn to_i16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0).round() as i16
}

/// Turns a device's interleaved samples into the API's format and hands them on.
pub struct Capture {
    channels: usize,
    resampler: Resampler,
    sink: Sender<Input>,
    buf: Vec<f32>,
}

impl Capture {
    pub fn new(channels: u16, rate: u32, sink: Sender<Input>) -> Self {
        Self {
            channels: usize::from(channels.max(1)),
            resampler: Resampler::new(rate, SAMPLE_RATE),
            sink,
            buf: Vec::new(),
        }
    }

    pub fn push(&mut self, interleaved: &[f32]) {
        let mono: Vec<f32> = interleaved
            .chunks(self.channels)
            .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
            .collect();
        self.buf.clear();
        self.resampler.push(&mono, &mut self.buf);
        if !self.buf.is_empty() {
            let samples = self.buf.iter().copied().map(to_i16).collect();
            let _ = self.sink.send(Input::Audio(samples));
        }
    }
}

/// The answer waiting to be played, already at the device's rate (mono).
pub struct Playback {
    state: Mutex<PlayState>,
}

struct PlayState {
    rate: u32,
    resampler: Resampler,
    queue: VecDeque<f32>,
}

impl Playback {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(PlayState {
                rate: SAMPLE_RATE,
                resampler: Resampler::new(SAMPLE_RATE, SAMPLE_RATE),
                queue: VecDeque::new(),
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PlayState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The device opened at `rate`; what is queued from now on is resampled to it.
    pub fn set_rate(&self, rate: u32) {
        let mut s = self.lock();
        s.rate = rate;
        s.resampler = Resampler::new(SAMPLE_RATE, rate);
        s.queue.clear();
    }

    /// Fills a device buffer of `channels` interleaved channels; silence once the queue
    /// is empty.
    pub fn fill(&self, out: &mut [f32], channels: u16) {
        let mut s = self.lock();
        for frame in out.chunks_mut(usize::from(channels.max(1))) {
            let v = s.queue.pop_front().unwrap_or(0.0);
            frame.fill(v);
        }
    }

    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.lock().queue.len()
    }
}

impl crate::voice::AudioOut for Arc<Playback> {
    fn play(&mut self, samples: &[i16]) {
        let input: Vec<f32> = samples.iter().map(|&s| f32::from(s) / 32768.0).collect();
        let mut s = self.lock();
        let mut out = Vec::with_capacity(input.len() * s.rate as usize / SAMPLE_RATE as usize);
        s.resampler.push(&input, &mut out);
        s.queue.extend(out);
    }

    fn stop(&mut self) {
        let mut s = self.lock();
        s.queue.clear();
        let rate = s.rate;
        s.resampler = Resampler::new(SAMPLE_RATE, rate);
    }
}

/// The system's default microphone and speaker.
pub struct Cpal;

fn device_error(what: &str, e: impl std::fmt::Display) -> String {
    format!("{what}: {e}")
}

impl Microphone for Cpal {
    fn open(&mut self, sink: Sender<Input>) -> Result<Stream, String> {
        let device = cpal::default_host()
            .default_input_device()
            .ok_or("no microphone")?;
        let supported = device
            .default_input_config()
            .map_err(|e| device_error("microphone", e))?;
        let format = supported.sample_format();
        let config = supported.config();
        let mut capture = Capture::new(config.channels, config.sample_rate, sink);
        let mut floats = Vec::new();
        let stream = device
            .build_input_stream_raw(
                config,
                format,
                move |data: &cpal::Data, _: &_| {
                    floats.clear();
                    if let Some(s) = data.as_slice::<f32>() {
                        floats.extend_from_slice(s);
                    } else if let Some(s) = data.as_slice::<i16>() {
                        floats.extend(s.iter().map(|&x| f32::from(x) / 32768.0));
                    } else if let Some(s) = data.as_slice::<i32>() {
                        floats.extend(s.iter().map(|&x| x as f32 / 2_147_483_648.0));
                    } else {
                        return;
                    }
                    capture.push(&floats);
                },
                |e| eprintln!("canvas: microphone: {e}"),
                None,
            )
            .map_err(|e| device_error("microphone", e))?;
        stream.play().map_err(|e| device_error("microphone", e))?;
        Ok(Box::new(stream))
    }
}

impl Speaker for Cpal {
    fn open(&mut self, queue: Arc<Playback>) -> Result<Stream, String> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or("no speaker")?;
        let supported = device
            .default_output_config()
            .map_err(|e| device_error("speaker", e))?;
        let format = supported.sample_format();
        let config = supported.config();
        let channels = config.channels;
        queue.set_rate(config.sample_rate);
        let mut floats = Vec::new();
        let stream = device
            .build_output_stream_raw(
                config,
                format,
                move |data: &mut cpal::Data, _: &_| {
                    floats.resize(data.len(), 0.0);
                    queue.fill(&mut floats, channels);
                    if let Some(s) = data.as_slice_mut::<f32>() {
                        s.copy_from_slice(&floats);
                    } else if let Some(s) = data.as_slice_mut::<i16>() {
                        for (d, &v) in s.iter_mut().zip(&floats) {
                            *d = to_i16(v);
                        }
                    } else if let Some(s) = data.as_slice_mut::<i32>() {
                        for (d, &v) in s.iter_mut().zip(&floats) {
                            *d = (f64::from(v.clamp(-1.0, 1.0)) * 2_147_483_647.0) as i32;
                        }
                    }
                },
                |e| eprintln!("canvas: speaker: {e}"),
                None,
            )
            .map_err(|e| device_error("speaker", e))?;
        stream.play().map_err(|e| device_error("speaker", e))?;
        Ok(Box::new(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::AudioOut;

    #[test]
    fn resampling_keeps_the_duration_across_pieces() {
        for (from, to) in [
            (48_000, 24_000),
            (44_100, 24_000),
            (16_000, 24_000),
            (24_000, 48_000),
        ] {
            let input: Vec<f32> = (0..from).map(|i| (i as f32 / 50.0).sin()).collect();
            let mut r = Resampler::new(from, to);
            let mut out = Vec::new();
            for piece in input.chunks(441) {
                r.push(piece, &mut out);
            }
            let expected = to as usize;
            // Up to `to / from` outputs wait for the next piece.
            assert!(
                out.len().abs_diff(expected) <= 4,
                "{from}->{to}: {}",
                out.len()
            );
            // A slow sine survives: the output at time t matches the input at time t.
            let at = |t: f64| (t * f64::from(from) / 50.0).sin() as f32;
            for (i, &v) in out.iter().enumerate().step_by(997) {
                assert!(
                    (v - at(i as f64 / f64::from(to))).abs() < 0.01,
                    "{from}->{to} at {i}"
                );
            }
        }
    }

    #[test]
    fn capture_mixes_to_mono_at_24_khz() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut c = Capture::new(2, 48_000, tx);
        // Left at full scale, right silent: the mix is half scale.
        let stereo: Vec<f32> = (0..9600).flat_map(|_| [1.0, 0.0]).collect();
        c.push(&stereo);
        let Input::Audio(samples) = rx.try_recv().unwrap() else {
            panic!("not audio")
        };
        assert_eq!(samples.len(), 4800);
        assert!(samples.iter().all(|&s| s == 16384));
    }

    #[test]
    fn playback_resamples_and_stop_empties_it() {
        let mut p = Playback::new();
        p.set_rate(48_000);
        p.play(&[16384; 2400]);
        assert!(p.queued().abs_diff(4800) <= 4, "{}", p.queued());
        let mut out = vec![0.0; 8];
        p.fill(&mut out, 2);
        assert_eq!(out, [0.5; 8], "each frame on both channels");
        p.stop();
        p.fill(&mut out, 2);
        assert_eq!(out, [0.0; 8], "silence after stop");
    }
}
