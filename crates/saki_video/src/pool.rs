//! 视频帧平面缓冲池：在后台解码线程与渲染主线程之间复用最多 2 组 NV12 平面缓冲（双缓冲），
//! 避免高频堆分配与跨线程大块 `VirtualFree` 抖动，并在空闲/停止时彻底释放内存。

use crate::VideoFrameData;

/// 缓冲池最多保留 2 组 NV12 平面缓冲（双缓冲：每路立省 1 帧大平面内存）。
pub(crate) const FRAME_POOL_CAPACITY: usize = 2;

/// 主线程归还但池已满时，最多暂存给后台线程延迟释放的槽位数（防止主线程触发大块 `VirtualFree`）。
pub(crate) const MAX_RETIRED_BUFFERS: usize = 2;

/// 可复用的 NV12 平面缓冲对（保留底层 `Vec<u8>` capacity 以消除重复分配）。
#[derive(Debug, Default)]
pub(crate) struct Nv12PlaneBuffer {
    pub(crate) luma: Vec<u8>,
    pub(crate) chroma: Vec<u8>,
}

/// 固定上限的 NV12 平面缓冲池。
#[derive(Debug)]
pub(crate) struct FrameBufferPool {
    free: Vec<Nv12PlaneBuffer>,
    retired: Vec<Nv12PlaneBuffer>,
    capacity: usize,
    /// 当前视频流是否真正从缓冲池借用缓冲（如 10-bit P010 -> NV12 降位路径）。
    /// 对于 `erika` 每次返回新分配 `Vec<u8>` 的 8-bit NV12 帧，关闭复用并直接 drop 归还 OS，
    /// 避免把不可复用的帧塞入 `free`/`retired` 形成只进不出的 11-22 MiB 死缓存。
    reuse_enabled: bool,
}

impl Default for FrameBufferPool {
    fn default() -> Self {
        Self::new(FRAME_POOL_CAPACITY)
    }
}

impl FrameBufferPool {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            // 零预分配占位：未实际播放视频时不产生任何堆分配
            free: Vec::new(),
            retired: Vec::new(),
            capacity: capacity.max(1),
            reuse_enabled: true,
        }
    }

    /// 开关当前流的缓冲池复用；关闭时立即清空已囤积的 `free`/`retired` 缓冲归还 OS。
    #[cfg(any(test, all(feature = "video-liberika", not(target_arch = "wasm32"))))]
    pub(crate) fn set_reuse_enabled(&mut self, enabled: bool) {
        self.reuse_enabled = enabled;
        if !enabled && (!self.free.is_empty() || !self.retired.is_empty()) {
            self.clear_and_release();
        }
    }

    /// 租借一组已调整到目标长度的 NV12 平面缓冲；当池中存在足够容量的槽位时零堆分配复用。
    pub(crate) fn acquire(&mut self, luma_len: usize, chroma_len: usize) -> Nv12PlaneBuffer {
        self.reuse_enabled = true;
        let mut buf = self.pop_best_fit(luma_len, chroma_len).unwrap_or_default();
        prepare_plane_vec(&mut buf.luma, luma_len);
        prepare_plane_vec(&mut buf.chroma, chroma_len);
        buf
    }

    /// 归还一对平面缓冲到复用池。
    ///
    /// - 当 `reuse_enabled == false`（如 8-bit NV12 不可复用帧）时直接 drop 归还 OS，
    ///   不进入 `free` 或 `retired`；
    /// - 当 `from_main_thread == true` 且池已满时，把多余缓冲暂存到 `retired` 交由后台线程释放，
    ///   避免渲染主线程触发跨线程大块内存归还（如 Windows `VirtualFree` / 堆锁竞争）。
    pub(crate) fn recycle_planes(
        &mut self,
        mut luma: Vec<u8>,
        mut chroma: Vec<u8>,
        from_main_thread: bool,
    ) {
        if !self.reuse_enabled || (luma.capacity() == 0 && chroma.capacity() == 0) {
            return;
        }
        luma.clear();
        chroma.clear();
        let entry = Nv12PlaneBuffer { luma, chroma };
        if self.free.len() < self.capacity {
            self.free.push(entry);
        } else if from_main_thread && self.retired.len() < MAX_RETIRED_BUFFERS {
            self.retired.push(entry);
        }
        // 其余情况在当前线程（通常是后台线程）直接 drop 释放
    }

    /// 回收一整帧 `VideoFrameData` 内的平面缓冲。
    pub(crate) fn recycle_frame(&mut self, frame: VideoFrameData, from_main_thread: bool) {
        if let VideoFrameData::Nv12 { luma, chroma, .. } = frame {
            self.recycle_planes(luma, chroma, from_main_thread);
        }
    }

    /// 在后台线程统一释放主线程退回的多余缓冲并收缩外层表容量。
    pub(crate) fn drain_retired_on_worker(&mut self) {
        self.retired.clear();
        if self.retired.capacity() > MAX_RETIRED_BUFFERS {
            self.retired.shrink_to(MAX_RETIRED_BUFFERS);
        }
    }

    /// 彻底清空并释放池内所有缓存的大块平面内存（用于停止播放、热备过期或 Drop）。
    pub(crate) fn clear_and_release(&mut self) {
        self.free.clear();
        self.free.shrink_to_fit();
        self.retired.clear();
        self.retired.shrink_to_fit();
    }

    #[cfg(test)]
    pub(crate) fn free_len(&self) -> usize {
        self.free.len()
    }

    #[cfg(test)]
    pub(crate) fn retired_len(&self) -> usize {
        self.retired.len()
    }

    fn pop_best_fit(&mut self, luma_len: usize, chroma_len: usize) -> Option<Nv12PlaneBuffer> {
        if self.free.is_empty() {
            return None;
        }
        // 优先挑选刚好满足容量需求且浪费最小的槽位；否则选最大容量槽位减少扩容次数。
        let mut best_fit_idx: Option<(usize, usize)> = None;
        let mut largest_idx: (usize, usize) = (0, 0);
        for (idx, buf) in self.free.iter().enumerate() {
            let cap_sum = buf.luma.capacity().saturating_add(buf.chroma.capacity());
            if cap_sum >= largest_idx.1 {
                largest_idx = (idx, cap_sum);
            }
            if buf.luma.capacity() >= luma_len && buf.chroma.capacity() >= chroma_len {
                let excess = (buf.luma.capacity() - luma_len)
                    .saturating_add(buf.chroma.capacity() - chroma_len);
                if best_fit_idx.is_none_or(|(_, best_excess)| excess < best_excess) {
                    best_fit_idx = Some((idx, excess));
                }
            }
        }
        let chosen = best_fit_idx.map(|(idx, _)| idx).unwrap_or(largest_idx.0);
        Some(self.free.swap_remove(chosen))
    }
}

/// 将 10-bit P010 平面（每像素 2 字节小端，高 8 位在低/高字节 `c[1]`）原地写入复用池缓冲。
#[cfg(any(test, all(feature = "video-liberika", not(target_arch = "wasm32"))))]
pub(crate) fn downconvert_p010_into_pool(
    pool: &mut FrameBufferPool,
    src_luma: &[u8],
    src_chroma: &[u8],
) -> Nv12PlaneBuffer {
    let luma_len = src_luma.len() / 2;
    let chroma_len = src_chroma.len() / 2;
    let mut buf = pool.acquire(luma_len, chroma_len);
    for (dst, pair) in buf.luma.iter_mut().zip(src_luma.chunks_exact(2)) {
        *dst = pair[1];
    }
    for (dst, pair) in buf.chroma.iter_mut().zip(src_chroma.chunks_exact(2)) {
        *dst = pair[1];
    }
    buf
}

fn prepare_plane_vec(vec: &mut Vec<u8>, target_len: usize) {
    // 若分辨率缩小（历史容量超过目标 2 倍以上且超过 256 KiB），及时收缩归还超大旧缓冲。
    if vec.capacity() > target_len.saturating_mul(2).max(256 * 1024) {
        vec.clear();
        vec.shrink_to(target_len);
    }
    vec.resize(target_len, 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VideoColorInfo;

    #[test]
    fn pool_reuses_allocated_capacity_without_reallocating() {
        let mut pool = FrameBufferPool::new(3);
        let buf1 = pool.acquire(1920 * 1080, 1920 * 540);
        let luma_ptr = buf1.luma.as_ptr();
        let chroma_ptr = buf1.chroma.as_ptr();

        pool.recycle_planes(buf1.luma, buf1.chroma, true);
        assert_eq!(pool.free_len(), 1);
        assert_eq!(pool.retired_len(), 0);

        let buf2 = pool.acquire(1920 * 1080, 1920 * 540);
        assert_eq!(buf2.luma.as_ptr(), luma_ptr, "应零分配复用同一块 Y 平面内存");
        assert_eq!(
            buf2.chroma.as_ptr(),
            chroma_ptr,
            "应零分配复用同一块 UV 平面内存"
        );
        assert_eq!(pool.free_len(), 0);
    }

    #[test]
    fn pool_bounds_capacity_and_defers_main_thread_drops_to_worker() {
        let mut pool = FrameBufferPool::new(2);
        for _ in 0..4 {
            let frame = VideoFrameData::Nv12 {
                width: 64,
                height: 64,
                luma: vec![1u8; 64 * 64],
                chroma: vec![2u8; 64 * 32],
                color_info: VideoColorInfo::default(),
            };
            pool.recycle_frame(frame, true);
        }
        assert_eq!(pool.free_len(), 2, "空闲池严格限制在上限 2");
        assert_eq!(
            pool.retired_len(),
            2,
            "主线程归还的溢出缓冲应交由后台延迟释放"
        );

        pool.drain_retired_on_worker();
        assert_eq!(pool.retired_len(), 0);

        pool.clear_and_release();
        assert_eq!(pool.free_len(), 0);
    }

    #[test]
    fn downconvert_p010_reuses_pooled_slot_and_extracts_high_bytes() {
        let mut pool = FrameBufferPool::new(3);
        let seed = pool.acquire(4, 2);
        let seed_luma_ptr = seed.luma.as_ptr();
        let seed_chroma_ptr = seed.chroma.as_ptr();
        pool.recycle_planes(seed.luma, seed.chroma, false);

        let p010_luma = [0x10u8, 0xAA, 0x20, 0xBB, 0x30, 0xCC, 0x40, 0xDD];
        let p010_chroma = [0x01u8, 0x80, 0x02, 0x90];
        let out = downconvert_p010_into_pool(&mut pool, &p010_luma, &p010_chroma);

        assert_eq!(out.luma.as_ptr(), seed_luma_ptr);
        assert_eq!(out.chroma.as_ptr(), seed_chroma_ptr);
        assert_eq!(out.luma, vec![0xAA, 0xBB, 0xCC, 0xDD]);
        assert_eq!(out.chroma, vec![0x80, 0x90]);
    }

    #[test]
    fn disabled_reuse_drops_non_pooled_8bit_frames_without_hoarding() {
        let mut pool = FrameBufferPool::new(2);
        // 先塞入一帧历史池缓冲，验证关闭复用时会立即释放残留槽位
        let seed = pool.acquire(64 * 64, 64 * 32);
        pool.recycle_planes(seed.luma, seed.chroma, false);
        assert_eq!(pool.free_len(), 1);

        pool.set_reuse_enabled(false);
        assert_eq!(pool.free_len(), 0);
        assert_eq!(pool.retired_len(), 0);

        for _ in 0..4 {
            let frame = VideoFrameData::Nv12 {
                width: 64,
                height: 64,
                luma: vec![7u8; 64 * 64],
                chroma: vec![8u8; 64 * 32],
                color_info: VideoColorInfo::default(),
            };
            pool.recycle_frame(frame, true);
        }
        assert_eq!(pool.free_len(), 0, "不可复用 8-bit 帧不得囤积在 free 池");
        assert_eq!(pool.retired_len(), 0, "不可复用 8-bit 帧不得囤积在 retired 队列");

        // 切回 P010 降位路径调用 acquire() 时应自动恢复复用
        let reused = pool.acquire(16, 8);
        pool.recycle_planes(reused.luma, reused.chroma, false);
        assert_eq!(pool.free_len(), 1);
    }
}
