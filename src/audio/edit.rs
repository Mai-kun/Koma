//! Неразрушающий редактор аудио (Trim, Fade In/Out, Gain, Normalization).
//!
//! Обеспечивает расчёт нормализации (-0.1 dBFS), применение фейдов и гейна к PCM-буферу,
//! а также стек Undo/Redo для параметров правки.

#[derive(Clone, Debug, PartialEq)]
pub struct AudioEditState {
    pub trim_start_sec: f64,
    pub trim_end_sec: f64,
    pub fade_in_sec: f64,
    pub fade_out_sec: f64,
    pub gain_db: f64,
    pub include_eq_and_speed: bool,
}

impl Default for AudioEditState {
    fn default() -> Self {
        Self {
            trim_start_sec: 0.0,
            trim_end_sec: 0.0,
            fade_in_sec: 0.0,
            fade_out_sec: 0.0,
            gain_db: 0.0,
            include_eq_and_speed: false,
        }
    }
}

/// История правок для Undo/Redo.
#[derive(Debug, Default)]
pub struct AudioEditHistory {
    undo_stack: Vec<AudioEditState>,
    redo_stack: Vec<AudioEditState>,
    current: AudioEditState,
    checkpoint: AudioEditState,
}

impl AudioEditHistory {
    pub fn new(initial: AudioEditState) -> Self {
        Self {
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            checkpoint: initial.clone(),
            current: initial,
        }
    }

    pub fn current(&self) -> &AudioEditState {
        &self.current
    }

    pub fn is_dirty(&self) -> bool {
        self.current != self.checkpoint
    }

    pub fn mark_exported(&mut self, snapshot: AudioEditState) {
        self.checkpoint = snapshot;
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn push_state(&mut self, new_state: AudioEditState) {
        if self.current != new_state {
            if self.undo_stack.len() == 128 {
                self.undo_stack.remove(0);
            }
            self.undo_stack.push(self.current.clone());
            self.redo_stack.clear();
            self.current = new_state;
        }
    }

    pub fn undo(&mut self) -> Option<&AudioEditState> {
        if let Some(prev) = self.undo_stack.pop() {
            self.redo_stack.push(self.current.clone());
            self.current = prev;
            Some(&self.current)
        } else {
            None
        }
    }

    pub fn redo(&mut self) -> Option<&AudioEditState> {
        if let Some(next) = self.redo_stack.pop() {
            self.undo_stack.push(self.current.clone());
            self.current = next;
            Some(&self.current)
        } else {
            None
        }
    }
}

/// Расчёт усиления для нормализации до -0.1 dBFS.
/// Вычисляет пик фрагмента и возвращает gain в dB (в диапазоне -24.0 .. +24.0 dB).
pub fn compute_normalization_gain(peak_amp: f32) -> f32 {
    const TARGET_LINEAR: f32 = 0.9885531; // 10^(-0.1 / 20)
    if peak_amp <= 1e-6 {
        return 0.0;
    }
    let gain_linear = TARGET_LINEAR / peak_amp;
    let gain_db = 20.0 * gain_linear.log10();
    gain_db.clamp(-24.0, 24.0)
}

/// Поиск пиковой амплитуды в interleaved PCM буфере.
#[allow(dead_code)]
pub fn find_peak_amplitude(pcm: &[f32]) -> f32 {
    let mut peak = 0.0_f32;
    for &s in pcm {
        let abs = s.abs();
        if abs > peak {
            peak = abs;
        }
    }
    peak
}

/// Применение фейдов (Fade In / Fade Out) и усиления (Gain) к PCM-буферу in-place.
pub fn apply_edits_to_pcm(pcm: &mut [f32], sample_rate: u32, channels: u16, edit: &AudioEditState) {
    let ch = channels.max(1) as usize;
    let total_frames = pcm.len() / ch;
    if total_frames == 0 {
        return;
    }

    let _duration_sec = total_frames as f64 / sample_rate as f64;
    let gain_linear = (10.0_f64.powf(edit.gain_db / 20.0)) as f32;
    let fade_in_frames = (edit.fade_in_sec * sample_rate as f64).round() as usize;
    let fade_out_frames = (edit.fade_out_sec * sample_rate as f64).round() as usize;

    for frame in 0..total_frames {
        let mut factor = gain_linear;

        // Fade In
        if fade_in_frames > 0 && frame < fade_in_frames {
            let ramp = frame as f32 / fade_in_frames as f32;
            factor *= ramp;
        }

        // Fade Out
        if fade_out_frames > 0 && frame + fade_out_frames >= total_frames {
            let frames_left = total_frames - frame;
            let ramp = frames_left as f32 / fade_out_frames as f32;
            factor *= ramp;
        }

        let base = frame * ch;
        for c in 0..ch {
            if base + c < pcm.len() {
                pcm[base + c] *= factor;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalization_gain() {
        // Пик 1.0 -> целевой уровень -0.1 dBFS
        let g1 = compute_normalization_gain(1.0);
        assert!((g1 - (-0.1)).abs() < 0.01);

        // Пик 0.5 -> нужно усилить примерно на +5.9 dB
        let g2 = compute_normalization_gain(0.5);
        assert!((g2 - 5.92).abs() < 0.05);

        // Тишина -> 0 dB
        let g0 = compute_normalization_gain(0.0);
        assert_eq!(g0, 0.0);
    }

    #[test]
    fn test_apply_edits_fades_and_gain() {
        let sample_rate = 1000;
        let channels = 1;
        let mut pcm = vec![1.0_f32; 1000]; // 1 секунда постоянного сигнала 1.0

        let edit = AudioEditState {
            trim_start_sec: 0.0,
            trim_end_sec: 1.0,
            fade_in_sec: 0.1,  // 100 сэмплов
            fade_out_sec: 0.2, // 200 сэмплов
            gain_db: 6.0206,   // ~2x gain
            include_eq_and_speed: false,
        };

        apply_edits_to_pcm(&mut pcm, sample_rate, channels, &edit);

        // В самом начале (frame 0) сигнал = 0.0 (fade in)
        assert_eq!(pcm[0], 0.0);

        // В середине fade in (frame 50) сигнал ~ 0.5 * 2.0 = 1.0
        assert!((pcm[50] - 1.0).abs() < 0.05);

        // В середине трека (frame 500) полный гейн ~ 2.0
        assert!((pcm[500] - 2.0).abs() < 0.05);

        // В конце (frame 999) сигнал стремится к 0.0 (fade out)
        assert!(pcm[999] < 0.05);
    }

    #[test]
    fn test_undo_redo_history() {
        let initial = AudioEditState {
            gain_db: 0.0,
            ..Default::default()
        };
        let mut history = AudioEditHistory::new(initial);
        assert!(!history.can_undo());
        assert!(!history.can_redo());

        let mut st1 = history.current().clone();
        st1.gain_db = 3.0;
        history.push_state(st1);
        assert!(history.can_undo());
        assert!(!history.can_redo());
        assert_eq!(history.current().gain_db, 3.0);

        history.undo();
        assert_eq!(history.current().gain_db, 0.0);
        assert!(history.can_redo());

        history.redo();
        assert_eq!(history.current().gain_db, 3.0);
    }
}

#[test]
fn export_checkpoint_tracks_the_submitted_edit_across_branches() {
    let mut history = AudioEditHistory::default();
    for i in 1..=200 {
        history.push_state(AudioEditState {
            trim_end_sec: i as f64,
            ..Default::default()
        });
    }
    assert_eq!(history.undo_stack.len(), 128);
    let submitted = history.current().clone();
    history.undo();
    history.mark_exported(submitted);
    assert!(history.is_dirty());
    history.redo();
    assert!(!history.is_dirty());
    history.undo();
    history.push_state(AudioEditState::default());
    assert!(history.is_dirty());
    assert!(!history.can_redo());
}
