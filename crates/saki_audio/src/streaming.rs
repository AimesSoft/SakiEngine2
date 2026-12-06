//! 基于 `symphonia` 的双路径音频加载与后台流式解码器。
//!
//! - 短音频（解码后立体声 `f32` PCM ≤ 4 MiB，约 10.9 秒 @ 48 kHz）一次性解码为 `DecodedClip`；
//! - 长音频（BGM / 环境音 / 长语音）优先直接持有文件 / `.sakipak` 有界切片流句柄（零整文件堆拷贝），
//!   仅在压缩封包条目或纯内存仓库下回退共享字节；由独立后台解码线程增量解码并在线重采样后写入
//!   有界无锁环形缓冲区（约 2.0 秒立体声 `f32` ≈ 768 KB）。
//! - 在 `wasm32` 目标下无 OS 线程，自动退化为按需分包增量解码，同样绝不全量常驻 PCM。

use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Condvar, Mutex};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use anyhow::{Result, anyhow};
use saki_assets::{AssetStream, AssetStreamHandle};
use symphonia::core::audio::{SampleBuffer, SignalSpec};
use symphonia::core::codecs::{CODEC_TYPE_NULL, Decoder, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use crate::DecodedClip;
use crate::resampler::StreamingResampler;
#[cfg(not(target_arch = "wasm32"))]
use crate::ring_buffer::AudioRingBuffer;

/// 短音频与流式音频的 PCM 字节阈值（4 MiB 立体声 `f32` ≈ 10.9 秒 @ 48 kHz）。
pub(crate) const SHORT_CLIP_MAX_PCM_BYTES: usize = 4 * 1024 * 1024;

/// 环形缓冲时长（秒），48 kHz 立体声 `f32` 下约为 768 KB。
#[cfg(not(target_arch = "wasm32"))]
const STREAM_RING_SECONDS: usize = 2;

/// 将 `saki_assets::AssetStream` 零拷贝适配为 `symphonia::core::io::MediaSource`。
struct AssetMediaSource(AssetStream);

impl Read for AssetMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

impl Seek for AssetMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}

impl MediaSource for AssetMediaSource {
    fn is_seekable(&self) -> bool {
        self.0.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.0.byte_len()
    }
}

/// 根据音频文件魔数嗅探真实容器扩展名（兼容 Web 转译后以原始 `.mp3`/`.wav` 逻辑路径存储 OGG Vorbis 字节，以及 `.m4a` ISO BMFF AAC-LC 容器）。
pub(crate) fn sniff_audio_extension(bytes: &[u8]) -> Option<&'static str> {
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

fn sniff_stream_head(stream: &mut AssetStream) -> Option<&'static str> {
    let mut head = [0u8; 16];
    let mut filled = 0usize;
    while filled < head.len() {
        match stream.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => break,
        }
    }
    let _ = stream.seek(SeekFrom::Start(0));
    sniff_audio_extension(&head[..filled])
}

fn open_format_and_decoder(
    path: &str,
    source: &AssetStreamHandle,
    initial_stream: Option<AssetStream>,
) -> Result<(
    Box<dyn FormatReader>,
    Box<dyn Decoder>,
    u32,
    u32,
    usize,
    Option<TimeBase>,
    Option<u64>,
)> {
    let mut first_stream = match initial_stream {
        Some(s) => s,
        None => source
            .open()
            .map_err(|e| anyhow!("打开音频流失败 {path}: {e}"))?,
    };
    let mut hint = Hint::new();
    if let Some(sniffed) = sniff_stream_head(&mut first_stream) {
        hint.with_extension(sniffed);
    } else if let Some(ext) = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
    {
        hint.with_extension(ext);
    }

    let probe_stream = |h: &Hint, stream: AssetStream| {
        let mss = MediaSourceStream::new(Box::new(AssetMediaSource(stream)), Default::default());
        symphonia::default::get_probe().format(
            h,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
    };
    let probed = probe_stream(&hint, first_stream)
        .or_else(|_| {
            let retry_stream = source
                .open()
                .map_err(|e| SymphoniaError::IoError(std::io::Error::other(e.to_string())))?;
            probe_stream(&Hint::new(), retry_stream)
        })
        .map_err(|e| anyhow!("探测音频格式失败 {path}: {e}"))?;
    let format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| anyhow!("未找到可用音轨: {path}"))?;
    let track_id = track.id;
    let src_rate = track.codec_params.sample_rate.unwrap_or(44_100).max(1);
    let src_channels = track
        .codec_params
        .channels
        .map(|c| c.count())
        .unwrap_or(2)
        .max(1);
    let time_base = track.codec_params.time_base;
    let n_frames = track.codec_params.n_frames;
    let decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| anyhow!("初始化音频解码器失败 {path}: {e}"))?;
    Ok((
        format,
        decoder,
        track_id,
        src_rate,
        src_channels,
        time_base,
        n_frames,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PacketResult {
    Produced,
    Eof,
}

/// 增量音频解码器：按包解码并在线重采样，不保留历史 PCM。
pub(crate) struct StreamDecoder {
    path: String,
    source: AssetStreamHandle,
    target_rate: u32,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    src_rate: u32,
    src_channels: usize,
    time_base: Option<TimeBase>,
    estimated_total_frames: Option<u64>,
    resampler: StreamingResampler,
    skip_src_frames: u64,
    decoded_dst_frames_this_pass: u64,
    started_from_zero: bool,
    sample_buf: Option<(SampleBuffer<f32>, SignalSpec, usize)>,
}

impl StreamDecoder {
    pub(crate) fn open(path: &str, source: AssetStreamHandle, target_rate: u32) -> Result<Self> {
        Self::open_internal(path, source, None, target_rate)
    }

    pub(crate) fn open_with_stream(
        path: &str,
        stream: AssetStream,
        target_rate: u32,
    ) -> Result<Self> {
        let source = stream.reopen_handle();
        Self::open_internal(path, source, Some(stream), target_rate)
    }

    fn open_internal(
        path: &str,
        source: AssetStreamHandle,
        initial_stream: Option<AssetStream>,
        target_rate: u32,
    ) -> Result<Self> {
        let rate = target_rate.max(1);
        let (format, decoder, track_id, src_rate, src_channels, time_base, n_frames) =
            open_format_and_decoder(path, &source, initial_stream)?;
        let estimated_total_frames = n_frames.map(|nf| {
            ((nf as f64 / src_rate as f64) * rate as f64)
                .round()
                .max(1.0) as u64
        });
        Ok(Self {
            path: path.to_string(),
            source,
            target_rate: rate,
            format,
            decoder,
            track_id,
            src_rate,
            src_channels,
            time_base,
            estimated_total_frames,
            resampler: StreamingResampler::new(src_rate, rate),
            skip_src_frames: 0,
            decoded_dst_frames_this_pass: 0,
            started_from_zero: true,
            sample_buf: None,
        })
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn target_rate(&self) -> u32 {
        self.target_rate
    }

    pub(crate) fn estimated_total_frames(&self) -> Option<u64> {
        self.estimated_total_frames
    }

    pub(crate) fn estimated_duration_secs(&self) -> Option<f64> {
        self.estimated_total_frames
            .map(|f| f as f64 / self.target_rate.max(1) as f64)
    }

    #[cfg(test)]
    pub(crate) fn clear_estimated_total_frames_for_test(&mut self) {
        self.estimated_total_frames = None;
    }

    pub(crate) fn rewind_to_start(&mut self) -> Result<()> {
        let (format, decoder, track_id, src_rate, src_channels, time_base, _) =
            open_format_and_decoder(&self.path, &self.source, None)?;
        self.format = format;
        self.decoder = decoder;
        self.track_id = track_id;
        self.src_rate = src_rate;
        self.src_channels = src_channels;
        self.time_base = time_base;
        self.resampler = StreamingResampler::new(src_rate, self.target_rate);
        self.skip_src_frames = 0;
        self.decoded_dst_frames_this_pass = 0;
        self.started_from_zero = true;
        Ok(())
    }

    pub(crate) fn seek_to_secs(&mut self, secs: f64) -> Result<()> {
        let clamped = secs.max(0.0);
        if clamped <= 0.0001 {
            return self.rewind_to_start();
        }

        let whole = clamped.floor() as u64;
        let frac = (clamped - whole as f64).clamp(0.0, 0.999_999_999);
        let target_time = Time::new(whole, frac);

        match self.format.seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: target_time,
                track_id: Some(self.track_id),
            },
        ) {
            Ok(seeked) => {
                self.decoder.reset();
                self.resampler.reset();
                self.started_from_zero = false;
                self.decoded_dst_frames_this_pass = 0;
                if seeked.required_ts > seeked.actual_ts {
                    if let Some(tb) = self.time_base {
                        let actual_t = tb.calc_time(seeked.actual_ts);
                        let req_t = tb.calc_time(seeked.required_ts);
                        let delta = (req_t.seconds as f64 + req_t.frac)
                            - (actual_t.seconds as f64 + actual_t.frac);
                        self.skip_src_frames =
                            (delta.max(0.0) * self.src_rate as f64).round() as u64;
                    } else {
                        self.skip_src_frames = seeked.required_ts - seeked.actual_ts;
                    }
                } else {
                    self.skip_src_frames = 0;
                }
                Ok(())
            }
            Err(_) => {
                // 容器不支持快速 seek（如部分无索引 VBR 流）：回退到从头解码并丢弃前置帧（零 PCM 累积）
                self.rewind_to_start()?;
                self.started_from_zero = false;
                self.skip_src_frames = (clamped * self.src_rate as f64).round() as u64;
                Ok(())
            }
        }
    }

    fn decode_next_packet_into(&mut self, out: &mut Vec<f32>) -> PacketResult {
        let packet = match self.format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => {
                let before = out.len();
                self.resampler.finish(out);
                self.decoded_dst_frames_this_pass += ((out.len() - before) / 2) as u64;
                return PacketResult::Eof;
            }
            Err(SymphoniaError::ResetRequired) => {
                self.decoder.reset();
                return PacketResult::Produced;
            }
            Err(_) => {
                let before = out.len();
                self.resampler.finish(out);
                self.decoded_dst_frames_this_pass += ((out.len() - before) / 2) as u64;
                return PacketResult::Eof;
            }
        };

        if packet.track_id() != self.track_id {
            return PacketResult::Produced;
        }

        let decoded = match self.decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymphoniaError::DecodeError(_)) => return PacketResult::Produced,
            Err(_) => {
                let before = out.len();
                self.resampler.finish(out);
                self.decoded_dst_frames_this_pass += ((out.len() - before) / 2) as u64;
                return PacketResult::Eof;
            }
        };

        let spec = *decoded.spec();
        if spec.rate > 0 {
            self.src_rate = spec.rate;
        }
        self.src_channels = spec.channels.count().max(1);
        let cap = decoded.capacity();

        let need_realloc = match &self.sample_buf {
            Some((_, prev_spec, prev_cap)) => *prev_spec != spec || *prev_cap < cap,
            None => true,
        };
        if need_realloc {
            self.sample_buf = Some((SampleBuffer::<f32>::new(cap as u64, spec), spec, cap));
        }
        let (sbuf, _, _) = self.sample_buf.as_mut().expect("sample_buf initialized");
        sbuf.copy_interleaved_ref(decoded);
        let samples = sbuf.samples();
        let pkt_frames = samples.len() / self.src_channels;
        if pkt_frames == 0 {
            return PacketResult::Produced;
        }

        let slice = if self.skip_src_frames >= pkt_frames as u64 {
            self.skip_src_frames -= pkt_frames as u64;
            return PacketResult::Produced;
        } else if self.skip_src_frames > 0 {
            let skip_samples = (self.skip_src_frames as usize) * self.src_channels;
            self.skip_src_frames = 0;
            &samples[skip_samples..]
        } else {
            samples
        };

        let before = out.len();
        self.resampler
            .push_interleaved(slice, self.src_channels, self.src_rate, out);
        self.decoded_dst_frames_this_pass += ((out.len() - before) / 2) as u64;
        PacketResult::Produced
    }
}

/// 音频双路径分流结果：短音频直接返回完整 `DecodedClip`，长音频返回就绪的 `StreamDecoder`。
pub(crate) enum LoadedAudio {
    Short(DecodedClip),
    Stream(StreamDecoder),
}

/// 智能分流加载：
/// 1. 若容器头元数据预估解码后立体声 `f32` PCM 超过 `max_short_pcm_bytes`，立刻走流式路径（0 浪费）；
/// 2. 否则边解码边计量，一旦超过阈值立即中止并丢弃临时缓冲、回绕切换为流式路径；
/// 3. 未超阈值到达 EOF 则返回 `DecodedClip`（适合高频短音效进入 LRU 缓存）。
pub(crate) fn load_audio_dual_path(
    path: &str,
    stream: AssetStream,
    target_rate: u32,
    max_short_pcm_bytes: usize,
) -> Result<LoadedAudio> {
    let decoder = StreamDecoder::open_with_stream(path, stream, target_rate)?;
    load_audio_from_decoder(decoder, max_short_pcm_bytes)
}

pub(crate) fn load_audio_from_decoder(
    mut decoder: StreamDecoder,
    max_short_pcm_bytes: usize,
) -> Result<LoadedAudio> {
    let target_rate = decoder.target_rate();

    if let Some(est_frames) = decoder.estimated_total_frames() {
        let est_pcm_bytes = (est_frames as usize)
            .saturating_mul(2)
            .saturating_mul(std::mem::size_of::<f32>());
        if est_pcm_bytes > max_short_pcm_bytes {
            return Ok(LoadedAudio::Stream(decoder));
        }
    }

    let mut samples: Vec<f32> = Vec::new();
    loop {
        match decoder.decode_next_packet_into(&mut samples) {
            PacketResult::Produced => {
                let pcm_bytes = samples.len().saturating_mul(std::mem::size_of::<f32>());
                if pcm_bytes > max_short_pcm_bytes {
                    drop(samples);
                    decoder.rewind_to_start()?;
                    return Ok(LoadedAudio::Stream(decoder));
                }
            }
            PacketResult::Eof => {
                let pcm_bytes = samples.len().saturating_mul(std::mem::size_of::<f32>());
                if pcm_bytes > max_short_pcm_bytes {
                    drop(samples);
                    decoder.rewind_to_start()?;
                    return Ok(LoadedAudio::Stream(decoder));
                }
                let path = decoder.path().to_string();
                return Ok(LoadedAudio::Short(DecodedClip {
                    samples: Arc::new(samples),
                    sample_rate: target_rate,
                    path,
                }));
            }
        }
    }
}

/// 一次性完整解码为 `DecodedClip`（保留公开 API `decode_audio_bytes` 语义）。
pub(crate) fn decode_full_clip(path: &str, bytes: &[u8], target_rate: u32) -> Result<DecodedClip> {
    let mut decoder =
        StreamDecoder::open_with_stream(path, AssetStream::from_bytes(bytes.to_vec()), target_rate)?;
    let mut samples = Vec::new();
    if let Some(est_frames) = decoder.estimated_total_frames() {
        let est_samples = (est_frames as usize).saturating_mul(2);
        // 避免受损文件头宣称超大帧数导致 OOM
        if est_samples <= 32 * 1024 * 1024 {
            samples.reserve(est_samples);
        }
    }
    while decoder.decode_next_packet_into(&mut samples) == PacketResult::Produced {}
    Ok(DecodedClip {
        samples: Arc::new(samples),
        sample_rate: target_rate,
        path: path.to_string(),
    })
}

/// 流式消费单帧结果。
pub(crate) enum StreamFrame {
    Sample(f32, f32),
    /// 解码线程正在 seek 或补充缓冲，输出静音但不推进位置且不结束音轨。
    #[cfg(not(target_arch = "wasm32"))]
    Buffering,
    /// 非循环音轨已真正播完。
    Eof,
}

// ============================================================================
// 原生平台：独立后台解码线程 + 有界无锁环形缓冲区
// ============================================================================

#[cfg(not(target_arch = "wasm32"))]
struct StreamShared {
    ring: AudioRingBuffer,
    stop: AtomicBool,
    eof: AtomicBool,
    total_frames: AtomicU64,
    seek_gen: AtomicU64,
    acked_gen: AtomicU64,
    seek_target_bits: AtomicU64,
    wake_lock: Mutex<()>,
    wake_cv: Condvar,
}

#[cfg(not(target_arch = "wasm32"))]
impl StreamShared {
    fn new(sample_rate: u32, estimated_total_frames: Option<u64>, initial_acked_gen: u64) -> Self {
        let cap_frames = (sample_rate as usize)
            .saturating_mul(STREAM_RING_SECONDS)
            .clamp(4_096, 384_000);
        Self {
            ring: AudioRingBuffer::new(cap_frames),
            stop: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            total_frames: AtomicU64::new(estimated_total_frames.unwrap_or(0)),
            seek_gen: AtomicU64::new(0),
            acked_gen: AtomicU64::new(initial_acked_gen),
            seek_target_bits: AtomicU64::new(0.0f64.to_bits()),
            wake_lock: Mutex::new(()),
            wake_cv: Condvar::new(),
        }
    }

    /// 供实时音频回调调用：绝不阻塞地唤醒解码线程。
    fn wake_nonblocking(&self) {
        if let Ok(_guard) = self.wake_lock.try_lock() {
            self.wake_cv.notify_one();
        } else {
            self.wake_cv.notify_one();
        }
    }

    /// 供控制线程（seek / stop）调用：同步拿锁唤醒解码线程，零丢失通知。
    fn wake_blocking(&self) {
        let _guard = self.wake_lock.lock();
        self.wake_cv.notify_one();
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct ActiveThreadGuard(Arc<AtomicUsize>);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for ActiveThreadGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct StreamingTrack {
    path: String,
    sample_rate: u32,
    shared: Arc<StreamShared>,
    cursor_frame: u64,
    current_gen: u64,
    low_water_frames: usize,
    notify_countdown: u32,
}

#[cfg(not(target_arch = "wasm32"))]
impl StreamingTrack {
    /// 将已打开并完成首段预填的 `StreamDecoder` 封装为 `StreamingTrack`，并返回驱动句柄，
    /// 由调用方当前后台线程直接执行 `StreamingProducer::run()`（无需二次 spawn）。
    pub(crate) fn prepare_with_decoder(
        mut decoder: StreamDecoder,
        start_secs: f64,
        looping: bool,
        active_threads: Arc<AtomicUsize>,
    ) -> (Self, StreamingProducer) {
        let path = decoder.path().to_string();
        let sample_rate = decoder.target_rate();
        let est_total = decoder.estimated_total_frames();

        let mut effective_start = start_secs.max(0.0);
        if let Some(total) = est_total {
            if total > 0 {
                let max_secs = (total.saturating_sub(1)) as f64 / sample_rate as f64;
                if effective_start > max_secs {
                    effective_start = max_secs;
                }
            }
        }
        let cursor_frame = (effective_start * sample_rate as f64).round() as u64;

        let shared = Arc::new(StreamShared::new(sample_rate, est_total, 0));
        if effective_start > 0.0001 {
            let _ = decoder.seek_to_secs(effective_start);
        }

        let mut pending = Vec::new();
        let mut pending_offset = 0usize;
        let prefill_target = (sample_rate as usize / 4).min(shared.ring.capacity_frames() / 2);
        prefill_ring(
            &mut decoder,
            &shared,
            looping,
            &mut pending,
            &mut pending_offset,
            prefill_target,
            0,
        );

        let low_water_frames = shared.ring.capacity_frames() / 2;
        active_threads.fetch_add(1, Ordering::AcqRel);

        let track = Self {
            path,
            sample_rate,
            shared: Arc::clone(&shared),
            cursor_frame,
            current_gen: 0,
            low_water_frames,
            notify_countdown: 0,
        };
        let producer = StreamingProducer {
            decoder: Some(decoder),
            deferred_open: None,
            shared,
            looping,
            cur_gen: 0,
            pending,
            pending_offset,
            _guard: ActiveThreadGuard(active_threads),
        };
        (track, producer)
    }

    /// 供队列切轨在音频回调中零阻塞启动：不在调用线程做解码或探测，将打开与解码交给独立后台线程。
    pub(crate) fn spawn_deferred(
        path: String,
        source: AssetStreamHandle,
        sample_rate: u32,
        start_secs: f64,
        looping: bool,
        estimated_duration_secs: Option<f64>,
        active_threads: Arc<AtomicUsize>,
    ) -> Self {
        let rate = sample_rate.max(1);
        let est_total = estimated_duration_secs.map(|d| (d * rate as f64).round() as u64);
        let effective_start = start_secs.max(0.0);
        let cursor_frame = (effective_start * rate as f64).round() as u64;
        // acked_gen 初始化为 u64::MAX，待后台线程完成打开+首段预填后置为 0，期间消费者输出静音
        let shared = Arc::new(StreamShared::new(rate, est_total, u64::MAX));
        let low_water_frames = shared.ring.capacity_frames() / 2;
        active_threads.fetch_add(1, Ordering::AcqRel);

        let producer = StreamingProducer {
            decoder: None,
            deferred_open: Some(DeferredOpen {
                path: path.clone(),
                source,
                target_rate: rate,
                start_secs: effective_start,
            }),
            shared: Arc::clone(&shared),
            looping,
            cur_gen: 0,
            pending: Vec::new(),
            pending_offset: 0,
            _guard: ActiveThreadGuard(active_threads),
        };
        let _ = std::thread::Builder::new()
            .name("saki-audio-stream".into())
            .spawn(move || producer.run());

        Self {
            path,
            sample_rate: rate,
            shared,
            cursor_frame,
            current_gen: 0,
            low_water_frames,
            notify_countdown: 0,
        }
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) fn position_secs(&self) -> f64 {
        self.cursor_frame as f64 / self.sample_rate.max(1) as f64
    }

    pub(crate) fn duration_secs(&self) -> f64 {
        let total = self.shared.total_frames.load(Ordering::Acquire);
        total as f64 / self.sample_rate.max(1) as f64
    }

    pub(crate) fn seek_secs(&mut self, secs: f64) {
        let mut target = secs.max(0.0);
        let total = self.shared.total_frames.load(Ordering::Acquire);
        if total > 0 {
            let max_secs = (total.saturating_sub(1)) as f64 / self.sample_rate.max(1) as f64;
            if target > max_secs {
                target = max_secs;
            }
        }
        self.cursor_frame = (target * self.sample_rate as f64).round() as u64;
        self.shared
            .seek_target_bits
            .store(target.to_bits(), Ordering::Relaxed);
        let next_gen = self.shared.seek_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.current_gen = next_gen;
        self.notify_countdown = 0;
        self.shared.wake_blocking();
    }

    /// 音频回调无锁读取下一帧。
    pub(crate) fn next_frame(&mut self) -> StreamFrame {
        if self.shared.acked_gen.load(Ordering::Acquire) != self.current_gen {
            return StreamFrame::Buffering;
        }
        if let Some(((l, r), wrapped)) = self.shared.ring.pop_frame() {
            if wrapped {
                self.cursor_frame = 0;
            }
            self.cursor_frame = self.cursor_frame.saturating_add(1);
            let avail = self.shared.ring.available_frames();
            if avail <= self.low_water_frames {
                if self.notify_countdown == 0 {
                    self.shared.wake_nonblocking();
                    self.notify_countdown = 1024;
                } else {
                    self.notify_countdown -= 1;
                }
            } else {
                self.notify_countdown = 0;
            }
            StreamFrame::Sample(l, r)
        } else if self.shared.eof.load(Ordering::Acquire) {
            StreamFrame::Eof
        } else {
            if self.notify_countdown == 0 {
                self.shared.wake_nonblocking();
                self.notify_countdown = 256;
            } else {
                self.notify_countdown -= 1;
            }
            StreamFrame::Buffering
        }
    }

    #[cfg(test)]
    pub(crate) fn buffered_frames(&self) -> usize {
        self.shared.ring.available_frames()
    }

    #[cfg(test)]
    pub(crate) fn ring_capacity_frames(&self) -> usize {
        self.shared.ring.capacity_frames()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for StreamingTrack {
    fn drop(&mut self) {
        // 绝不在 Drop 里 join（可能在 cpal 实时音频回调中触发 Drop），仅无阻塞唤醒解码线程立刻退出。
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake_nonblocking();
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct DeferredOpen {
    path: String,
    source: AssetStreamHandle,
    target_rate: u32,
    start_secs: f64,
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct StreamingProducer {
    decoder: Option<StreamDecoder>,
    deferred_open: Option<DeferredOpen>,
    shared: Arc<StreamShared>,
    looping: bool,
    cur_gen: u64,
    pending: Vec<f32>,
    pending_offset: usize,
    _guard: ActiveThreadGuard,
}

#[cfg(not(target_arch = "wasm32"))]
impl StreamingProducer {
    /// 当轨道在推入 `MixerState` 前已被新指令淘汰时调用：释放资源并立刻归还线程计数。
    pub(crate) fn abort(self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake_nonblocking();
    }

    pub(crate) fn run(mut self) {
        let mut decoder = match self.decoder.take() {
            Some(d) => d,
            None => {
                let Some(def) = self.deferred_open.take() else {
                    self.shared.eof.store(true, Ordering::Release);
                    self.shared.acked_gen.store(0, Ordering::Release);
                    return;
                };
                if self.shared.stop.load(Ordering::Acquire) {
                    return;
                }
                let Ok(mut d) = StreamDecoder::open(&def.path, def.source, def.target_rate) else {
                    self.shared.eof.store(true, Ordering::Release);
                    self.shared.acked_gen.store(0, Ordering::Release);
                    return;
                };
                if let Some(est) = d.estimated_total_frames() {
                    self.shared.total_frames.store(est, Ordering::Release);
                }
                if def.start_secs > 0.0001 {
                    let _ = d.seek_to_secs(def.start_secs);
                }
                let prefill =
                    (d.target_rate() as usize / 4).min(self.shared.ring.capacity_frames() / 2);
                prefill_ring(
                    &mut d,
                    &self.shared,
                    self.looping,
                    &mut self.pending,
                    &mut self.pending_offset,
                    prefill,
                    0,
                );
                self.shared.acked_gen.store(0, Ordering::Release);
                d
            }
        };

        loop {
            if self.shared.stop.load(Ordering::Acquire) {
                break;
            }

            // 1. 响应 seek 请求
            let req_gen = self.shared.seek_gen.load(Ordering::Acquire);
            if req_gen != self.cur_gen {
                let target_secs =
                    f64::from_bits(self.shared.seek_target_bits.load(Ordering::Relaxed));
                self.shared.ring.reset_exclusive();
                self.shared.eof.store(false, Ordering::Release);
                self.pending.clear();
                self.pending_offset = 0;

                if decoder.seek_to_secs(target_secs).is_err() {
                    let _ = decoder.rewind_to_start();
                }

                let prefill = (decoder.target_rate() as usize / 8)
                    .min(self.shared.ring.capacity_frames() / 2);
                prefill_ring(
                    &mut decoder,
                    &self.shared,
                    self.looping,
                    &mut self.pending,
                    &mut self.pending_offset,
                    prefill,
                    req_gen,
                );

                self.cur_gen = req_gen;
                self.shared.acked_gen.store(self.cur_gen, Ordering::Release);
                continue;
            }

            // 2. 先刷完上一包未写完的剩余样本
            if self.pending_offset < self.pending.len() {
                let pushed = self.shared.ring.push_frames(&self.pending[self.pending_offset..]);
                self.pending_offset += pushed * 2;
                if self.pending_offset >= self.pending.len() {
                    self.pending.clear();
                    self.pending_offset = 0;
                } else {
                    wait_for_space_or_signal(&self.shared, self.cur_gen, 256);
                    continue;
                }
            }

            // 3. 非循环流到达 EOF 后静默休眠，等待消费完成 Drop(stop) 或用户再次 seek
            if self.shared.eof.load(Ordering::Acquire) {
                wait_until_stop_or_seek(&self.shared, self.cur_gen);
                continue;
            }

            // 4. 环形缓冲接近满载时休眠等待消费者拉取
            if self.shared.ring.free_frames() < 512 {
                wait_for_space_or_signal(&self.shared, self.cur_gen, 512);
                continue;
            }

            // 5. 增量解码下一包
            self.pending.clear();
            self.pending_offset = 0;
            match decoder.decode_next_packet_into(&mut self.pending) {
                PacketResult::Produced => {
                    if !self.pending.is_empty() {
                        let pushed = self.shared.ring.push_frames(&self.pending);
                        self.pending_offset = pushed * 2;
                        if self.pending_offset >= self.pending.len() {
                            self.pending.clear();
                            self.pending_offset = 0;
                        }
                    }
                }
                PacketResult::Eof => {
                    // 将 EOF 刷出的末尾重采样帧全部推入环形缓冲
                    while self.pending_offset < self.pending.len() {
                        if self.shared.stop.load(Ordering::Acquire)
                            || self.shared.seek_gen.load(Ordering::Acquire) != self.cur_gen
                        {
                            break;
                        }
                        let pushed =
                            self.shared.ring.push_frames(&self.pending[self.pending_offset..]);
                        self.pending_offset += pushed * 2;
                        if self.pending_offset < self.pending.len() {
                            wait_for_space_or_signal(&self.shared, self.cur_gen, 64);
                        }
                    }
                    self.pending.clear();
                    self.pending_offset = 0;

                    if self.shared.stop.load(Ordering::Acquire)
                        || self.shared.seek_gen.load(Ordering::Acquire) != self.cur_gen
                    {
                        continue;
                    }

                    if decoder.started_from_zero && decoder.decoded_dst_frames_this_pass > 0 {
                        self.shared
                            .total_frames
                            .store(decoder.decoded_dst_frames_this_pass, Ordering::Release);
                    }

                    if self.looping {
                        if decoder.started_from_zero && decoder.decoded_dst_frames_this_pass == 0 {
                            self.shared.eof.store(true, Ordering::Release);
                            continue;
                        }
                        self.shared.ring.mark_loop_wrap_at_write_pos();
                        if decoder.rewind_to_start().is_err() {
                            self.shared.eof.store(true, Ordering::Release);
                        }
                    } else {
                        self.shared.eof.store(true, Ordering::Release);
                    }
                }
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn prefill_ring(
    decoder: &mut StreamDecoder,
    shared: &StreamShared,
    looping: bool,
    pending: &mut Vec<f32>,
    pending_offset: &mut usize,
    target_frames: usize,
    expected_gen: u64,
) {
    let mut filled = 0usize;
    while filled < target_frames {
        if shared.stop.load(Ordering::Acquire)
            || shared.seek_gen.load(Ordering::Acquire) != expected_gen
        {
            return;
        }
        if shared.ring.free_frames() == 0 {
            return;
        }
        pending.clear();
        *pending_offset = 0;
        match decoder.decode_next_packet_into(pending) {
            PacketResult::Produced => {
                if !pending.is_empty() {
                    let pushed = shared.ring.push_frames(pending);
                    filled += pushed;
                    *pending_offset = pushed * 2;
                    if *pending_offset >= pending.len() {
                        pending.clear();
                        *pending_offset = 0;
                    } else {
                        return;
                    }
                }
            }
            PacketResult::Eof => {
                if !pending.is_empty() {
                    let pushed = shared.ring.push_frames(pending);
                    filled += pushed;
                    *pending_offset = pushed * 2;
                    if *pending_offset >= pending.len() {
                        pending.clear();
                        *pending_offset = 0;
                    } else {
                        return;
                    }
                }
                if decoder.started_from_zero && decoder.decoded_dst_frames_this_pass > 0 {
                    shared
                        .total_frames
                        .store(decoder.decoded_dst_frames_this_pass, Ordering::Release);
                }
                if looping {
                    if decoder.started_from_zero && decoder.decoded_dst_frames_this_pass == 0 {
                        shared.eof.store(true, Ordering::Release);
                        return;
                    }
                    shared.ring.mark_loop_wrap_at_write_pos();
                    if decoder.rewind_to_start().is_err() {
                        shared.eof.store(true, Ordering::Release);
                        return;
                    }
                } else {
                    shared.eof.store(true, Ordering::Release);
                    return;
                }
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn wait_for_space_or_signal(shared: &StreamShared, cur_gen: u64, min_free: usize) {
    let Ok(guard) = shared.wake_lock.lock() else {
        return;
    };
    if shared.stop.load(Ordering::Acquire)
        || shared.seek_gen.load(Ordering::Acquire) != cur_gen
        || shared.ring.free_frames() >= min_free
    {
        return;
    }
    let _ = shared
        .wake_cv
        .wait_timeout(guard, Duration::from_millis(15));
}

#[cfg(not(target_arch = "wasm32"))]
fn wait_until_stop_or_seek(shared: &StreamShared, cur_gen: u64) {
    let Ok(guard) = shared.wake_lock.lock() else {
        return;
    };
    if shared.stop.load(Ordering::Acquire) || shared.seek_gen.load(Ordering::Acquire) != cur_gen {
        return;
    }
    let _ = shared
        .wake_cv
        .wait_timeout(guard, Duration::from_millis(25));
}

// ============================================================================
// WASM 目标：单线程按需分包增量流式解码（同样绝不全量常驻 PCM）
// ============================================================================

#[cfg(target_arch = "wasm32")]
pub(crate) struct StreamingTrack {
    decoder: StreamDecoder,
    looping: bool,
    eof: bool,
    cursor_frame: u64,
    total_frames: u64,
    buf: Vec<f32>,
    buf_offset: usize,
    wrap_at_offset: Option<usize>,
}

#[cfg(target_arch = "wasm32")]
impl StreamingTrack {
    pub(crate) fn new_inline(
        mut decoder: StreamDecoder,
        start_secs: f64,
        looping: bool,
    ) -> Self {
        let rate = decoder.target_rate();
        let total_frames = decoder.estimated_total_frames().unwrap_or(0);
        let mut effective_start = start_secs.max(0.0);
        if total_frames > 0 {
            let max_secs = (total_frames.saturating_sub(1)) as f64 / rate as f64;
            if effective_start > max_secs {
                effective_start = max_secs;
            }
        }
        if effective_start > 0.0001 {
            let _ = decoder.seek_to_secs(effective_start);
        }
        Self {
            decoder,
            looping,
            eof: false,
            cursor_frame: (effective_start * rate as f64).round() as u64,
            total_frames,
            buf: Vec::new(),
            buf_offset: 0,
            wrap_at_offset: None,
        }
    }

    pub(crate) fn path(&self) -> &str {
        self.decoder.path()
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.decoder.target_rate()
    }

    pub(crate) fn position_secs(&self) -> f64 {
        self.cursor_frame as f64 / self.sample_rate().max(1) as f64
    }

    pub(crate) fn duration_secs(&self) -> f64 {
        self.total_frames as f64 / self.sample_rate().max(1) as f64
    }

    pub(crate) fn seek_secs(&mut self, secs: f64) {
        let mut target = secs.max(0.0);
        if self.total_frames > 0 {
            let max_secs =
                (self.total_frames.saturating_sub(1)) as f64 / self.sample_rate().max(1) as f64;
            if target > max_secs {
                target = max_secs;
            }
        }
        self.cursor_frame = (target * self.sample_rate() as f64).round() as u64;
        self.buf.clear();
        self.buf_offset = 0;
        self.wrap_at_offset = None;
        self.eof = false;
        let _ = self.decoder.seek_to_secs(target);
    }

    pub(crate) fn next_frame(&mut self) -> StreamFrame {
        while self.buf_offset + 1 >= self.buf.len() {
            if self.eof {
                return StreamFrame::Eof;
            }
            self.buf.clear();
            self.buf_offset = 0;
            self.wrap_at_offset = None;
            match self.decoder.decode_next_packet_into(&mut self.buf) {
                PacketResult::Produced => {}
                PacketResult::Eof => {
                    if self.decoder.started_from_zero
                        && self.decoder.decoded_dst_frames_this_pass > 0
                    {
                        self.total_frames = self.decoder.decoded_dst_frames_this_pass;
                    }
                    if self.looping {
                        if self.decoder.started_from_zero
                            && self.decoder.decoded_dst_frames_this_pass == 0
                        {
                            self.eof = true;
                            break;
                        }
                        if self.buf.is_empty() {
                            self.cursor_frame = 0;
                        } else {
                            self.wrap_at_offset = Some(self.buf.len());
                        }
                        if self.decoder.rewind_to_start().is_err() {
                            self.eof = true;
                            break;
                        }
                    } else {
                        self.eof = true;
                        if self.buf.is_empty() {
                            return StreamFrame::Eof;
                        }
                        break;
                    }
                }
            }
        }

        if let Some(wrap_off) = self.wrap_at_offset {
            if self.buf_offset >= wrap_off {
                self.cursor_frame = 0;
                self.wrap_at_offset = None;
            }
        }
        if self.buf_offset + 1 < self.buf.len() {
            let l = self.buf[self.buf_offset];
            let r = self.buf[self.buf_offset + 1];
            self.buf_offset += 2;
            self.cursor_frame = self.cursor_frame.saturating_add(1);
            StreamFrame::Sample(l, r)
        } else {
            StreamFrame::Eof
        }
    }
}
