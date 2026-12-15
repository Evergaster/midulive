//! Reducción de ruido del micrófono mono a 48 kHz.

use crate::config::{Config, NoiseModel};
use nnnoiseless::{DenoiseState, FRAME_SIZE, FastEnhancer, FastEnhancerError, FastEnhancerPreset};

enum Backend {
    Rnnoise(Box<DenoiseState<'static>>),
    FastEnhancer(Box<FastEnhancer>),
}

pub(super) struct MicNoiseFilter {
    pub(super) requested: NoiseModel,
    backend: Backend,
    generation: u64,
    input: Vec<f32>,
    output: Vec<f32>,
    position: usize,
    priming: usize,
}

impl MicNoiseFilter {
    pub(super) fn new(model: NoiseModel) -> Self {
        let preset = match model {
            NoiseModel::Rnnoise => return Self::rnnoise(),
            NoiseModel::Tiny => FastEnhancerPreset::Tiny,
            NoiseModel::Base => FastEnhancerPreset::Base,
            NoiseModel::Small => FastEnhancerPreset::Small,
        };
        let path = Config::path()
            .with_file_name("models")
            .join(format!("{}.onnx", preset.name()));
        match FastEnhancer::from_path(preset, &path) {
            Ok(state) => Self::with_backend(model, Backend::FastEnhancer(Box::new(state)), preset.hop_size()),
            Err(error) => {
                log::warn!(
                    "FastEnhancer {} ({}): {error}; usando RNNoise",
                    preset.name(),
                    path.display()
                );
                Self::fallback(model)
            }
        }
    }

    pub(super) fn fallback(requested: NoiseModel) -> Self {
        Self::with_backend(requested, Backend::Rnnoise(DenoiseState::new()), FRAME_SIZE)
    }

    fn rnnoise() -> Self {
        Self::fallback(NoiseModel::Rnnoise)
    }

    fn with_backend(requested: NoiseModel, backend: Backend, hop: usize) -> Self {
        let mut filter = Self {
            requested,
            backend,
            generation: 0,
            input: vec![0.0; hop],
            output: vec![0.0; hop],
            position: 0,
            priming: 0,
        };
        filter.priming = filter.priming_frames();
        filter
    }

    pub(super) fn active_model(&self) -> NoiseModel {
        match self.backend {
            Backend::Rnnoise(_) => NoiseModel::Rnnoise,
            Backend::FastEnhancer(_) => self.requested,
        }
    }

    fn priming_frames(&self) -> usize {
        match &self.backend {
            Backend::Rnnoise(state) => state.latency_frames(),
            // FastEnhancer ya descarta sus muestras iniciales sin alinear.
            Backend::FastEnhancer(_) => 0,
        }
    }

    fn reset(&mut self) {
        match &mut self.backend {
            Backend::Rnnoise(state) => state.reset(),
            Backend::FastEnhancer(state) => state.reset(),
        }
        self.output.fill(0.0);
        self.position = 0;
        self.priming = self.priming_frames();
    }

    pub(super) fn process(
        &mut self,
        stereo: &mut [f32],
        generation: u64,
        discontinuity: bool,
    ) -> Result<(), FastEnhancerError> {
        if self.generation != generation || discontinuity {
            self.generation = generation;
            self.reset();
        }
        for frame in stereo.chunks_exact_mut(2) {
            let mono = frame[0] * 0.5 + frame[1] * 0.5;
            self.input[self.position] = if mono.is_finite() { mono } else { 0.0 };
            frame.fill(self.output[self.position]);
            self.position += 1;
            if self.position == self.input.len() {
                self.process_hop()?;
                self.position = 0;
            }
        }
        Ok(())
    }

    fn process_hop(&mut self) -> Result<(), FastEnhancerError> {
        match &mut self.backend {
            Backend::Rnnoise(state) => {
                for sample in &mut self.input {
                    *sample = (*sample * 32768.0).clamp(-32768.0, 32767.0);
                }
                state.process_frame(&mut self.output, &self.input);
                for sample in &mut self.output {
                    *sample /= 32768.0;
                }
                if self.priming > 0 {
                    self.priming -= 1;
                    self.output.fill(0.0);
                }
            }
            Backend::FastEnhancer(state) => {
                // En Tiny, Base y Small el retardo es un hop completo.
                self.output.clear();
                state.process(&self.input, &mut self.output)?;
                self.output.resize(self.input.len(), 0.0);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::audio::BLOCK_FRAMES;

    #[test]
    fn rnnoise_streams_across_mixer_blocks_and_forgets_previous_mic_audio() {
        let mut filter = MicNoiseFilter::rnnoise();
        let mut seed = 1u32;
        let dry: Vec<f32> = (0..10 * BLOCK_FRAMES)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as i32 as f32 / i32::MAX as f32) * 0.1
            })
            .collect();
        let mut stereo: Vec<_> = dry.iter().flat_map(|&sample| [sample; 2]).collect();
        for mixer_block in stereo.chunks_exact_mut(BLOCK_FRAMES * 2) {
            filter.process(mixer_block, 0, false).unwrap();
        }
        let wet: Vec<_> = stereo
            .chunks_exact(2)
            .map(|frame| {
                assert_eq!(frame[0], frame[1]);
                frame[0]
            })
            .collect();
        let pcm: Vec<_> = dry.iter().map(|sample| sample * 32768.0).collect();
        let reference = nnnoiseless::denoise_offline(nnnoiseless::DenoiseParams::default(), &pcm);
        let delay = (filter.priming_frames() + 1) * FRAME_SIZE;
        assert_eq!(&wet[..delay], vec![0.0; delay]);
        assert!(
            wet[delay..]
                .iter()
                .zip(&reference)
                .all(|(wet, expected)| *wet == expected / 32768.0)
        );
        assert_ne!(wet[delay..], dry[..dry.len() - delay]);
        for _ in 0..4 {
            let mut silence = [0.0; BLOCK_FRAMES * 2];
            filter.process(&mut silence, 1, false).unwrap();
            assert_eq!(silence, [0.0; BLOCK_FRAMES * 2]);
        }
    }
}
