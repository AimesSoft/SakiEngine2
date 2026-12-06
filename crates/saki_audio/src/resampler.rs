//! 连续在线立体声线性重采样器（支持分包流式输入且跨包无相位跳变、无累积漂移）。

/// 有状态流式立体声线性重采样器。
#[derive(Debug, Clone)]
pub(crate) struct StreamingResampler {
    src_rate: u32,
    dst_rate: u32,
    src_buf: Vec<(f32, f32)>,
    src_consumed: u64,
    dst_emitted: u64,
}

impl StreamingResampler {
    pub(crate) fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            src_rate: src_rate.max(1),
            dst_rate: dst_rate.max(1),
            src_buf: Vec::new(),
            src_consumed: 0,
            dst_emitted: 0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.src_buf.clear();
        self.src_consumed = 0;
        self.dst_emitted = 0;
    }

    /// 推入一包交错浮点 PCM，将已可插值生成的目标采样率立体声帧追加到 `out`。
    pub(crate) fn push_interleaved(
        &mut self,
        interleaved: &[f32],
        src_channels: usize,
        src_rate: u32,
        out: &mut Vec<f32>,
    ) {
        if interleaved.is_empty() || src_channels == 0 || src_rate == 0 || self.dst_rate == 0 {
            return;
        }
        let src_frames = interleaved.len() / src_channels;
        if src_frames == 0 {
            return;
        }

        if src_rate != self.src_rate {
            if !self.src_buf.is_empty() {
                self.finish(out);
            }
            self.src_rate = src_rate;
            self.src_consumed = 0;
            self.dst_emitted = 0;
        }

        // 同采样率零缓冲直通快路径
        if self.src_rate == self.dst_rate && self.src_buf.is_empty() {
            out.reserve(src_frames * 2);
            if src_channels == 1 {
                for &s in &interleaved[..src_frames] {
                    out.push(s);
                    out.push(s);
                }
            } else {
                for f in 0..src_frames {
                    let base = f * src_channels;
                    out.push(interleaved[base]);
                    out.push(interleaved[base + 1]);
                }
            }
            return;
        }

        self.src_buf.reserve(src_frames);
        if src_channels == 1 {
            for &s in &interleaved[..src_frames] {
                self.src_buf.push((s, s));
            }
        } else {
            for f in 0..src_frames {
                let base = f * src_channels;
                self.src_buf.push((interleaved[base], interleaved[base + 1]));
            }
        }

        let ratio = self.src_rate as f64 / self.dst_rate as f64;
        let est_out = ((self.src_buf.len() as f64) / ratio).ceil() as usize;
        out.reserve(est_out.saturating_mul(2));

        let buf_len = self.src_buf.len() as f64;
        loop {
            let rel_pos = (self.dst_emitted as f64 * ratio) - self.src_consumed as f64;
            // 需要 idx 与 idx + 1 均在缓冲中，保证跨包无缝线性插值
            if rel_pos + 1.0 >= buf_len {
                break;
            }
            let idx = rel_pos.max(0.0).floor() as usize;
            let frac = (rel_pos - idx as f64).clamp(0.0, 1.0) as f32;
            let (l0, r0) = self.src_buf[idx];
            let (l1, r1) = self.src_buf[idx + 1];
            out.push(l0 + (l1 - l0) * frac);
            out.push(r0 + (r1 - r0) * frac);
            self.dst_emitted += 1;
        }

        let next_rel = (self.dst_emitted as f64 * ratio) - self.src_consumed as f64;
        let drop_count = (next_rel.max(0.0).floor() as usize).min(self.src_buf.len());
        if drop_count > 0 {
            self.src_buf.drain(..drop_count);
            self.src_consumed += drop_count as u64;
        }
    }

    /// 在到达流尾（EOF）时刷出末尾剩余帧，并重置内部状态。
    pub(crate) fn finish(&mut self, out: &mut Vec<f32>) {
        if self.src_buf.is_empty() {
            self.reset();
            return;
        }
        let ratio = self.src_rate as f64 / self.dst_rate as f64;
        let total_src = self.src_consumed + self.src_buf.len() as u64;
        let target_dst = ((total_src as f64) / ratio).ceil().max(1.0) as u64;
        let last_idx = self.src_buf.len() - 1;

        while self.dst_emitted < target_dst {
            let rel_pos = (self.dst_emitted as f64 * ratio) - self.src_consumed as f64;
            let idx = (rel_pos.max(0.0).floor() as usize).min(last_idx);
            let idx1 = (idx + 1).min(last_idx);
            let frac = (rel_pos - idx as f64).clamp(0.0, 1.0) as f32;
            let (l0, r0) = self.src_buf[idx];
            let (l1, r1) = self.src_buf[idx1];
            out.push(l0 + (l1 - l0) * frac);
            out.push(r0 + (r1 - r0) * frac);
            self.dst_emitted += 1;
        }
        self.reset();
    }
}

/// 一次性将整段交错浮点 PCM 重采样为目标采样率立体声（用于视频伴音等短片段）。
pub(crate) fn resample_to_stereo(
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
    let est_frames = ((src_frames as f64) / ratio).ceil().max(1.0) as usize;
    let mut out = Vec::with_capacity(est_frames * 2);
    let mut resampler = StreamingResampler::new(src_rate, dst_rate);
    resampler.push_interleaved(interleaved, src_channels, src_rate, &mut out);
    resampler.finish(&mut out);
    out
}
