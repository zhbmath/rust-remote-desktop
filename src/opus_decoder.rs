/// Opus decoder for microphone channel (client → server)
/// Decodes Opus frames from WebRTC RTP payloads into f32 PCM.
use opus_rs::OpusDecoder;

pub struct MicOpusDecoder {
    decoder: OpusDecoder,
    channels: usize,
}

impl MicOpusDecoder {
    /// Create a new Opus decoder for WebRTC audio (48kHz, stereo)
    pub fn new() -> anyhow::Result<Self> {
        let decoder = OpusDecoder::new(48000, 2)
            .map_err(|e| anyhow::anyhow!("Opus decoder init failed: {:?}", e))?;
        Ok(Self {
            decoder,
            channels: 2,
        })
    }

    /// Decode a single Opus frame (from RTP payload) into f32 PCM
    /// Returns interleaved stereo samples
    pub fn decode(&mut self, opus_data: &[u8]) -> anyhow::Result<Vec<f32>> {
        // Max frame size: 120ms @ 48kHz = 5760 samples per channel
        let max_samples_per_ch = 5760;
        let max_samples = max_samples_per_ch * self.channels;
        let mut pcm = vec![0.0f32; max_samples];

        let samples = self
            .decoder
            .decode(opus_data, max_samples_per_ch, &mut pcm)
            .map_err(|e| anyhow::anyhow!("Opus decode error: {:?}", e))?;

        pcm.truncate(samples * self.channels);
        Ok(pcm)
    }
}
