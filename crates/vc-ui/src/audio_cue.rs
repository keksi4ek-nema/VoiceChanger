use std::f32::consts::PI;
use std::ffi::c_void;
use std::ptr;

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn PlaySoundW(psz_sound: *const u16, hmod: *mut c_void, fdw_sound: u32) -> i32;
}

const SND_ASYNC: u32 = 0x0001;
const SND_NODEFAULT: u32 = 0x0002;
const SND_MEMORY: u32 = 0x0004;

/// Генератор мягких локальных звуковых сигналов (играют только в наушники, мимо микрофона).
pub struct AudioCuePlayer {
    enabled: bool,
    volume: f32,
    cue_off: Vec<u8>,
    cue_slots: [Vec<u8>; 4],
    cue_template: Vec<u8>,
}

impl AudioCuePlayer {
    pub fn new(enabled: bool, volume: f32) -> Self {
        let mut p = Self {
            enabled,
            volume: volume.clamp(0.0, 1.0),
            cue_off: Vec::new(),
            cue_slots: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            cue_template: Vec::new(),
        };
        p.rebuild_buffers();
        p
    }

    pub fn update(&mut self, enabled: bool, volume: f32) {
        self.enabled = enabled;
        let new_vol = volume.clamp(0.0, 1.0);
        if (new_vol - self.volume).abs() > 1e-3 {
            self.volume = new_vol;
            self.rebuild_buffers();
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn play_slot(&self, slot_number: usize) {
        if !self.enabled {
            return;
        }
        let wav = match slot_number {
            1 => &self.cue_off,
            2..=5 => &self.cue_slots[slot_number - 2],
            _ => &self.cue_off,
        };
        play_wav_memory(wav);
    }

    pub fn play_template_switched(&self) {
        if self.enabled {
            play_wav_memory(&self.cue_template);
        }
    }

    fn rebuild_buffers(&mut self) {
        let vol = self.volume;
        self.cue_off = synth_two_tone_wav(520.0, 340.0, 65, 85, vol);
        self.cue_slots = [
            synth_two_tone_wav(440.0, 587.0, 55, 70, vol),
            synth_two_tone_wav(494.0, 659.0, 55, 70, vol),
            synth_two_tone_wav(554.0, 740.0, 55, 70, vol),
            synth_two_tone_wav(622.0, 830.0, 55, 70, vol),
        ];
        self.cue_template = synth_two_tone_wav(660.0, 880.0, 45, 55, vol);
    }
}

fn play_wav_memory(wav: &[u8]) {
    if wav.len() < 44 {
        return;
    }
    #[cfg(windows)]
    unsafe {
        PlaySoundW(
            wav.as_ptr() as *const u16,
            ptr::null_mut(),
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

fn synth_two_tone_wav(f1: f32, f2: f32, ms1: usize, ms2: usize, volume: f32) -> Vec<u8> {
    let sample_rate: u32 = 44_100;
    let n1 = (sample_rate as usize * ms1) / 1000;
    let n2 = (sample_rate as usize * ms2) / 1000;
    let total_samples = n1 + n2;

    let mut pcm: Vec<i16> = Vec::with_capacity(total_samples);
    for (freq, len) in [(f1, n1), (f2, n2)] {
        let fade = (len / 5).max(1);
        for i in 0..len {
            let env = if i < fade {
                i as f32 / fade as f32
            } else if i > len - fade {
                (len - i) as f32 / fade as f32
            } else {
                1.0
            };
            let t = i as f32 / sample_rate as f32;
            let sample = (2.0 * PI * freq * t).sin() * env * volume;
            pcm.push((sample.clamp(-1.0, 1.0) * 32767.0) as i16);
        }
    }

    let data_bytes = (pcm.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for s in pcm {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}
