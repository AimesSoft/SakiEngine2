//! 视频播放适配层：通过 `VideoPlayer` Trait 封装 `liberika` (`erika` crate)。
//!
//! 桌面端启用 `video-liberika` feature 时直连同级 `../liberika`（`erika` crate）；
//! WASM / 主机端关闭该 feature 时自动切换为平台可替换的空实现，保持核心零强耦合。

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use std::path::Path;
#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use std::time::{Duration, Instant};

use anyhow::Result;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoStatus {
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

#[derive(Default)]
pub struct NullVideoPlayer {
    status: VideoStatus,
}

impl Default for VideoStatus {
    fn default() -> Self {
        Self::Idle
    }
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
const RECOVERY_COOLDOWN: Duration = Duration::from_millis(300);

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
const WATCHDOG_POLL_GAP_RESET: Duration = Duration::from_secs(1);

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
const WATCHDOG_STALL_TIMEOUT: Duration = Duration::from_secs(4);

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
const HW_IMPORT_FAILURE_FALLBACK_THRESHOLD: u32 = 3;

/// 自愈重建冷却节流器：限制在冷却窗口（300ms）内最多触发一次重建，防止异常风暴。
#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
#[derive(Debug, Default)]
struct RecoveryThrottle {
    last_attempt_at: Option<Instant>,
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
impl RecoveryThrottle {
    fn try_acquire(&mut self, now: Instant) -> bool {
        if let Some(last) = self.last_attempt_at {
            if now.saturating_duration_since(last) < RECOVERY_COOLDOWN {
                return false;
            }
        }
        self.last_attempt_at = Some(now);
        true
    }

    fn reset(&mut self) {
        self.last_attempt_at = None;
    }
}

/// 前台活跃出帧停滞看门狗：
/// 仅在循环播放、非主动暂停且处于 `Playing` 态时监控连续前台轮询出帧；
/// 若两次轮询间隔超过 1.0s（如刚从后台/阻塞恢复），先重置缓冲期避免首帧误判；
/// 仅在连续前台轮询超过 4.0s 仍无新视频帧时触发自愈。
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
struct ActiveLiberika {
    player: erika::Player,
    events: crossbeam_channel::Receiver<erika::PlayerEvent>,
    video_rx: crossbeam_channel::Receiver<erika::PlayerVideoFrame>,
    audio_rx: Option<crossbeam_channel::Receiver<erika::PlayerAudioFrame>>,
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
pub struct LiberikaVideoPlayer {
    /// 懒初始化：仅在实际播放视频时创建 `erika::Player`，空闲或 `stop()` 后立即释放解码线程与帧队列内存。
    inner: Option<ActiveLiberika>,
    status: VideoStatus,
    looping: bool,
    loop_start_secs: f64,
    muted: bool,
    playback_rate: f64,
    pending_start_secs: f64,
    current_uri: Option<String>,
    user_paused: bool,
    last_known_position_secs: f64,
    preferred_audio_track_id: Option<i64>,
    consecutive_hw_import_failures: u32,
    recovery_throttle: RecoveryThrottle,
    stall_watchdog: FrameStallWatchdog,
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
impl LiberikaVideoPlayer {
    pub fn new() -> Self {
        Self {
            inner: None,
            status: VideoStatus::Idle,
            looping: false,
            loop_start_secs: 0.0,
            muted: false,
            playback_rate: 1.0,
            pending_start_secs: 0.0,
            current_uri: None,
            user_paused: false,
            last_known_position_secs: 0.0,
            preferred_audio_track_id: None,
            consecutive_hw_import_failures: 0,
            recovery_throttle: RecoveryThrottle::default(),
            stall_watchdog: FrameStallWatchdog::default(),
        }
    }

    fn recreate_player(&mut self) {
        if let Some(old) = self.inner.take() {
            let _ = old.player.close();
        }
        let player = erika::Player::new(erika::PlayerConfig::default());
        let events = player.subscribe();
        let video_rx = player.subscribe_video_frames();
        // 静音通道不订阅音频流，根除未消费 PCM 导致的 `audio_output_backpressure` 致命超时
        let audio_rx = if self.muted {
            None
        } else {
            Some(player.subscribe_audio_frames())
        };
        self.inner = Some(ActiveLiberika {
            player,
            events,
            video_rx,
            audio_rx,
        });
    }

    fn open_internal(&mut self, uri: &str, options: VideoOpenOptions) -> Result<()> {
        if !Path::new(uri).exists() && !uri.contains("://") {
            anyhow::bail!("视频文件不存在: {uri}");
        }
        // 先同步配置状态再重建播放器，确保 `recreate_player` 按最新 `muted` 决定是否订阅音频帧
        self.looping = options.looping;
        self.muted = options.muted;
        self.playback_rate = options.playback_rate.clamp(0.1, 16.0);
        self.pending_start_secs = options.start_secs.max(0.0);
        self.last_known_position_secs = self.pending_start_secs;
        self.current_uri = Some(uri.to_string());
        self.user_paused = false;
        self.preferred_audio_track_id = None;
        self.consecutive_hw_import_failures = 0;
        self.stall_watchdog.reset(Instant::now());

        // 重建干净的 liberika 实例，彻底杜绝 close() 后的 `player is closed` 与旧媒体事件串流
        self.recreate_player();

        let open_res = if let Some(active) = self.inner.as_ref() {
            active
                .player
                .open(erika::MediaRequest::new(uri.to_string()))
                .map_err(|e| anyhow::anyhow!("liberika 打开视频失败 {uri}: {e}"))
        } else {
            Ok(())
        };

        if let Err(err) = open_res {
            if let Some(active) = self.inner.take() {
                let _ = active.player.close();
            }
            self.status = VideoStatus::Error;
            return Err(err);
        }

        if let Some(active) = self.inner.as_ref() {
            if active.player.state() == erika::PlayerState::Ready {
                self.preferred_audio_track_id = Self::resolve_audio_track_id(&active.player, None);
                if self.muted {
                    let _ = active.player.select_audio_track(None);
                }
            }
        }
        self.status = VideoStatus::Opening;
        Ok(())
    }

    fn resolve_audio_track_id(player: &erika::Player, preferred: Option<i64>) -> Option<i64> {
        let tracks = player.tracks();
        if let Some(id) = preferred {
            if tracks
                .iter()
                .any(|t| t.kind == erika::TrackKind::Audio && t.id == id)
            {
                return Some(id);
            }
        }
        if let Some(id) = player.track_selection().audio {
            return Some(id);
        }
        tracks
            .into_iter()
            .find(|t| t.kind == erika::TrackKind::Audio)
            .map(|t| t.id)
    }

    fn play_or_already_playing(player: &erika::Player) -> std::result::Result<(), erika::PlayerError> {
        if player.playback_intent_state() == erika::PlayerState::Playing {
            return Ok(());
        }
        match player.play() {
            Ok(())
            | Err(erika::PlayerError::InvalidStateTransition {
                from: erika::PlayerState::Playing,
                ..
            }) => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn resume_recovery_position(&self) -> f64 {
        let fallback = self.loop_start_secs.max(0.0);
        if self.status == VideoStatus::Ended {
            return fallback;
        }
        if let Some(active) = self.inner.as_ref() {
            if active.player.state() == erika::PlayerState::Stopped {
                return fallback;
            }
        }
        let pos = self.last_known_position_secs.max(0.0);
        let duration = self.duration_secs();
        if pos > 0.01 && (duration <= 0.0 || pos < (duration - 0.25).max(0.0)) {
            pos
        } else {
            fallback
        }
    }

    /// 统一带 300ms 冷却的自愈重建入口：重建全新的 `erika::Player` 并从目标位置恢复。
    fn recover_playback(&mut self, seek_secs: Option<f64>) -> bool {
        let Some(uri) = self.current_uri.clone() else {
            return false;
        };
        if !self.recovery_throttle.try_acquire(Instant::now()) {
            return false;
        }
        let target_secs = seek_secs.unwrap_or(self.loop_start_secs).max(0.0);
        let preserve_paused = self.user_paused;
        let opts = VideoOpenOptions {
            looping: self.looping,
            start_secs: target_secs,
            playback_rate: self.playback_rate,
            muted: self.muted,
        };
        eprintln!(
            "[saki_video] 触发播放器自愈重建: uri={uri}, start_secs={target_secs:.3}, looping={}, muted={}",
            opts.looping, opts.muted
        );
        match self.open_internal(&uri, opts) {
            Ok(()) => {
                if preserve_paused {
                    self.user_paused = true;
                }
                true
            }
            Err(err) => {
                eprintln!("[saki_video] 播放器自愈重建失败: {err}");
                self.status = VideoStatus::Error;
                false
            }
        }
    }

    fn drain_events(&mut self) {
        let mut pending_recovery: Option<f64> = None;
        let mut rewound_this_drain = false;
        let now = Instant::now();

        if let Some(active) = self.inner.as_mut() {
            while let Ok(ev) = active.events.try_recv() {
                match ev {
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Ready) => {
                        if self.preferred_audio_track_id.is_none() {
                            self.preferred_audio_track_id =
                                Self::resolve_audio_track_id(&active.player, None);
                        }
                        if self.muted {
                            let _ = active.player.select_audio_track(None);
                        }
                        if self.pending_start_secs > 0.01 {
                            let start = self.pending_start_secs;
                            if let Err(err) = active.player.seek(Duration::from_secs_f64(start)) {
                                eprintln!(
                                    "[saki_video] Ready 态起始定位 seek({start:.3}s) 失败: {err}"
                                );
                            } else {
                                self.last_known_position_secs = start;
                            }
                            self.pending_start_secs = 0.0;
                        }
                        if (self.playback_rate - 1.0).abs() > 0.005 {
                            let _ = active.player.set_playback_rate(self.playback_rate);
                        }
                        if self.user_paused {
                            self.status = VideoStatus::Paused;
                            self.stall_watchdog.reset(now);
                        } else {
                            match Self::play_or_already_playing(&active.player) {
                                Ok(()) => {
                                    self.status = VideoStatus::Playing;
                                    self.stall_watchdog.reset(now);
                                }
                                Err(err) => {
                                    eprintln!("[saki_video] Ready 态启动播放失败: {err}");
                                    self.status = VideoStatus::Error;
                                    if self.looping && self.current_uri.is_some() {
                                        pending_recovery = Some(self.loop_start_secs);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Playing) => {
                        self.status = VideoStatus::Playing;
                        self.stall_watchdog.reset(now);
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Paused) => {
                        self.status = VideoStatus::Paused;
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Stopped) => {
                        if self.looping && !self.user_paused {
                            let target_secs = self.loop_start_secs.max(0.0);
                            let target = Duration::from_secs_f64(target_secs);
                            let rewind_res = active
                                .player
                                .seek(target)
                                .and_then(|()| Self::play_or_already_playing(&active.player));
                            match rewind_res {
                                Ok(()) => {
                                    if (self.playback_rate - 1.0).abs() > 0.005 {
                                        let _ =
                                            active.player.set_playback_rate(self.playback_rate);
                                    }
                                    self.last_known_position_secs = target_secs;
                                    self.status = VideoStatus::Playing;
                                    self.stall_watchdog.reset(now);
                                    rewound_this_drain = true;
                                    continue;
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[saki_video] Stopped 态循环重绕失败，准备自愈重建: {err}"
                                    );
                                    if self.current_uri.is_some() {
                                        pending_recovery = Some(target_secs);
                                        break;
                                    }
                                }
                            }
                        }
                        self.status = VideoStatus::Ended;
                    }
                    erika::PlayerEvent::Ended => {
                        if rewound_this_drain {
                            continue;
                        }
                        if self.looping && !self.user_paused {
                            let target_secs = self.loop_start_secs.max(0.0);
                            let target = Duration::from_secs_f64(target_secs);
                            let rewind_res = active
                                .player
                                .seek(target)
                                .and_then(|()| Self::play_or_already_playing(&active.player));
                            match rewind_res {
                                Ok(()) => {
                                    if (self.playback_rate - 1.0).abs() > 0.005 {
                                        let _ =
                                            active.player.set_playback_rate(self.playback_rate);
                                    }
                                    self.last_known_position_secs = target_secs;
                                    self.status = VideoStatus::Playing;
                                    self.stall_watchdog.reset(now);
                                    rewound_this_drain = true;
                                    continue;
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[saki_video] Ended 事件循环重绕失败，准备自愈重建: {err}"
                                    );
                                    if self.current_uri.is_some() {
                                        pending_recovery = Some(target_secs);
                                        break;
                                    }
                                }
                            }
                        }
                        self.status = VideoStatus::Ended;
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Closed) => {
                        eprintln!("[saki_video] 底层播放器意外进入 Closed 状态");
                        self.status = VideoStatus::Ended;
                        if self.looping && !self.user_paused && self.current_uri.is_some() {
                            pending_recovery = Some(self.loop_start_secs);
                            break;
                        }
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Error) => {
                        eprintln!("[saki_video] 底层播放器状态切换为 Error");
                        self.status = VideoStatus::Error;
                        if self.looping && !self.user_paused && self.current_uri.is_some() {
                            pending_recovery = Some(self.loop_start_secs);
                            break;
                        }
                    }
                    erika::PlayerEvent::Error(err) => {
                        eprintln!("[saki_video] 底层播放器报错: {err}");
                        self.status = VideoStatus::Error;
                        if self.looping && !self.user_paused && self.current_uri.is_some() {
                            pending_recovery = Some(self.loop_start_secs);
                            break;
                        }
                    }
                    erika::PlayerEvent::PositionChanged(pos) => {
                        self.last_known_position_secs = pos.as_secs_f64();
                    }
                    _ => {}
                }
            }
        }

        // 兜底检查底层实时状态，防止事件丢弃或早先已进入 Error/Closed
        if pending_recovery.is_none() {
            if let Some(active) = self.inner.as_ref() {
                match active.player.state() {
                    erika::PlayerState::Error => {
                        if self.status != VideoStatus::Error {
                            eprintln!("[saki_video] 检测到播放器底层处于 Error 状态");
                            self.status = VideoStatus::Error;
                        }
                        if self.looping && !self.user_paused && self.current_uri.is_some() {
                            pending_recovery = Some(self.loop_start_secs);
                        }
                    }
                    erika::PlayerState::Closed => {
                        if self.status != VideoStatus::Ended {
                            eprintln!("[saki_video] 检测到播放器底层处于 Closed 状态");
                            self.status = VideoStatus::Ended;
                        }
                        if self.looping && !self.user_paused && self.current_uri.is_some() {
                            pending_recovery = Some(self.loop_start_secs);
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(target_secs) = pending_recovery {
            self.recover_playback(Some(target_secs));
        }
    }

    fn try_take_latest_video_frame(&mut self) -> Option<VideoFrameData> {
        let latest = {
            let active = self.inner.as_ref()?;
            if self.muted {
                if let Some(audio_rx) = active.audio_rx.as_ref() {
                    while audio_rx.try_recv().is_ok() {}
                }
            }
            // 只保留最新一帧避免积压掉帧
            let mut latest = None;
            while let Ok(frame) = active.video_rx.try_recv() {
                latest = Some(frame);
            }
            latest?
        };

        let color_info = map_erika_color_info(
            latest.frame.color_range(),
            latest.frame.matrix_coefficients(),
            latest.frame.transfer_function(),
        );
        // 先判断硬件解码帧（D3D11VA / VideoToolbox 等）再通过 av_hwframe_transfer_data 下传至系统内存，
        // 避免对硬件像素格式直接调用 to_planar_frame() 触发 swscaler 不支持硬件格式的报错刷屏。
        let planar = if latest.frame.has_hw_frames_context()
            || latest.frame.is_d3d11va()
            || latest.frame.is_videotoolbox()
        {
            let hw = latest.frame.decoded_frame()?;
            match hw.transfer_to_system_memory() {
                Ok(sw) => {
                    self.consecutive_hw_import_failures = 0;
                    sw.to_planar_frame()?
                }
                Err(err) => {
                    self.consecutive_hw_import_failures =
                        self.consecutive_hw_import_failures.saturating_add(1);
                    eprintln!(
                        "[saki_video] 硬件帧下传系统内存失败 ({}/{}): {err}",
                        self.consecutive_hw_import_failures, HW_IMPORT_FAILURE_FALLBACK_THRESHOLD
                    );
                    if self.consecutive_hw_import_failures >= HW_IMPORT_FAILURE_FALLBACK_THRESHOLD {
                        if let Some(active) = self.inner.as_ref() {
                            let codec = active
                                .player
                                .tracks()
                                .into_iter()
                                .find(|t| t.kind == erika::TrackKind::Video && t.selected)
                                .and_then(|t| t.codec);
                            let failure = erika::VideoFrameImportFailure {
                                decode_backend: latest.decode_backend,
                                mediacodec_surface: false,
                                codec,
                                pixel_format: latest.frame.pixel_format(),
                                line_sizes: latest.frame.line_sizes(),
                                width: latest.frame.width(),
                                height: latest.frame.height(),
                                generation: latest.generation,
                                reason: format!("hw_transfer_to_system_memory_failed: {err}"),
                            };
                            if let Err(report_err) =
                                active.player.report_video_frame_import_failure(failure)
                            {
                                eprintln!(
                                    "[saki_video] 上报硬件帧导入失败并请求回退软解失败: {report_err}"
                                );
                            }
                        }
                        self.consecutive_hw_import_failures = 0;
                    }
                    return None;
                }
            }
        } else {
            let p = latest.frame.to_planar_frame()?;
            self.consecutive_hw_import_failures = 0;
            p
        };

        if let Some(pts) = latest.pts {
            self.last_known_position_secs = pts.as_secs_f64();
        }
        let (luma, chroma) = match planar.format {
            erika::ffmpeg::PlanarPixelFormat::Nv12 => (planar.luma, planar.chroma),
            erika::ffmpeg::PlanarPixelFormat::P010 => (
                planar.luma.chunks_exact(2).map(|c| c[1]).collect(),
                planar.chroma.chunks_exact(2).map(|c| c[1]).collect(),
            ),
        };
        Some(VideoFrameData::Nv12 {
            width: planar.width,
            height: planar.height,
            luma,
            chroma,
            color_info,
        })
    }
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
impl Default for LiberikaVideoPlayer {
    fn default() -> Self {
        Self::new()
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
        self.recovery_throttle.reset();
        self.open_internal(uri, options)
    }

    fn pause(&mut self) {
        let pos = self.position_secs();
        if pos > 0.0 {
            self.last_known_position_secs = pos;
        }
        self.user_paused = true;
        self.status = VideoStatus::Paused;
        self.stall_watchdog.reset(Instant::now());
        if let Some(active) = self.inner.as_ref() {
            let _ = active.player.pause();
        }
    }

    fn resume(&mut self) {
        // 先消费挂后台期间可能累积的 Error/Stopped/Closed/Ended 事件，再结合实时状态判断是否需要自愈重建
        self.drain_events();
        self.user_paused = false;

        let backend_state = self.inner.as_ref().map(|a| a.player.state());
        let needs_recovery = self.inner.is_none()
            || matches!(self.status, VideoStatus::Error | VideoStatus::Ended)
            || matches!(
                backend_state,
                Some(
                    erika::PlayerState::Error
                        | erika::PlayerState::Closed
                        | erika::PlayerState::Stopped
                )
            );

        if needs_recovery {
            if self.current_uri.is_some() {
                let target = self.resume_recovery_position();
                self.recover_playback(Some(target));
            }
            return;
        }

        if self.status == VideoStatus::Opening {
            self.stall_watchdog.reset(Instant::now());
            return;
        }

        let play_result = self
            .inner
            .as_ref()
            .map(|active| Self::play_or_already_playing(&active.player));
        match play_result {
            Some(Ok(())) => {
                self.status = VideoStatus::Playing;
                self.stall_watchdog.reset(Instant::now());
            }
            Some(Err(err)) => {
                eprintln!("[saki_video] resume() 启动播放失败，尝试自愈重建: {err}");
                let target = self.resume_recovery_position();
                self.recover_playback(Some(target));
            }
            None => {}
        }
    }

    fn stop(&mut self) {
        if let Some(active) = self.inner.take() {
            let _ = active.player.close();
            while active.video_rx.try_recv().is_ok() {}
            if let Some(audio_rx) = active.audio_rx {
                while audio_rx.try_recv().is_ok() {}
            }
        }
        self.status = VideoStatus::Idle;
        self.looping = false;
        self.loop_start_secs = 0.0;
        self.muted = false;
        self.pending_start_secs = 0.0;
        self.current_uri = None;
        self.user_paused = false;
        self.last_known_position_secs = 0.0;
        self.preferred_audio_track_id = None;
        self.consecutive_hw_import_failures = 0;
        self.recovery_throttle.reset();
        self.stall_watchdog.clear();
    }

    fn seek(&mut self, secs: f64) {
        let clamped = secs.max(0.0);
        self.last_known_position_secs = clamped;
        if self.status == VideoStatus::Opening {
            self.pending_start_secs = clamped;
            self.stall_watchdog.reset(Instant::now());
            return;
        }

        let backend_dead = matches!(
            self.inner.as_ref().map(|a| a.player.state()),
            Some(erika::PlayerState::Error | erika::PlayerState::Closed)
        );
        if self.status == VideoStatus::Error || self.inner.is_none() || backend_dead {
            if self.current_uri.is_some() {
                self.recover_playback(Some(clamped));
            }
            return;
        }

        let ensure_playing =
            self.status == VideoStatus::Ended || (self.looping && !self.user_paused);
        let mut needs_recovery = false;
        if let Some(active) = self.inner.as_ref() {
            match active.player.seek(Duration::from_secs_f64(clamped)) {
                Ok(()) => {
                    self.stall_watchdog.reset(Instant::now());
                    if ensure_playing {
                        match Self::play_or_already_playing(&active.player) {
                            Ok(()) => {
                                self.status = VideoStatus::Playing;
                            }
                            Err(err) => {
                                eprintln!(
                                    "[saki_video] seek({clamped:.3}s) 后恢复播放失败，尝试自愈重建: {err}"
                                );
                                needs_recovery = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    eprintln!("[saki_video] seek({clamped:.3}s) 失败，尝试自愈重建: {err}");
                    needs_recovery = true;
                }
            }
        }
        if needs_recovery && self.current_uri.is_some() {
            self.recover_playback(Some(clamped));
        }
    }

    fn set_looping(&mut self, looping: bool) {
        self.looping = looping;
    }

    fn set_loop_start_secs(&mut self, secs: f64) {
        self.loop_start_secs = secs.max(0.0);
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        let Some(active) = self.inner.as_mut() else {
            return;
        };
        if muted {
            if let Some(track_id) = active.player.track_selection().audio {
                self.preferred_audio_track_id = Some(track_id);
            }
            active.audio_rx = None;
            let _ = active.player.select_audio_track(None);
        } else {
            if active.audio_rx.is_none() {
                active.audio_rx = Some(active.player.subscribe_audio_frames());
            }
            if active.player.track_selection().audio.is_none() {
                if let Some(track_id) =
                    Self::resolve_audio_track_id(&active.player, self.preferred_audio_track_id)
                {
                    let _ = active.player.select_audio_track(Some(track_id));
                }
            }
        }
    }

    fn set_playback_rate(&mut self, rate: f32) {
        self.playback_rate = (rate as f64).clamp(0.1, 16.0);
        if self.status != VideoStatus::Opening {
            if let Some(active) = self.inner.as_ref() {
                let _ = active.player.set_playback_rate(self.playback_rate);
            }
        }
    }

    fn position_secs(&self) -> f64 {
        self.inner
            .as_ref()
            .map(|a| a.player.playback_snapshot().media_time().as_secs_f64())
            .unwrap_or(0.0)
    }

    fn duration_secs(&self) -> f64 {
        self.inner
            .as_ref()
            .and_then(|a| a.player.duration())
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }

    fn status(&self) -> VideoStatus {
        self.status
    }

    fn poll_video_frame(&mut self) -> Option<VideoFrameData> {
        self.drain_events();
        let now = Instant::now();
        let frame_out = self.try_take_latest_video_frame();
        let watchdog_active =
            self.looping && !self.user_paused && self.status == VideoStatus::Playing;
        if self
            .stall_watchdog
            .check_poll(now, watchdog_active, frame_out.is_some())
        {
            eprintln!(
                "[saki_video] 前台循环播放连续 {}s 未收到新视频帧，触发自愈重建",
                WATCHDOG_STALL_TIMEOUT.as_secs()
            );
            self.recover_playback(Some(self.loop_start_secs));
        }
        frame_out
    }

    fn poll_audio_chunks(&mut self) -> Vec<VideoAudioChunk> {
        self.drain_events();
        if self.muted {
            return Vec::new();
        }
        let Some(active) = self.inner.as_ref() else {
            return Vec::new();
        };
        let Some(audio_rx) = active.audio_rx.as_ref() else {
            return Vec::new();
        };
        let mut chunks = Vec::new();
        while let Ok(pcm) = audio_rx.try_recv() {
            chunks.push(VideoAudioChunk {
                samples: pcm.frame.samples,
                sample_rate: pcm.frame.format.sample_rate,
                channels: pcm.frame.format.channels as u16,
            });
        }
        chunks
    }
}

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
fn map_erika_color_info(
    range: erika::renderer::pipeline::ColorRange,
    matrix: erika::renderer::pipeline::MatrixCoefficients,
    transfer: erika::TransferFunction,
) -> VideoColorInfo {
    VideoColorInfo {
        full_range: matches!(range, erika::renderer::pipeline::ColorRange::Full),
        matrix: match matrix {
            erika::renderer::pipeline::MatrixCoefficients::Bt601 => VideoColorMatrix::Bt601,
            _ => VideoColorMatrix::Bt709,
        },
        transfer: match transfer {
            erika::TransferFunction::Bt1886 => VideoColorTransfer::Bt1886,
            _ => VideoColorTransfer::Srgb,
        },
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
        use erika::renderer::pipeline::{ColorRange, MatrixCoefficients};
        use erika::TransferFunction;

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

        // 静音状态下创建底层播放器不订阅音频流
        player.muted = true;
        player.recreate_player();
        assert!(
            player.inner.as_ref().unwrap().audio_rx.is_none(),
            "静音重建时不应订阅音频帧通道"
        );
        assert!(player.poll_audio_chunks().is_empty());

        // 解除静音时重新订阅音频帧通道
        player.set_muted(false);
        assert!(!player.muted);
        assert!(
            player.inner.as_ref().unwrap().audio_rx.is_some(),
            "取消静音后应重新订阅音频帧通道"
        );

        // 再次静音时立即释放音频接收端
        player.set_muted(true);
        assert!(player.muted);
        assert!(
            player.inner.as_ref().unwrap().audio_rx.is_none(),
            "再次静音后应丢弃音频帧通道避免背压"
        );

        // 清理测试创建的播放器线程
        player.stop();
        assert!(player.inner.is_none());
        assert!(!player.muted);
    }

    #[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
    #[test]
    fn pause_and_resume_track_user_paused_state() {
        let mut player = LiberikaVideoPlayer::new();
        player.recreate_player();
        player.status = VideoStatus::Playing;

        player.pause();
        assert!(player.user_paused);
        assert_eq!(player.status(), VideoStatus::Paused);

        // 没有 current_uri 且底层未打开媒体时 resume 清除 user_paused 而不 panic
        player.resume();
        assert!(!player.user_paused);

        player.stop();
        assert!(!player.user_paused);
        assert_eq!(player.status(), VideoStatus::Idle);
    }
}
