//! 视频播放适配层：通过 `VideoPlayer` Trait 封装 `liberika` (`erika` crate)。
//!
//! 桌面端启用 `video-liberika` feature 时直连同级 `../liberika`（`erika` crate）；
//! WASM / 主机端关闭该 feature 时自动切换为平台可替换的空实现，保持核心零强耦合。

#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use std::path::Path;
#[cfg(all(feature = "video-liberika", not(target_arch = "wasm32")))]
use std::time::Duration;

use anyhow::Result;

/// 渲染器可直接消费的视频帧（NV12 平面纹理或 RGBA8）。
#[derive(Debug, Clone)]
pub enum VideoFrameData {
    Nv12 {
        width: u32,
        height: u32,
        luma: Vec<u8>,
        chroma: Vec<u8>,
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
struct ActiveLiberika {
    player: erika::Player,
    events: crossbeam_channel::Receiver<erika::PlayerEvent>,
    video_rx: crossbeam_channel::Receiver<erika::PlayerVideoFrame>,
    audio_rx: crossbeam_channel::Receiver<erika::PlayerAudioFrame>,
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
        }
    }

    fn recreate_player(&mut self) {
        if let Some(old) = self.inner.take() {
            let _ = old.player.close();
        }
        let player = erika::Player::new(erika::PlayerConfig::default());
        let events = player.subscribe();
        let video_rx = player.subscribe_video_frames();
        let audio_rx = player.subscribe_audio_frames();
        self.inner = Some(ActiveLiberika {
            player,
            events,
            video_rx,
            audio_rx,
        });
    }

    fn drain_events(&mut self) {
        let mut restart_loop: Option<String> = None;
        if let Some(active) = self.inner.as_mut() {
            while let Ok(ev) = active.events.try_recv() {
                match ev {
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Ready) => {
                        if self.pending_start_secs > 0.01 {
                            let _ = active
                                .player
                                .seek(Duration::from_secs_f64(self.pending_start_secs));
                            self.pending_start_secs = 0.0;
                        }
                        if (self.playback_rate - 1.0).abs() > 0.005 {
                            let _ = active.player.set_playback_rate(self.playback_rate);
                        }
                        let _ = active.player.play();
                        self.status = VideoStatus::Playing;
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Playing) => {
                        self.status = VideoStatus::Playing;
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Paused) => {
                        self.status = VideoStatus::Paused;
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Stopped) => {
                        if self.looping {
                            let target = Duration::from_secs_f64(self.loop_start_secs.max(0.0));
                            let rewound =
                                active.player.seek(target).is_ok() && active.player.play().is_ok();
                            if rewound {
                                if (self.playback_rate - 1.0).abs() > 0.005 {
                                    let _ = active.player.set_playback_rate(self.playback_rate);
                                }
                                self.status = VideoStatus::Playing;
                                continue;
                            }
                            if let Some(uri) = self.current_uri.clone() {
                                restart_loop = Some(uri);
                                break;
                            }
                        }
                        self.status = VideoStatus::Ended;
                    }
                    erika::PlayerEvent::StateChanged(erika::PlayerState::Closed) => {
                        if self.looping {
                            if let Some(uri) = self.current_uri.clone() {
                                restart_loop = Some(uri);
                                break;
                            }
                        }
                        self.status = VideoStatus::Ended;
                    }
                    erika::PlayerEvent::Error(_) => {
                        self.status = VideoStatus::Error;
                    }
                    _ => {}
                }
            }
        }
        if let Some(uri) = restart_loop {
            let opts = VideoOpenOptions {
                looping: true,
                start_secs: self.loop_start_secs,
                playback_rate: self.playback_rate,
                muted: self.muted,
            };
            let _ = self.open_with_options(&uri, opts);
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
        // 重建干净的 liberika 实例，彻底杜绝 close() 后的 `player is closed` 与旧媒体事件串流
        self.recreate_player();
        self.looping = options.looping;
        self.muted = options.muted;
        self.playback_rate = options.playback_rate.clamp(0.1, 16.0);
        self.pending_start_secs = options.start_secs.max(0.0);
        self.current_uri = Some(uri.to_string());
        if let Some(active) = self.inner.as_ref() {
            active
                .player
                .open(erika::MediaRequest::new(uri.to_string()))
                .map_err(|e| anyhow::anyhow!("liberika 打开视频失败 {uri}: {e}"))?;
        }
        self.status = VideoStatus::Opening;
        Ok(())
    }

    fn pause(&mut self) {
        if let Some(active) = self.inner.as_ref() {
            let _ = active.player.pause();
        }
        self.status = VideoStatus::Paused;
    }

    fn resume(&mut self) {
        if let Some(active) = self.inner.as_ref() {
            let _ = active.player.play();
        }
        self.status = VideoStatus::Playing;
    }

    fn stop(&mut self) {
        if let Some(active) = self.inner.take() {
            let _ = active.player.close();
            while active.video_rx.try_recv().is_ok() {}
            while active.audio_rx.try_recv().is_ok() {}
        }
        self.status = VideoStatus::Idle;
        self.looping = false;
        self.loop_start_secs = 0.0;
        self.muted = false;
        self.pending_start_secs = 0.0;
        self.current_uri = None;
    }

    fn seek(&mut self, secs: f64) {
        let clamped = secs.max(0.0);
        if self.status == VideoStatus::Opening {
            self.pending_start_secs = clamped;
            return;
        }
        if let Some(active) = self.inner.as_ref() {
            let _ = active.player.seek(Duration::from_secs_f64(clamped));
            if self.status == VideoStatus::Ended {
                let _ = active.player.play();
                self.status = VideoStatus::Playing;
            }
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
        if muted {
            if let Some(active) = self.inner.as_ref() {
                while active.audio_rx.try_recv().is_ok() {}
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
        let active = self.inner.as_ref()?;
        if self.muted {
            while active.audio_rx.try_recv().is_ok() {}
        }
        // 只保留最新一帧避免积压掉帧
        let mut latest = None;
        while let Ok(frame) = active.video_rx.try_recv() {
            latest = Some(frame);
        }
        let frame = latest?;
        // 先判断硬件解码帧（D3D11VA / VideoToolbox 等）再通过 av_hwframe_transfer_data 下传至系统内存，
        // 避免对硬件像素格式直接调用 to_planar_frame() 触发 swscaler 不支持 d3d11 格式的报错刷屏。
        let planar = if frame.frame.has_hw_frames_context()
            || frame.frame.is_d3d11va()
            || frame.frame.is_videotoolbox()
        {
            let hw = frame.frame.decoded_frame()?;
            let sw = hw.transfer_to_system_memory().ok()?;
            sw.to_planar_frame()
        } else {
            frame.frame.to_planar_frame()
        }?;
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
        })
    }

    fn poll_audio_chunks(&mut self) -> Vec<VideoAudioChunk> {
        self.drain_events();
        let Some(active) = self.inner.as_ref() else {
            return Vec::new();
        };
        let mut chunks = Vec::new();
        while let Ok(pcm) = active.audio_rx.try_recv() {
            if self.muted {
                continue;
            }
            chunks.push(VideoAudioChunk {
                samples: pcm.frame.samples,
                sample_rate: pcm.frame.format.sample_rate,
                channels: pcm.frame.format.channels as u16,
            });
        }
        chunks
    }
}
