//! 纯 Rust 三通道音频混音器（`symphonia` 双路径解码 + `cpal` 实时输出）。
//!
//! 特性：
//! - 双路径架构：
//!   - **短音效路径（`DecodedClip`）**：解码后立体声 `f32` PCM ≤ 4 MiB（约 10.9 秒 @ 48 kHz）的音频
//!     一次性解码并进入 16 MiB LRU 缓存，保证高频音效零延迟触发；
//!   - **长音频流式路径（`StreamingTrack`）**：BGM、环境音与长语音仅保留紧凑的压缩字节
//!     `Arc<Vec<u8>>`，由独立后台线程通过 `symphonia` 增量解码并在线重采样后写入 2.0 秒有界无锁
//!     环形缓冲区（≈ 768 KB @ 48 kHz），`cpal` 实时音频回调完全无锁读取、绝不阻塞。
//! - 独立 `music` / `sound` / `voice` 三通道 + 外部视频伴音 PCM 注入（来自 `liberika`）。
//! - 支持淡入/淡出、队列 (`queue`)、`<from N>` 与 `<from pos>` 毫秒级定位同步切轨。
//! - 支持 `voice sustain` 与静音/音量控制。
//! - 无音频设备（如 CI/无头环境）时优雅退化为软件时钟而不崩溃。

mod resampler;
#[cfg(not(target_arch = "wasm32"))]
mod ring_buffer;
mod streaming;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicUsize;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Condvar;
use std::sync::{Arc, Mutex, Weak};

use anyhow::{Context, Result};
#[cfg(not(target_arch = "wasm32"))]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use saki_assets::{AssetStore, AssetStream, AssetStreamHandle};

use crate::resampler::resample_to_stereo;
#[cfg(target_arch = "wasm32")]
use crate::streaming::StreamDecoder;
use crate::streaming::{
    LoadedAudio, SHORT_CLIP_MAX_PCM_BYTES, StreamFrame, StreamingTrack, decode_full_clip,
    load_audio_dual_path,
};

/// 短音频 `DecodedClip` LRU 缓存预算上限（16 MiB；长音频走流式路径不再进入此缓存）。
const CLIP_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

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

/// 将 0.0..=1.0 的线性音量滑块值映射为人耳感知增益（二次幂曲线：`v^2`）。
///
/// - `1.0` (100%) -> `1.0` (0 dB)
/// - `0.5` (50%) -> `0.25` (-12.0 dB)
/// - `0.25` (25%) -> `0.0625` (-24.1 dB)
/// - `0.0` (0%) -> `0.0` (静音)
pub fn perceptual_volume_gain(v: f32) -> f32 {
    if v.is_nan() {
        return 0.0;
    }
    let clamped = v.clamp(0.0, 1.0);
    clamped * clamped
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

enum TrackSource {
    Clip {
        clip: DecodedClip,
        cursor_frame: usize,
        looping: bool,
    },
    Stream(StreamingTrack),
}

struct ActiveTrack {
    source: TrackSource,
    sample_rate: u32,
    paused: bool,
    gain: f32,
    fade_gain: f32,
    fade_target: f32,
    fade_step_per_frame: f32,
    stop_when_silent: bool,
}

impl ActiveTrack {
    fn new_clip(
        clip: DecodedClip,
        start_secs: f64,
        looping: bool,
        gain: f32,
        fadein: f32,
    ) -> Self {
        let sample_rate = clip.sample_rate.max(1);
        let total_frames = clip.samples.len() / 2;
        let start_frame = ((start_secs.max(0.0) * sample_rate as f64) as usize)
            .min(total_frames.saturating_sub(1));
        let (fade_gain, fade_step) = Self::initial_fade(fadein, sample_rate);
        Self {
            source: TrackSource::Clip {
                clip,
                cursor_frame: start_frame,
                looping,
            },
            sample_rate,
            paused: false,
            gain,
            fade_gain,
            fade_target: 1.0,
            fade_step_per_frame: fade_step,
            stop_when_silent: false,
        }
    }

    fn new_stream(stream: StreamingTrack, gain: f32, fadein: f32) -> Self {
        let sample_rate = stream.sample_rate().max(1);
        let (fade_gain, fade_step) = Self::initial_fade(fadein, sample_rate);
        Self {
            source: TrackSource::Stream(stream),
            sample_rate,
            paused: false,
            gain,
            fade_gain,
            fade_target: 1.0,
            fade_step_per_frame: fade_step,
            stop_when_silent: false,
        }
    }

    fn initial_fade(fadein: f32, sample_rate: u32) -> (f32, f32) {
        if fadein > 0.001 {
            (0.0, 1.0 / (fadein * sample_rate.max(1) as f32))
        } else {
            (1.0, 0.0)
        }
    }

    fn path(&self) -> &str {
        match &self.source {
            TrackSource::Clip { clip, .. } => &clip.path,
            TrackSource::Stream(s) => s.path(),
        }
    }

    fn position_secs(&self) -> f64 {
        match &self.source {
            TrackSource::Clip { cursor_frame, .. } => {
                *cursor_frame as f64 / self.sample_rate.max(1) as f64
            }
            TrackSource::Stream(s) => s.position_secs(),
        }
    }

    fn duration_secs(&self) -> f64 {
        match &self.source {
            TrackSource::Clip { clip, .. } => clip.duration_secs(),
            TrackSource::Stream(s) => s.duration_secs(),
        }
    }

    fn seek_secs(&mut self, secs: f64) {
        match &mut self.source {
            TrackSource::Clip {
                clip, cursor_frame, ..
            } => {
                let total_frames = clip.samples.len() / 2;
                let target = (secs.max(0.0) * self.sample_rate as f64) as usize;
                *cursor_frame = target.min(total_frames.saturating_sub(1));
            }
            TrackSource::Stream(s) => s.seek_secs(secs),
        }
    }

    fn begin_fadeout(&mut self, secs: f32) {
        if secs <= 0.001 {
            self.fade_gain = 0.0;
            self.fade_target = 0.0;
            self.fade_step_per_frame = 0.0;
            self.stop_when_silent = true;
        } else {
            self.fade_target = 0.0;
            self.fade_step_per_frame =
                -self.fade_gain.max(0.01) / (secs * self.sample_rate.max(1) as f32);
            self.stop_when_silent = true;
        }
    }

    fn advance_fade(&mut self) -> bool {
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
        !(self.stop_when_silent && self.fade_gain <= 0.0001)
    }

    /// 混合 1 帧 (L, R)，返回 `None` 表示已播完或已淡出结束。
    fn next_frame(&mut self, channel_gain: f32) -> Option<(f32, f32)> {
        if self.paused {
            return Some((0.0, 0.0));
        }

        if let TrackSource::Clip {
            clip,
            cursor_frame,
            looping,
        } = &mut self.source
        {
            let total_frames = clip.samples.len() / 2;
            if total_frames == 0 {
                return None;
            }
            if *cursor_frame >= total_frames {
                if *looping {
                    *cursor_frame = 0;
                } else {
                    return None;
                }
            }
        }

        if !self.advance_fade() {
            return None;
        }
        let g = self.gain * self.fade_gain * channel_gain;

        match &mut self.source {
            TrackSource::Clip {
                clip, cursor_frame, ..
            } => {
                let idx = *cursor_frame * 2;
                let raw_l = clip.samples[idx];
                let raw_r = clip.samples[idx + 1];
                *cursor_frame += 1;
                Some((raw_l * g, raw_r * g))
            }
            TrackSource::Stream(stream) => match stream.next_frame() {
                StreamFrame::Sample(l, r) => Some((l * g, r * g)),
                #[cfg(not(target_arch = "wasm32"))]
                StreamFrame::Buffering => Some((0.0, 0.0)),
                StreamFrame::Eof => None,
            },
        }
    }
}

enum QueuedAudio {
    Clip(DecodedClip),
    Stream {
        path: String,
        source: AssetStreamHandle,
        duration_secs: Option<f64>,
    },
}

struct MixerState {
    sample_rate: u32,
    volumes: AudioVolumes,
    music: Vec<ActiveTrack>,
    music_queue: VecDeque<(QueuedAudio, bool, f32)>,
    sounds: Vec<ActiveTrack>,
    ui_sounds: Vec<ActiveTrack>,
    voice: Option<ActiveTrack>,
    video_pcm: VecDeque<f32>,
    video_gain_scale: f32,
    #[cfg(not(target_arch = "wasm32"))]
    active_stream_threads: Arc<AtomicUsize>,
}

impl MixerState {
    fn new(
        sample_rate: u32,
        #[cfg(not(target_arch = "wasm32"))] active_stream_threads: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            sample_rate,
            volumes: AudioVolumes::default(),
            music: Vec::new(),
            music_queue: VecDeque::new(),
            sounds: Vec::new(),
            ui_sounds: Vec::new(),
            voice: None,
            // 惰性分配，未播放视频时不预占 768 KB 内存
            video_pcm: VecDeque::new(),
            video_gain_scale: 1.0,
            #[cfg(not(target_arch = "wasm32"))]
            active_stream_threads,
        }
    }

    fn mix_into(&mut self, output: &mut [f32], out_channels: usize) {
        let frames = output.len() / out_channels.max(1);
        let master = if self.volumes.muted {
            0.0
        } else {
            perceptual_volume_gain(self.volumes.master)
        };
        let music_gain = master * perceptual_volume_gain(self.volumes.music);
        let sound_gain = master * perceptual_volume_gain(self.volumes.sound);
        let voice_gain = master * perceptual_volume_gain(self.volumes.voice);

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
                if let Some((queued, looping, gain)) = self.music_queue.pop_front() {
                    match queued {
                        QueuedAudio::Clip(clip) => {
                            self.music
                                .push(ActiveTrack::new_clip(clip, 0.0, looping, gain, 0.0));
                        }
                        QueuedAudio::Stream {
                            path,
                            source,
                            duration_secs,
                        } => {
                            #[cfg(not(target_arch = "wasm32"))]
                            {
                                let stream = StreamingTrack::spawn_deferred(
                                    path,
                                    source,
                                    self.sample_rate,
                                    0.0,
                                    looping,
                                    duration_secs,
                                    Arc::clone(&self.active_stream_threads),
                                );
                                self.music.push(ActiveTrack::new_stream(stream, gain, 0.0));
                            }
                            #[cfg(target_arch = "wasm32")]
                            {
                                let _ = duration_secs;
                                if let Ok(decoder) =
                                    StreamDecoder::open(&path, source, self.sample_rate)
                                {
                                    let stream = StreamingTrack::new_inline(decoder, 0.0, looping);
                                    self.music.push(ActiveTrack::new_stream(stream, gain, 0.0));
                                }
                            }
                        }
                    }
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
        if bytes > self.max_bytes || bytes > SHORT_CLIP_MAX_PCM_BYTES {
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

/// 活跃压缩音频字节的弱引用去重表：
/// 同一路径在多轨并发播放或队列排队时共享同一份 `Arc<Vec<u8>>`，避免重复读盘和内存翻倍；
/// 一旦所有引用该路径的音轨停止/淡出结束，弱引用自动失效、原始压缩字节立刻释放。
struct RawBytesIntern {
    entries: HashMap<String, Weak<Vec<u8>>>,
}

impl RawBytesIntern {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &str) -> Option<Arc<Vec<u8>>> {
        if let Some(weak) = self.entries.get(key) {
            if let Some(arc) = weak.upgrade() {
                return Some(arc);
            }
            self.entries.remove(key);
        }
        None
    }

    fn insert(&mut self, key: String, bytes: &Arc<Vec<u8>>) {
        if self.entries.len() >= 32 {
            self.entries.retain(|_, w| w.strong_count() > 0);
        }
        self.entries.insert(key, Arc::downgrade(bytes));
    }

    fn retain_keys<F: FnMut(&str) -> bool>(&mut self, mut keep: F) {
        self.entries
            .retain(|k, w| w.strong_count() > 0 && keep(k));
    }
}

/// 跨线程可控的纯 Rust 音频引擎（短音频 16 MB LRU 缓存 + 长音频后台流式解码，切轨零卡顿且内存有界）。
pub struct AudioEngine {
    // 后台音频主机线程关闭信号：Drop 时置 true 并唤醒线程立即释放 cpal::Stream，
    // 既避免主线程构造时被 CoreAudio/WASAPI 硬件唤醒阻塞 150–2000ms，也让 AudioEngine 保持 Send。
    #[cfg(not(target_arch = "wasm32"))]
    host_shutdown: Option<Arc<(Mutex<bool>, Condvar)>>,
    state: Arc<Mutex<MixerState>>,
    clip_cache: Arc<Mutex<ClipCache>>,
    raw_bytes_intern: Arc<Mutex<RawBytesIntern>>,
    ui_clips: Arc<Mutex<HashMap<String, DecodedClip>>>,
    music_gen: Arc<AtomicU64>,
    sound_gen: Arc<AtomicU64>,
    voice_gen: Arc<AtomicU64>,
    music_loading: Arc<AtomicBool>,
    #[cfg(not(target_arch = "wasm32"))]
    active_stream_threads: Arc<AtomicUsize>,
    sample_rate: Arc<AtomicU32>,
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(signal) = self.host_shutdown.take() {
            let (lock, cvar) = &*signal;
            if let Ok(mut stopped) = lock.lock() {
                *stopped = true;
                cvar.notify_all();
            }
        }
        if let Ok(mut guard) = self.state.lock() {
            guard.music.clear();
            guard.music_queue.clear();
            guard.sounds.clear();
            guard.ui_sounds.clear();
            guard.voice = None;
            guard.video_pcm.clear();
        }
    }
}

impl AudioEngine {
    /// 软件混音模式（用于 Web/WASM 由 Web Audio 回调拉取混合 PCM，或无音频设备环境）。
    pub fn new_software(sample_rate: u32) -> Self {
        let rate = sample_rate.clamp(8_000, 192_000);
        #[cfg(not(target_arch = "wasm32"))]
        let active_stream_threads = Arc::new(AtomicUsize::new(0));
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            host_shutdown: None,
            state: Arc::new(Mutex::new(MixerState::new(
                rate,
                #[cfg(not(target_arch = "wasm32"))]
                Arc::clone(&active_stream_threads),
            ))),
            clip_cache: Arc::new(Mutex::new(ClipCache::new(CLIP_CACHE_MAX_BYTES))),
            raw_bytes_intern: Arc::new(Mutex::new(RawBytesIntern::new())),
            ui_clips: Arc::new(Mutex::new(HashMap::new())),
            music_gen: Arc::new(AtomicU64::new(0)),
            sound_gen: Arc::new(AtomicU64::new(0)),
            voice_gen: Arc::new(AtomicU64::new(0)),
            music_loading: Arc::new(AtomicBool::new(false)),
            #[cfg(not(target_arch = "wasm32"))]
            active_stream_threads,
            sample_rate: Arc::new(AtomicU32::new(rate)),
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
            let clip_cache = Arc::new(Mutex::new(ClipCache::new(CLIP_CACHE_MAX_BYTES)));
            let raw_bytes_intern = Arc::new(Mutex::new(RawBytesIntern::new()));
            let ui_clips = Arc::new(Mutex::new(HashMap::<String, DecodedClip>::new()));
            let music_gen = Arc::new(AtomicU64::new(0));
            let sound_gen = Arc::new(AtomicU64::new(0));
            let voice_gen = Arc::new(AtomicU64::new(0));
            let music_loading = Arc::new(AtomicBool::new(false));
            let active_stream_threads = Arc::new(AtomicUsize::new(0));
            let sample_rate = Arc::new(AtomicU32::new(48_000));
            let state = Arc::new(Mutex::new(MixerState::new(
                48_000,
                Arc::clone(&active_stream_threads),
            )));
            let host_shutdown = Arc::new((Mutex::new(false), Condvar::new()));

            let state_bg = Arc::clone(&state);
            let sample_rate_bg = Arc::clone(&sample_rate);
            let clip_cache_bg = Arc::clone(&clip_cache);
            let ui_clips_bg = Arc::clone(&ui_clips);
            let shutdown_bg = Arc::clone(&host_shutdown);

            // 在独立后台线程打开硬件音频输出流，彻底避免 CoreAudio/WASAPI 设备初始化或蓝牙唤醒
            // 在主线程阻塞启动窗口 150ms–2000ms。
            let _ = std::thread::Builder::new()
                .name("saki-audio-host".into())
                .spawn(move || {
                    let is_stopped = || {
                        shutdown_bg
                            .0
                            .lock()
                            .map(|g| *g)
                            .unwrap_or(true)
                    };
                    if is_stopped() {
                        return;
                    }
                    let host = cpal::default_host();
                    let Some(device) = host.default_output_device() else {
                        return;
                    };
                    let Ok(config) = device.default_output_config() else {
                        return;
                    };
                    if is_stopped() {
                        return;
                    }
                    let hw_rate = config.sample_rate().0.clamp(8_000, 192_000);
                    let channels = config.channels() as usize;
                    let prev_rate = sample_rate_bg.swap(hw_rate, Ordering::Relaxed);
                    if prev_rate != hw_rate {
                        if let Ok(mut guard) = state_bg.lock() {
                            let mixer = &mut *guard;
                            mixer.sample_rate = hw_rate;
                            for track in mixer
                                .music
                                .iter_mut()
                                .chain(mixer.sounds.iter_mut())
                                .chain(mixer.ui_sounds.iter_mut())
                                .chain(mixer.voice.iter_mut())
                            {
                                if let TrackSource::Clip {
                                    clip,
                                    cursor_frame,
                                    ..
                                } = &mut track.source
                                {
                                    if clip.sample_rate != hw_rate && clip.sample_rate > 0 {
                                        let ratio = hw_rate as f64 / clip.sample_rate as f64;
                                        let resampled = resample_to_stereo(
                                            &clip.samples,
                                            2,
                                            clip.sample_rate,
                                            hw_rate,
                                        );
                                        clip.samples = Arc::new(resampled);
                                        clip.sample_rate = hw_rate;
                                        *cursor_frame = ((*cursor_frame as f64) * ratio) as usize;
                                        track.sample_rate = hw_rate;
                                    }
                                }
                            }
                        }
                        if let Ok(mut cache) = clip_cache_bg.lock() {
                            cache.entries.clear();
                            cache.total_bytes = 0;
                        }
                        if let Ok(mut ui_map) = ui_clips_bg.lock() {
                            for clip in ui_map.values_mut() {
                                if clip.sample_rate != hw_rate && clip.sample_rate > 0 {
                                    let resampled = resample_to_stereo(
                                        &clip.samples,
                                        2,
                                        clip.sample_rate,
                                        hw_rate,
                                    );
                                    clip.samples = Arc::new(resampled);
                                    clip.sample_rate = hw_rate;
                                }
                            }
                        }
                    }

                    let state_cb = Arc::clone(&state_bg);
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

                    let Ok(stream) = stream_res else {
                        return;
                    };
                    if is_stopped() {
                        drop(stream);
                        return;
                    }
                    if stream.play().is_err() {
                        drop(stream);
                        return;
                    }
                    let (lock, cvar) = &*shutdown_bg;
                    if let Ok(mut stopped) = lock.lock() {
                        while !*stopped {
                            match cvar.wait(stopped) {
                                Ok(guard) => stopped = guard,
                                Err(_) => break,
                            }
                        }
                    }
                    drop(stream);
                });

            Self {
                host_shutdown: Some(host_shutdown),
                state,
                clip_cache,
                raw_bytes_intern,
                ui_clips,
                music_gen,
                sound_gen,
                voice_gen,
                music_loading,
                active_stream_threads,
                sample_rate,
            }
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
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
            .and_then(|g| g.music.last().map(|t| t.duration_secs()))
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
            .and_then(|g| g.music.last().map(|t| t.path().to_string()))
    }

    fn open_audio_stream(
        &self,
        store: &dyn AssetStore,
        raw_path: &str,
        share_weak: bool,
    ) -> Result<AssetStream> {
        let norm = saki_assets::normalize_logical_asset_path(raw_path);
        let intern_key = if norm.is_empty() {
            raw_path
        } else {
            norm.as_str()
        };
        if share_weak {
            if let Some(existing) = self
                .raw_bytes_intern
                .lock()
                .ok()
                .and_then(|mut intern| intern.get(intern_key))
            {
                return Ok(AssetStream::from_shared_bytes(existing));
            }
        }
        let candidates = saki_assets::expand_asset_path_candidates(raw_path, &[]);
        let mut last_err = None;
        let mut opened = None;
        for cand in &candidates {
            match store.open_stream(cand) {
                Ok(s) => {
                    opened = Some(s);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        let stream = match opened {
            Some(s) => s,
            None => match last_err {
                Some(e) => {
                    return Err(e).with_context(|| format!("读取音频资源失败: {raw_path}"));
                }
                None => {
                    anyhow::bail!("读取音频资源失败（路径为空）: {raw_path}");
                }
            },
        };
        // 仅当底层回退为内存字节（如 WASM/压缩封包条目/内存仓）时登记弱引用去重；
        // 散文件与 `.sakipak` 未压缩音频直接走文件/切片句柄流式直读，零整文件堆占用。
        if share_weak {
            if let Some(arc) = stream.shared_bytes() {
                if let Ok(mut intern) = self.raw_bytes_intern.lock() {
                    intern.insert(intern_key.to_string(), &arc);
                }
            }
        }
        Ok(stream)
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
            self.play_clip(
                channel,
                cached,
                from_secs,
                looping,
                fadein,
                fadeout_prev,
                volume,
            );
            return Ok(());
        }

        let stream = self.open_audio_stream(store, &raw_path, channel != AudioChannel::Voice)?;

        let my_gen = match channel {
            AudioChannel::Music => {
                let g = self.music_gen.fetch_add(1, Ordering::AcqRel) + 1;
                self.music_loading.store(true, Ordering::Release);
                if let Ok(mut guard) = self.state.lock() {
                    guard.music_queue.clear();
                    if fadeout_prev <= 0.001 {
                        // 立即切断旧轨以立刻停止其解码线程并释放内存
                        guard.music.clear();
                    } else {
                        for prev in guard.music.iter_mut() {
                            prev.begin_fadeout(fadeout_prev);
                        }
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
            AudioChannel::Sound => self.sound_gen.load(Ordering::Acquire),
        };

        let state = Arc::clone(&self.state);
        let cache = Arc::clone(&self.clip_cache);
        let music_gen = Arc::clone(&self.music_gen);
        let sound_gen = Arc::clone(&self.sound_gen);
        let voice_gen = Arc::clone(&self.voice_gen);
        let music_loading = Arc::clone(&self.music_loading);
        #[cfg(not(target_arch = "wasm32"))]
        let active_stream_threads = Arc::clone(&self.active_stream_threads);
        let sample_rate = self.sample_rate();
        let effective_looping = if channel == AudioChannel::Voice {
            false
        } else {
            looping
        };

        let is_superseded = |ch: AudioChannel,
                             gen_id: u64,
                             m_gen: &AtomicU64,
                             s_gen: &AtomicU64,
                             v_gen: &AtomicU64|
         -> bool {
            match ch {
                AudioChannel::Music => m_gen.load(Ordering::Acquire) != gen_id,
                AudioChannel::Sound => s_gen.load(Ordering::Acquire) != gen_id,
                AudioChannel::Voice => v_gen.load(Ordering::Acquire) != gen_id,
            }
        };

        let task = move || {
            if is_superseded(channel, my_gen, &music_gen, &sound_gen, &voice_gen) {
                return;
            }
            let Ok(loaded) =
                load_audio_dual_path(&raw_path, stream, sample_rate, SHORT_CLIP_MAX_PCM_BYTES)
            else {
                if channel == AudioChannel::Music && music_gen.load(Ordering::Acquire) == my_gen {
                    music_loading.store(false, Ordering::Release);
                }
                return;
            };

            match loaded {
                LoadedAudio::Short(clip) => {
                    // 一次性对白语音不驻留长久缓存，短 BGM/SFX 进入 16 MB LRU 缓存
                    if channel != AudioChannel::Voice {
                        if let Ok(mut c) = cache.lock() {
                            c.insert(raw_path.clone(), clip.clone());
                        }
                    }
                    if is_superseded(channel, my_gen, &music_gen, &sound_gen, &voice_gen) {
                        return;
                    }
                    let track = ActiveTrack::new_clip(
                        clip,
                        from_secs,
                        effective_looping,
                        volume,
                        fadein,
                    );
                    if let Ok(mut guard) = state.lock() {
                        if !is_superseded(channel, my_gen, &music_gen, &sound_gen, &voice_gen) {
                            match channel {
                                AudioChannel::Music => guard.music.push(track),
                                AudioChannel::Sound => guard.sounds.push(track),
                                AudioChannel::Voice => guard.voice = Some(track),
                            }
                        }
                    }
                    if channel == AudioChannel::Music && music_gen.load(Ordering::Acquire) == my_gen
                    {
                        music_loading.store(false, Ordering::Release);
                    }
                }
                LoadedAudio::Stream(decoder) => {
                    if is_superseded(channel, my_gen, &music_gen, &sound_gen, &voice_gen) {
                        return;
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let (stream_track, producer) = StreamingTrack::prepare_with_decoder(
                            decoder,
                            from_secs,
                            effective_looping,
                            active_stream_threads,
                        );
                        if is_superseded(channel, my_gen, &music_gen, &sound_gen, &voice_gen) {
                            producer.abort();
                            drop(stream_track);
                            return;
                        }
                        let track = ActiveTrack::new_stream(stream_track, volume, fadein);
                        let pushed = if let Ok(mut guard) = state.lock() {
                            if is_superseded(channel, my_gen, &music_gen, &sound_gen, &voice_gen) {
                                false
                            } else {
                                match channel {
                                    AudioChannel::Music => guard.music.push(track),
                                    AudioChannel::Sound => guard.sounds.push(track),
                                    AudioChannel::Voice => guard.voice = Some(track),
                                }
                                true
                            }
                        } else {
                            false
                        };
                        if channel == AudioChannel::Music
                            && music_gen.load(Ordering::Acquire) == my_gen
                        {
                            music_loading.store(false, Ordering::Release);
                        }
                        if pushed {
                            // 复用当前后台线程直接运行流式解码循环，无需二次 spawn
                            producer.run();
                        } else {
                            producer.abort();
                        }
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        let stream_track =
                            StreamingTrack::new_inline(decoder, from_secs, effective_looping);
                        let track = ActiveTrack::new_stream(stream_track, volume, fadein);
                        if let Ok(mut guard) = state.lock() {
                            if !is_superseded(channel, my_gen, &music_gen, &sound_gen, &voice_gen) {
                                match channel {
                                    AudioChannel::Music => guard.music.push(track),
                                    AudioChannel::Sound => guard.sounds.push(track),
                                    AudioChannel::Voice => guard.voice = Some(track),
                                }
                            }
                        }
                        if channel == AudioChannel::Music
                            && music_gen.load(Ordering::Acquire) == my_gen
                        {
                            music_loading.store(false, Ordering::Release);
                        }
                    }
                }
            }
        };

        #[cfg(not(target_arch = "wasm32"))]
        let _ = std::thread::Builder::new()
            .name("saki-audio-stream".into())
            .spawn(task);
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
                guard
                    .music_queue
                    .push_back((QueuedAudio::Clip(cached), looping, volume));
            }
            return Ok(());
        }
        let stream = self
            .open_audio_stream(store, &raw_path, true)
            .with_context(|| format!("读取队列音频失败: {raw_path}"))?;
        let reopen_handle = stream.reopen_handle();
        let my_gen = self.music_gen.load(Ordering::Acquire);
        let state = Arc::clone(&self.state);
        let cache = Arc::clone(&self.clip_cache);
        let music_gen = Arc::clone(&self.music_gen);
        let sample_rate = self.sample_rate();
        let task = move || {
            let Ok(loaded) = load_audio_dual_path(
                &raw_path,
                stream,
                sample_rate,
                SHORT_CLIP_MAX_PCM_BYTES,
            ) else {
                return;
            };
            let queued = match loaded {
                LoadedAudio::Short(clip) => {
                    if let Ok(mut c) = cache.lock() {
                        c.insert(raw_path.clone(), clip.clone());
                    }
                    QueuedAudio::Clip(clip)
                }
                LoadedAudio::Stream(decoder) => {
                    // 队列中的长曲目仅保存轻量流句柄与时长元数据，切入播放时才打开句柄与解码线程
                    let duration_secs = decoder.estimated_duration_secs();
                    drop(decoder);
                    QueuedAudio::Stream {
                        path: raw_path,
                        source: reopen_handle,
                        duration_secs,
                    }
                }
            };
            if music_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            if let Ok(mut guard) = state.lock() {
                guard.music_queue.push_back((queued, looping, volume));
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let _ = std::thread::Builder::new()
            .name("saki-audio-queue".into())
            .spawn(task);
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
                if fadeout_prev <= 0.001 {
                    guard.music.clear();
                } else {
                    for prev in guard.music.iter_mut() {
                        prev.begin_fadeout(fadeout_prev);
                    }
                }
                guard.music.push(ActiveTrack::new_clip(
                    clip, start_secs, looping, volume, fadein,
                ));
            }
            AudioChannel::Sound => {
                guard.sounds.push(ActiveTrack::new_clip(
                    clip, start_secs, looping, volume, fadein,
                ));
            }
            AudioChannel::Voice => {
                guard.voice = Some(ActiveTrack::new_clip(
                    clip, start_secs, false, volume, fadein,
                ));
            }
        }
    }

    pub fn stop(&self, channel: AudioChannel, fadeout: f32) {
        if channel == AudioChannel::Music {
            self.music_gen.fetch_add(1, Ordering::AcqRel);
            self.music_loading.store(false, Ordering::Release);
        } else if channel == AudioChannel::Sound {
            self.sound_gen.fetch_add(1, Ordering::AcqRel);
        } else if channel == AudioChannel::Voice {
            self.voice_gen.fetch_add(1, Ordering::AcqRel);
        }
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        match channel {
            AudioChannel::Music => {
                guard.music_queue.clear();
                if fadeout <= 0.001 {
                    guard.music.clear();
                } else {
                    for t in guard.music.iter_mut() {
                        t.begin_fadeout(fadeout);
                    }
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
        let sr = self.sample_rate();
        let stereo = resample_to_stereo(interleaved, src_channels as usize, src_rate, sr);
        let max_buf = sr as usize * 4;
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
            guard.video_pcm.shrink_to_fit();
        }
    }

    /// 后台预解码短 UI 交互音效并常驻内存（永不被 BGM/SFX LRU 缓存驱逐），确保点击/悬停零延迟触发。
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
        let Ok(stream) = self.open_audio_stream(store, &key, false) else {
            return;
        };
        let ui_clips = Arc::clone(&self.ui_clips);
        let sample_rate = self.sample_rate();
        let task = move || {
            if let Ok(LoadedAudio::Short(clip)) =
                load_audio_dual_path(&key, stream, sample_rate, SHORT_CLIP_MAX_PCM_BYTES)
            {
                if let Ok(mut c) = ui_clips.lock() {
                    c.insert(key, clip);
                }
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let _ = std::thread::Builder::new()
            .name("saki-audio-ui".into())
            .spawn(task);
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
        let Ok(stream) = self.open_audio_stream(store, &key, false) else {
            return false;
        };
        let state = Arc::clone(&self.state);
        let ui_clips = Arc::clone(&self.ui_clips);
        #[cfg(not(target_arch = "wasm32"))]
        let active_stream_threads = Arc::clone(&self.active_stream_threads);
        let sample_rate = self.sample_rate();
        let vol = volume_scale.clamp(0.0, 2.0);
        let task = move || {
            let Ok(loaded) =
                load_audio_dual_path(&key, stream, sample_rate, SHORT_CLIP_MAX_PCM_BYTES)
            else {
                return;
            };
            match loaded {
                LoadedAudio::Short(clip) => {
                    if let Ok(mut c) = ui_clips.lock() {
                        c.insert(key, clip.clone());
                    }
                    if let Ok(mut guard) = state.lock() {
                        if guard.ui_sounds.len() >= 16 {
                            guard.ui_sounds.remove(0);
                        }
                        guard
                            .ui_sounds
                            .push(ActiveTrack::new_clip(clip, 0.0, false, vol, 0.0));
                    }
                }
                LoadedAudio::Stream(decoder) => {
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let (stream_track, producer) = StreamingTrack::prepare_with_decoder(
                            decoder,
                            0.0,
                            false,
                            active_stream_threads,
                        );
                        let pushed = if let Ok(mut guard) = state.lock() {
                            if guard.ui_sounds.len() >= 16 {
                                guard.ui_sounds.remove(0);
                            }
                            guard
                                .ui_sounds
                                .push(ActiveTrack::new_stream(stream_track, vol, 0.0));
                            true
                        } else {
                            false
                        };
                        if pushed {
                            producer.run();
                        } else {
                            producer.abort();
                        }
                    }
                    #[cfg(target_arch = "wasm32")]
                    {
                        let stream_track = StreamingTrack::new_inline(decoder, 0.0, false);
                        if let Ok(mut guard) = state.lock() {
                            if guard.ui_sounds.len() >= 16 {
                                guard.ui_sounds.remove(0);
                            }
                            guard
                                .ui_sounds
                                .push(ActiveTrack::new_stream(stream_track, vol, 0.0));
                        }
                    }
                }
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        let _ = std::thread::Builder::new()
            .name("saki-audio-ui".into())
            .spawn(task);
        #[cfg(target_arch = "wasm32")]
        task();
        true
    }

    fn push_ui_sound_clip(&self, clip: DecodedClip, volume_scale: f32) {
        if let Ok(mut guard) = self.state.lock() {
            if guard.ui_sounds.len() >= 16 {
                guard.ui_sounds.remove(0);
            }
            guard.ui_sounds.push(ActiveTrack::new_clip(
                clip,
                0.0,
                false,
                volume_scale.clamp(0.0, 2.0),
                0.0,
            ));
        }
    }

    pub fn active_sound_count(&self) -> usize {
        self.state
            .lock()
            .ok()
            .map(|g| g.sounds.iter().filter(|t| !t.stop_when_silent).count())
            .unwrap_or(0)
    }

    pub fn active_ui_sound_count(&self) -> usize {
        self.state
            .lock()
            .ok()
            .map(|g| g.ui_sounds.len())
            .unwrap_or(0)
    }

    /// 热重载音频缓存：磁盘音频文件更新后按路径失效 `clip_cache`、`raw_bytes_intern` 与 `ui_clips`（对称支持 `Assets/` / `assets/` 前缀与无前缀路径）。
    pub fn invalidate_cache(&self, path: &str) {
        let norm = saki_assets::normalize_logical_asset_path(path);
        if norm.is_empty() {
            return;
        }
        let stripped = saki_assets::strip_assets_root_prefix(&norm);
        let norm_suffix = format!("/{norm}");
        let stripped_suffix = (!stripped.is_empty()).then(|| format!("/{stripped}"));
        let matches_key = |k: &str| {
            let kn = saki_assets::normalize_logical_asset_path(k);
            let ks = saki_assets::strip_assets_root_prefix(&kn);
            kn == norm
                || (!stripped.is_empty() && ks == stripped)
                || kn.ends_with(&norm_suffix)
                || stripped_suffix
                    .as_deref()
                    .is_some_and(|sfx| kn.ends_with(sfx))
        };
        if let Ok(mut cache) = self.clip_cache.lock() {
            cache.retain_keys(|k| !matches_key(k));
        }
        if let Ok(mut intern) = self.raw_bytes_intern.lock() {
            intern.retain_keys(|k| !matches_key(k));
        }
        if let Ok(mut ui_clips) = self.ui_clips.lock() {
            ui_clips.retain(|k, _| !matches_key(k));
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn active_stream_thread_count(&self) -> usize {
        self.active_stream_threads.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn clip_cache_stats(&self) -> (usize, usize) {
        self.clip_cache
            .lock()
            .map(|c| (c.entries.len(), c.total_bytes))
            .unwrap_or((0, 0))
    }

    #[cfg(test)]
    fn raw_bytes_live_count(&self) -> usize {
        self.raw_bytes_intern
            .lock()
            .map(|intern| {
                intern
                    .entries
                    .values()
                    .filter(|w| w.strong_count() > 0)
                    .count()
            })
            .unwrap_or(0)
    }

    #[cfg(test)]
    fn is_current_music_streaming(&self) -> Option<bool> {
        self.state.lock().ok().and_then(|g| {
            g.music.last().map(|t| matches!(t.source, TrackSource::Stream(_)))
        })
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn current_music_buffered_frames(&self) -> usize {
        self.state
            .lock()
            .ok()
            .and_then(|g| {
                g.music.last().map(|t| match &t.source {
                    TrackSource::Stream(s) => s.buffered_frames(),
                    TrackSource::Clip { .. } => 0,
                })
            })
            .unwrap_or(0)
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn current_music_ring_capacity_frames(&self) -> Option<usize> {
        self.state.lock().ok().and_then(|g| {
            g.music.last().and_then(|t| match &t.source {
                TrackSource::Stream(s) => Some(s.ring_capacity_frames()),
                TrackSource::Clip { .. } => None,
            })
        })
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

/// 用纯 Rust `symphonia` 解码 OGG/Vorbis、MP3、WAV、FLAC、M4A/AAC 并线性重采样为目标采样率立体声。
pub fn decode_audio_bytes(path: &str, bytes: &[u8], target_rate: u32) -> Result<DecodedClip> {
    decode_full_clip(path, bytes, target_rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streaming::sniff_audio_extension;
    use std::time::{Duration, Instant};

    /// 内存资源仓库，用于离线确定性单元测试。
    struct MemStore {
        files: HashMap<String, Vec<u8>>,
    }

    impl MemStore {
        fn new() -> Self {
            Self {
                files: HashMap::new(),
            }
        }

        fn insert(&mut self, path: &str, data: Vec<u8>) {
            self.files.insert(path.to_string(), data);
        }
    }

    impl AssetStore for MemStore {
        fn read_bytes(&self, logical_path: &str) -> saki_assets::Result<Vec<u8>> {
            self.files
                .get(logical_path)
                .cloned()
                .ok_or_else(|| saki_assets::AssetError::NotFound(logical_path.to_string()))
        }

        fn exists(&self, logical_path: &str) -> bool {
            self.files.contains_key(logical_path)
        }

        fn list_files(&self) -> Vec<String> {
            self.files.keys().cloned().collect()
        }
    }

    /// 生成可编码每秒唯一恒定振幅标记的 16-bit PCM WAV 字节（便于精确验证 seek / 循环 / 重采样）。
    /// 第 `sec` 秒的样本值固定为 `amp_fn(sec)`。
    fn make_stepped_wav(
        sample_rate: u32,
        channels: u16,
        duration_secs: u32,
        amp_fn: impl Fn(u32) -> f32,
    ) -> Vec<u8> {
        let total_frames = sample_rate as usize * duration_secs as usize;
        let data_bytes = total_frames * channels as usize * 2;
        let mut buf = Vec::with_capacity(44 + data_bytes);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&((36 + data_bytes) as u32).to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM format
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        let byte_rate = sample_rate * channels as u32 * 2;
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        let block_align = channels * 2;
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&(data_bytes as u32).to_le_bytes());

        for sec in 0..duration_secs {
            let amp = amp_fn(sec).clamp(-0.95, 0.95);
            let sample = (amp * i16::MAX as f32) as i16;
            let le = sample.to_le_bytes();
            for _ in 0..sample_rate {
                for _ in 0..channels {
                    buf.extend_from_slice(&le);
                }
            }
        }
        buf
    }

    /// 等待条件在超时时间内成立。
    fn wait_until(timeout_ms: u64, mut cond: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(timeout_ms) {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        cond()
    }

    /// 以稳健分块方式从软件混音器渲染指定帧数，并确保后台解码线程有充足机会填充环形缓冲。
    fn render_frames_paced(engine: &AudioEngine, total_frames: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(total_frames * 2);
        let chunk_frames = 2048usize;
        let mut scratch = vec![0.0f32; chunk_frames * 2];
        let mut remaining = total_frames;
        while remaining > 0 {
            let take = remaining.min(chunk_frames);
            // 若当前为流式曲目且环形缓冲偏低，短暂让出 CPU 等待后台线程补齐，避免极速测试循环制造伪欠载
            if engine.is_current_music_streaming() == Some(true) {
                let _ = wait_until(200, || {
                    engine.current_music_buffered_frames() >= take
                        || !engine.has_active_music()
                });
            }
            let slice = &mut scratch[..take * 2];
            slice.fill(0.0);
            engine.render_mixed_stereo(slice);
            out.extend_from_slice(slice);
            remaining -= take;
        }
        out
    }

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
        let mut mixer = MixerState::new(48_000, Arc::new(AtomicUsize::new(0)));
        let dummy = DecodedClip {
            samples: Arc::new(vec![0.5; 4800]),
            sample_rate: 48_000,
            path: "ui_button.wav".into(),
        };
        mixer
            .ui_sounds
            .push(ActiveTrack::new_clip(dummy, 0.0, false, 1.0, 0.0));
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
        for fname in [
            "ui_button.wav",
            "ui_hover.wav",
            "ui_switch.wav",
            "ui_slider.wav",
        ] {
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

    #[test]
    fn short_clip_uses_cache_and_long_audio_uses_bounded_streaming() {
        let mut store = MemStore::new();
        // 1 秒 48kHz 立体声：解码后 PCM ≈ 384 KB (≤ 4 MiB) -> 走短音频缓存路径
        let short_wav = make_stepped_wav(48_000, 2, 1, |_| 0.5);
        // 14 秒 48kHz 立体声：解码后 PCM ≈ 5.37 MiB (> 4 MiB) -> 走流式路径
        let long_wav = make_stepped_wav(48_000, 2, 14, |sec| 0.05 * (sec as f32 + 1.0));
        store.insert("sfx/click.wav", short_wav);
        store.insert("music/long_bgm.wav", long_wav);

        let engine = AudioEngine::new_software(48_000);
        engine.set_volumes(AudioVolumes {
            master: 1.0,
            music: 1.0,
            sound: 1.0,
            voice: 1.0,
            muted: false,
        });

        // 1. 播放短音效 -> 进入 ClipCache，且不启动流式解码线程
        engine
            .play_from_store(&store, AudioChannel::Sound, "sfx/click.wav", false, 0.0, 0.0, 1.0)
            .expect("play short sfx");
        assert!(wait_until(1000, || engine.clip_cache_stats().0 == 1));
        assert_eq!(engine.active_stream_thread_count(), 0);
        let sfx_pcm = render_frames_paced(&engine, 1024);
        let sfx_avg = sfx_pcm.iter().map(|s| s.abs()).sum::<f32>() / sfx_pcm.len() as f32;
        assert!((sfx_avg - 0.5).abs() < 0.01, "短音效期望振幅 ~0.5，实际 {sfx_avg}");
        engine.stop(AudioChannel::Sound, 0.0);

        // 2. 播放长 BGM -> 走 StreamingTrack，不进入 ClipCache，环形缓冲有界（2s = 96,000 帧 ≈ 768 KB）
        engine
            .play_from_store(
                &store,
                AudioChannel::Music,
                "music/long_bgm.wav",
                true,
                0.0,
                0.0,
                1.0,
            )
            .expect("play long bgm");
        assert!(wait_until(2000, || {
            engine.is_current_music_streaming() == Some(true)
        }));
        assert_eq!(engine.clip_cache_stats().0, 1, "长音频绝不进入 ClipCache");
        assert_eq!(engine.active_stream_thread_count(), 1);
        assert_eq!(engine.current_music_ring_capacity_frames(), Some(96_000));
        assert!((engine.music_duration_secs() - 14.0).abs() < 0.05);

        let pcm = render_frames_paced(&engine, 4096);
        // 第 0 秒标记振幅约 0.05
        let avg = pcm.iter().map(|s| s.abs()).sum::<f32>() / pcm.len() as f32;
        assert!((avg - 0.05).abs() < 0.01, "expected ~0.05, got {avg}");

        // 3. 停止音乐 -> 解码线程干净退出、压缩字节立即释放
        engine.stop(AudioChannel::Music, 0.0);
        assert!(
            wait_until(1000, || engine.active_stream_thread_count() == 0),
            "停止音乐后流式解码线程应立刻退出"
        );
        assert!(
            wait_until(1000, || engine.raw_bytes_live_count() == 0),
            "停止音乐后压缩字节应被立即释放"
        );
    }

    #[test]
    fn non_looping_stream_finishes_cleanly_and_long_voice_never_caches() {
        let mut store = MemStore::new();
        // 12 秒单声道 48kHz WAV（输出立体声 f32 PCM ≈ 4.6 MB > 4 MiB）
        let long_voice = make_stepped_wav(48_000, 1, 12, |sec| 0.05 * (sec as f32 + 1.0));
        store.insert("voice/long_line.wav", long_voice);

        let engine = AudioEngine::new_software(48_000);
        engine.set_volumes(AudioVolumes {
            master: 1.0,
            music: 1.0,
            sound: 1.0,
            voice: 1.0,
            muted: false,
        });

        // 从 11.7 秒开始播放长语音（非循环），验证自然播完 EOF 后自动停止并退出解码线程
        engine
            .play_from_store(
                &store,
                AudioChannel::Voice,
                "<from 11.7>voice/long_line.wav",
                false,
                0.0,
                0.0,
                1.0,
            )
            .expect("play long voice");
        assert!(wait_until(2000, || engine.active_stream_thread_count() == 1));
        assert_eq!(engine.clip_cache_stats().0, 0, "语音不进入 ClipCache");
        assert_eq!(engine.raw_bytes_live_count(), 0, "一次性语音不进入共享表");

        // 渲染 0.5 秒使剩余 0.3 秒语音自然播完到达 EOF
        let mut out = vec![0.0f32; 2048 * 2];
        let mut non_zero = false;
        for _ in 0..16 {
            out.fill(0.0);
            engine.render_mixed_stereo(&mut out);
            if out.iter().any(|s| s.abs() > 0.1) {
                non_zero = true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(non_zero, "长语音播完前应输出有效采样");
        assert!(
            wait_until(1000, || engine.active_stream_thread_count() == 0),
            "非循环流自然播完后后台解码线程应立刻退出"
        );
    }

    #[test]
    fn dual_path_aborts_full_decode_when_header_missing_duration_and_exceeds_threshold() {
        // 模拟无头部总帧数（如无 Xing 头的 VBR MP3 / 流式 OGG），验证边解码边计量一旦超阈值
        // 会立刻中止全量解码、丢弃临时缓冲、回绕并切换为流式路径，且首帧数据完整。
        let wav = make_stepped_wav(48_000, 2, 2, |sec| if sec == 0 { 0.3 } else { 0.7 });
        let mut decoder = crate::streaming::StreamDecoder::open(
            "stream/unknown_len.wav",
            AssetStreamHandle::from_shared_bytes(Arc::new(wav)),
            48_000,
        )
        .expect("open wav");
        decoder.clear_estimated_total_frames_for_test();

        // 阈值设为 128 KiB，2 秒 48kHz 立体声 PCM 为 768 KiB，应在解码中途立刻中止并切为流式
        let res = crate::streaming::load_audio_from_decoder(decoder, 128 * 1024)
            .expect("dual path load");
        let LoadedAudio::Stream(stream_dec) = res else {
            panic!("未知时长且解码超出阈值应中止全量解码并切为流式路径");
        };

        // 验证回绕后的流式解码器能从第 0 秒（振幅 0.3）完整起播
        let active = Arc::new(AtomicUsize::new(0));
        let (mut track, producer) =
            StreamingTrack::prepare_with_decoder(stream_dec, 0.0, false, Arc::clone(&active));
        let first = match track.next_frame() {
            StreamFrame::Sample(l, r) => (l, r),
            _ => panic!("预填后的流式轨应立即可读首帧"),
        };
        assert!(
            (first.0 - 0.3).abs() < 0.01 && (first.1 - 0.3).abs() < 0.01,
            "回绕后首帧振幅应为 ~0.3，实际 {:?}",
            first
        );
        producer.abort();
        drop(track);
        assert_eq!(active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn streaming_seek_start_secs_and_seamless_looping_with_resampling() {
        let mut store = MemStore::new();
        // 使用 24kHz 单声道 12 秒 WAV（目标输出 48kHz 立体声 -> PCM 约 4.6 MB > 4 MiB），同时验证在线重采样
        // 每秒振幅标记为 0.06 * (sec + 1)：第 0 秒 0.06，第 5 秒 0.36，第 11 秒 0.72
        let wav = make_stepped_wav(24_000, 1, 12, |sec| 0.06 * (sec as f32 + 1.0));
        store.insert("music/resampled_loop.wav", wav);

        let engine = AudioEngine::new_software(48_000);
        engine.set_volumes(AudioVolumes {
            master: 1.0,
            music: 1.0,
            sound: 1.0,
            voice: 1.0,
            muted: false,
        });

        // 1. 从 <from 10.5> 启动循环播放，测试起始 seek + 跨 EOF 无缝循环回到第 0 秒
        engine
            .play_from_store(
                &store,
                AudioChannel::Music,
                "<from 10.5>music/resampled_loop.wav",
                true,
                0.0,
                0.0,
                1.0,
            )
            .expect("play with start_secs");
        assert!(wait_until(2000, || {
            engine.is_current_music_streaming() == Some(true)
        }));
        assert!((engine.music_position_secs() - 10.5).abs() < 0.05);

        // 渲染前 0.25 秒（处于第 10 秒：振幅 ≈ 0.66）
        let seg_10 = render_frames_paced(&engine, 12_000);
        let avg_10 = seg_10.iter().map(|s| s.abs()).sum::<f32>() / seg_10.len() as f32;
        assert!(
            (avg_10 - 0.66).abs() < 0.03,
            "10.5s 处期望振幅 ~0.66，实际 {avg_10}"
        );

        // 继续渲染 1.75 秒（越过 12.0s EOF 边界无缝循环进入第 0 秒 0.5s 处）
        let _across = render_frames_paced(&engine, 84_000);
        // 确认播放位置已精确回绕到 ~0.5s 附近
        let pos_after_loop = engine.music_position_secs();
        assert!(
            pos_after_loop < 1.2,
            "无缝循环后位置应回绕至开头附近，实际 {pos_after_loop}"
        );

        // 渲染 0.2 秒采样确认已回到第 0 秒（振幅 ≈ 0.06）且无静音断档
        let seg_0 = render_frames_paced(&engine, 9_600);
        let avg_0 = seg_0.iter().map(|s| s.abs()).sum::<f32>() / seg_0.len() as f32;
        assert!(
            (avg_0 - 0.06).abs() < 0.02,
            "循环回绕后第 0 秒期望振幅 ~0.06，实际 {avg_0}"
        );
        assert!(
            seg_0.iter().all(|s| s.abs() > 0.02),
            "无缝循环区间不应出现静音断层"
        );

        // 2. 运行中动态 seek_music 到第 5.2 秒（振幅 ≈ 0.36）
        engine.seek_music(5.2);
        assert!((engine.music_position_secs() - 5.2).abs() < 0.05);
        // 等待后台线程完成 seek 确认并预填
        assert!(wait_until(1000, || {
            let mut probe = vec![0.0f32; 64];
            engine.render_mixed_stereo(&mut probe);
            probe.iter().any(|s| s.abs() > 0.1)
        }));
        let seg_5 = render_frames_paced(&engine, 8_192);
        let avg_5 = seg_5.iter().map(|s| s.abs()).sum::<f32>() / seg_5.len() as f32;
        assert!(
            (avg_5 - 0.36).abs() < 0.03,
            "seek 到 5.2s 后期望振幅 ~0.36，实际 {avg_5}"
        );

        engine.stop(AudioChannel::Music, 0.0);
        assert!(wait_until(1000, || engine.active_stream_thread_count() == 0));
    }

    #[test]
    fn streaming_fadein_fadeout_and_replace_releases_old_track_and_threads() {
        let mut store = MemStore::new();
        let bgm_a = make_stepped_wav(48_000, 2, 13, |_| 0.8);
        let bgm_b = make_stepped_wav(48_000, 2, 13, |_| 0.4);
        store.insert("music/bgm_a.wav", bgm_a);
        store.insert("music/bgm_b.wav", bgm_b);

        let engine = AudioEngine::new_software(48_000);
        engine.set_volumes(AudioVolumes {
            master: 1.0,
            music: 1.0,
            sound: 1.0,
            voice: 1.0,
            muted: false,
        });

        // 1. 以 0.5s 淡入启动 BGM A
        engine
            .play_from_store(
                &store,
                AudioChannel::Music,
                "music/bgm_a.wav",
                true,
                0.5,
                0.0,
                1.0,
            )
            .expect("play bgm_a");
        assert!(wait_until(2000, || {
            engine.current_music_path().as_deref() == Some("music/bgm_a.wav")
        }));
        let fadein_pcm = render_frames_paced(&engine, 24_000); // 0.5s
        let first_avg = fadein_pcm[..400].iter().map(|s| s.abs()).sum::<f32>() / 400.0;
        let end_avg =
            fadein_pcm[fadein_pcm.len() - 400..].iter().map(|s| s.abs()).sum::<f32>() / 400.0;
        assert!(first_avg < 0.05, "淡入起始应接近静音，实际 {first_avg}");
        assert!(end_avg > 0.70, "淡入结束应达到目标振幅，实际 {end_avg}");

        // 2. 切轨到 BGM B，同时对旧轨 BGM A 施以 0.25s 淡出
        engine
            .play_from_store(
                &store,
                AudioChannel::Music,
                "music/bgm_b.wav",
                true,
                0.0,
                0.25,
                1.0,
            )
            .expect("switch to bgm_b");
        assert!(wait_until(2000, || {
            engine.current_music_path().as_deref() == Some("music/bgm_b.wav")
        }));
        // 交叉淡化期间两条流式轨同时存活
        assert_eq!(engine.active_stream_thread_count(), 2);

        // 渲染 0.35s 推进混音，旧轨 BGM A 淡出结束并被自动丢弃
        let _cross = render_frames_paced(&engine, 16_800);
        assert!(
            wait_until(1000, || engine.active_stream_thread_count() == 1),
            "旧 BGM 淡出结束后其解码线程应立刻退出"
        );
        assert!(
            wait_until(1000, || engine.raw_bytes_live_count() == 1),
            "旧 BGM 淡出结束后其压缩字节应立刻释放，仅保留当前 BGM B"
        );

        // 3. 暂停与恢复测试
        engine.pause_music();
        assert!(engine.is_music_paused());
        let pos_paused = engine.music_position_secs();
        let mut paused_buf = vec![0.0f32; 2048];
        engine.render_mixed_stereo(&mut paused_buf);
        assert!(paused_buf.iter().all(|&s| s == 0.0));
        assert!((engine.music_position_secs() - pos_paused).abs() < 1e-6);

        engine.resume_music();
        assert!(!engine.is_music_paused());
        let resumed_pcm = render_frames_paced(&engine, 2048);
        assert!(resumed_pcm.iter().any(|s| s.abs() > 0.3));

        // 4. Drop 引擎后所有流式解码线程干净归零
        let threads_handle = Arc::clone(&engine.active_stream_threads);
        drop(engine);
        assert!(
            wait_until(1000, || threads_handle.load(Ordering::Acquire) == 0),
            "AudioEngine Drop 后所有后台解码线程必须完全退出"
        );
    }

    #[test]
    fn clip_cache_lru_eviction_respects_16mb_budget_and_short_limit() {
        let mut cache = ClipCache::new(CLIP_CACHE_MAX_BYTES);
        assert_eq!(CLIP_CACHE_MAX_BYTES, 16 * 1024 * 1024);

        // 超过 4 MiB 单条阈值的 Clip 被拒绝缓存
        let oversized = DecodedClip {
            samples: Arc::new(vec![0.0f32; (SHORT_CLIP_MAX_PCM_BYTES / 4) + 1024]),
            sample_rate: 48_000,
            path: "too_big.wav".into(),
        };
        cache.insert("too_big.wav".into(), oversized);
        assert_eq!(cache.entries.len(), 0);
        assert_eq!(cache.total_bytes, 0);

        // 插入 5 个 3.5 MiB 短音频（总计 17.5 MiB > 16 MiB），验证 LRU 淘汰最久未用项
        let samples_3_5mb = (3_500_000 / 4) & !1;
        for i in 0..4 {
            let clip = DecodedClip {
                samples: Arc::new(vec![0.1f32; samples_3_5mb]),
                sample_rate: 48_000,
                path: format!("sfx_{i}.wav"),
            };
            cache.insert(format!("sfx_{i}.wav"), clip);
        }
        assert_eq!(cache.entries.len(), 4);
        assert!(cache.total_bytes <= CLIP_CACHE_MAX_BYTES);

        // 访问 sfx_0 刷新其活跃度，此时最旧变为 sfx_1
        assert!(cache.get("sfx_0.wav").is_some());

        let clip4 = DecodedClip {
            samples: Arc::new(vec![0.1f32; samples_3_5mb]),
            sample_rate: 48_000,
            path: "sfx_4.wav".into(),
        };
        cache.insert("sfx_4.wav".into(), clip4);
        assert!(cache.total_bytes <= CLIP_CACHE_MAX_BYTES);
        assert!(cache.entries.contains_key("sfx_0.wav"), "刚访问的 sfx_0 应保留");
        assert!(!cache.entries.contains_key("sfx_1.wav"), "最久未用的 sfx_1 应被淘汰");
        assert!(cache.entries.contains_key("sfx_4.wav"));
    }

    #[test]
    fn queued_long_music_starts_lazily_when_previous_finishes() {
        let mut store = MemStore::new();
        // 短曲 0.1s 作为当前音乐，长曲 13s 排入队列
        let intro_wav = make_stepped_wav(48_000, 2, 1, |_| 0.25);
        let queued_long_wav = make_stepped_wav(48_000, 2, 13, |_| 0.55);
        store.insert("music/intro.wav", intro_wav);
        store.insert("music/queued_long.wav", queued_long_wav);

        let engine = AudioEngine::new_software(48_000);
        engine.set_volumes(AudioVolumes {
            master: 1.0,
            music: 1.0,
            sound: 1.0,
            voice: 1.0,
            muted: false,
        });

        engine
            .play_from_store(
                &store,
                AudioChannel::Music,
                "<from 0.9>music/intro.wav",
                false,
                0.0,
                0.0,
                1.0,
            )
            .expect("play intro");
        assert!(wait_until(1000, || {
            engine.current_music_path().as_deref() == Some("music/intro.wav")
        }));

        engine
            .queue_from_store(&store, "music/queued_long.wav", true, 1.0)
            .expect("queue long");
        // 等待队列加载完毕，期间不应为尚未开始播放的队列曲目启动流式解码线程
        assert!(wait_until(1000, || {
            engine
                .state
                .lock()
                .map(|g| !g.music_queue.is_empty())
                .unwrap_or(false)
        }));
        assert_eq!(engine.active_stream_thread_count(), 0);

        // 播完剩余 0.1s intro，触发自动切入队列长曲并懒启动流式线程
        let _drain = render_frames_paced(&engine, 8_000);
        assert!(wait_until(2000, || {
            engine.current_music_path().as_deref() == Some("music/queued_long.wav")
                && engine.is_current_music_streaming() == Some(true)
        }));
        assert_eq!(engine.active_stream_thread_count(), 1);

        // 等待延迟打开线程完成预填并输出非零样本
        assert!(wait_until(1000, || {
            let mut probe = vec![0.0f32; 64];
            engine.render_mixed_stereo(&mut probe);
            probe.iter().any(|s| s.abs() > 0.3)
        }));

        engine.stop(AudioChannel::Music, 0.0);
        assert!(wait_until(1000, || engine.active_stream_thread_count() == 0));
    }

    #[test]
    fn streaming_resampler_matches_oneshot_without_packet_boundary_discontinuity() {
        // 44.1kHz -> 48kHz 线性斜坡信号：分包流式重采样应与整段重采样误差极小且完全平滑
        let src_frames = 4410usize;
        let mut src = Vec::with_capacity(src_frames * 2);
        for i in 0..src_frames {
            let v = (i as f32 / src_frames as f32) * 2.0 - 1.0;
            src.push(v);
            src.push(-v);
        }

        let oneshot = resample_to_stereo(&src, 2, 44_100, 48_000);

        let mut streamed = Vec::new();
        let mut resampler = crate::resampler::StreamingResampler::new(44_100, 48_000);
        // 故意用非对齐包长（每次 137 帧 = 274 样本）切分输入
        for chunk in src.chunks(137 * 2) {
            resampler.push_interleaved(chunk, 2, 44_100, &mut streamed);
        }
        resampler.finish(&mut streamed);

        assert_eq!(oneshot.len(), streamed.len());
        for (i, (a, b)) in oneshot.iter().zip(streamed.iter()).enumerate() {
            assert!(
                (a - b).abs() < 1e-6,
                "sample {i} mismatch: oneshot={a}, streamed={b}"
            );
        }
    }

    #[test]
    fn local_store_streams_loose_and_sakipak_bgm_without_buffering_whole_file() {
        let dir = std::env::temp_dir().join(format!(
            "saki_audio_direct_stream_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("music")).unwrap();

        // 13s 立体声 WAV（> 4 MiB PCM 阈值 -> 强制走 StreamingTrack）
        let loose_wav = make_stepped_wav(48_000, 2, 13, |sec| 0.05 * (sec as f32 + 1.0));
        std::fs::write(dir.join("music/loose_bgm.wav"), &loose_wav).unwrap();

        // 在 .sakipak 中以未压缩 .mp3 路径存放相同 WAV 字节（触发魔数嗅探 + 有界 XOR 切片直读）
        let pak_path = dir.join("audio.sakipak");
        let mut writer =
            saki_assets::SakipakWriter::create(&pak_path, saki_assets::SakipakOptions::default())
                .unwrap();
        writer.add_bytes("music/packed_bgm.mp3", &loose_wav).unwrap();
        writer.finish().unwrap();

        let store = saki_assets::LocalAssetStore::new(&dir);
        let engine = AudioEngine::new_software(48_000);
        engine.set_volumes(AudioVolumes {
            master: 1.0,
            music: 1.0,
            sound: 1.0,
            voice: 1.0,
            muted: false,
        });

        // 1. 散文件直读流式播放
        engine
            .play_from_store(
                &store,
                AudioChannel::Music,
                "music/loose_bgm.wav",
                true,
                0.0,
                0.0,
                1.0,
            )
            .expect("play loose file bgm");
        assert!(wait_until(2000, || {
            engine.is_current_music_streaming() == Some(true)
        }));
        assert_eq!(
            engine.raw_bytes_live_count(),
            0,
            "散文件直读流式播放不应将整首音频读入内存共享表"
        );
        let seg0 = render_frames_paced(&engine, 4096);
        let avg0 = seg0.iter().map(|s| s.abs()).sum::<f32>() / seg0.len() as f32;
        assert!((avg0 - 0.05).abs() < 0.02, "expected ~0.05, got {avg0}");

        // 2. .sakipak 未压缩 XOR 条目直读流式播放 + seek
        engine
            .play_from_store(
                &store,
                AudioChannel::Music,
                "<from 6.2>music/packed_bgm.mp3",
                true,
                0.0,
                0.0,
                1.0,
            )
            .expect("play sakipak direct stream bgm");
        assert!(wait_until(2000, || {
            engine.current_music_path().as_deref() == Some("music/packed_bgm.mp3")
                && engine.is_current_music_streaming() == Some(true)
        }));
        assert_eq!(
            engine.raw_bytes_live_count(),
            0,
            ".sakipak 未压缩音频条目直读流式播放不应整包读入内存"
        );
        let seg6 = render_frames_paced(&engine, 4096);
        let avg6 = seg6.iter().map(|s| s.abs()).sum::<f32>() / seg6.len() as f32;
        // 第 6 秒标记振幅 = 0.05 * 7 = 0.35
        assert!((avg6 - 0.35).abs() < 0.03, "expected ~0.35, got {avg6}");

        engine.stop(AudioChannel::Music, 0.0);
        assert!(wait_until(1000, || engine.active_stream_thread_count() == 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn perceptual_volume_gain_curve_and_clamping() {
        assert_eq!(perceptual_volume_gain(0.0), 0.0);
        assert!((perceptual_volume_gain(0.25) - 0.0625).abs() < 1e-6);
        assert!((perceptual_volume_gain(0.5) - 0.25).abs() < 1e-6);
        assert!((perceptual_volume_gain(1.0) - 1.0).abs() < 1e-6);

        // 超界与 NaN 输入安全收敛
        assert_eq!(perceptual_volume_gain(-0.5), 0.0);
        assert_eq!(perceptual_volume_gain(f32::NEG_INFINITY), 0.0);
        assert_eq!(perceptual_volume_gain(1.5), 1.0);
        assert_eq!(perceptual_volume_gain(f32::INFINITY), 1.0);
        assert_eq!(perceptual_volume_gain(f32::NAN), 0.0);

        // 0%..100% 全段严格单调平滑递增
        let mut prev = -1.0f32;
        for step in 0..=20 {
            let v = step as f32 / 20.0;
            let g = perceptual_volume_gain(v);
            assert!(g > prev, "gain should increase strictly at v={v}: {g} <= {prev}");
            prev = g;
        }
    }

    #[test]
    fn mixer_applies_perceptual_gain_to_all_channels_and_keeps_track_gain_linear() {
        let make_const_clip = |name: &str, amp: f32| DecodedClip {
            samples: Arc::new(vec![amp; 128]),
            sample_rate: 48_000,
            path: name.into(),
        };

        // 1. master=1.0, music=0.5 -> music_gain = 1.0 * 0.25 = 0.25
        //    ActiveTrack.gain=0.5 保持线性 -> 0.8 * 0.5 * 0.25 = 0.10
        let mut mixer = MixerState::new(48_000, Arc::new(AtomicUsize::new(0)));
        mixer.volumes = AudioVolumes {
            master: 1.0,
            music: 0.5,
            sound: 0.5,
            voice: 0.5,
            muted: false,
        };
        mixer.music.push(ActiveTrack::new_clip(
            make_const_clip("bgm.wav", 0.8),
            0.0,
            false,
            0.5,
            0.0,
        ));
        let mut out = vec![0.0f32; 8];
        mixer.mix_into(&mut out, 2);
        assert!((out[0] - 0.10).abs() < 1e-5, "music out={}", out[0]);
        assert!((out[1] - 0.10).abs() < 1e-5);

        // 2. master=0.5 (0.25) × music=0.5 (0.25) = 0.0625; track gain=1.0 -> 0.8 * 0.0625 = 0.05
        mixer.music.clear();
        mixer.volumes.master = 0.5;
        mixer.music.push(ActiveTrack::new_clip(
            make_const_clip("bgm2.wav", 0.8),
            0.0,
            false,
            1.0,
            0.0,
        ));
        mixer.mix_into(&mut out, 2);
        assert!((out[0] - 0.05).abs() < 1e-5, "master*music out={}", out[0]);

        // 3. sound & ui_sounds: master=0.5 (0.25) × sound=0.8 (0.64) = 0.16
        mixer.music.clear();
        mixer.volumes.sound = 0.8;
        mixer.sounds.push(ActiveTrack::new_clip(
            make_const_clip("sfx.wav", 0.5),
            0.0,
            false,
            1.0,
            0.0,
        ));
        mixer.mix_into(&mut out, 2);
        assert!((out[0] - 0.08).abs() < 1e-5, "sound out={}", out[0]);

        mixer.sounds.clear();
        mixer.ui_sounds.push(ActiveTrack::new_clip(
            make_const_clip("ui.wav", 0.5),
            0.0,
            false,
            1.0,
            0.0,
        ));
        mixer.mix_into(&mut out, 2);
        assert!((out[0] - 0.08).abs() < 1e-5, "ui_sound out={}", out[0]);

        // 4. voice: master=0.8 (0.64) × voice=0.5 (0.25) = 0.16
        mixer.ui_sounds.clear();
        mixer.volumes.master = 0.8;
        mixer.volumes.voice = 0.5;
        mixer.voice = Some(ActiveTrack::new_clip(
            make_const_clip("voice.wav", 0.5),
            0.0,
            false,
            1.0,
            0.0,
        ));
        mixer.mix_into(&mut out, 2);
        assert!((out[0] - 0.08).abs() < 1e-5, "voice out={}", out[0]);

        // 5. video_pcm 跟随感知 music_gain，且 video_gain_scale 保持线性
        //    master=0.8 (0.64) × music=0.5 (0.25) × video_gain_scale=0.5 = 0.08 -> 0.5 * 0.08 = 0.04
        mixer.voice = None;
        mixer.video_gain_scale = 0.5;
        for _ in 0..8 {
            mixer.video_pcm.push_back(0.5);
        }
        mixer.mix_into(&mut out, 2);
        assert!((out[0] - 0.04).abs() < 1e-5, "video_pcm out={}", out[0]);

        // 6. muted=true 时全通道严格静音
        mixer.volumes.muted = true;
        mixer.music.push(ActiveTrack::new_clip(
            make_const_clip("bgm_muted.wav", 0.8),
            0.0,
            false,
            1.0,
            0.0,
        ));
        mixer.mix_into(&mut out, 2);
        assert!(out.iter().all(|&s| s == 0.0), "muted should output silence");
    }

    #[test]
    fn sound_stop_cancels_looping_and_concurrent_sounds_and_supersedes_inflight_decode() {
        let mut store = MemStore::new();
        let rain_wav = make_stepped_wav(48_000, 2, 1, |_| 0.35);
        let wind_wav = make_stepped_wav(48_000, 2, 1, |_| 0.25);
        store.insert("sound/rain.wav", rain_wav);
        store.insert("sound/wind.wav", wind_wav);

        let engine = AudioEngine::new_software(48_000);
        engine.set_volumes(AudioVolumes::default());

        // 1. 多个并发循环音效不互相取消（sound_gen 仅在 stop 时递增）
        engine
            .play_from_store(&store, AudioChannel::Sound, "sound/rain.wav", true, 0.0, 0.0, 1.0)
            .unwrap();
        engine
            .play_from_store(&store, AudioChannel::Sound, "sound/wind.wav", true, 0.0, 0.0, 1.0)
            .unwrap();
        assert!(
            wait_until(1500, || engine.active_sound_count() == 2),
            "两条并发循环音效均应进入活跃播放列表，实际={}",
            engine.active_sound_count()
        );

        let mut buf = vec![0.0f32; 48_000 * 2];
        engine.render_mixed_stereo(&mut buf);
        assert!(
            buf.iter().any(|&s| s.abs() > 0.1),
            "循环音效混音输出应为非静音"
        );

        // 2. 带淡出停止：active_sound_count 立即清零，淡出完成后混音彻底静音
        engine.stop(AudioChannel::Sound, 0.05);
        assert_eq!(engine.active_sound_count(), 0);
        let mut fade_buf = vec![0.0f32; 4_800 * 2]; // 0.1s > 0.05s fadeout
        engine.render_mixed_stereo(&mut fade_buf);
        let mut silence_buf = vec![0.0f32; 1_024 * 2];
        engine.render_mixed_stereo(&mut silence_buf);
        assert!(
            silence_buf.iter().all(|&s| s == 0.0),
            "stop(Sound, fadeout) 淡出结束后不应再有残留声音"
        );

        // 3. 在途异步解码遇立即 stop(Sound, 0.0) 必须被 sound_gen 取消，不得穿透进混音器
        let mut store2 = MemStore::new();
        store2.insert("sound/late.wav", make_stepped_wav(48_000, 2, 2, |_| 0.5));
        engine
            .play_from_store(&store2, AudioChannel::Sound, "sound/late.wav", true, 0.0, 0.0, 1.0)
            .unwrap();
        engine.stop(AudioChannel::Sound, 0.0);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            engine.active_sound_count(),
            0,
            "stop 后完成的异步解码音效不得重新写入混音器"
        );
        engine.render_mixed_stereo(&mut silence_buf);
        assert!(silence_buf.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn open_audio_stream_supports_uppercase_and_lowercase_assets_prefixes() {
        let mut store = MemStore::new();
        let wav_upper = make_stepped_wav(48_000, 1, 1, |_| 0.25);
        let wav_lower = make_stepped_wav(48_000, 1, 1, |_| 0.5);
        store.insert("Assets/bgm/theme_upper.wav", wav_upper);
        store.insert("assets/bgm/theme_lower.wav", wav_lower);

        let engine = AudioEngine::new_software(48_000);

        // 1. 不带前缀、带小写前缀、带反斜杠/前导 ./ 均应能命中 Assets/ 下的资源
        for query in [
            "bgm/theme_upper.wav",
            "assets/bgm/theme_upper.wav",
            "./bgm\\theme_upper.wav",
            "Assets/bgm/theme_upper.wav",
        ] {
            let stream = engine
                .open_audio_stream(&store, query, true)
                .unwrap_or_else(|e| panic!("应打开 {query}: {e}"));
            assert!(stream.byte_len().unwrap_or(0) > 44);
        }

        // 2. 反向：带大写 Assets/ 或无前缀也应命中 assets/ 下的资源
        for query in [
            "bgm/theme_lower.wav",
            "Assets/bgm/theme_lower.wav",
            "./assets\\bgm/theme_lower.wav",
        ] {
            let stream = engine
                .open_audio_stream(&store, query, false)
                .unwrap_or_else(|e| panic!("应打开 {query}: {e}"));
            assert!(stream.byte_len().unwrap_or(0) > 44);
        }
    }

    #[test]
    fn invalidate_cache_symmetrically_evicts_uppercase_and_lowercase_assets_prefixes() {
        let engine = AudioEngine::new_software(48_000);
        let make_const_clip = |name: &str, amp: f32| DecodedClip {
            samples: Arc::new(vec![amp; 128]),
            sample_rate: 48_000,
            path: name.into(),
        };

        // 1. clip_cache 与 ui_clips 写入 Assets/、assets/、无前缀和无关音频
        {
            let mut cache = engine.clip_cache.lock().unwrap();
            cache.insert("Assets/sound/click.wav".into(), make_const_clip("Assets/sound/click.wav", 0.2));
            cache.insert("assets/sound/click.wav".into(), make_const_clip("assets/sound/click.wav", 0.2));
            cache.insert("sound/click.wav".into(), make_const_clip("sound/click.wav", 0.2));
            cache.insert("Assets/sound/keep.wav".into(), make_const_clip("Assets/sound/keep.wav", 0.2));
        }
        {
            let mut ui_clips = engine.ui_clips.lock().unwrap();
            ui_clips.insert("Assets/sound/click.wav".into(), make_const_clip("Assets/sound/click.wav", 0.2));
            ui_clips.insert("assets/sound/click.wav".into(), make_const_clip("assets/sound/click.wav", 0.2));
            ui_clips.insert("Assets/sound/keep.wav".into(), make_const_clip("Assets/sound/keep.wav", 0.2));
        }
        let shared_click = Arc::new(vec![1u8, 2, 3, 4]);
        let shared_keep = Arc::new(vec![5u8, 6, 7, 8]);
        {
            let mut intern = engine.raw_bytes_intern.lock().unwrap();
            intern.insert("Assets/sound/click.wav".into(), &shared_click);
            intern.insert("assets/sound/click.wav".into(), &shared_click);
            intern.insert("Assets/sound/keep.wav".into(), &shared_keep);
        }

        // 用大写 Assets/ + 反斜杠触发失效：应将 Assets/、assets/、无前缀全部清空，保留 keep.wav
        engine.invalidate_cache("./Assets\\sound/click.wav");
        {
            let cache = engine.clip_cache.lock().unwrap();
            assert_eq!(cache.entries.len(), 1);
            assert!(cache.entries.contains_key("Assets/sound/keep.wav"));
        }
        {
            let ui_clips = engine.ui_clips.lock().unwrap();
            assert_eq!(ui_clips.len(), 1);
            assert!(ui_clips.contains_key("Assets/sound/keep.wav"));
        }
        assert_eq!(engine.raw_bytes_live_count(), 1);

        // 再用无前缀失效剩余的 Assets/sound/keep.wav
        engine.invalidate_cache("sound/keep.wav");
        assert_eq!(engine.clip_cache_stats().0, 0);
        assert!(engine.ui_clips.lock().unwrap().is_empty());
        assert_eq!(engine.raw_bytes_live_count(), 0);
    }
}
