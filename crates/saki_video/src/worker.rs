//! `liberika` (`erika`) 后台视频解码、硬件帧回读、无缝循环与短片热备工作线程。
//!
//! 设计目标：
//! 1. **主线程零阻塞**：`erika::Player` 的 `open()` / `close()` / `seek()`、硬件帧回读
//!    （`transfer_to_system_memory`）与平面转换（`to_planar_frame`）全部在后台工作线程执行；
//! 2. **硬件表面最短存活期**：硬件 `AVFrame`（D3D11VA / VideoToolbox）在完成系统内存回读后
//!    立即在后台线程 `drop`，绝不跨越帧周期滞留；销毁播放器前严格先排空并丢弃通道内所有帧再 `close()`；
//! 3. **无缝后台循环**：`looping == true` 视频到达 EOF 时由后台线程第一时间完成
//!    `seek(loop_start)` + `play()` + preroll，对外 `VideoStatus` 全程保持 `Playing` 不抖动；
//! 4. **短转场热备复用（TTL 自动回收）**：针对 `glitch_video` 等短本地视频（<= 10s），
//!    `stop()` 后暂停并复位到 0s 保留最多 10 秒热备；同 URI 再次打开免重建 D3D11VA 设备与表面池，
//!    到期或切换 URI / Drop 时彻底销毁并释放全部硬件句柄与 CPU 缓冲池。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

fn video_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SAKI_VIDEO_DEBUG")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
    })
}

use crossbeam_channel::{Receiver, RecvTimeoutError, Select, Sender};

use crate::pool::{FrameBufferPool, downconvert_p010_into_pool};
use crate::{
    VideoAudioChunk, VideoColorInfo, VideoColorMatrix, VideoColorTransfer, VideoFrameData,
    VideoOpenOptions, VideoStatus,
};

pub(crate) const RECOVERY_COOLDOWN: Duration = Duration::from_millis(300);
pub(crate) const HW_IMPORT_FAILURE_FALLBACK_THRESHOLD: u32 = 3;

/// 短片热备最大允许时长（秒）：仅短本地视频（如故障转场、短循环片段）在 `stop()` 后保留短期热备。
pub(crate) const SHORT_STANDBY_MAX_DURATION_SECS: f64 = 10.0;
/// 短片热备最大空闲存活时间：超时无复用即彻底销毁解码器与全部缓冲，零常驻内存负担。
pub(crate) const SHORT_STANDBY_TTL: Duration = Duration::from_secs(10);
/// 活跃播放时 `Select` 超时周期，用于兜底巡检底层异常状态与清理延迟释放队列。
const WORKER_ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// 音频队列上限，防止调用方未及时消费 PCM 造成无界内存增长。
const MAX_QUEUED_AUDIO_CHUNKS: usize = 24;

/// 自愈重建冷却节流器：限制在冷却窗口（300ms）内最多触发一次重建，防止异常风暴。
#[derive(Debug, Default)]
pub(crate) struct RecoveryThrottle {
    last_attempt_at: Option<Instant>,
}

impl RecoveryThrottle {
    pub(crate) fn try_acquire(&mut self, now: Instant) -> bool {
        if let Some(last) = self.last_attempt_at {
            if now.saturating_duration_since(last) < RECOVERY_COOLDOWN {
                return false;
            }
        }
        self.last_attempt_at = Some(now);
        true
    }

    pub(crate) fn reset(&mut self) {
        self.last_attempt_at = None;
    }
}

/// 主线程与后台线程共享的媒体 I/O 缓冲（仅持微秒级短锁，绝不跨 I/O 持有）。
#[derive(Debug, Default)]
pub(crate) struct SharedMediaIo {
    pub(crate) ready_frame: Option<VideoFrameData>,
    pub(crate) frame_pool: FrameBufferPool,
    pub(crate) audio_chunks: VecDeque<VideoAudioChunk>,
    pub(crate) published_frame_seq: u64,
}

impl SharedMediaIo {
    /// 后台发布新就绪帧：若前序帧尚未被主线程取走，自动回收到复用池避免丢失预分配内存。
    pub(crate) fn publish_frame(&mut self, frame: VideoFrameData) {
        if let Some(prev) = self.ready_frame.replace(frame) {
            self.frame_pool.recycle_frame(prev, false);
        }
        self.published_frame_seq = self.published_frame_seq.wrapping_add(1);
    }

    /// 丢弃待展示帧与积压音频（帧内存回收进复用池）。
    pub(crate) fn discard_pending_media(&mut self, from_main_thread: bool) {
        if let Some(prev) = self.ready_frame.take() {
            self.frame_pool.recycle_frame(prev, from_main_thread);
        }
        self.audio_chunks.clear();
    }

    /// 完全清空并释放所有帧缓冲与音频缓冲。
    pub(crate) fn clear_all(&mut self) {
        self.ready_frame = None;
        self.audio_chunks.clear();
        self.audio_chunks.shrink_to_fit();
        self.frame_pool.clear_and_release();
    }
}

/// 主线程 O(1) 读取的播放状态与时钟快照。
#[derive(Debug)]
pub(crate) struct SharedPlaybackMeta {
    pub(crate) session_gen: u64,
    pub(crate) status: VideoStatus,
    pub(crate) clock_base_secs: f64,
    pub(crate) clock_anchor: Option<Instant>,
    pub(crate) clock_rate: f64,
    pub(crate) clock_running: bool,
    pub(crate) duration_secs: f64,
    pub(crate) audio_subscribed: bool,
    pub(crate) has_active_backend: bool,
    pub(crate) has_standby_backend: bool,
    pub(crate) standby_reuse_count: u64,
}

impl Default for SharedPlaybackMeta {
    fn default() -> Self {
        Self {
            session_gen: 0,
            status: VideoStatus::Idle,
            clock_base_secs: 0.0,
            clock_anchor: None,
            clock_rate: 1.0,
            clock_running: false,
            duration_secs: 0.0,
            audio_subscribed: false,
            has_active_backend: false,
            has_standby_backend: false,
            standby_reuse_count: 0,
        }
    }
}

impl SharedPlaybackMeta {
    pub(crate) fn current_position_secs(&self) -> f64 {
        let pos = if self.clock_running {
            match self.clock_anchor {
                Some(anchor) => {
                    self.clock_base_secs
                        + anchor.elapsed().as_secs_f64() * self.clock_rate.max(0.0)
                }
                None => self.clock_base_secs,
            }
        } else {
            self.clock_base_secs
        };
        let clamped = pos.max(0.0);
        if self.duration_secs > 0.0 {
            clamped.min(self.duration_secs)
        } else {
            clamped
        }
    }
}

/// 主线程与后台线程共享容器。
///
/// 锁约定：`io` 与 `meta` 永远互相独立加锁，绝不嵌套获取，彻底杜绝死锁。
pub(crate) struct SharedVideoState {
    pub(crate) latest_session_gen: AtomicU64,
    pub(crate) io: Mutex<SharedMediaIo>,
    pub(crate) meta: Mutex<SharedPlaybackMeta>,
}

impl SharedVideoState {
    pub(crate) fn new() -> Self {
        Self {
            latest_session_gen: AtomicU64::new(0),
            io: Mutex::new(SharedMediaIo::default()),
            meta: Mutex::new(SharedPlaybackMeta::default()),
        }
    }
}

pub(crate) enum WorkerCommand {
    Open {
        session_gen: u64,
        uri: String,
        options: VideoOpenOptions,
        loop_start_secs: f64,
    },
    Pause {
        session_gen: u64,
    },
    Resume {
        session_gen: u64,
    },
    Stop {
        session_gen: u64,
        allow_standby: bool,
    },
    Seek {
        session_gen: u64,
        secs: f64,
    },
    SetLooping {
        session_gen: u64,
        looping: bool,
    },
    SetLoopStartSecs {
        session_gen: u64,
        secs: f64,
    },
    SetMuted {
        session_gen: u64,
        muted: bool,
    },
    SetPlaybackRate {
        session_gen: u64,
        rate: f64,
    },
    Recover {
        session_gen: u64,
        target_secs: f64,
    },
    #[cfg(test)]
    SyncBarrier(Sender<()>),
    #[cfg(test)]
    CreateBarePlayerForTest {
        session_gen: u64,
        muted: bool,
    },
    #[cfg(test)]
    SetStandbyTtlForTest(Duration),
    Shutdown,
}

pub(crate) struct WorkerHandle {
    pub(crate) cmd_tx: Sender<WorkerCommand>,
    join_handle: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    pub(crate) fn spawn(shared: Arc<SharedVideoState>) -> Self {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let join_handle = thread::Builder::new()
            .name("saki-video-worker".to_string())
            .spawn(move || {
                let mut worker = VideoWorker::new(cmd_rx, shared);
                worker.run();
            })
            .expect("spawn saki-video-worker thread");
        Self {
            cmd_tx,
            join_handle: Some(join_handle),
        }
    }

    pub(crate) fn shutdown(mut self) {
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

struct ActiveErika {
    player: erika::Player,
    events: Receiver<erika::PlayerEvent>,
    video_rx: Receiver<erika::PlayerVideoFrame>,
    audio_rx: Option<Receiver<erika::PlayerAudioFrame>>,
}

struct StandbyErika {
    uri: String,
    active: ActiveErika,
    duration_secs: f64,
    preferred_audio_track_id: Option<i64>,
    entered_at: Instant,
    rewound_to_zero: bool,
}

struct VideoWorker {
    cmd_rx: Receiver<WorkerCommand>,
    shared: Arc<SharedVideoState>,
    active: Option<ActiveErika>,
    standby: Option<StandbyErika>,
    standby_ttl: Duration,
    active_session_gen: u64,
    current_uri: Option<String>,
    looping: bool,
    loop_start_secs: f64,
    muted: bool,
    playback_rate: f64,
    pending_start_secs: f64,
    user_paused: bool,
    last_known_position_secs: f64,
    duration_secs: f64,
    preferred_audio_track_id: Option<i64>,
    consecutive_hw_import_failures: u32,
    recovery_throttle: RecoveryThrottle,
    logged_debug_for_current_session: bool,
    should_shutdown: bool,
}

impl VideoWorker {
    fn new(cmd_rx: Receiver<WorkerCommand>, shared: Arc<SharedVideoState>) -> Self {
        Self {
            cmd_rx,
            shared,
            active: None,
            standby: None,
            standby_ttl: SHORT_STANDBY_TTL,
            active_session_gen: 0,
            current_uri: None,
            looping: false,
            loop_start_secs: 0.0,
            muted: false,
            playback_rate: 1.0,
            pending_start_secs: 0.0,
            user_paused: false,
            last_known_position_secs: 0.0,
            duration_secs: 0.0,
            preferred_audio_track_id: None,
            consecutive_hw_import_failures: 0,
            recovery_throttle: RecoveryThrottle::default(),
            logged_debug_for_current_session: false,
            should_shutdown: false,
        }
    }

    fn run(&mut self) {
        while !self.should_shutdown {
            self.drain_commands();
            if self.should_shutdown {
                break;
            }

            // 后台线程统一释放主线程归还的多余平面缓冲，避免主线程触发 VirtualFree
            if let Ok(mut io) = self.shared.io.lock() {
                io.frame_pool.drain_retired_on_worker();
            }

            if self.active.is_some() {
                self.wait_active_tick();
                self.drain_commands();
                if self.should_shutdown {
                    break;
                }
                self.drain_active_events();
                self.drain_active_video_frames();
                self.drain_active_audio_frames();
                self.check_backend_health();
            } else if let Some(entered_at) = self.standby.as_ref().map(|s| s.entered_at) {
                let remaining = self.standby_ttl.saturating_sub(entered_at.elapsed());
                if remaining.is_zero() {
                    self.teardown_standby(true);
                    continue;
                }
                match self.cmd_rx.recv_timeout(remaining) {
                    Ok(cmd) => self.handle_command(cmd),
                    Err(RecvTimeoutError::Timeout) => self.teardown_standby(true),
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                // 完全空闲（既无活跃播放也无短片热备）时彻底清零帧池与残留音频缓冲
                if let Ok(mut io) = self.shared.io.lock() {
                    io.clear_all();
                }
                match self.cmd_rx.recv() {
                    Ok(cmd) => self.handle_command(cmd),
                    Err(_) => break,
                }
            }
        }

        self.teardown_active();
        self.teardown_standby(true);
        if let Ok(mut io) = self.shared.io.lock() {
            io.clear_all();
        }
        self.publish_backend_flags();
    }

    fn wait_active_tick(&self) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let mut sel = Select::new();
        sel.recv(&self.cmd_rx);
        sel.recv(&active.events);
        sel.recv(&active.video_rx);
        if let Some(audio_rx) = active.audio_rx.as_ref() {
            sel.recv(audio_rx);
        }
        let _ = sel.ready_timeout(WORKER_ACTIVE_POLL_INTERVAL);
    }

    fn drain_commands(&mut self) {
        while !self.should_shutdown {
            match self.cmd_rx.try_recv() {
                Ok(cmd) => self.handle_command(cmd),
                Err(_) => break,
            }
        }
    }

    fn is_session_current(&self, session_gen: u64) -> bool {
        session_gen != 0 && self.shared.latest_session_gen.load(Ordering::Acquire) == session_gen
    }

    fn handle_command(&mut self, cmd: WorkerCommand) {
        match cmd {
            WorkerCommand::Open {
                session_gen,
                uri,
                options,
                loop_start_secs,
            } => {
                // 若主线程随后已发出更新的 Open 或 Stop，跳过已过期的冷打开请求，避免无谓消耗。
                if !self.is_session_current(session_gen) {
                    return;
                }
                self.recovery_throttle.reset();
                self.loop_start_secs = loop_start_secs.max(0.0);
                self.open_on_worker(session_gen, &uri, options, false);
            }
            WorkerCommand::Pause { session_gen } => {
                if !self.is_session_current(session_gen) || self.active_session_gen != session_gen
                {
                    return;
                }
                self.user_paused = true;
                if let Some(active) = self.active.as_ref() {
                    let pos = active.player.playback_snapshot().media_time().as_secs_f64();
                    if pos > 0.0 {
                        self.last_known_position_secs = pos;
                    }
                    let _ = active.player.pause();
                }
                self.update_meta_if_current(|meta| {
                    meta.status = VideoStatus::Paused;
                    meta.clock_base_secs = self.last_known_position_secs;
                    meta.clock_anchor = None;
                    meta.clock_running = false;
                });
            }
            WorkerCommand::Resume { session_gen } => {
                if !self.is_session_current(session_gen) || self.active_session_gen != session_gen
                {
                    return;
                }
                self.drain_active_events();
                self.user_paused = false;

                let backend_state = self.active.as_ref().map(|a| a.player.state());
                let needs_recovery = self.active.is_none()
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
                        self.recover_playback_on_worker(Some(target));
                    }
                    return;
                }

                if matches!(backend_state, Some(erika::PlayerState::Opening)) {
                    return;
                }

                let play_res = self
                    .active
                    .as_ref()
                    .map(|active| Self::play_or_already_playing(&active.player));
                match play_res {
                    Some(Ok(())) => {
                        let now = Instant::now();
                        let pos = self
                            .active
                            .as_ref()
                            .map(|a| a.player.playback_snapshot().media_time().as_secs_f64())
                            .unwrap_or(self.last_known_position_secs);
                        self.last_known_position_secs = pos;
                        self.update_meta_if_current(|meta| {
                            meta.status = VideoStatus::Playing;
                            meta.clock_base_secs = pos;
                            meta.clock_anchor = Some(now);
                            meta.clock_rate = self.playback_rate;
                            meta.clock_running = true;
                        });
                    }
                    Some(Err(err)) => {
                        eprintln!("[saki_video] resume() 启动播放失败，尝试后台自愈重建: {err}");
                        let target = self.resume_recovery_position();
                        self.recover_playback_on_worker(Some(target));
                    }
                    None => {}
                }
            }
            WorkerCommand::Stop {
                session_gen,
                allow_standby,
            } => {
                // Stop 总是立即终止旧会话；若已有更新的 Open 在后，只清旧 active 不动新 session_gen 状态。
                self.active_session_gen = session_gen;
                self.stop_active_with_optional_standby(allow_standby);
                self.looping = false;
                self.loop_start_secs = 0.0;
                self.muted = false;
                self.pending_start_secs = 0.0;
                self.current_uri = None;
                self.user_paused = false;
                self.last_known_position_secs = 0.0;
                self.duration_secs = 0.0;
                self.preferred_audio_track_id = None;
                self.consecutive_hw_import_failures = 0;
                self.recovery_throttle.reset();
                self.logged_debug_for_current_session = false;
                self.publish_backend_flags();
            }
            WorkerCommand::Seek { session_gen, secs } => {
                if !self.is_session_current(session_gen) || self.active_session_gen != session_gen
                {
                    return;
                }
                let clamped = secs.max(0.0);
                self.last_known_position_secs = clamped;
                if self.active.is_none() {
                    if self.current_uri.is_some() {
                        self.recover_playback_on_worker(Some(clamped));
                    }
                    return;
                }
                let backend_state = self.active.as_ref().map(|a| a.player.state());
                if matches!(backend_state, Some(erika::PlayerState::Opening)) {
                    self.pending_start_secs = clamped;
                    return;
                }
                if matches!(
                    backend_state,
                    Some(erika::PlayerState::Error | erika::PlayerState::Closed)
                ) {
                    if self.current_uri.is_some() {
                        self.recover_playback_on_worker(Some(clamped));
                    }
                    return;
                }
                let ensure_playing = !self.user_paused
                    && (self.looping
                        || matches!(
                            backend_state,
                            Some(erika::PlayerState::Stopped | erika::PlayerState::Playing)
                        ));
                let mut needs_recovery = false;
                if let Some(active) = self.active.as_ref() {
                    // 显式 seek 前排空旧帧，防止展示旧时间点的残留硬件帧
                    while active.video_rx.try_recv().is_ok() {}
                    match active.player.seek(Duration::from_secs_f64(clamped)) {
                        Ok(()) => {
                            if ensure_playing {
                                match Self::play_or_already_playing(&active.player) {
                                    Ok(()) => {
                                        let now = Instant::now();
                                        self.update_meta_if_current(|meta| {
                                            meta.status = VideoStatus::Playing;
                                            meta.clock_base_secs = clamped;
                                            meta.clock_anchor = Some(now);
                                            meta.clock_rate = self.playback_rate;
                                            meta.clock_running = true;
                                        });
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "[saki_video] seek({clamped:.3}s) 后恢复播放失败，尝试后台自愈重建: {err}"
                                        );
                                        needs_recovery = true;
                                    }
                                }
                            } else {
                                self.update_meta_if_current(|meta| {
                                    meta.clock_base_secs = clamped;
                                    meta.clock_anchor = None;
                                    meta.clock_running = false;
                                });
                            }
                        }
                        Err(err) => {
                            eprintln!(
                                "[saki_video] seek({clamped:.3}s) 失败，尝试后台自愈重建: {err}"
                            );
                            needs_recovery = true;
                        }
                    }
                }
                if needs_recovery && self.current_uri.is_some() {
                    self.recover_playback_on_worker(Some(clamped));
                }
            }
            WorkerCommand::SetLooping {
                session_gen,
                looping,
            } => {
                if self.active_session_gen == session_gen {
                    self.looping = looping;
                }
            }
            WorkerCommand::SetLoopStartSecs { session_gen, secs } => {
                if self.active_session_gen == session_gen {
                    self.loop_start_secs = secs.max(0.0);
                }
            }
            WorkerCommand::SetMuted { session_gen, muted } => {
                if self.active_session_gen != session_gen {
                    return;
                }
                self.muted = muted;
                self.apply_muted_to_active(muted);
                self.publish_backend_flags();
            }
            WorkerCommand::SetPlaybackRate { session_gen, rate } => {
                if self.active_session_gen != session_gen {
                    return;
                }
                self.playback_rate = rate.clamp(0.1, 16.0);
                if let Some(active) = self.active.as_ref() {
                    if active.player.state() != erika::PlayerState::Opening {
                        let _ = active.player.set_playback_rate(self.playback_rate);
                    }
                }
                let now = Instant::now();
                self.update_meta_if_current(|meta| {
                    if meta.clock_running {
                        meta.clock_base_secs = meta.current_position_secs();
                        meta.clock_anchor = Some(now);
                    }
                    meta.clock_rate = self.playback_rate;
                });
            }
            WorkerCommand::Recover {
                session_gen,
                target_secs,
            } => {
                if !self.is_session_current(session_gen) || self.active_session_gen != session_gen
                {
                    return;
                }
                self.recover_playback_on_worker(Some(target_secs));
            }
            #[cfg(test)]
            WorkerCommand::SyncBarrier(tx) => {
                let _ = tx.send(());
            }
            #[cfg(test)]
            WorkerCommand::CreateBarePlayerForTest { session_gen, muted } => {
                self.active_session_gen = session_gen;
                self.muted = muted;
                self.teardown_active();
                self.active = Some(Self::spawn_erika_player(muted));
                self.publish_backend_flags();
            }
            #[cfg(test)]
            WorkerCommand::SetStandbyTtlForTest(ttl) => {
                self.standby_ttl = ttl;
            }
            WorkerCommand::Shutdown => {
                self.should_shutdown = true;
            }
        }
    }

    fn spawn_erika_player(muted: bool) -> ActiveErika {
        // 收紧 erika 通道容量，减少每路播放器的帧队列与控制通道常驻内存
        // （注：erika v0.3.8 内部 DEMUX_PACKET_QUEUE_LIMIT=512 与解码帧内部队列上限为硬编码常量，未通过 PlayerConfig 暴露）
        let config = erika::PlayerConfig {
            event_channel_capacity: 64,
            video_frame_queue_capacity: 2,
            audio_frame_queue_capacity: if muted { 1 } else { 32 },
            subtitle_frame_queue_capacity: 1,
            ..erika::PlayerConfig::default()
        };
        let player = erika::Player::new(config);
        let events = player.subscribe();
        let video_rx = player.subscribe_video_frames();
        // 静音通道不订阅音频流，根除未消费 PCM 导致的 `audio_output_backpressure` 致命超时
        let audio_rx = if muted {
            None
        } else {
            Some(player.subscribe_audio_frames())
        };
        ActiveErika {
            player,
            events,
            video_rx,
            audio_rx,
        }
    }

    /// 严格顺序销毁 `ActiveErika`：先排空并丢弃所有通道里的硬件帧（释放 D3D11VA/VideoToolbox
    /// 表面引用），再 `player.close()` 关闭解码线程与硬件上下文，防止任何表面或句柄泄漏。
    fn teardown_erika(active: ActiveErika) {
        let ActiveErika {
            player,
            events,
            video_rx,
            audio_rx,
        } = active;
        while video_rx.try_recv().is_ok() {}
        drop(video_rx);
        if let Some(rx) = audio_rx {
            while rx.try_recv().is_ok() {}
            drop(rx);
        }
        while events.try_recv().is_ok() {}
        drop(events);
        let _ = player.close();
        drop(player);
    }

    fn teardown_active(&mut self) {
        if let Some(active) = self.active.take() {
            Self::teardown_erika(active);
        }
    }

    fn teardown_standby(&mut self, release_pool_if_idle: bool) {
        if let Some(standby) = self.standby.take() {
            Self::teardown_erika(standby.active);
        }
        if release_pool_if_idle && self.active.is_none() {
            if let Ok(mut io) = self.shared.io.lock() {
                io.clear_all();
            }
        }
        self.publish_backend_flags();
    }

    /// 停止当前播放：对符合条件的短本地视频（<= 10s）进入短期暂停热备（预先复位到 0s），
    /// 对长视频、流媒体或异常实例立即彻底销毁释放。
    fn stop_active_with_optional_standby(&mut self, allow_standby: bool) {
        let Some(mut active) = self.active.take() else {
            if !allow_standby {
                self.teardown_standby(true);
            }
            return;
        };

        let uri = self.current_uri.clone();
        let duration = active
            .player
            .duration()
            .map(|d| d.as_secs_f64())
            .unwrap_or(self.duration_secs);
        let backend_state = active.player.state();
        let eligible_for_standby = allow_standby
            && uri.as_deref().is_some_and(|u| !u.contains("://"))
            && duration.is_finite()
            && duration > 0.0
            && duration <= SHORT_STANDBY_MAX_DURATION_SECS
            && !matches!(
                backend_state,
                erika::PlayerState::Idle
                    | erika::PlayerState::Opening
                    | erika::PlayerState::Error
                    | erika::PlayerState::Closed
            );

        if eligible_for_standby {
            // 释放之前的旧热备，确保单实例最多只保留 1 个短片热备
            if let Some(old_standby) = self.standby.take() {
                Self::teardown_erika(old_standby.active);
            }
            // 暂停并退订音频、排空全部硬件视频帧，再静默预 seek(0) 准备下次零重建秒开
            let _ = active.player.pause();
            if let Some(rx) = active.audio_rx.take() {
                while rx.try_recv().is_ok() {}
            }
            while active.video_rx.try_recv().is_ok() {}
            let rewound_to_zero = active.player.seek(Duration::ZERO).is_ok();
            while active.video_rx.try_recv().is_ok() {}
            while active.events.try_recv().is_ok() {}
            self.standby = Some(StandbyErika {
                uri: uri.unwrap_or_default(),
                active,
                duration_secs: duration,
                preferred_audio_track_id: self.preferred_audio_track_id,
                entered_at: Instant::now(),
                rewound_to_zero,
            });
            // 停止即刻释放 CPU 平面缓冲池与待播帧，仅保留轻量热备解码器句柄以实现秒开复用
            if let Ok(mut io) = self.shared.io.lock() {
                io.clear_all();
            }
        } else {
            Self::teardown_erika(active);
            self.teardown_standby(false);
            if let Ok(mut io) = self.shared.io.lock() {
                io.clear_all();
            }
        }
    }

    fn try_reuse_standby(&mut self, uri: &str, options: VideoOpenOptions) -> bool {
        let matches_uri = self
            .standby
            .as_ref()
            .is_some_and(|s| s.uri == uri && !matches!(
                s.active.player.state(),
                erika::PlayerState::Error | erika::PlayerState::Closed | erika::PlayerState::Idle
            ));
        if !matches_uri {
            return false;
        }
        let Some(standby) = self.standby.take() else {
            return false;
        };

        self.teardown_active();
        let active = standby.active;
        // 清空休眠期间残留事件与帧
        while active.events.try_recv().is_ok() {}
        while active.video_rx.try_recv().is_ok() {}

        self.preferred_audio_track_id = standby.preferred_audio_track_id;
        self.duration_secs = standby.duration_secs;
        self.active = Some(active);
        self.apply_muted_to_active(options.muted);

        let start_secs = options.start_secs.max(0.0);
        let rate = options.playback_rate.clamp(0.1, 16.0);
        let reuse_res = if let Some(active) = self.active.as_ref() {
            let cur_pos = active.player.playback_snapshot().media_time();
            let need_seek = start_secs > 0.01
                || !standby.rewound_to_zero
                || cur_pos > Duration::from_millis(50);
            let seek_res = if need_seek {
                active.player.seek(Duration::from_secs_f64(start_secs))
            } else {
                Ok(())
            };
            seek_res.and_then(|()| {
                let _ = active.player.set_playback_rate(rate);
                if self.user_paused {
                    Ok(())
                } else {
                    Self::play_or_already_playing(&active.player)
                }
            })
        } else {
            Ok(())
        };

        match reuse_res {
            Ok(()) => {
                let now = Instant::now();
                self.pending_start_secs = 0.0;
                self.last_known_position_secs = start_secs;
                let paused = self.user_paused;
                let duration = self.duration_secs;
                self.update_meta_if_current(|meta| {
                    meta.status = if paused {
                        VideoStatus::Paused
                    } else {
                        VideoStatus::Playing
                    };
                    meta.clock_base_secs = start_secs;
                    meta.clock_anchor = (!paused).then_some(now);
                    meta.clock_rate = rate;
                    meta.clock_running = !paused;
                    meta.duration_secs = duration;
                    meta.standby_reuse_count = meta.standby_reuse_count.saturating_add(1);
                });
                self.publish_backend_flags();
                true
            }
            Err(err) => {
                eprintln!("[saki_video] 短片热备复用失败，自动降级为冷打开 ({uri}): {err}");
                self.teardown_active();
                false
            }
        }
    }

    fn open_on_worker(
        &mut self,
        session_gen: u64,
        uri: &str,
        options: VideoOpenOptions,
        preserve_paused: bool,
    ) {
        self.active_session_gen = session_gen;
        self.looping = options.looping;
        self.muted = options.muted;
        self.playback_rate = options.playback_rate.clamp(0.1, 16.0);
        self.pending_start_secs = options.start_secs.max(0.0);
        self.last_known_position_secs = self.pending_start_secs;
        self.current_uri = Some(uri.to_string());
        self.user_paused = preserve_paused;
        self.preferred_audio_track_id = None;
        self.consecutive_hw_import_failures = 0;
        self.logged_debug_for_current_session = false;

        // 优先尝试同 URI 短片热备复用（免 D3D11VA 重建）
        if self.try_reuse_standby(uri, options) {
            return;
        }

        // 冷打开：先清理旧 active 与旧 standby，防止 D3D11VA 设备重叠占显存
        self.teardown_standby(false);
        self.teardown_active();

        let fresh = Self::spawn_erika_player(self.muted);
        let request = if self.pending_start_secs > 0.01 {
            erika::MediaRequest::new(uri.to_string())
                .with_start_position(Some(Duration::from_secs_f64(self.pending_start_secs)))
        } else {
            erika::MediaRequest::new(uri.to_string())
        };
        let open_res = fresh
            .player
            .open(request)
            .map_err(|e| anyhow::anyhow!("liberika 打开视频失败 {uri}: {e}"));

        // 若打开期间主线程已经发出 Stop 或打开了新视频，立即释放刚打开的播放器。
        if !self.is_session_current(session_gen) {
            Self::teardown_erika(fresh);
            self.publish_backend_flags();
            return;
        }

        if let Err(err) = open_res {
            eprintln!("[saki_video] {err}");
            Self::teardown_erika(fresh);
            self.update_meta_if_current(|meta| {
                meta.status = VideoStatus::Error;
                meta.clock_running = false;
                meta.clock_anchor = None;
            });
            self.publish_backend_flags();
            return;
        }

        self.active = Some(fresh);
        if let Some(active) = self.active.as_ref() {
            let dur = active
                .player
                .duration()
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            self.duration_secs = dur;
            if active.player.state() == erika::PlayerState::Ready {
                self.preferred_audio_track_id =
                    Self::resolve_audio_track_id(&active.player, None);
                if self.muted {
                    let _ = active.player.select_audio_track(None);
                }
                if (self.playback_rate - 1.0).abs() > 0.005 {
                    let _ = active.player.set_playback_rate(self.playback_rate);
                }
                self.pending_start_secs = 0.0;
                if self.user_paused {
                    self.update_meta_if_current(|meta| {
                        meta.status = VideoStatus::Paused;
                        meta.duration_secs = dur;
                        meta.clock_base_secs = self.last_known_position_secs;
                        meta.clock_anchor = None;
                        meta.clock_running = false;
                    });
                } else {
                    match Self::play_or_already_playing(&active.player) {
                        Ok(()) => {
                            let now = Instant::now();
                            self.update_meta_if_current(|meta| {
                                meta.status = VideoStatus::Playing;
                                meta.duration_secs = dur;
                                meta.clock_base_secs = self.last_known_position_secs;
                                meta.clock_anchor = Some(now);
                                meta.clock_rate = self.playback_rate;
                                meta.clock_running = true;
                            });
                        }
                        Err(err) => {
                            eprintln!("[saki_video] Ready 态启动播放失败: {err}");
                            self.update_meta_if_current(|meta| {
                                meta.status = VideoStatus::Error;
                                meta.duration_secs = dur;
                                meta.clock_running = false;
                            });
                        }
                    }
                }
            } else {
                self.update_meta_if_current(|meta| {
                    meta.duration_secs = dur;
                });
            }
        }
        self.publish_backend_flags();
    }

    fn apply_muted_to_active(&mut self, muted: bool) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if muted {
            if let Some(track_id) = active.player.track_selection().audio {
                self.preferred_audio_track_id = Some(track_id);
            }
            if let Some(rx) = active.audio_rx.take() {
                while rx.try_recv().is_ok() {}
            }
            let _ = active.player.select_audio_track(None);
            if let Ok(mut io) = self.shared.io.lock() {
                io.audio_chunks.clear();
            }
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

    fn play_or_already_playing(
        player: &erika::Player,
    ) -> std::result::Result<(), erika::PlayerError> {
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
        if let Some(active) = self.active.as_ref() {
            if active.player.state() == erika::PlayerState::Stopped {
                return fallback;
            }
        }
        let pos = self.last_known_position_secs.max(0.0);
        let duration = self.duration_secs;
        if pos > 0.01 && (duration <= 0.0 || pos < (duration - 0.25).max(0.0)) {
            pos
        } else {
            fallback
        }
    }

    fn recover_playback_on_worker(&mut self, seek_secs: Option<f64>) -> bool {
        let Some(uri) = self.current_uri.clone() else {
            return false;
        };
        let session_gen = self.active_session_gen;
        if !self.is_session_current(session_gen) {
            return false;
        }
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
            "[saki_video] 后台触发播放器自愈重建: uri={uri}, start_secs={target_secs:.3}, looping={}, muted={}",
            opts.looping, opts.muted
        );
        self.open_on_worker(session_gen, &uri, opts, preserve_paused);
        self.active.is_some()
    }

    /// 后台无缝循环重绕：直接完成 `seek(loop_start)` + `play()`，对外保持 `Playing` 状态不断流。
    fn rewind_loop_on_worker(
        active: &ActiveErika,
        loop_start_secs: f64,
        playback_rate: f64,
    ) -> std::result::Result<f64, erika::PlayerError> {
        let target_secs = loop_start_secs.max(0.0);
        let target = Duration::from_secs_f64(target_secs);
        active
            .player
            .seek(target)
            .and_then(|()| Self::play_or_already_playing(&active.player))?;
        if (playback_rate - 1.0).abs() > 0.005 {
            let _ = active.player.set_playback_rate(playback_rate);
        }
        Ok(target_secs)
    }

    fn drain_active_events(&mut self) {
        let mut pending_recovery: Option<f64> = None;
        let mut rewound_this_drain = false;
        let mut status_update: Option<(VideoStatus, Option<(f64, bool)>)> = None;
        let mut duration_update: Option<f64> = None;

        if let Some(active) = self.active.as_ref() {
            while let Ok(ev) = active.events.try_recv() {
                match ev {
                    erika::PlayerEvent::DurationChanged(dur) => {
                        let d = dur.map(|v| v.as_secs_f64()).unwrap_or(0.0);
                        self.duration_secs = d;
                        duration_update = Some(d);
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Ready) => {
                        if let Some(d) = active.player.duration() {
                            self.duration_secs = d.as_secs_f64();
                            duration_update = Some(self.duration_secs);
                        }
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
                            status_update = Some((
                                VideoStatus::Paused,
                                Some((self.last_known_position_secs, false)),
                            ));
                        } else {
                            match Self::play_or_already_playing(&active.player) {
                                Ok(()) => {
                                    status_update = Some((
                                        VideoStatus::Playing,
                                        Some((self.last_known_position_secs, true)),
                                    ));
                                }
                                Err(err) => {
                                    eprintln!("[saki_video] Ready 态启动播放失败: {err}");
                                    if self.looping && self.current_uri.is_some() {
                                        pending_recovery = Some(self.loop_start_secs);
                                        break;
                                    }
                                    status_update = Some((VideoStatus::Error, None));
                                }
                            }
                        }
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Playing) => {
                        status_update = Some((
                            VideoStatus::Playing,
                            Some((self.last_known_position_secs, true)),
                        ));
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Paused) => {
                        if self.user_paused {
                            status_update = Some((
                                VideoStatus::Paused,
                                Some((self.last_known_position_secs, false)),
                            ));
                        }
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Stopped) => {
                        if self.looping && !self.user_paused {
                            match Self::rewind_loop_on_worker(
                                active,
                                self.loop_start_secs,
                                self.playback_rate,
                            ) {
                                Ok(target_secs) => {
                                    self.last_known_position_secs = target_secs;
                                    status_update =
                                        Some((VideoStatus::Playing, Some((target_secs, true))));
                                    rewound_this_drain = true;
                                    continue;
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[saki_video] Stopped 态后台循环重绕失败，准备自愈重建: {err}"
                                    );
                                    if self.current_uri.is_some() {
                                        pending_recovery = Some(self.loop_start_secs);
                                        break;
                                    }
                                }
                            }
                        }
                        status_update = Some((
                            VideoStatus::Ended,
                            Some((self.last_known_position_secs, false)),
                        ));
                    }
                    erika::PlayerEvent::Ended => {
                        if rewound_this_drain {
                            continue;
                        }
                        if self.looping && !self.user_paused {
                            match Self::rewind_loop_on_worker(
                                active,
                                self.loop_start_secs,
                                self.playback_rate,
                            ) {
                                Ok(target_secs) => {
                                    self.last_known_position_secs = target_secs;
                                    status_update =
                                        Some((VideoStatus::Playing, Some((target_secs, true))));
                                    rewound_this_drain = true;
                                    continue;
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[saki_video] Ended 事件后台循环重绕失败，准备自愈重建: {err}"
                                    );
                                    if self.current_uri.is_some() {
                                        pending_recovery = Some(self.loop_start_secs);
                                        break;
                                    }
                                }
                            }
                        }
                        status_update = Some((
                            VideoStatus::Ended,
                            Some((self.last_known_position_secs, false)),
                        ));
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Closed) => {
                        eprintln!("[saki_video] 底层播放器意外进入 Closed 状态");
                        if self.looping && !self.user_paused && self.current_uri.is_some() {
                            pending_recovery = Some(self.loop_start_secs);
                            break;
                        }
                        status_update = Some((VideoStatus::Ended, None));
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Error) => {
                        eprintln!("[saki_video] 底层播放器状态切换为 Error");
                        if self.looping && !self.user_paused && self.current_uri.is_some() {
                            pending_recovery = Some(self.loop_start_secs);
                            break;
                        }
                        status_update = Some((VideoStatus::Error, None));
                    }
                    erika::PlayerEvent::Error(err) => {
                        eprintln!("[saki_video] 底层播放器报错: {err}");
                        if self.looping && !self.user_paused && self.current_uri.is_some() {
                            pending_recovery = Some(self.loop_start_secs);
                            break;
                        }
                        status_update = Some((VideoStatus::Error, None));
                    }
                    erika::PlayerEvent::PositionChanged(pos) => {
                        let secs = pos.as_secs_f64();
                        self.last_known_position_secs = secs;
                        if status_update.is_none() {
                            let running = !self.user_paused;
                            let now = Instant::now();
                            self.update_meta_if_current(|meta| {
                                meta.clock_base_secs = secs;
                                meta.clock_anchor = running.then_some(now);
                                meta.clock_running = running;
                            });
                        }
                    }
                    _ => {}
                }
            }
        }

        if duration_update.is_some() || status_update.is_some() {
            let now = Instant::now();
            let rate = self.playback_rate;
            self.update_meta_if_current(|meta| {
                if let Some(d) = duration_update {
                    meta.duration_secs = d;
                }
                if let Some((status, clock_opt)) = status_update {
                    meta.status = status;
                    if let Some((secs, running)) = clock_opt {
                        meta.clock_base_secs = secs;
                        meta.clock_anchor = running.then_some(now);
                        meta.clock_rate = rate;
                        meta.clock_running = running;
                    } else if matches!(status, VideoStatus::Error | VideoStatus::Ended) {
                        meta.clock_running = false;
                        meta.clock_anchor = None;
                    }
                }
            });
        }

        if let Some(target_secs) = pending_recovery {
            self.recover_playback_on_worker(Some(target_secs));
        }
    }

    fn check_backend_health(&mut self) {
        let state = match self.active.as_ref() {
            Some(active) => active.player.state(),
            None => return,
        };
        match state {
            erika::PlayerState::Error => {
                if self.looping && !self.user_paused && self.current_uri.is_some() {
                    self.recover_playback_on_worker(Some(self.loop_start_secs));
                } else {
                    self.update_meta_if_current(|meta| {
                        if meta.status != VideoStatus::Error {
                            eprintln!("[saki_video] 检测到播放器底层处于 Error 状态");
                            meta.status = VideoStatus::Error;
                            meta.clock_running = false;
                            meta.clock_anchor = None;
                        }
                    });
                }
            }
            erika::PlayerState::Closed => {
                if self.looping && !self.user_paused && self.current_uri.is_some() {
                    self.recover_playback_on_worker(Some(self.loop_start_secs));
                } else {
                    self.update_meta_if_current(|meta| {
                        if meta.status != VideoStatus::Ended {
                            eprintln!("[saki_video] 检测到播放器底层处于 Closed 状态");
                            meta.status = VideoStatus::Ended;
                            meta.clock_running = false;
                            meta.clock_anchor = None;
                        }
                    });
                }
            }
            _ => {}
        }
    }

    /// 后台消费最新视频帧：在此线程完成全部硬件回读与平面整理，立即释放硬件表面并写入共享槽位。
    fn drain_active_video_frames(&mut self) {
        let latest = {
            let Some(active) = self.active.as_ref() else {
                return;
            };
            if self.muted {
                if let Some(audio_rx) = active.audio_rx.as_ref() {
                    while audio_rx.try_recv().is_ok() {}
                }
            }
            // 只保留最新一帧，积压的旧硬件帧在后台线程立即 drop 归还解码器表面池
            let mut latest = None;
            while let Ok(frame) = active.video_rx.try_recv() {
                latest = Some(frame);
            }
            match latest {
                Some(f) => f,
                None => return,
            }
        };

        if !self.is_session_current(self.active_session_gen) {
            drop(latest);
            return;
        }

        let color_info = map_erika_color_info(
            latest.frame.color_range(),
            latest.frame.matrix_coefficients(),
            latest.frame.transfer_function(),
        );
        let pts_secs = latest.pts.map(|p| p.as_secs_f64());

        // 硬件帧（D3D11VA / VideoToolbox 等）在后台线程下传到系统内存后立即 drop 硬件 AVFrame，
        // 绝不在后续像素重排或加锁阶段占住 D3D11 表面池。
        let is_hw = latest.frame.has_hw_frames_context()
            || latest.frame.is_d3d11va()
            || latest.frame.is_videotoolbox();
        let should_log_debug = video_debug_enabled() && !self.logged_debug_for_current_session;
        let debug_info = should_log_debug.then(|| {
            (
                latest.decode_backend,
                latest
                    .frame
                    .pixel_format()
                    .unwrap_or_else(|| "unknown".to_string()),
            )
        });

        let (planar, sw_pix_fmt_for_debug) = if is_hw {
            let Some(hw) = latest.frame.decoded_frame() else {
                drop(latest);
                return;
            };
            match hw.transfer_to_system_memory() {
                Ok(sw) => {
                    self.consecutive_hw_import_failures = 0;
                    // 立刻释放硬件帧引用，归还 D3D11VA / VideoToolbox 表面
                    drop(latest);
                    let sw_fmt = should_log_debug.then(|| {
                        sw.pixel_format().unwrap_or_else(|| "unknown".to_string())
                    });
                    match sw.to_planar_frame() {
                        Some(p) => (p, sw_fmt),
                        None => {
                            eprintln!(
                                "[saki_video] 硬件帧下传后 to_planar_frame 返回 None: pix_fmt={:?} ({}x{})",
                                sw.pixel_format(),
                                sw.width(),
                                sw.height()
                            );
                            return;
                        }
                    }
                }
                Err(err) => {
                    self.handle_hw_transfer_failure(&latest, err);
                    drop(latest);
                    return;
                }
            }
        } else {
            self.consecutive_hw_import_failures = 0;
            let p = match latest.frame.to_planar_frame() {
                Some(p) => p,
                None => {
                    eprintln!(
                        "[saki_video] 软解帧 to_planar_frame 返回 None: pix_fmt={:?} ({}x{})",
                        latest.frame.pixel_format(),
                        latest.frame.width(),
                        latest.frame.height()
                    );
                    drop(latest);
                    return;
                }
            };
            drop(latest);
            (p, None)
        };

        if !self.is_session_current(self.active_session_gen) {
            return;
        }

        let width = planar.width;
        let height = planar.height;
        let planar_format = planar.format;
        if let Some((decode_backend, raw_fmt)) = debug_info {
            self.logged_debug_for_current_session = true;
            let uri = self.current_uri.as_deref().unwrap_or("<unknown>");
            let sw_fmt = sw_pix_fmt_for_debug.as_deref().unwrap_or("-");
            eprintln!(
                "[saki_video][debug] uri={uri} backend={decode_backend:?} hw={is_hw} raw_fmt={raw_fmt} sw_fmt={sw_fmt} planar={planar_format:?} size={width}x{height} sw_threads={}",
                erika::ffmpeg::software_video_decode_threads()
            );
        }

        let (frame_out, pool_reusable) = match planar_format {
            // erika v0.3.8 公开 API `to_planar_frame()` 对 8-bit 帧每次返回独立分配的 Vec<u8>
            // （内部 `write_planar_frame` 为 pub(crate) 不可复用外部缓冲），因此标记为不可入池：
            // 展示完直接 drop 归还 OS，避免往 FrameBufferPool.free/retired 白囤只进不出的死缓存。
            erika::ffmpeg::PlanarPixelFormat::Nv12 => (
                VideoFrameData::Nv12 {
                    width,
                    height,
                    luma: planar.luma,
                    chroma: planar.chroma,
                    color_info,
                },
                false,
            ),
            erika::ffmpeg::PlanarPixelFormat::P010 => {
                // 10-bit P010 -> 8-bit NV12 直接写入复用池预分配缓冲，消除二次大块堆分配
                let pooled = {
                    let mut io = self.shared.io.lock().expect("video io mutex poisoned");
                    downconvert_p010_into_pool(&mut io.frame_pool, &planar.luma, &planar.chroma)
                };
                drop(planar);
                (
                    VideoFrameData::Nv12 {
                        width,
                        height,
                        luma: pooled.luma,
                        chroma: pooled.chroma,
                        color_info,
                    },
                    true,
                )
            }
        };

        if let Some(secs) = pts_secs {
            self.last_known_position_secs = secs;
            let now = Instant::now();
            let running = !self.user_paused;
            let rate = self.playback_rate;
            self.update_meta_if_current(|meta| {
                meta.clock_base_secs = secs;
                meta.clock_anchor = running.then_some(now);
                meta.clock_rate = rate;
                meta.clock_running = running;
            });
        }

        if self.is_session_current(self.active_session_gen) {
            if let Ok(mut io) = self.shared.io.lock() {
                if !pool_reusable {
                    io.frame_pool.set_reuse_enabled(false);
                }
                io.publish_frame(frame_out);
            }
        }
    }

    fn handle_hw_transfer_failure(
        &mut self,
        latest: &erika::PlayerVideoFrame,
        err: erika::ffmpeg::FfmpegError,
    ) {
        self.consecutive_hw_import_failures = self.consecutive_hw_import_failures.saturating_add(1);
        eprintln!(
            "[saki_video] 后台硬件帧下传系统内存失败 ({}/{}): {err}",
            self.consecutive_hw_import_failures, HW_IMPORT_FAILURE_FALLBACK_THRESHOLD
        );
        if self.consecutive_hw_import_failures >= HW_IMPORT_FAILURE_FALLBACK_THRESHOLD {
            if let Some(active) = self.active.as_ref() {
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
                if let Err(report_err) = active.player.report_video_frame_import_failure(failure) {
                    eprintln!(
                        "[saki_video] 上报硬件帧导入失败并请求回退软解失败: {report_err}"
                    );
                }
            }
            self.consecutive_hw_import_failures = 0;
        }
    }

    fn drain_active_audio_frames(&mut self) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        let Some(audio_rx) = active.audio_rx.as_ref() else {
            return;
        };
        if self.muted || !self.is_session_current(self.active_session_gen) {
            while audio_rx.try_recv().is_ok() {}
            return;
        }
        let mut batch = Vec::new();
        while let Ok(pcm) = audio_rx.try_recv() {
            batch.push(VideoAudioChunk {
                samples: pcm.frame.samples,
                sample_rate: pcm.frame.format.sample_rate,
                channels: pcm.frame.format.channels as u16,
            });
        }
        if batch.is_empty() {
            return;
        }
        if let Ok(mut io) = self.shared.io.lock() {
            for chunk in batch {
                if io.audio_chunks.len() >= MAX_QUEUED_AUDIO_CHUNKS {
                    io.audio_chunks.pop_front();
                }
                io.audio_chunks.push_back(chunk);
            }
        }
    }

    fn update_meta_if_current(&self, f: impl FnOnce(&mut SharedPlaybackMeta)) {
        let session_gen = self.active_session_gen;
        if !self.is_session_current(session_gen) {
            return;
        }
        if let Ok(mut meta) = self.shared.meta.lock() {
            if meta.session_gen == session_gen {
                f(&mut meta);
            }
        }
    }

    fn publish_backend_flags(&self) {
        let has_active = self.active.is_some();
        let has_standby = self.standby.is_some();
        let audio_sub = self
            .active
            .as_ref()
            .is_some_and(|a| a.audio_rx.is_some());
        if let Ok(mut meta) = self.shared.meta.lock() {
            meta.has_active_backend = has_active;
            meta.has_standby_backend = has_standby;
            meta.audio_subscribed = audio_sub;
        }
    }
}

pub(crate) fn map_erika_color_info(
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
