//! 视频播放适配层：通过 `VideoPlayer` Trait 封装 `liberika` (`erika` crate)。
//!
//! 桌面端启用 `video-liberika` feature 时直连 `erika` 并在后台专属工作线程中完成全部
//! 解码调度、硬件帧回读（D3D11VA / VideoToolbox → 系统内存）、平面整理、无缝循环
//! `seek(0)` preroll 以及短转场热备复用；渲染主线程取帧严格 O(1) 非阻塞。
//! WASM / 关闭该 feature 时自动切换为平台可替换的空实现，保持核心零强耦合。

#[cfg(any(test, all(feature = "video-liberika", not(target_arch = "wasm32"))))]
mod pool;
#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
mod worker;

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use std::path::Path;
#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use std::sync::Arc;
#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use std::sync::atomic::Ordering;
#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use std::time::{Duration, Instant};

use anyhow::Result;

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use worker::{SharedVideoState, WorkerCommand, WorkerHandle};

/// 视频色彩转换矩阵标准（BT.709 / BT.601）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoColorMatrix {
    #[default]
    Bt709,
    Bt601,
}

/// 视频色彩传递函数（用于判断是否需要应用 BT.1886 → sRGB 映射）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoColorTransfer {
    #[default]
    Srgb,
    Bt1886,
}

/// 视频帧色彩元数据，透传至渲染器用于精确还原 YCbCr 范围、矩阵与传递函数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoColorInfo {
    pub full_range: bool,
    pub matrix: VideoColorMatrix,
    pub transfer: VideoColorTransfer,
}

impl Default for VideoColorInfo {
    fn default() -> Self {
        Self {
            full_range: false,
            matrix: VideoColorMatrix::Bt709,
            transfer: VideoColorTransfer::Srgb,
        }
    }
}

/// 渲染器可直接消费的视频帧（NV12 平面纹理或 RGBA8）。
#[derive(Debug, Clone)]
pub enum VideoFrameData {
    Nv12 {
        width: u32,
        height: u32,
        luma: Vec<u8>,
        chroma: Vec<u8>,
        color_info: VideoColorInfo,
    },
    Rgba8 {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
}

impl VideoFrameData {
    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            VideoFrameData::Nv12 { width, height, .. }
            | VideoFrameData::Rgba8 { width, height, .. } => (*width, *height),
        }
    }
}

/// 视频伴音 PCM 切片，可送入 `saki_audio::AudioEngine::push_video_pcm`。
#[derive(Debug, Clone)]
pub struct VideoAudioChunk {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoStatus {
    #[default]
    Idle,
    Opening,
    Playing,
    Paused,
    Ended,
    Error,
}

#[derive(Debug, Clone, Copy)]
pub struct VideoOpenOptions {
    pub looping: bool,
    pub start_secs: f64,
    pub playback_rate: f64,
    pub muted: bool,
}

impl Default for VideoOpenOptions {
    fn default() -> Self {
        Self {
            looping: false,
            start_secs: 0.0,
            playback_rate: 1.0,
            muted: false,
        }
    }
}

pub trait VideoPlayer: Send {
    fn open(&mut self, uri: &str, looping: bool) -> Result<()>;
    fn open_with_options(&mut self, uri: &str, options: VideoOpenOptions) -> Result<()> {
        self.open(uri, options.looping)
    }
    fn pause(&mut self);
    fn resume(&mut self);
    fn stop(&mut self);
    fn seek(&mut self, _secs: f64) {}
    fn seek_secs(&mut self, secs: f64) {
        self.seek(secs);
    }
    fn set_looping(&mut self, _looping: bool) {}
    fn set_loop_start_secs(&mut self, _secs: f64) {}
    fn set_muted(&mut self, _muted: bool) {}
    fn set_playback_rate(&mut self, _rate: f32) {}
    fn position_secs(&self) -> f64 {
        0.0
    }
    fn duration_secs(&self) -> f64 {
        0.0
    }
    fn status(&self) -> VideoStatus;
    fn poll_video_frame(&mut self) -> Option<VideoFrameData>;
    fn poll_audio_chunks(&mut self) -> Vec<VideoAudioChunk>;

    /// 零拷贝借用最新已就绪的视频帧（向后兼容扩展，object-safe）。
    ///
    /// 仅在后台已产出新帧时返回 `Some(&VideoFrameData)`，同时将上一帧平面缓冲自动归还内部
    /// 复用池，彻底消除主线程每帧释放大块 `Vec<u8>` 的堆抖动与跨线程释放争用。
    fn poll_video_frame_ref(&mut self) -> Option<&VideoFrameData> {
        None
    }

    /// 将通过 `poll_video_frame()` 取出的帧缓冲显式归还给内部缓冲池复用（向后兼容扩展）。
    fn recycle_video_frame(&mut self, _frame: VideoFrameData) {}
}

/// 创建当前平台默认视频播放器。
pub fn create_default_video_player() -> Box<dyn VideoPlayer> {
    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    {
        Box::new(LiberikaVideoPlayer::new())
    }
    #[cfg(not(all(feature = "video-liberika", not(target_arch = "wasm32"))))]
    {
        Box::new(NullVideoPlayer::default())
    }
}

/// 在进程启动最早期（单线程阶段）为 `erika` 软件视频解码设置默认线程上限（4 线程）。
///
/// `erika v0.3.8` 未通过 `PlayerConfig`/`PlaybackSessionConfig` 暴露解码线程数 API，
/// 仅读取 `ERIKA_VIDEO_DECODE_THREADS`（未设置时 `0` 表示 FFmpeg 自动按 `核心数 + 1` 上限 16、
/// `libdav1d` 按 `1.5 × 核心数` 分配帧级解码线程，多核桌面机软解回退时每路解码器会多囤积数十 MB 参考帧）。
/// 若外部已设置 `ERIKA_VIDEO_DECODE_THREADS`，则完全尊重外部配置。
///
/// # Safety
/// 必须在 `main()` 最早期、尚未派生任何后台线程前调用，以满足 Rust 2024 `std::env::set_var` 线程安全约束。
pub unsafe fn configure_default_decode_threads_before_spawning_threads() {
    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    {
        if std::env::var_os(erika::ffmpeg::VIDEO_DECODE_THREADS_ENV).is_none() {
            // SAFETY: 调用方保证此时进程仍为单线程启动阶段。
            unsafe {
                std::env::set_var(erika::ffmpeg::VIDEO_DECODE_THREADS_ENV, "4");
            }
        }
    }
}

#[derive(Default)]
pub struct NullVideoPlayer {
    status: VideoStatus,
}

impl VideoPlayer for NullVideoPlayer {
    fn open(&mut self, _uri: &str, _looping: bool) -> Result<()> {
        self.status = VideoStatus::Ended;
        Ok(())
    }
    fn pause(&mut self) {}
    fn resume(&mut self) {}
    fn stop(&mut self) {
        self.status = VideoStatus::Idle;
    }
    fn status(&self) -> VideoStatus {
        self.status
    }
    fn poll_video_frame(&mut self) -> Option<VideoFrameData> {
        None
    }
    fn poll_audio_chunks(&mut self) -> Vec<VideoAudioChunk> {
        Vec::new()
    }
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
const WATCHDOG_POLL_GAP_RESET: Duration = Duration::from_secs(1);

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
const WATCHDOG_STALL_TIMEOUT: Duration = Duration::from_secs(4);

/// 前台活跃出帧停滞看门狗：
/// 仅在循环播放、非主动暂停且处于 `Playing` 态时监控连续前台轮询出帧；
/// 若两次轮询间隔超过 1.0s（如刚从后台/阻塞恢复），先重置缓冲期避免首帧误判；
/// 仅在连续前台轮询超过 4.0s 仍无新视频帧时触发后台自愈。
#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
#[derive(Debug, Default)]
struct FrameStallWatchdog {
    last_video_frame_at: Option<Instant>,
    last_poll_at: Option<Instant>,
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
impl FrameStallWatchdog {
    fn reset(&mut self, now: Instant) {
        self.last_video_frame_at = Some(now);
        self.last_poll_at = Some(now);
    }

    fn clear(&mut self) {
        self.last_video_frame_at = None;
        self.last_poll_at = None;
    }

    fn check_poll(&mut self, now: Instant, active: bool, got_frame: bool) -> bool {
        if !active {
            self.clear();
            return false;
        }
        if got_frame {
            self.last_video_frame_at = Some(now);
            self.last_poll_at = Some(now);
            return false;
        }
        if let Some(prev_poll) = self.last_poll_at {
            if now.saturating_duration_since(prev_poll) > WATCHDOG_POLL_GAP_RESET {
                // 刚从后台或长阻塞恢复：刷新计时起点，给予播放器恢复缓冲期
                self.last_video_frame_at = Some(now);
                self.last_poll_at = Some(now);
                return false;
            }
        }
        self.last_poll_at = Some(now);
        match self.last_video_frame_at {
            Some(last_frame) => now.saturating_duration_since(last_frame) >= WATCHDOG_STALL_TIMEOUT,
            None => {
                self.last_video_frame_at = Some(now);
                false
            }
        }
    }
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
pub struct LiberikaVideoPlayer {
    /// 主线程与后台解码/回读线程共享的 O(1) 状态与复用缓冲池。
    shared: Arc<SharedVideoState>,
    /// 懒启动的后台工作线程：仅在首次打开视频时创建，Drop 时优雅关停并释放全部解码器与缓冲。
    worker: Option<WorkerHandle>,
    /// 供 `poll_video_frame_ref()` 零拷贝借用的主线程展示槽，下次取新帧或停止时自动归还复用池。
    presented_frame: Option<VideoFrameData>,
    /// 单调递增会话代数，彻底隔离异步打开/停止后的旧事件与旧帧。
    session_gen: u64,
    looping: bool,
    loop_start_secs: f64,
    muted: bool,
    playback_rate: f64,
    current_uri: Option<String>,
    user_paused: bool,
    stall_watchdog: FrameStallWatchdog,
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
impl LiberikaVideoPlayer {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(SharedVideoState::new()),
            worker: None,
            presented_frame: None,
            session_gen: 0,
            looping: false,
            loop_start_secs: 0.0,
            muted: false,
            playback_rate: 1.0,
            current_uri: None,
            user_paused: false,
            stall_watchdog: FrameStallWatchdog::default(),
        }
    }

    fn ensure_worker(&mut self) -> &WorkerHandle {
        self.worker
            .get_or_insert_with(|| WorkerHandle::spawn(Arc::clone(&self.shared)))
    }

    fn send_command(&mut self, cmd: WorkerCommand) {
        if let Some(worker) = self.worker.as_ref() {
            let _ = worker.cmd_tx.send(cmd);
        }
    }

    fn next_session_gen(&mut self) -> u64 {
        self.session_gen = self.session_gen.wrapping_add(1).max(1);
        self.shared
            .latest_session_gen
            .store(self.session_gen, Ordering::Release);
        self.session_gen
    }

    fn recycle_presented_frame(&mut self) {
        if let Some(prev) = self.presented_frame.take() {
            if let Ok(mut io) = self.shared.io.lock() {
                io.frame_pool.recycle_frame(prev, true);
            }
        }
    }

    fn check_watchdog_and_trigger_recovery(&mut self, got_frame: bool) {
        let now = Instant::now();
        let status = self.status();
        let watchdog_active = self.looping && !self.user_paused && status == VideoStatus::Playing;
        if self
            .stall_watchdog
            .check_poll(now, watchdog_active, got_frame)
        {
            // 重置看门狗计时，防止异步重建期间每一帧都重复向后台灌入 Recover 命令
            self.stall_watchdog.reset(now);
            eprintln!(
                "[saki_video] 前台循环播放连续 {}s 未收到新视频帧，触发后台异步自愈重建",
                WATCHDOG_STALL_TIMEOUT.as_secs()
            );
            let target_secs = self.loop_start_secs;
            let session_gen = self.session_gen;
            self.send_command(WorkerCommand::Recover {
                session_gen,
                target_secs,
            });
        }
    }

    #[cfg(test)]
    fn sync_worker_for_test(&mut self) {
        if let Some(worker) = self.worker.as_ref() {
            let (tx, rx) = crossbeam_channel::bounded(1);
            let _ = worker.cmd_tx.send(WorkerCommand::SyncBarrier(tx));
            let _ = rx.recv_timeout(Duration::from_secs(5));
        }
    }
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
impl Default for LiberikaVideoPlayer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
impl Drop for LiberikaVideoPlayer {
    fn drop(&mut self) {
        self.presented_frame = None;
        if let Some(worker) = self.worker.take() {
            worker.shutdown();
        }
        if let Ok(mut io) = self.shared.io.lock() {
            io.clear_all();
        }
    }
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
impl VideoPlayer for LiberikaVideoPlayer {
    fn open(&mut self, uri: &str, looping: bool) -> Result<()> {
        self.open_with_options(
            uri,
            VideoOpenOptions {
                looping,
                ..VideoOpenOptions::default()
            },
        )
    }

    fn open_with_options(&mut self, uri: &str, options: VideoOpenOptions) -> Result<()> {
        if !Path::new(uri).exists() && !uri.contains("://") {
            anyhow::bail!("视频文件不存在: {uri}");
        }

        // 先回收主线程展示槽并清空旧会话残留帧（保留缓冲池容量供新帧复用）
        self.recycle_presented_frame();
        if let Ok(mut io) = self.shared.io.lock() {
            io.discard_pending_media(true);
        }

        let start_secs = options.start_secs.max(0.0);
        let rate = options.playback_rate.clamp(0.1, 16.0);
        self.looping = options.looping;
        self.muted = options.muted;
        self.playback_rate = rate;
        self.current_uri = Some(uri.to_string());
        self.user_paused = false;
        self.stall_watchdog.reset(Instant::now());

        let session_gen = self.next_session_gen();
        if let Ok(mut meta) = self.shared.meta.lock() {
            meta.session_gen = session_gen;
            meta.status = VideoStatus::Opening;
            meta.clock_base_secs = start_secs;
            meta.clock_anchor = None;
            meta.clock_rate = rate;
            meta.clock_running = false;
            meta.duration_secs = 0.0;
        }

        let loop_start_secs = self.loop_start_secs;
        let worker = self.ensure_worker();
        let _ = worker.cmd_tx.send(WorkerCommand::Open {
            session_gen,
            uri: uri.to_string(),
            options: VideoOpenOptions {
                looping: options.looping,
                start_secs,
                playback_rate: rate,
                muted: options.muted,
            },
            loop_start_secs,
        });
        Ok(())
    }

    fn pause(&mut self) {
        let pos = self.position_secs();
        self.user_paused = true;
        self.stall_watchdog.reset(Instant::now());
        if let Ok(mut meta) = self.shared.meta.lock() {
            meta.status = VideoStatus::Paused;
            if pos > 0.0 {
                meta.clock_base_secs = pos;
            }
            meta.clock_anchor = None;
            meta.clock_running = false;
        }
        let session_gen = self.session_gen;
        self.send_command(WorkerCommand::Pause { session_gen });
    }

    fn resume(&mut self) {
        self.user_paused = false;
        let now = Instant::now();
        self.stall_watchdog.reset(now);

        let cur_status = self.status();
        if matches!(cur_status, VideoStatus::Error | VideoStatus::Ended) {
            if self.current_uri.is_some() {
                if let Ok(mut meta) = self.shared.meta.lock() {
                    meta.status = VideoStatus::Opening;
                    meta.clock_anchor = None;
                    meta.clock_running = false;
                }
                let session_gen = self.session_gen;
                self.send_command(WorkerCommand::Resume { session_gen });
            }
            return;
        }

        if cur_status == VideoStatus::Paused {
            let rate = self.playback_rate;
            if let Ok(mut meta) = self.shared.meta.lock() {
                meta.status = VideoStatus::Playing;
                meta.clock_anchor = Some(now);
                meta.clock_rate = rate;
                meta.clock_running = true;
            }
        }

        let session_gen = self.session_gen;
        self.send_command(WorkerCommand::Resume { session_gen });
    }

    fn stop(&mut self) {
        if self.worker.is_none() {
            // 尚未启动后台线程时直接彻底释放全部缓冲，绝不滞留内存
            self.presented_frame = None;
            if let Ok(mut io) = self.shared.io.lock() {
                io.clear_all();
            }
        } else {
            // 先把主线程展示槽归还给后台线程统一释放，避免主线程触发大块 VirtualFree，
            // 后台线程收到 Stop 后会立刻调用 io.clear_all() 彻底释放缓冲池与 ready_frame。
            self.recycle_presented_frame();
            if let Ok(mut io) = self.shared.io.lock() {
                io.discard_pending_media(true);
            }
        }

        let session_gen = self.next_session_gen();
        if let Ok(mut meta) = self.shared.meta.lock() {
            meta.session_gen = session_gen;
            meta.status = VideoStatus::Idle;
            meta.clock_base_secs = 0.0;
            meta.clock_anchor = None;
            meta.clock_rate = 1.0;
            meta.clock_running = false;
            meta.duration_secs = 0.0;
        }

        self.looping = false;
        self.loop_start_secs = 0.0;
        self.muted = false;
        self.current_uri = None;
        self.user_paused = false;
        self.stall_watchdog.clear();

        self.send_command(WorkerCommand::Stop {
            session_gen,
            allow_standby: true,
        });
    }

    fn seek(&mut self, secs: f64) {
        let clamped = secs.max(0.0);
        let now = Instant::now();
        self.stall_watchdog.reset(now);

        // 显式 seek 时丢弃待播旧帧（回收到池），避免拖动进度条后闪现旧位置画面
        if let Ok(mut io) = self.shared.io.lock() {
            if let Some(prev) = io.ready_frame.take() {
                io.frame_pool.recycle_frame(prev, true);
            }
        }

        let ensure_playing =
            !self.user_paused && (self.looping || self.status() == VideoStatus::Ended);
        let rate = self.playback_rate;
        if let Ok(mut meta) = self.shared.meta.lock() {
            meta.clock_base_secs = clamped;
            if ensure_playing && meta.status != VideoStatus::Opening {
                meta.status = VideoStatus::Playing;
                meta.clock_anchor = Some(now);
                meta.clock_rate = rate;
                meta.clock_running = true;
            } else if meta.clock_running {
                meta.clock_anchor = Some(now);
            }
        }

        let session_gen = self.session_gen;
        self.send_command(WorkerCommand::Seek {
            session_gen,
            secs: clamped,
        });
    }

    fn set_looping(&mut self, looping: bool) {
        self.looping = looping;
        let session_gen = self.session_gen;
        self.send_command(WorkerCommand::SetLooping {
            session_gen,
            looping,
        });
    }

    fn set_loop_start_secs(&mut self, secs: f64) {
        let clamped = secs.max(0.0);
        self.loop_start_secs = clamped;
        let session_gen = self.session_gen;
        self.send_command(WorkerCommand::SetLoopStartSecs {
            session_gen,
            secs: clamped,
        });
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            if let Ok(mut io) = self.shared.io.lock() {
                io.audio_chunks.clear();
            }
        }
        let session_gen = self.session_gen;
        self.send_command(WorkerCommand::SetMuted { session_gen, muted });
    }

    fn set_playback_rate(&mut self, rate: f32) {
        let clamped = (rate as f64).clamp(0.1, 16.0);
        self.playback_rate = clamped;
        let now = Instant::now();
        if let Ok(mut meta) = self.shared.meta.lock() {
            if meta.clock_running {
                meta.clock_base_secs = meta.current_position_secs();
                meta.clock_anchor = Some(now);
            }
            meta.clock_rate = clamped;
        }
        let session_gen = self.session_gen;
        self.send_command(WorkerCommand::SetPlaybackRate {
            session_gen,
            rate: clamped,
        });
    }

    fn position_secs(&self) -> f64 {
        self.shared
            .meta
            .lock()
            .map(|m| m.current_position_secs())
            .unwrap_or(0.0)
    }

    fn duration_secs(&self) -> f64 {
        self.shared
            .meta
            .lock()
            .map(|m| m.duration_secs)
            .unwrap_or(0.0)
    }

    fn status(&self) -> VideoStatus {
        self.shared
            .meta
            .lock()
            .map(|m| m.status)
            .unwrap_or(VideoStatus::Idle)
    }

    fn poll_video_frame(&mut self) -> Option<VideoFrameData> {
        // 若此前使用过借用接口，将旧展示槽归还复用池
        self.recycle_presented_frame();
        let frame_out = self
            .shared
            .io
            .lock()
            .ok()
            .and_then(|mut io| io.ready_frame.take());
        self.check_watchdog_and_trigger_recovery(frame_out.is_some());
        frame_out
    }

    fn poll_video_frame_ref(&mut self) -> Option<&VideoFrameData> {
        let got_frame = {
            if let Ok(mut io) = self.shared.io.lock() {
                if let Some(next_frame) = io.ready_frame.take() {
                    if let Some(prev) = self.presented_frame.replace(next_frame) {
                        io.frame_pool.recycle_frame(prev, true);
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        self.check_watchdog_and_trigger_recovery(got_frame);
        if got_frame {
            self.presented_frame.as_ref()
        } else {
            None
        }
    }

    fn recycle_video_frame(&mut self, frame: VideoFrameData) {
        if let Ok(mut io) = self.shared.io.lock() {
            io.frame_pool.recycle_frame(frame, true);
        }
    }

    fn poll_audio_chunks(&mut self) -> Vec<VideoAudioChunk> {
        if self.muted {
            return Vec::new();
        }
        self.shared
            .io
            .lock()
            .map(|mut io| io.audio_chunks.drain(..).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_color_info_defaults() {
        let info = VideoColorInfo::default();
        assert!(!info.full_range);
        assert_eq!(info.matrix, VideoColorMatrix::Bt709);
        assert_eq!(info.transfer, VideoColorTransfer::Srgb);
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn map_erika_color_metadata_accurately() {
        use erika::TransferFunction;
        use erika::renderer::pipeline::{ColorRange, MatrixCoefficients};
        use worker::map_erika_color_info;

        // BT.709 limited + BT.1886 常规视频
        let bt709_tv = map_erika_color_info(
            ColorRange::Limited,
            MatrixCoefficients::Bt709,
            TransferFunction::Bt1886,
        );
        assert!(!bt709_tv.full_range);
        assert_eq!(bt709_tv.matrix, VideoColorMatrix::Bt709);
        assert_eq!(bt709_tv.transfer, VideoColorTransfer::Bt1886);

        // 未知 transfer 的叠加视频不应被误套 BT.1886
        let overlay_unknown = map_erika_color_info(
            ColorRange::Unspecified,
            MatrixCoefficients::Unspecified,
            TransferFunction::Unknown,
        );
        assert!(!overlay_unknown.full_range);
        assert_eq!(overlay_unknown.matrix, VideoColorMatrix::Bt709);
        assert_eq!(overlay_unknown.transfer, VideoColorTransfer::Srgb);

        // Full-range BT.601 + sRGB
        let full_601 = map_erika_color_info(
            ColorRange::Full,
            MatrixCoefficients::Bt601,
            TransferFunction::Srgb,
        );
        assert!(full_601.full_range);
        assert_eq!(full_601.matrix, VideoColorMatrix::Bt601);
        assert_eq!(full_601.transfer, VideoColorTransfer::Srgb);
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn watchdog_resets_after_background_gap_and_triggers_on_4s_foreground_stall() {
        let base = Instant::now();
        let mut watchdog = FrameStallWatchdog::default();

        // 正常出帧初始化计时
        assert!(!watchdog.check_poll(base, true, true));

        // 模拟前台短间隔轮询（无新帧，但未满 4s）
        assert!(!watchdog.check_poll(base + Duration::from_millis(500), true, false));

        // 模拟切后台 15s 后返回前台的第一帧 poll（间隔 > 1.0s，不应误触发，应重置缓冲期）
        let resume_at = base + Duration::from_secs(15);
        assert!(!watchdog.check_poll(resume_at, true, false));

        // 连续前台高频轮询至 3.9s：仍未达到 4.0s，不应触发
        for step in 1..=39 {
            let t = resume_at + Duration::from_millis(step * 100);
            assert!(
                !watchdog.check_poll(t, true, false),
                "step={step} ({}ms) 不应提前触发看门狗",
                step * 100
            );
        }

        // 达到 4.0s 连续前台停滞：应触发自愈
        assert!(watchdog.check_poll(resume_at + Duration::from_secs(4), true, false));

        // 收到新帧后重新清零停滞计时
        let recovered_at = resume_at + Duration::from_millis(4100);
        assert!(!watchdog.check_poll(recovered_at, true, true));
        assert!(!watchdog.check_poll(recovered_at + Duration::from_millis(3500), true, false));

        // 非活跃状态（如暂停或非循环）不触发且清空计时
        assert!(!watchdog.check_poll(recovered_at + Duration::from_secs(10), false, false));
        assert!(!watchdog.check_poll(recovered_at + Duration::from_secs(15), true, false));
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn recovery_throttle_enforces_300ms_cooldown() {
        use worker::RecoveryThrottle;

        let base = Instant::now();
        let mut throttle = RecoveryThrottle::default();

        // 首次重建立即允许
        assert!(throttle.try_acquire(base));
        // 300ms 冷却期内禁止重复重建
        assert!(!throttle.try_acquire(base + Duration::from_millis(1)));
        assert!(!throttle.try_acquire(base + Duration::from_millis(299)));
        // 达到 300ms 后允许下一次重建
        assert!(throttle.try_acquire(base + Duration::from_millis(300)));
        assert!(!throttle.try_acquire(base + Duration::from_millis(450)));
        // 显式 reset 后立即允许
        throttle.reset();
        assert!(throttle.try_acquire(base + Duration::from_millis(460)));
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn muted_toggle_controls_audio_subscription() {
        let mut player = LiberikaVideoPlayer::new();
        let session_gen = player.next_session_gen();
        player.muted = true;
        {
            let worker = player.ensure_worker();
            let _ = worker.cmd_tx.send(WorkerCommand::CreateBarePlayerForTest {
                session_gen,
                muted: true,
            });
        }
        player.sync_worker_for_test();
        assert!(
            !player.shared.meta.lock().unwrap().audio_subscribed,
            "静音重建时不应订阅音频帧通道"
        );
        assert!(player.poll_audio_chunks().is_empty());

        // 解除静音时在后台重新订阅音频帧通道
        player.set_muted(false);
        player.sync_worker_for_test();
        assert!(!player.muted);
        assert!(
            player.shared.meta.lock().unwrap().audio_subscribed,
            "取消静音后应重新订阅音频帧通道"
        );

        // 再次静音时立即释放音频接收端
        player.set_muted(true);
        player.sync_worker_for_test();
        assert!(player.muted);
        assert!(
            !player.shared.meta.lock().unwrap().audio_subscribed,
            "再次静音后应丢弃音频帧通道避免背压"
        );

        // 停止后释放空测试播放器（无媒体时长，不进入热备）
        player.stop();
        player.sync_worker_for_test();
        let meta = player.shared.meta.lock().unwrap();
        assert!(!meta.has_active_backend);
        assert!(!meta.has_standby_backend);
        drop(meta);
        assert!(!player.muted);
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn pause_and_resume_track_user_paused_state() {
        let mut player = LiberikaVideoPlayer::new();
        let session_gen = player.next_session_gen();
        {
            let mut meta = player.shared.meta.lock().unwrap();
            meta.session_gen = session_gen;
            meta.status = VideoStatus::Playing;
        }
        {
            let worker = player.ensure_worker();
            let _ = worker.cmd_tx.send(WorkerCommand::CreateBarePlayerForTest {
                session_gen,
                muted: true,
            });
        }
        player.sync_worker_for_test();

        player.pause();
        assert!(player.user_paused);
        assert_eq!(player.status(), VideoStatus::Paused);

        // 没有 current_uri 且底层未打开媒体时 resume 清除 user_paused 而不 panic
        player.resume();
        player.sync_worker_for_test();
        assert!(!player.user_paused);

        player.stop();
        player.sync_worker_for_test();
        assert!(!player.user_paused);
        assert_eq!(player.status(), VideoStatus::Idle);
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn poll_video_frame_ref_and_recycle_reuse_frame_pool() {
        let mut player = LiberikaVideoPlayer::new();

        // 模拟后台连续发布两帧
        let f1 = VideoFrameData::Nv12 {
            width: 16,
            height: 16,
            luma: vec![11u8; 16 * 16],
            chroma: vec![22u8; 16 * 8],
            color_info: VideoColorInfo::default(),
        };
        let f2 = VideoFrameData::Nv12 {
            width: 16,
            height: 16,
            luma: vec![33u8; 16 * 16],
            chroma: vec![44u8; 16 * 8],
            color_info: VideoColorInfo::default(),
        };

        player.shared.io.lock().unwrap().publish_frame(f1);
        {
            let frame_ref = player
                .poll_video_frame_ref()
                .expect("首帧应通过借用接口立即可见");
            assert_eq!(frame_ref.dimensions(), (16, 16));
        }
        // 无新帧时再次 poll_video_frame_ref 应返回 None，避免重复上传 GPU
        assert!(player.poll_video_frame_ref().is_none());

        // 后台发布第二帧，再次借用时应把第一帧自动回收进复用池
        player.shared.io.lock().unwrap().publish_frame(f2);
        {
            let frame_ref = player
                .poll_video_frame_ref()
                .expect("新帧应通过借用接口 O(1) 换入");
            assert_eq!(frame_ref.dimensions(), (16, 16));
        }
        assert_eq!(
            player.shared.io.lock().unwrap().frame_pool.free_len(),
            1,
            "上一帧展示槽应已自动归还到缓冲池"
        );

        // 测试按值接口 + 显式 recycle_video_frame 归还
        let f3 = VideoFrameData::Nv12 {
            width: 16,
            height: 16,
            luma: vec![55u8; 16 * 16],
            chroma: vec![66u8; 16 * 8],
            color_info: VideoColorInfo::default(),
        };
        player.shared.io.lock().unwrap().publish_frame(f3);
        let owned = player.poll_video_frame().expect("按值取帧应成功");
        // 调 poll_video_frame 时之前的 presented_frame (f2) 也会归还池（双缓冲上限 2）
        assert_eq!(player.shared.io.lock().unwrap().frame_pool.free_len(), 2);
        player.recycle_video_frame(owned);
        {
            let io = player.shared.io.lock().unwrap();
            assert_eq!(io.frame_pool.free_len(), 2, "双缓冲池上限严格控制在 2 帧");
            assert_eq!(
                io.frame_pool.retired_len(),
                1,
                "超出双缓冲上限的归还帧应进入 retired 队列由后台线程释放"
            );
        }

        // 未启动后台线程时调用 stop() 必须立刻清零全部帧缓冲与池内存
        player.stop();
        {
            let io = player.shared.io.lock().unwrap();
            assert!(io.ready_frame.is_none());
            assert_eq!(io.frame_pool.free_len(), 0);
            assert_eq!(io.frame_pool.retired_len(), 0);
        }
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn open_missing_file_returns_error_immediately_without_spawning_worker() {
        let mut player = LiberikaVideoPlayer::new();
        let res = player.open("/nonexistent/path/to/saki_video_missing.mp4", true);
        assert!(res.is_err());
        assert!(player.worker.is_none(), "不存在的文件应同步报错，不启动后台线程");
        assert_eq!(player.status(), VideoStatus::Idle);
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn real_short_video_async_loop_standby_reuse_and_ttl_release() {
        use std::process::Command;

        // 利用本机 ffmpeg 生成 0.6 秒 320x240 VP8 WebM 短测试片（贴合真实故障转场视频格式，
        // 且避免无 GUI 沙盒 CI 环境下系统硬件解码服务无 XPC 权限导致阻塞）；若无 ffmpeg 则跳过。
        let temp_path = std::env::temp_dir().join(format!(
            "saki_video_e2e_short_{}.webm",
            std::process::id()
        ));
        let gen_status = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=0.6:size=320x240:rate=30",
                "-pix_fmt",
                "yuv420p",
                "-c:v",
                "libvpx",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-g",
                "15",
            ])
            .arg(&temp_path)
            .status();
        let Ok(status) = gen_status else {
            return;
        };
        if !status.success() || !temp_path.exists() {
            let _ = std::fs::remove_file(&temp_path);
            return;
        }

        let uri = temp_path.to_string_lossy().to_string();
        let mut player = LiberikaVideoPlayer::new();

        // 1. 验证 open 异步非阻塞返回
        let open_start = Instant::now();
        player
            .open_with_options(
                &uri,
                VideoOpenOptions {
                    looping: true,
                    start_secs: 0.0,
                    playback_rate: 1.0,
                    muted: true,
                },
            )
            .expect("open short mp4");
        assert!(
            open_start.elapsed() < Duration::from_millis(50),
            "open_with_options 不应阻塞主线程: {:?}",
            open_start.elapsed()
        );

        // 先等待后台冷打开完成并产出首帧（隔离冷打开时间与后续循环验证窗口）
        let open_wait_start = Instant::now();
        let mut first_frame_ready = false;
        while open_wait_start.elapsed() < Duration::from_secs(5) {
            if player.poll_video_frame_ref().is_some() {
                first_frame_ready = true;
                break;
            }
            let st = player.status();
            assert!(
                !matches!(st, VideoStatus::Error),
                "打开短测试片不应进入 Error 状态"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            first_frame_ready,
            "后台应在 5s 内完成冷打开并产出首帧 (status={:?})",
            player.status()
        );

        // 2. 跨过至少 2 个 0.6s EOF 周期，验证无缝后台循环不闪 Ended、持续出帧且 poll 非阻塞
        let loop_start = Instant::now();
        let mut frames_seen = 1usize;
        let mut frames_after_first_eof = 0usize;
        let mut max_poll_cost = Duration::ZERO;
        while loop_start.elapsed() < Duration::from_millis(1600) {
            let poll_begin = Instant::now();
            let got = player.poll_video_frame_ref().is_some();
            let poll_cost = poll_begin.elapsed();
            if poll_cost > max_poll_cost {
                max_poll_cost = poll_cost;
            }
            if got {
                frames_seen += 1;
                if loop_start.elapsed() > Duration::from_millis(850) {
                    frames_after_first_eof += 1;
                }
            }
            let st = player.status();
            assert!(
                !matches!(st, VideoStatus::Ended | VideoStatus::Error),
                "循环视频跨 EOF 期间状态不应闪变至 {st:?}"
            );
            std::thread::sleep(Duration::from_millis(12));
        }
        assert!(frames_seen >= 5, "后台应稳定输出解码帧，实际={frames_seen}");
        assert!(
            frames_after_first_eof >= 2,
            "跨过首次 0.6s EOF 后应继续无缝出帧，实际={frames_after_first_eof}"
        );
        assert!(
            max_poll_cost < Duration::from_millis(10),
            "主线程 poll_video_frame_ref 必须 O(1) 非阻塞，最大耗时={max_poll_cost:?}"
        );
        {
            let io = player.shared.io.lock().unwrap();
            assert_eq!(
                io.frame_pool.free_len(),
                0,
                "8-bit NV12 帧不可复用，播放期间不得囤积在 free 缓冲池"
            );
            assert_eq!(
                io.frame_pool.retired_len(),
                0,
                "8-bit NV12 帧不可复用，播放期间不得囤积在 retired 队列"
            );
        }

        // 3. stop 后短片应进入热备（standby），再次打开同 URI 应热复用免重建
        player.stop();
        assert_eq!(player.status(), VideoStatus::Idle);
        player.sync_worker_for_test();
        {
            let meta = player.shared.meta.lock().unwrap();
            assert!(!meta.has_active_backend);
            assert!(meta.has_standby_backend, "<=10s 短片 stop 后应进入热备");
            assert_eq!(meta.standby_reuse_count, 0);
        }

        player
            .open_with_options(
                &uri,
                VideoOpenOptions {
                    looping: false,
                    start_secs: 0.0,
                    playback_rate: 1.5,
                    muted: true,
                },
            )
            .expect("reopen from standby");
        player.sync_worker_for_test();
        {
            let meta = player.shared.meta.lock().unwrap();
            assert!(meta.has_active_backend);
            assert!(!meta.has_standby_backend);
            assert_eq!(meta.standby_reuse_count, 1, "同 URI 再次打开应命中热备复用");
        }

        // 验证热复用后能正常出帧
        let reuse_wait = Instant::now();
        let mut reuse_frames = 0usize;
        while reuse_wait.elapsed() < Duration::from_millis(600) {
            if player.poll_video_frame_ref().is_some() {
                reuse_frames += 1;
                if reuse_frames >= 2 {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(reuse_frames >= 1, "热复用恢复播放后应快速出帧");

        // 4. 再次 stop 并缩短测试 TTL，验证到期后彻底销毁热备与 CPU 缓冲池
        {
            let worker = player.ensure_worker();
            let _ = worker
                .cmd_tx
                .send(WorkerCommand::SetStandbyTtlForTest(Duration::from_millis(80)));
        }
        player.stop();
        player.sync_worker_for_test();
        assert!(player.shared.meta.lock().unwrap().has_standby_backend);

        std::thread::sleep(Duration::from_millis(220));
        player.sync_worker_for_test();
        {
            let meta = player.shared.meta.lock().unwrap();
            assert!(
                !meta.has_standby_backend,
                "热备超过 TTL 后必须自动销毁释放全部解码器与硬件句柄"
            );
            assert!(!meta.has_active_backend);
        }
        assert_eq!(
            player.shared.io.lock().unwrap().frame_pool.free_len(),
            0,
            "热备销毁后应清空全部 CPU 平面缓冲池内存"
        );

        drop(player);
        let _ = std::fs::remove_file(&temp_path);
    }
}
