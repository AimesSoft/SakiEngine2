//! 零 `unsafe` 无锁单生产者单消费者（SPSC）立体声 `f32` 环形缓冲区。
//!
//! - 生产者：后台 `symphonia` 流式解码线程；
//! - 消费者：`cpal` 实时音频回调 / `MixerState::mix_into`（完全无锁、O(1)、绝不阻塞）；
//! - 附带无锁循环边界标记队列，使流式循环曲目在采样点级别精确回零播放位置。

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

const WRAP_CAP: usize = 32;

pub(crate) struct AudioRingBuffer {
    cap_frames: usize,
    samples: Box<[AtomicU32]>,
    read_pos: AtomicU64,
    write_pos: AtomicU64,
    wrap_points: [AtomicU64; WRAP_CAP],
    wrap_read: AtomicU64,
    wrap_write: AtomicU64,
}

impl AudioRingBuffer {
    /// 创建容量为 `cap_frames` 立体声帧的环形缓冲区（占用约 `cap_frames * 8` 字节）。
    pub(crate) fn new(cap_frames: usize) -> Self {
        let cap = cap_frames.max(256);
        let samples: Vec<AtomicU32> = (0..cap * 2).map(|_| AtomicU32::new(0)).collect();
        let wrap_points = std::array::from_fn(|_| AtomicU64::new(0));
        Self {
            cap_frames: cap,
            samples: samples.into_boxed_slice(),
            read_pos: AtomicU64::new(0),
            write_pos: AtomicU64::new(0),
            wrap_points,
            wrap_read: AtomicU64::new(0),
            wrap_write: AtomicU64::new(0),
        }
    }

    pub(crate) fn capacity_frames(&self) -> usize {
        self.cap_frames
    }

    /// 消费者侧查询当前可读帧数。
    pub(crate) fn available_frames(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        w.saturating_sub(r) as usize
    }

    /// 生产者侧查询当前剩余可写帧数。
    pub(crate) fn free_frames(&self) -> usize {
        let r = self.read_pos.load(Ordering::Acquire);
        let w = self.write_pos.load(Ordering::Relaxed);
        self.cap_frames.saturating_sub(w.saturating_sub(r) as usize)
    }

    /// 生产者写入一段交错立体声帧（`L, R, L, R...`），返回实际写入的帧数。
    pub(crate) fn push_frames(&self, interleaved_stereo: &[f32]) -> usize {
        let in_frames = interleaved_stereo.len() / 2;
        if in_frames == 0 {
            return 0;
        }
        let r = self.read_pos.load(Ordering::Acquire);
        let w = self.write_pos.load(Ordering::Relaxed);
        let free = self.cap_frames.saturating_sub(w.saturating_sub(r) as usize);
        let count = in_frames.min(free);
        if count == 0 {
            return 0;
        }

        let mut slot_frame = (w as usize) % self.cap_frames;
        for i in 0..count {
            let slot = slot_frame * 2;
            self.samples[slot].store(interleaved_stereo[i * 2].to_bits(), Ordering::Relaxed);
            self.samples[slot + 1]
                .store(interleaved_stereo[i * 2 + 1].to_bits(), Ordering::Relaxed);
            slot_frame += 1;
            if slot_frame == self.cap_frames {
                slot_frame = 0;
            }
        }
        self.write_pos.store(w + count as u64, Ordering::Release);
        count
    }

    /// 消费者无锁弹出 1 帧 `(L, R)`，同时返回该帧是否为无缝循环回绕后的第 0 帧。
    pub(crate) fn pop_frame(&self) -> Option<((f32, f32), bool)> {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        if r >= w {
            return None;
        }

        let mut wrapped = false;
        let ww = self.wrap_write.load(Ordering::Acquire);
        let mut wr = self.wrap_read.load(Ordering::Relaxed);
        while wr < ww {
            let wp = self.wrap_points[(wr as usize) % WRAP_CAP].load(Ordering::Relaxed);
            if wp < r {
                wr += 1;
                self.wrap_read.store(wr, Ordering::Release);
            } else {
                if wp == r {
                    wr += 1;
                    self.wrap_read.store(wr, Ordering::Release);
                    wrapped = true;
                }
                break;
            }
        }

        let slot = ((r as usize) % self.cap_frames) * 2;
        let l = f32::from_bits(self.samples[slot].load(Ordering::Relaxed));
        let r_sample = f32::from_bits(self.samples[slot + 1].load(Ordering::Relaxed));
        self.read_pos.store(r + 1, Ordering::Release);
        Some(((l, r_sample), wrapped))
    }

    /// 生产者在无缝循环回到音频开头时标记当前写位置，供消费者在播放到该帧时精确归零位置计数。
    pub(crate) fn mark_loop_wrap_at_write_pos(&self) {
        let w = self.write_pos.load(Ordering::Relaxed);
        let wr = self.wrap_read.load(Ordering::Acquire);
        let ww = self.wrap_write.load(Ordering::Relaxed);
        if ww.saturating_sub(wr) < WRAP_CAP as u64 {
            self.wrap_points[(ww as usize) % WRAP_CAP].store(w, Ordering::Relaxed);
            self.wrap_write.store(ww + 1, Ordering::Release);
        }
    }

    /// 仅当消费者已通过 `acked_gen != seek_gen` 停止访问环形缓冲时，由生产者独占重置读写指针。
    pub(crate) fn reset_exclusive(&self) {
        self.read_pos.store(0, Ordering::Relaxed);
        self.write_pos.store(0, Ordering::Relaxed);
        self.wrap_read.store(0, Ordering::Relaxed);
        self.wrap_write.store(0, Ordering::Relaxed);
    }
}
