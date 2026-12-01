// SakiEngine2 Web Audio Ring-Buffer AudioWorkletProcessor
// 无需 SharedArrayBuffer / COOP / COEP，兼容任意静态托管（GitHub Pages / itch.io / 本地 HTTP）。

class SakiPcmProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.capacity = 48000 * 2; // 约 1 秒立体声浮点环形缓冲
    this.ring = new Float32Array(this.capacity);
    this.readPos = 0;
    this.writePos = 0;
    this.available = 0;

    this.port.onmessage = (event) => {
      const chunk = event.data;
      if (!(chunk instanceof Float32Array) || chunk.length === 0) return;
      for (let i = 0; i < chunk.length; i++) {
        if (this.available >= this.capacity) {
          this.readPos = (this.readPos + 2) % this.capacity;
          this.available -= 2;
        }
        this.ring[this.writePos] = chunk[i];
        this.writePos = (this.writePos + 1) % this.capacity;
        this.available++;
      }
    };
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    if (!out || out.length === 0) return true;
    const left = out[0];
    const right = out.length > 1 ? out[1] : null;
    const frames = left.length;

    for (let i = 0; i < frames; i++) {
      if (this.available >= 2) {
        const l = this.ring[this.readPos];
        this.readPos = (this.readPos + 1) % this.capacity;
        const r = this.ring[this.readPos];
        this.readPos = (this.readPos + 1) % this.capacity;
        this.available -= 2;
        left[i] = l;
        if (right) right[i] = r;
      } else {
        left[i] = 0;
        if (right) right[i] = 0;
      }
    }
    return true;
  }
}

registerProcessor("saki-pcm-processor", SakiPcmProcessor);
