//! 纯 Rust 三通道音频混音器（`symphonia` 解码 OGG/MP3/WAV/FLAC + `cpal` 实时输出）。
//!
//! 特性：
//! - 独立 `music` / `sound` / `voice` 三通道 + 外部视频伴音 PCM 注入（来自 `liberika`）。
//! - 支持淡入/淡出、队列 (`queue`)、`<from N>` 与 `<from pos>` 毫秒级定位同步切轨。
//! - 支持 `voice sustain` 与静音/音量控制。
//! - 无音频设备（如 CI/无头环境）时优雅退化为软件时钟而不崩溃。

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
#[cfg(not(target_arch = "wasm32"))]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use saki_assets::AssetStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioChannel {
    Music,
    Sound,
    Voice,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioVolumes {
    pub master: f32,
    pub music: f32,
    pub sound: f32,
    pub voice: f32,
    pub muted: bool,
}

impl Default for AudioVolumes {
    fn default() -> Self {
        Self {
            master: 1.0,
            music: 0.75,
            sound: 0.85,
            voice: 0.95,
            muted: false,
        }
    }
}

/// 解码后的立体声浮点 PCM 音频片段（重采样到输出采样率）。
#[derive(Debug, Clone)]
pub struct DecodedClip {
    pub samples: Arc<Vec<f32>>, // interleaved L, R
    pub sample_rate: u32,
    pub path: String,
}

impl DecodedClip {
    pub fn duration_secs(&self) -> f64 {
        let frames = self.samples.len() / 2;
        frames as f64 / self.sample_rate.max(1) as f64
    }
}

struct ActiveTrack {
    clip: DecodedClip,
    cursor_frame: usize,
    looping: bool,
    paused: bool,
    gain: f32,
    fade_gain: f32,
    fade_target: f32,
    fade_step_per_frame: f32,
    stop_when_silent: bool,
}

impl ActiveTrack {
    fn new(clip: DecodedClip, start_secs: f64, looping: bool, gain: f32, fadein: f32) -> Self {
        let total_frames = clip.samples.len() / 2;
        let start_frame = ((start_secs.max(0.0) * clip.sample_rate as f64) as usize)
            .min(total_frames.saturating_sub(1));
        let (fade_gain, fade_step) = if fadein > 0.001 {
            (0.0, 1.0 / (fadein * clip.sample_rate as f32))
        } else {
            (1.0, 0.0)
        };
        Self {
            clip,
            cursor_frame: start_frame,
            looping,
            paused: false,
            gain,
            fade_gain,
            fade_target: 1.0,
            fade_step_per_frame: fade_step,
            stop_when_silent: false,
        }
    }

    fn position_secs(&self) -> f64 {
        self.cursor_frame as f64 / self.clip.sample_rate.max(1) as f64
    }

    fn seek_secs(&mut self, secs: f64) {
        let total_frames = self.clip.samples.len() / 2;
        let target = (secs.max(0.0) * self.clip.sample_rate as f64) as usize;
        self.cursor_frame = target.min(total_frames.saturating_sub(1));
    }

    fn begin_fadeout(&mut self, secs: f32) {
        if secs <= 0.001 {
            self.fade_gain = 0.0;
            self.fade_target = 0.0;
            self.fade_step_per_frame = 0.0;
            self.stop_when_silent = true;
        } else {
            self.fade_target = 0.0;
            self.fade_step_per_frame = -self.fade_gain.max(0.01) / (secs * self.clip.sample_rate as f32);
            self.stop_when_silent = true;
        }
    }

    /// 混合 1 帧 (L, R)，返回 `None` 表示已播完或已淡出结束。
    fn next_frame(&mut self, channel_gain: f32) -> Option<(f32, f32)> {
        if self.paused {
            return Some((0.0, 0.0));
        }
        let total_frames = self.clip.samples.len() / 2;
        if total_frames == 0 {
            return None;
        }
        if self.cursor_frame >= total_frames {
            if self.looping {
                self.cursor_frame = 0;
            } else {
                return None;
            }
        }
        // 更新淡入/淡出增益
        if self.fade_step_per_frame > 0.0 {
            self.fade_gain = (self.fade_gain + self.fade_step_per_frame).min(self.fade_target);
            if self.fade_gain >= self.fade_target {
                self.fade_step_per_frame = 0.0;
            }
        } else if self.fade_step_per_frame < 0.0 {
            self.fade_gain = (self.fade_gain + self.fade_step_per_frame).max(self.fade_target);
            if self.fade_gain <= self.fade_target {
                self.fade_step_per_frame = 0.0;
            }
        }
        if self.stop_when_silent && self.fade_gain <= 0.0001 {
            return None;
        }

        let idx = self.cursor_frame * 2;
        let g = self.gain * self.fade_gain * channel_gain;
        let l = self.clip.samples[idx] * g;
        let r = self.clip.samples[idx + 1] * g;
        self.cursor_frame += 1;
        Some((l, r))
    }
}

struct MixerState {
    volumes: AudioVolumes,
    music: Vec<ActiveTrack>,
    music_queue: VecDeque<(DecodedClip, bool, f32)>,
    sounds: Vec<ActiveTrack>,
    ui_sounds: Vec<ActiveTrack>,
    voice: Option<ActiveTrack>,
    video_pcm: VecDeque<f32>,
    video_gain_scale: f32,
}

impl MixerState {
    fn new(sample_rate: u32) -> Self {
        Self {
            volumes: AudioVolumes::default(),
            music: Vec::new(),
            music_queue: VecDeque::new(),
            sounds: Vec::new(),
            ui_sounds: Vec::new(),
            voice: None,
            video_pcm: VecDeque::with_capacity(sample_rate as usize * 4),
            video_gain_scale: 1.0,
        }
    }

    fn mix_into(&mut self, output: &mut [f32], out_channels: usize) {
        let frames = output.len() / out_channels.max(1);
        let master = if self.volumes.muted {
            0.0
        } else {
            self.volumes.master
        };
        let music_gain = master * self.volumes.music;
        let sound_gain = master * self.volumes.sound;
        let voice_gain = master * self.volumes.voice;

        for f in 0..frames {
            let mut l = 0.0f32;
            let mut r = 0.0f32;

            self.music.retain_mut(|t| {
                if let Some((tl, tr)) = t.next_frame(music_gain) {
                    l += tl;
                    r += tr;
                    true
                } else {
                    false
                }
            });
            if self.music.is_empty() {
                if let Some((clip, looping, gain)) = self.music_queue.pop_front() {
                    self.music.push(ActiveTrack::new(clip, 0.0, looping, gain, 0.0));
                }
            }

            self.sounds.retain_mut(|t| {
                if let Some((tl, tr)) = t.next_frame(sound_gain) {
                    l += tl;
                    r += tr;
                    true
                } else {
                    false
                }
            });

            self.ui_sounds.retain_mut(|t| {
                if let Some((tl, tr)) = t.next_frame(sound_gain) {
                    l += tl;
                    r += tr;
                    true
                } else {
                    false
                }
            });

            if let Some(v) = self.voice.as_mut() {
                if let Some((tl, tr)) = v.next_frame(voice_gain) {
                    l += tl;
                    r += tr;
                } else {
                    self.voice = None;
                }
            }

            if self.video_pcm.len() >= 2 {
                let vg = music_gain * self.video_gain_scale;
                let vl = self.video_pcm.pop_front().unwrap_or(0.0) * vg;
                let vr = self.video_pcm.pop_front().unwrap_or(0.0) * vg;
                l += vl;
                r += vr;
            }

            // 软限幅防止爆音
            l = l.clamp(-0.98, 0.98);
            r = r.clamp(-0.98, 0.98);
            let base = f * out_channels;
            if out_channels == 1 {
                output[base] = (l + r) * 0.5;
            } else {
                output[base] = l;
                output[base + 1] = r;
                for extra in 2..out_channels {
                    output[base + extra] = 0.0;
                }
            }
        }
    }
}

struct ClipCache {
    entries: HashMap<String, (DecodedClip, u64, usize)>,
    total_bytes: usize,
    tick: u64,
    max_bytes: usize,
}

impl ClipCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            tick: 0,
            max_bytes,
        }
    }

    fn get(&mut self, key: &str) -> Option<DecodedClip> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.1 = tick;
        Some(entry.0.clone())
    }

    fn insert(&mut self, key: String, clip: DecodedClip) {
        let bytes = clip.samples.len().saturating_mul(std::mem::size_of::<f32>());
        if bytes > self.max_bytes {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some((_, _, old_b)) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old_b);
        }
        while self.total_bytes.saturating_add(bytes) > self.max_bytes && !self.entries.is_empty() {
            if let Some(oldest_k) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, used, _))| *used)
                .map(|(k, _)| k.clone())
            {
                if let Some((_, _, b)) = self.entries.remove(&oldest_k) {
                    self.total_bytes = self.total_bytes.saturating_sub(b);
                }
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(key, (clip, tick, bytes));
    }

    fn retain_keys<F: FnMut(&str) -> bool>(&mut self, mut keep: F) {
        self.entries.retain(|k, (_, _, b)| {
            if keep(k) {
                true
            } else {
                self.total_bytes = self.total_bytes.saturating_sub(*b);
                false
            }
        });
    }
}

/// 跨线程可控的纯 Rust 音频引擎（带 64 MB 字节预算 LRU 缓存 + 后台异步解码，切轨零卡顿且内存有界）。
pub struct AudioEngine {
    state: Arc<Mutex<MixerState>>,
    clip_cache: Arc<Mutex<ClipCache>>,
    ui_clips: Arc<Mutex<HashMap<String, DecodedClip>>>,
    music_gen: Arc<AtomicU64>,
    voice_gen: Arc<AtomicU64>,
    music_loading: Arc<AtomicBool>,
    sample_rate: u32,
    #[cfg(not(target_arch = "wasm32"))]
    _stream: Option<cpal::Stream>,
}

// `cpal::Stream` 在 macOS/Windows 上非 Send，保持在主线程持有即可。
impl AudioEngine {
    /// 软件混音模式（用于 Web/WASM 由 Web Audio 回调拉取混合 PCM，或无音频设备环境）。
    pub fn new_software(sample_rate: u32) -> Self {
        let rate = sample_rate.clamp(8_000, 192_000);
        Self {
            state: Arc::new(Mutex::new(MixerState::new(rate))),
            clip_cache: Arc::new(Mutex::new(ClipCache::new(64 * 1024 * 1024))),
            ui_clips: Arc::new(Mutex::new(HashMap::new())),
            music_gen: Arc::new(AtomicU64::new(0)),
            voice_gen: Arc::new(AtomicU64::new(0)),
            music_loading: Arc::new(AtomicBool::new(false)),
            sample_rate: rate,
            #[cfg(not(target_arch = "wasm32"))]
            _stream: None,
        }
    }

    /// 供 Web/WASM 宿主从 Web Audio 回调直接拉取混音后的立体声交错浮点 PCM（`L, R, L, R...`）。
    pub fn render_mixed_stereo(&self, output_interleaved: &mut [f32]) {
        if let Ok(mut guard) = self.state.lock() {
            guard.mix_into(output_interleaved, 2);
        } else {
            output_interleaved.fill(0.0);
        }
    }

    pub fn new() -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            Self::new_software(48_000)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let clip_cache = Arc::new(Mutex::new(ClipCache::new(64 * 1024 * 1024)));
            let ui_clips = Arc::new(Mutex::new(HashMap::new()));
            let music_gen = Arc::new(AtomicU64::new(0));
            let voice_gen = Arc::new(AtomicU64::new(0));
            let music_loading = Arc::new(AtomicBool::new(false));
            let host = cpal::default_host();
            if let Some(device) = host.default_output_device() {
                if let Ok(config) = device.default_output_config() {
                    let sample_rate = config.sample_rate().0;
                    let channels = config.channels() as usize;
                    let state = Arc::new(Mutex::new(MixerState::new(sample_rate)));
                    let state_cb = Arc::clone(&state);
                    let stream_res = match config.sample_format() {
                        cpal::SampleFormat::F32 => device.build_output_stream(
                            &config.into(),
                            move |data: &mut [f32], _| {
                                if let Ok(mut guard) = state_cb.lock() {
                                    guard.mix_into(data, channels);
                                }
                            },
                            |_err| {},
                            None,
                        ),
                        cpal::SampleFormat::I16 => {
                            let mut scratch = Vec::new();
                            device.build_output_stream(
                                &config.into(),
                                move |data: &mut [i16], _| {
                                    scratch.resize(data.len(), 0.0);
                                    if let Ok(mut guard) = state_cb.lock() {
                                        guard.mix_into(&mut scratch, channels);
                                    }
                                    for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                                        *dst = (src.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                                    }
                                },
                                |_err| {},
                                None,
                            )
                        }
                        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
                    };

                    if let Ok(stream) = stream_res {
                        if stream.play().is_ok() {
                            return Self {
                                state,
                                clip_cache,
                                ui_clips,
                                music_gen,
                                voice_gen,
                                music_loading,
                                sample_rate,
                                _stream: Some(stream),
                            };
                        }
                    }
                }
            }
            // 无音频输出设备时的静默软件模式
            Self {
                state: Arc::new(Mutex::new(MixerState::new(48_000))),
                clip_cache,
                ui_clips,
                music_gen,
                voice_gen,
                music_loading,
                sample_rate: 48_000,
                _stream: None,
            }
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn set_volumes(&self, volumes: AudioVolumes) {
        if let Ok(mut guard) = self.state.lock() {
            guard.volumes = volumes;
        }
    }

    pub fn volumes(&self) -> AudioVolumes {
        self.state
            .lock()
            .map(|g| g.volumes.clone())
            .unwrap_or_default()
    }

    pub fn music_position_secs(&self) -> f64 {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.music.last().map(|t| t.position_secs()))
            .unwrap_or(0.0)
    }

    pub fn music_duration_secs(&self) -> f64 {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.music.last().map(|t| t.clip.duration_secs()))
            .unwrap_or(0.0)
    }

    pub fn has_active_music(&self) -> bool {
        if self.music_loading.load(Ordering::Acquire) {
            return true;
        }
        self.state
            .lock()
            .ok()
            .is_some_and(|g| !g.music.is_empty())
    }

    pub fn is_music_paused(&self) -> bool {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.music.last().map(|t| t.paused))
            .unwrap_or(false)
    }

    pub fn pause_music(&self) {
        if let Ok(mut guard) = self.state.lock() {
            for t in guard.music.iter_mut() {
                t.paused = true;
            }
        }
    }

    pub fn resume_music(&self) {
        if let Ok(mut guard) = self.state.lock() {
            for t in guard.music.iter_mut() {
                t.paused = false;
            }
        }
    }

    pub fn seek_music(&self, secs: f64) {
        if let Ok(mut guard) = self.state.lock() {
            if let Some(t) = guard.music.last_mut() {
                t.seek_secs(secs);
            }
        }
    }

    pub fn set_music_track_gain(&self, gain: f32) {
        if let Ok(mut guard) = self.state.lock() {
            for t in guard.music.iter_mut() {
                t.gain = gain.clamp(0.0, 2.0);
            }
        }
    }

    pub fn set_video_gain_scale(&self, scale: f32) {
        if let Ok(mut guard) = self.state.lock() {
            guard.video_gain_scale = scale.clamp(0.0, 2.0);
        }
    }

    pub fn current_music_path(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.music.last().map(|t| t.clip.path.clone()))
    }

    pub fn play_from_store(
        &self,
        store: &dyn AssetStore,
        channel: AudioChannel,
        spec: &str,
        looping: bool,
        fadein: f32,
        fadeout_prev: f32,
        volume: f32,
    ) -> Result<()> {
        let (from_secs, raw_path) = parse_audio_spec(spec, self.music_position_secs());
        if let Some(cached) = self
            .clip_cache
            .lock()
            .ok()
            .and_then(|mut c| c.get(&raw_path))
        {
            if channel == AudioChannel::Music {
                self.music_gen.fetch_add(1, Ordering::AcqRel);
                self.music_loading.store(false, Ordering::Release);
            } else if channel == AudioChannel::Voice {
                self.voice_gen.fetch_add(1, Ordering::AcqRel);
            }
            self.play_clip(channel, cached, from_secs, looping, fadein, fadeout_prev, volume);
            return Ok(());
        }

        let bytes = store
            .read_bytes(&raw_path)
            .or_else(|_| store.read_bytes(&format!("assets/{raw_path}")))
            .with_context(|| format!("读取音频资源失败: {raw_path}"))?;

        let my_gen = match channel {
            AudioChannel::Music => {
                let g = self.music_gen.fetch_add(1, Ordering::AcqRel) + 1;
                self.music_loading.store(true, Ordering::Release);
                if let Ok(mut guard) = self.state.lock() {
                    guard.music_queue.clear();
                    for prev in guard.music.iter_mut() {
                        prev.begin_fadeout(fadeout_prev);
                    }
                }
                g
            }
            AudioChannel::Voice => {
                let g = self.voice_gen.fetch_add(1, Ordering::AcqRel) + 1;
                if let Ok(mut guard) = self.state.lock() {
                    guard.voice = None;
                }
                g
            }
            AudioChannel::Sound => 0,
        };

        let state = Arc::clone(&self.state);
        let cache = Arc::clone(&self.clip_cache);
        let music_gen = Arc::clone(&self.music_gen);
        let voice_gen = Arc::clone(&self.voice_gen);
        let music_loading = Arc::clone(&self.music_loading);
        let sample_rate = self.sample_rate;
        let task = move || {
            let Ok(clip) = decode_audio_bytes(&raw_path, &bytes, sample_rate) else {
                if channel == AudioChannel::Music && music_gen.load(Ordering::Acquire) == my_gen {
                    music_loading.store(false, Ordering::Release);
                }
                return;
            };
            // 一次性对白语音不驻留长久缓存，BGM/SFX 受 64MB LRU 预算保护
            if channel != AudioChannel::Voice {
                if let Ok(mut c) = cache.lock() {
                    c.insert(raw_path.clone(), clip.clone());
                }
            }
            match channel {
                AudioChannel::Music => {
                    if music_gen.load(Ordering::Acquire) != my_gen {
                        return;
                    }
                    if let Ok(mut guard) = state.lock() {
                        guard.music.push(ActiveTrack::new(
                            clip, from_secs, looping, volume, fadein,
                        ));
                    }
                    music_loading.store(false, Ordering::Release);
                }
                AudioChannel::Sound => {
                    if let Ok(mut guard) = state.lock() {
                        guard.sounds.push(ActiveTrack::new(
                            clip, from_secs, looping, volume, fadein,
                        ));
                    }
                }
                AudioChannel::Voice => {
                    if voice_gen.load(Ordering::Acquire) != my_gen {
                        return;
                    }
                    if let Ok(mut guard) = state.lock() {
                        guard.voice = Some(ActiveTrack::new(
                            clip, from_secs, false, volume, fadein,
                        ));
                    }
                }
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(task);
        #[cfg(target_arch = "wasm32")]
        task();
        Ok(())
    }

    pub fn queue_from_store(
        &self,
        store: &dyn AssetStore,
        spec: &str,
        looping: bool,
        volume: f32,
    ) -> Result<()> {
        let (_, raw_path) = parse_audio_spec(spec, 0.0);
        if let Some(cached) = self
            .clip_cache
            .lock()
            .ok()
            .and_then(|mut c| c.get(&raw_path))
        {
            if let Ok(mut guard) = self.state.lock() {
                guard.music_queue.push_back((cached, looping, volume));
            }
            return Ok(());
        }
        let bytes = store
            .read_bytes(&raw_path)
            .or_else(|_| store.read_bytes(&format!("assets/{raw_path}")))
            .with_context(|| format!("读取队列音频失败: {raw_path}"))?;
        let my_gen = self.music_gen.load(Ordering::Acquire);
        let state = Arc::clone(&self.state);
        let cache = Arc::clone(&self.clip_cache);
        let music_gen = Arc::clone(&self.music_gen);
        let sample_rate = self.sample_rate;
        let task = move || {
            let Ok(clip) = decode_audio_bytes(&raw_path, &bytes, sample_rate) else {
                return;
            };
            if let Ok(mut c) = cache.lock() {
                c.insert(raw_path.clone(), clip.clone());
            }
            if music_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            if let Ok(mut guard) = state.lock() {
                guard.music_queue.push_back((clip, looping, volume));
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(task);
        #[cfg(target_arch = "wasm32")]
        task();
        Ok(())
    }

    pub fn play_clip(
        &self,
        channel: AudioChannel,
        clip: DecodedClip,
        start_secs: f64,
        looping: bool,
        fadein: f32,
        fadeout_prev: f32,
        volume: f32,
    ) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        match channel {
            AudioChannel::Music => {
                guard.music_queue.clear();
                for prev in guard.music.iter_mut() {
                    prev.begin_fadeout(fadeout_prev);
                }
                guard.music.push(ActiveTrack::new(
                    clip, start_secs, looping, volume, fadein,
                ));
            }
            AudioChannel::Sound => {
                guard.sounds.push(ActiveTrack::new(
                    clip, start_secs, looping, volume, fadein,
                ));
            }
            AudioChannel::Voice => {
                guard.voice = Some(ActiveTrack::new(clip, start_secs, false, volume, fadein));
            }
        }
    }

    pub fn stop(&self, channel: AudioChannel, fadeout: f32) {
        if channel == AudioChannel::Music {
            self.music_gen.fetch_add(1, Ordering::AcqRel);
            self.music_loading.store(false, Ordering::Release);
        } else if channel == AudioChannel::Voice {
            self.voice_gen.fetch_add(1, Ordering::AcqRel);
        }
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        match channel {
            AudioChannel::Music => {
                guard.music_queue.clear();
                for t in guard.music.iter_mut() {
                    t.begin_fadeout(fadeout);
                }
                if fadeout <= 0.001 {
                    guard.music.clear();
                }
            }
            AudioChannel::Sound => {
                if fadeout <= 0.001 {
                    guard.sounds.clear();
                } else {
                    for t in guard.sounds.iter_mut() {
                        t.begin_fadeout(fadeout);
                    }
                }
            }
            AudioChannel::Voice => {
                if fadeout <= 0.001 {
                    guard.voice = None;
                } else if let Some(v) = guard.voice.as_mut() {
                    v.begin_fadeout(fadeout);
                }
            }
        }
    }

    /// 供 `saki_video` (`liberika`) 注入视频解码出的立体声 PCM 伴音。
    pub fn push_video_pcm(&self, interleaved: &[f32], src_rate: u32, src_channels: u16) {
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        let stereo = resample_to_stereo(interleaved, src_channels as usize, src_rate, self.sample_rate);
        let max_buf = self.sample_rate as usize * 4;
        for s in stereo {
            if guard.video_pcm.len() >= max_buf {
                guard.video_pcm.pop_front();
            }
            guard.video_pcm.push_back(s);
        }
    }

    pub fn clear_video_pcm(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.video_pcm.clear();
        }
    }

    /// 后台预解码 UI 交互音效并常驻内存（永不被 BGM/SFX LRU 缓存驱逐），确保点击/悬停零延迟触发。
    pub fn preload_ui_clip_from_store(&self, store: &dyn AssetStore, path: &str) {
        let key = path.trim().to_string();
        if key.is_empty() {
            return;
        }
        if self
            .ui_clips
            .lock()
            .ok()
            .is_some_and(|c| c.contains_key(&key))
        {
            return;
        }
        let Ok(bytes) = store
            .read_bytes(&key)
            .or_else(|_| store.read_bytes(&format!("assets/{key}")))
        else {
            return;
        };
        let ui_clips = Arc::clone(&self.ui_clips);
        let sample_rate = self.sample_rate;
        let task = move || {
            if let Ok(clip) = decode_audio_bytes(&key, &bytes, sample_rate) {
                if let Ok(mut c) = ui_clips.lock() {
                    c.insert(key, clip);
                }
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(task);
        #[cfg(target_arch = "wasm32")]
        task();
    }

    /// 播放独立 UI 交互音效（遵循 `master * sound * volume_scale` 与静音开关，但不被剧本 `stop sound` 切断）。
    pub fn play_ui_sound_from_store(
        &self,
        store: &dyn AssetStore,
        path: &str,
        volume_scale: f32,
    ) -> bool {
        let key = path.trim().to_string();
        if key.is_empty() || volume_scale <= 0.0 {
            return false;
        }
        if let Some(clip) = self
            .ui_clips
            .lock()
            .ok()
            .and_then(|c| c.get(&key).cloned())
        {
            self.push_ui_sound_clip(clip, volume_scale);
            return true;
        }
        let Ok(bytes) = store
            .read_bytes(&key)
            .or_else(|_| store.read_bytes(&format!("assets/{key}")))
        else {
            return false;
        };
        let state = Arc::clone(&self.state);
        let ui_clips = Arc::clone(&self.ui_clips);
        let sample_rate = self.sample_rate;
        let vol = volume_scale.clamp(0.0, 2.0);
        let task = move || {
            let Ok(clip) = decode_audio_bytes(&key, &bytes, sample_rate) else {
                return;
            };
            if let Ok(mut c) = ui_clips.lock() {
                c.insert(key, clip.clone());
            }
            if let Ok(mut guard) = state.lock() {
                if guard.ui_sounds.len() >= 16 {
                    guard.ui_sounds.remove(0);
                }
                guard
                    .ui_sounds
                    .push(ActiveTrack::new(clip, 0.0, false, vol, 0.0));
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(task);
        #[cfg(target_arch = "wasm32")]
        task();
        true
    }

    fn push_ui_sound_clip(&self, clip: DecodedClip, volume_scale: f32) {
        if let Ok(mut guard) = self.state.lock() {
            if guard.ui_sounds.len() >= 16 {
                guard.ui_sounds.remove(0);
            }
            guard.ui_sounds.push(ActiveTrack::new(
                clip,
                0.0,
                false,
                volume_scale.clamp(0.0, 2.0),
                0.0,
            ));
        }
    }

    pub fn active_ui_sound_count(&self) -> usize {
        self.state
            .lock()
            .ok()
            .map(|g| g.ui_sounds.len())
            .unwrap_or(0)
    }

    /// 热重载音频缓存：磁盘音频文件更新后按路径失效 `clip_cache`（支持带或不带 `assets/` 前缀）。
    pub fn invalidate_cache(&self, path: &str) {
        let norm = path.replace('\\', "/").trim_start_matches('/').to_string();
        let stripped = norm.strip_prefix("assets/").unwrap_or(&norm).to_string();
        let matches_key = |k: &str| {
            let kn = k.replace('\\', "/").trim_start_matches('/').to_string();
            let ks = kn.strip_prefix("assets/").unwrap_or(&kn);
            kn == norm
                || ks == stripped
                || kn.ends_with(&format!("/{norm}"))
                || kn.ends_with(&format!("/{stripped}"))
        };
        if let Ok(mut cache) = self.clip_cache.lock() {
            cache.retain_keys(|k| !matches_key(k));
        }
        if let Ok(mut ui_clips) = self.ui_clips.lock() {
            ui_clips.retain(|k, _| !matches_key(k));
        }
    }
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

/// 解析 Ren'Py 音频标签，如 `"<from 12.5>music/boring.mp3"` 或 `"<from pos>music/boring_low_ver.ogg"`。
pub fn parse_audio_spec(spec: &str, current_music_pos: f64) -> (f64, String) {
    let trimmed = spec.trim();
    if let Some(rest) = trimmed.strip_prefix('<') {
        if let Some((tag, path)) = rest.split_once('>') {
            let mut from_secs = 0.0;
            let tokens: Vec<&str> = tag.split_whitespace().collect();
            for pair in tokens.windows(2) {
                if pair[0] == "from" {
                    if pair[1] == "pos" {
                        from_secs = current_music_pos;
                    } else if let Ok(v) = pair[1].parse::<f64>() {
                        from_secs = v;
                    }
                }
            }
            return (from_secs, path.trim().to_string());
        }
    }
    (0.0, trimmed.to_string())
}

/// 根据音频文件魔数嗅探真实容器扩展名（兼容 Web 转译后以原始 `.mp3`/`.wav` 逻辑路径存储 OGG Vorbis 字节，以及 `.m4a` ISO BMFF AAC-LC 容器）。
fn sniff_audio_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("m4a");
    }
    if bytes.len() >= 4 {
        if &bytes[..4] == b"OggS" {
            return Some("ogg");
        }
        if &bytes[..4] == b"fLaC" {
            return Some("flac");
        }
        if &bytes[..4] == b"RIFF" && bytes.len() >= 12 && &bytes[8..12] == b"WAVE" {
            return Some("wav");
        }
        if &bytes[..3] == b"ID3" || (bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0) {
            return Some("mp3");
        }
    }
    None
}

/// 用纯 Rust `symphonia` 解码 OGG/Vorbis、MP3、WAV、FLAC、M4A/AAC 并线性重采样为目标采样率立体声。
pub fn decode_audio_bytes(path: &str, bytes: &[u8], target_rate: u32) -> Result<DecodedClip> {
    let mut hint = Hint::new();
    if let Some(sniffed) = sniff_audio_extension(bytes) {
        hint.with_extension(sniffed);
    } else if let Some(ext) = std::path::Path::new(path).extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }

    let probe_once = |h: &Hint| {
        let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
        symphonia::default::get_probe().format(
            h,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
    };
    let probed = probe_once(&hint)
        .or_else(|_| probe_once(&Hint::new()))
        .map_err(|e| anyhow!("探测音频格式失败 {path}: {e}"))?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("未找到可用音轨: {path}"))?;
    let track_id = track.id;
    let mut src_rate = track.codec_params.sample_rate.unwrap_or(44_100);
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| anyhow!("初始化音频解码器失败 {path}: {e}"))?;

    let mut raw_interleaved: Vec<f32> = Vec::new();
    let mut src_channels = track.codec_params.channels.map(|c| c.count()).unwrap_or(2);

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        if spec.rate > 0 {
            src_rate = spec.rate;
        }
        src_channels = spec.channels.count().max(1);
        let mut sbuf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        sbuf.copy_interleaved_ref(decoded);
        raw_interleaved.extend_from_slice(sbuf.samples());
    }

    let stereo = resample_to_stereo(&raw_interleaved, src_channels, src_rate, target_rate);
    Ok(DecodedClip {
        samples: Arc::new(stereo),
        sample_rate: target_rate,
        path: path.to_string(),
    })
}

fn resample_to_stereo(
    interleaved: &[f32],
    src_channels: usize,
    src_rate: u32,
    dst_rate: u32,
) -> Vec<f32> {
    if interleaved.is_empty() || src_channels == 0 || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    let src_frames = interleaved.len() / src_channels;
    if src_frames == 0 {
        return Vec::new();
    }
    let ratio = src_rate as f64 / dst_rate as f64;
    let dst_frames = ((src_frames as f64) / ratio).ceil().max(1.0) as usize;
    let mut out = Vec::with_capacity(dst_frames * 2);

    let read_lr = |frame: usize| -> (f32, f32) {
        let f = frame.min(src_frames - 1);
        let base = f * src_channels;
        if src_channels == 1 {
            let s = interleaved[base];
            (s, s)
        } else {
            (interleaved[base], interleaved[base + 1])
        }
    };

    for i in 0..dst_frames {
        let src_pos = i as f64 * ratio;
        let idx = src_pos.floor() as usize;
        let frac = (src_pos - idx as f64) as f32;
        let (l0, r0) = read_lr(idx);
        let (l1, r1) = read_lr(idx + 1);
        out.push(l0 + (l1 - l0) * frac);
        out.push(r0 + (r1 - r0) * frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_from_pos_and_decode_real_project_ogg() {
        let (pos, path) = parse_audio_spec("<from pos>music/theme_low.ogg", 42.25);
        assert!((pos - 42.25).abs() < 1e-6);
        assert_eq!(path, "music/theme_low.ogg");

        let (pos2, path2) = parse_audio_spec("<from 12.5>music/theme.mp3", 1.0);
        assert!((pos2 - 12.5).abs() < 1e-6);
        assert_eq!(path2, "music/theme.mp3");

        let Ok(root) = std::env::var("SAKI_TEST_RPY_PROJECT") else {
            return;
        };
        let voice_dir = std::path::Path::new(&root).join("game/assets/voice");
        if let Ok(rd) = std::fs::read_dir(&voice_dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("ogg"))
                {
                    let bytes = std::fs::read(&p).expect("read sample ogg");
                    let clip = decode_audio_bytes("voice/sample.ogg", &bytes, 48_000)
                        .expect("decode ogg");
                    assert!(clip.duration_secs() > 0.05);
                    assert!(clip.samples.len() > 1_000);
                    break;
                }
            }
        }
    }

    #[test]
    fn decode_ui_wavs_and_keep_ui_sounds_across_sound_stop() {
        // 验证独立 UI 音效通道不受 stop(AudioChannel::Sound) 切断
        let mut mixer = MixerState::new(48_000);
        let dummy = DecodedClip {
            samples: Arc::new(vec![0.5; 4800]),
            sample_rate: 48_000,
            path: "ui_button.wav".into(),
        };
        mixer.ui_sounds.push(ActiveTrack::new(dummy, 0.0, false, 1.0, 0.0));
        mixer.sounds.clear();
        let mut buf = vec![0.0f32; 64];
        mixer.mix_into(&mut buf, 2);
        assert!(buf.iter().any(|s| s.abs() > 0.1));

        let Ok(root) = std::env::var("SAKI_TEST_RPY_PROJECT") else {
            return;
        };
        let base = std::path::Path::new(&root).join("game/assets/web_overlay/audio");
        if !base.is_dir() {
            return;
        }
        for fname in ["ui_button.wav", "ui_hover.wav", "ui_switch.wav", "ui_slider.wav"] {
            let full = base.join(fname);
            if !full.is_file() {
                continue;
            }
            let bytes = std::fs::read(&full).expect("read ui wav");
            let clip = decode_audio_bytes(fname, &bytes, 48_000).expect("decode ui wav");
            assert!(
                clip.duration_secs() > 0.05 && clip.duration_secs() < 2.0,
                "{fname} 时长异常: {}",
                clip.duration_secs()
            );
        }
    }

    #[test]
    fn decode_real_project_m4a_voices() {
        let Ok(root) = std::env::var("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let base = std::path::Path::new(&root).join("Assets/voice");
        if !base.is_dir() {
            return;
        }
        let mut stack = vec![base];
        let mut decoded = 0usize;
        while let Some(dir) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for entry in rd.flatten() {
                    let full = entry.path();
                    if full.is_dir() {
                        stack.push(full);
                    } else if full
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("m4a"))
                    {
                        let bytes = std::fs::read(&full).expect("read m4a voice");
                        assert_eq!(sniff_audio_extension(&bytes), Some("m4a"));
                        let clip = decode_audio_bytes("voice/sample.m4a", &bytes, 48_000)
                            .expect("decode m4a voice");
                        assert!(clip.duration_secs() > 0.1);
                        assert!(clip.samples.len() > 2_000);
                        assert!(clip.samples.iter().any(|s| s.abs() > 0.01));
                        decoded += 1;
                        if decoded >= 3 {
                            return;
                        }
                    }
                }
            }
        }
    }
}
