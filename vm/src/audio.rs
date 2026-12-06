//! The machine's sound on the host: the default output device, in WASAPI shared mode through
//! cpal. The sound card hands over stereo frames at the guest's rate as the machine plays
//! them; they are resampled to the device's rate into a short queue the device drains.
//!
//! The guest is paced by the host clock and the device by its own, so the queue absorbs the
//! drift: it starts playing once it holds `START` of sound, and drops the oldest frames past
//! `MOST`, which keeps latency low without stutter.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use virtualmachine_engine::devices::hda::AudioOut;

/// Queued sound before playback starts, and the most kept, in milliseconds.
const START: u32 = 40;
const MOST: u32 = 120;

struct Queue {
    frames: VecDeque<[f32; 2]>,
    /// The device's rate.
    rate: u32,
    /// Playing, rather than waiting for `START` after running dry.
    playing: bool,
    /// Linear resampling: the last input frame, and where the next output falls after it.
    previous: [f32; 2],
    phase: f64,
}

impl Queue {
    fn frames_for(&self, milliseconds: u32) -> usize {
        (self.rate * milliseconds / 1000) as usize
    }

    /// Adds guest frames at `rate`, resampled to the device's.
    fn push(&mut self, frames: &[[i16; 2]], rate: u32) {
        let step = f64::from(rate) / f64::from(self.rate);
        for frame in frames {
            let next = frame.map(|sample| f32::from(sample) / 32768.0);
            while self.phase < 1.0 {
                let weight = self.phase as f32;
                self.frames.push_back([0, 1].map(|channel| {
                    self.previous[channel] + (next[channel] - self.previous[channel]) * weight
                }));
                self.phase += step;
            }
            self.phase -= 1.0;
            self.previous = next;
        }
        let most = self.frames_for(MOST);
        if self.frames.len() > most {
            let excess = self.frames.len() - self.frames_for(START);
            self.frames.drain(..excess);
        }
    }

    /// The next frame for the device; silence while filling up.
    fn pop(&mut self) -> [f32; 2] {
        if !self.playing && self.frames.len() >= self.frames_for(START) {
            self.playing = true;
        }
        let frame = if self.playing { self.frames.pop_front() } else { None };
        self.playing &= frame.is_some();
        frame.unwrap_or_default()
    }
}

/// The host's speakers, shared by the window (mute) and the sound card (frames).
#[derive(Clone)]
pub struct Speaker {
    queue: Arc<Mutex<Queue>>,
    muted: Arc<AtomicBool>,
}

impl Speaker {
    /// Opens the default output device. Without one the speaker still takes frames, and
    /// drops them.
    pub fn open() -> Self {
        let speaker = Self {
            queue: Arc::new(Mutex::new(Queue {
                frames: VecDeque::new(),
                rate: 48_000,
                playing: false,
                previous: [0.0; 2],
                phase: 0.0,
            })),
            muted: Arc::default(),
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        let output = speaker.clone();
        // The stream lives on its own thread, with its own COM apartment, for the process.
        let started = std::thread::Builder::new()
            .name("virtualmachine-audio".into())
            .spawn(move || match output.start() {
                Ok(_stream) => {
                    let _ = sender.send(Ok(()));
                    loop {
                        std::thread::park();
                    }
                }
                Err(err) => {
                    let _ = sender.send(Err(err));
                }
            });
        let result = match started {
            Ok(_) => receiver.recv().unwrap_or_else(|_| Err("the audio thread stopped".into())),
            Err(err) => Err(err.to_string()),
        };
        if let Err(err) = result {
            eprintln!("virtualmachine: no sound output: {err}");
        }
        speaker
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Builds and starts the output stream in the device's own mix format.
    fn start(&self) -> Result<cpal::Stream, String> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or("no default output device")?;
        let supported = device.default_output_config().map_err(|err| err.to_string())?;
        let config = supported.config();
        self.lock().rate = config.sample_rate;
        let stream = match supported.sample_format() {
            SampleFormat::F32 => self.build::<f32>(&device, config),
            SampleFormat::I16 => self.build::<i16>(&device, config),
            SampleFormat::I32 => self.build::<i32>(&device, config),
            SampleFormat::U16 => self.build::<u16>(&device, config),
            format => return Err(format!("unsupported sample format {format}")),
        }?;
        stream.play().map_err(|err| err.to_string())?;
        Ok(stream)
    }

    fn build<T: SizedSample + FromSample<f32>>(
        &self,
        device: &cpal::Device,
        config: cpal::StreamConfig,
    ) -> Result<cpal::Stream, String> {
        let channels = usize::from(config.channels.max(1));
        let speaker = self.clone();
        device
            .build_output_stream(
                config,
                move |data: &mut [T], _| {
                    let muted = speaker.muted();
                    let mut queue = speaker.lock();
                    for frame in data.chunks_mut(channels) {
                        let [left, right] = if muted { [0.0; 2] } else { queue.pop() };
                        match frame {
                            [mono] => *mono = T::from_sample((left + right) / 2.0),
                            // Front left and right; the other channels stay silent.
                            [first, second, ..] => {
                                *first = T::from_sample(left);
                                *second = T::from_sample(right);
                            }
                            [] => {}
                        }
                    }
                },
                |err| eprintln!("virtualmachine: sound output: {err}"),
                None,
            )
            .map_err(|err| err.to_string())
    }
}

impl AudioOut for Speaker {
    fn play(&mut self, frames: &[[i16; 2]], rate: u32) {
        self.lock().push(frames, rate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(rate: u32) -> Queue {
        Queue {
            frames: VecDeque::new(),
            rate,
            playing: false,
            previous: [0.0; 2],
            phase: 0.0,
        }
    }

    /// The host device drains what the speaker queues (silence, so nothing is heard).
    #[test]
    #[ignore = "needs a sound device"]
    fn the_host_device_plays() {
        let mut speaker = Speaker::open();
        speaker.play(&[[0, 0]; 4800], 48_000);
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(speaker.lock().frames.is_empty());
    }

    #[test]
    fn resamples_to_the_device_rate() {
        let mut same = queue(48_000);
        same.push(&[[16384, -16384]; 480], 48_000);
        assert_eq!(same.frames.len(), 480);
        let mut up = queue(48_000);
        up.push(&[[0, 0]; 441], 44_100);
        assert!((479..=481).contains(&up.frames.len())); // Rounding moves the edge.
    }

    #[test]
    fn waits_to_fill_then_plays_and_bounds_latency() {
        let mut queue = queue(48_000);
        queue.push(&[[16384, 16384]; 960], 48_000); // 20 ms: not enough to start.
        assert_eq!(queue.pop(), [0.0; 2]);
        queue.push(&[[16384, 16384]; 960], 48_000);
        queue.pop();
        assert!(queue.playing);
        assert_eq!(queue.pop(), [0.5; 2]);
        queue.push(&[[0, 0]; 48_000], 48_000); // A second: trimmed back.
        assert!(queue.frames.len() <= queue.frames_for(MOST));
    }
}
