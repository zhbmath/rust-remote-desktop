/// Audio playback for microphone channel (client → server)
/// Uses cpal for cross-platform audio output and ringbuf for
/// lock-free communication between Opus decoder and audio callback.
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::{HeapProd, HeapRb};
use ringbuf::traits::{Consumer, Producer, Split};

pub struct AudioPlayback {
    _stream: cpal::Stream,
    producer: HeapProd<f32>,
}

impl AudioPlayback {
    /// Initialize audio playback: 48kHz, stereo, f32 output
    /// Creates a 200ms ringbuf between decoder and cpal callback
    pub fn new() -> anyhow::Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow::anyhow!("No audio output device available"))?;

        log!("[mic] output device: {}", device);

        // Target config: 48kHz, stereo, f32
        // cpal::SampleRate is a type alias for u32 in cpal 0.18
        let config = cpal::StreamConfig {
            channels: 2,
            sample_rate: 48000,
            buffer_size: cpal::BufferSize::Fixed(960), // 20ms @ 48kHz
        };

        // Ring buffer: 200ms @ 48kHz stereo = 19200 samples
        let rb = HeapRb::<f32>::new(48000 * 2 / 5);
        let (producer, mut consumer) = rb.split();

        let stream = device.build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                // Real-time callback: read from ringbuf into output buffer
                let read = consumer.pop_slice(data);
                // Fill remaining with silence
                data[read..].fill(0.0);
            },
            |err| {
                log!("[mic] cpal playback error: {}", err);
            },
            None,
        )?;

        stream.play()?;

        log!("[mic] audio playback initialized (48kHz, stereo, 200ms buffer)");

        Ok(Self {
            _stream: stream,
            producer,
        })
    }

    /// Write PCM data to the playback buffer (non-blocking)
    /// If buffer is full, excess samples are dropped
    pub fn write_pcm(&mut self, pcm: &[f32]) {
        let written = self.producer.push_slice(pcm);
        if written < pcm.len() {
            log!(
                "[mic] playback buffer overflow, dropped {} samples",
                pcm.len() - written
            );
        }
    }
}
