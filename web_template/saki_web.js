// SakiEngine2 Web/WASM 宿主壳层：
// - 首次启动预下载全部分块 `.sakipak` 资源并持久化写入 Cache API（二次进入秒开）；
// - IndexedDB 持久化 `.save` 与 `persistent.json` 存档；
// - Web Audio (`AudioWorkletNode` + `ScriptProcessorNode` 回退) 直连 `saki_audio` 混音器；
// - `liberika` (`erika_web`) 原生 WebCodecs + WebGL2 视频播放器直连主视频与后期视频滤镜。

import initWasm, { WebGameRuntime } from "./pkg/saki_web_runtime.js";

const VIRTUAL_W = 1280;
const VIRTUAL_H = 720;

const stageFrame = document.getElementById("stage-frame");
const gameCanvas = document.getElementById("game-canvas");
const videoCanvas = document.getElementById("liberika-video-canvas");
const cinematicCanvas = document.getElementById("liberika-cinematic-canvas");
const loaderOverlay = document.getElementById("loader-overlay");
const loaderTitle = document.getElementById("loader-title");
const loaderBarFill = document.getElementById("loader-bar-fill");
const loaderStatus = document.getElementById("loader-status");
const loaderBytes = document.getElementById("loader-bytes");
const loaderEnterBtn = document.getElementById("loader-enter-btn");
const loaderError = document.getElementById("loader-error");

function formatMb(bytes) {
  return (bytes / (1024 * 1024)).toFixed(1) + " MB";
}

function showFatalError(err) {
  const msg = err instanceof Error ? err.message : String(err);
  console.error("[saki_web]", err);
  loaderStatus.textContent = "加载失败";
  loaderError.textContent = msg;
  loaderError.classList.add("visible");
}

function setProgress(ratio, statusText, bytesText) {
  const clamped = Math.max(0, Math.min(1, ratio));
  loaderBarFill.style.width = `${(clamped * 100).toFixed(1)}%`;
  if (statusText !== undefined) loaderStatus.textContent = statusText;
  if (bytesText !== undefined) loaderBytes.textContent = bytesText;
}

// ─── IndexedDB 持久化存档 ───

function openSavesDb(gameName) {
  return new Promise((resolve, reject) => {
    if (!("indexedDB" in window)) {
      resolve(null);
      return;
    }
    const req = indexedDB.open(`saki-saves-${gameName}`, 1);
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains("files")) {
        db.createObjectStore("files");
      }
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => reject(req.error);
  });
}

async function readAllSaves(db) {
  if (!db) return {};
  return new Promise((resolve) => {
    const out = {};
    const tx = db.transaction("files", "readonly");
    const store = tx.objectStore("files");
    const req = store.openCursor();
    req.onsuccess = (ev) => {
      const cursor = ev.target.result;
      if (cursor) {
        out[cursor.key] = cursor.value;
        cursor.continue();
      } else {
        resolve(out);
      }
    };
    req.onerror = () => resolve(out);
  });
}

function flushSaveMutations(db, mutations) {
  if (!db || !mutations || mutations.length === 0) return;
  try {
    const tx = db.transaction("files", "readwrite");
    const store = tx.objectStore("files");
    for (const m of mutations) {
      if (m.op === "write" && typeof m.data_b64 === "string") {
        store.put(m.data_b64, m.name);
      } else if (m.op === "delete") {
        store.delete(m.name);
      }
    }
  } catch (e) {
    console.warn("[saki_web] 写入 IndexedDB 存档失败:", e);
  }
}

// ─── Cache API 分块预下载（含并发、重试与旧缓存清理） ───

async function fetchChunkWithRetry(url, onBytesDelta, retries = 3) {
  let lastErr;
  for (let attempt = 0; attempt < retries; attempt++) {
    let attemptLoaded = 0;
    try {
      const resp = await fetch(url, { cache: "force-cache" });
      if (!resp.ok) throw new Error(`HTTP ${resp.status} (${url})`);
      if (resp.body && resp.body.getReader) {
        const reader = resp.body.getReader();
        const parts = [];
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          parts.push(value);
          attemptLoaded += value.byteLength;
          onBytesDelta(value.byteLength);
        }
        const merged = new Uint8Array(attemptLoaded);
        let offset = 0;
        for (const p of parts) {
          merged.set(p, offset);
          offset += p.byteLength;
        }
        return merged;
      } else {
        const buf = new Uint8Array(await resp.arrayBuffer());
        onBytesDelta(buf.byteLength);
        return buf;
      }
    } catch (e) {
      if (attemptLoaded > 0) onBytesDelta(-attemptLoaded);
      lastErr = e;
      await new Promise((r) => setTimeout(r, 400 * (attempt + 1)));
    }
  }
  throw lastErr;
}

async function downloadAllChunks(manifest) {
  const chunks = manifest.chunks || [];
  const totalBytes = Math.max(1, manifest.total_chunk_bytes || chunks.reduce((s, c) => s + c.bytes, 0));
  const results = new Array(chunks.length);

  let cache = null;
  if ("caches" in window) {
    try {
      cache = await caches.open(`saki-assets-${manifest.game_name}`);
    } catch {
      cache = null;
    }
  }

  let loadedBytes = 0;
  let cachedCount = 0;
  const startTime = performance.now();

  const updateProgress = () => {
    const pct = Math.min(1, loadedBytes / totalBytes);
    const elapsed = Math.max(0.2, (performance.now() - startTime) / 1000);
    const speed = loadedBytes > 0 ? loadedBytes / elapsed : 0;
    const status =
      cachedCount === chunks.length
        ? "已命中本地离线缓存"
        : `正在下载游戏资源 (${Math.round(pct * 100)}%) · ${formatMb(speed)}/s`;
    setProgress(pct, status, `${formatMb(Math.min(loadedBytes, totalBytes))} / ${formatMb(totalBytes)}`);
  };

  // 先并行检查 Cache API 命中
  const missingIndices = [];
  for (let i = 0; i < chunks.length; i++) {
    const ch = chunks[i];
    const cacheKey = new URL(ch.file, window.location.href).href;
    let hit = null;
    if (cache) {
      try {
        const matched = await cache.match(cacheKey);
        if (matched && matched.ok) {
          const buf = new Uint8Array(await matched.arrayBuffer());
          if (buf.byteLength === ch.bytes) {
            hit = buf;
          }
        }
      } catch {
        hit = null;
      }
    }
    if (hit) {
      results[i] = hit;
      loadedBytes += hit.byteLength;
      cachedCount++;
      updateProgress();
    } else {
      missingIndices.push(i);
    }
  }

  // 并发下载未命中的分块（4 路并发）
  const concurrency = Math.min(4, Math.max(1, missingIndices.length));
  let cursor = 0;
  const worker = async () => {
    while (cursor < missingIndices.length) {
      const idx = missingIndices[cursor++];
      const ch = chunks[idx];
      const bytes = await fetchChunkWithRetry(ch.file, (delta) => {
        loadedBytes = Math.max(0, loadedBytes + delta);
        updateProgress();
      });
      results[idx] = bytes;
      if (cache) {
        try {
          const cacheKey = new URL(ch.file, window.location.href).href;
          await cache.put(
            cacheKey,
            new Response(bytes, {
              headers: { "Content-Type": "application/octet-stream" },
            }),
          );
        } catch {
          // 忽略浏览器配额异常，已下载数据依然可运行
        }
      }
    }
  };
  await Promise.all(Array.from({ length: concurrency }, () => worker()));

  // 异步清理旧版本遗留分块缓存
  if (cache) {
    const validUrls = new Set(chunks.map((c) => new URL(c.file, window.location.href).href));
    cache
      .keys()
      .then((keys) => Promise.all(keys.filter((k) => !validUrls.has(k.url)).map((k) => cache.delete(k))))
      .catch(() => {});
  }

  setProgress(1, "资源准备完成", `${formatMb(totalBytes)} / ${formatMb(totalBytes)}`);
  return results;
}

// ─── Web Audio 宿主桥（无 SharedArrayBuffer 依赖） ───

class WebAudioBridge {
  constructor() {
    const AudioCtx = window.AudioContext || window.webkitAudioContext;
    this.ctx = AudioCtx ? new AudioCtx() : null;
    this.sampleRate = this.ctx ? this.ctx.sampleRate : 48000;
    this.workletNode = null;
    this.scriptNode = null;
    this.runtime = null;
    this.started = false;
    this.pumpTimer = null;
    this.scratch = new Float32Array(2048 * 2);
  }

  async attach(runtime) {
    this.runtime = runtime;
    if (!this.ctx) return;

    if (this.ctx.audioWorklet) {
      try {
        await this.ctx.audioWorklet.addModule("./audio_worklet.js");
        this.workletNode = new AudioWorkletNode(this.ctx, "saki-pcm-processor", {
          numberOfInputs: 0,
          numberOfOutputs: 1,
          outputChannelCount: [2],
        });
        this.workletNode.connect(this.ctx.destination);
        const chunkFrames = 1024;
        this.pumpTimer = window.setInterval(() => {
          if (!this.runtime || !this.workletNode || this.ctx.state !== "running") return;
          const buf = new Float32Array(chunkFrames * 2);
          this.runtime.render_audio(buf);
          this.workletNode.port.postMessage(buf, [buf.buffer]);
        }, Math.max(8, Math.floor((chunkFrames / this.sampleRate) * 1000 * 0.85)));
        this.started = true;
        return;
      } catch (e) {
        console.warn("[saki_web] AudioWorklet 初始化回退至 ScriptProcessorNode:", e);
      }
    }

    // 兜底：非安全上下文（如局域网 http://IP）使用 ScriptProcessorNode
    if (typeof this.ctx.createScriptProcessor === "function") {
      const node = this.ctx.createScriptProcessor(2048, 0, 2);
      node.onaudioprocess = (ev) => {
        const left = ev.outputBuffer.getChannelData(0);
        const right = ev.outputBuffer.getChannelData(1);
        const needed = left.length * 2;
        if (this.scratch.length !== needed) {
          this.scratch = new Float32Array(needed);
        }
        if (this.runtime) {
          this.runtime.render_audio(this.scratch);
        } else {
          this.scratch.fill(0);
        }
        for (let i = 0; i < left.length; i++) {
          left[i] = this.scratch[i * 2];
          right[i] = this.scratch[i * 2 + 1];
        }
      };
      node.connect(this.ctx.destination);
      this.scriptNode = node;
      this.started = true;
    }
  }

  unlock() {
    if (this.ctx && this.ctx.state === "suspended") {
      this.ctx.resume().catch(() => {});
    }
  }
}

// ─── liberika (`erika_web`) 视频宿主桥 ───

class LiberikaVideoBridge {
  constructor(mainCanvas, cinCanvas) {
    this.mainCanvas = mainCanvas;
    this.cinCanvas = cinCanvas;
    this.erikaMod = null;
    this.mainPlayer = null;
    this.mainAudioSession = null;
    this.cinPlayer = null;
    this.runtime = null;
    this.mainLooping = false;
    this.mainUrl = null;
    this.cinUrl = null;
    this.cinLooping = true;
    this.queue = Promise.resolve();
  }

  async init(runtime) {
    this.runtime = runtime;
    try {
      this.erikaMod = await import("./liberika/index.js");
      if (this.erikaMod.AudioSession) {
        this.mainAudioSession = new this.erikaMod.AudioSession();
      }
    } catch (e) {
      console.warn("[saki_web] 未加载到 liberika/index.js，视频播放将不可用:", e);
    }
  }

  async ensureMainPlayer() {
    if (this.mainPlayer || !this.erikaMod?.Player) return this.mainPlayer;
    this.mainPlayer = await this.erikaMod.Player.create({
      canvas: this.mainCanvas,
      volume: 1,
      audioSession: this.mainAudioSession || undefined,
    });
    this.mainPlayer.addEventListener("timeupdate", (ev) => {
      if (!this.runtime || !this.mainPlayer) return;
      const dur = this.mainPlayer.info?.duration || 0;
      this.runtime.on_video_progress(ev.detail || 0, dur, !!this.mainPlayer.playing);
    });
    this.mainPlayer.addEventListener("ended", () => {
      if (this.mainLooping && this.mainUrl && this.mainPlayer) {
        this.mainPlayer.seek(0).then(() => this.mainPlayer.play()).catch(() => {});
      } else if (this.runtime) {
        this.runtime.on_video_ended();
      }
    });
    this.mainPlayer.addEventListener("error", (ev) => {
      console.error("[saki_web] liberika 主视频错误:", ev.detail);
      if (this.runtime) this.runtime.on_video_ended();
    });
    return this.mainPlayer;
  }

  async ensureCinematicPlayer() {
    if (this.cinPlayer || !this.erikaMod?.Player) return this.cinPlayer;
    this.cinPlayer = await this.erikaMod.Player.create({
      canvas: this.cinCanvas,
      volume: 0,
    });
    this.cinPlayer.addEventListener("ended", () => {
      if (this.cinLooping && this.cinUrl && this.cinPlayer) {
        this.cinPlayer.seek(0).then(() => this.cinPlayer.play()).catch(() => {});
      }
    });
    return this.cinPlayer;
  }

  enqueue(fn) {
    this.queue = this.queue.then(fn).catch((e) => {
      console.warn("[saki_web] liberika 视频操作异常:", e);
    });
  }

  applyCommands(cmds) {
    if (!cmds || cmds.length === 0) return;
    for (const cmd of cmds) {
      switch (cmd.type) {
        case "open":
          this.enqueue(async () => {
            const p = await this.ensureMainPlayer();
            if (!p) {
              if (this.runtime) this.runtime.on_video_ended();
              return;
            }
            this.mainLooping = !!cmd.looping;
            this.mainUrl = new URL(cmd.url, window.location.href).href;
            p.setVolume(cmd.volume ?? 1);
            await p.open(this.mainUrl);
            await p.play();
          });
          break;
        case "pause":
          this.enqueue(async () => {
            if (this.mainPlayer) await this.mainPlayer.pause();
          });
          break;
        case "resume":
          this.enqueue(async () => {
            if (this.mainPlayer) await this.mainPlayer.play();
          });
          break;
        case "seek":
          this.enqueue(async () => {
            if (this.mainPlayer) await this.mainPlayer.seek(Math.max(0, cmd.secs || 0));
          });
          break;
        case "set_looping":
          this.mainLooping = !!cmd.looping;
          break;
        case "set_volume":
          if (this.mainPlayer) {
            try {
              this.mainPlayer.setVolume(Math.max(0, Math.min(1, cmd.volume ?? 1)));
            } catch {}
          }
          break;
        case "stop":
          this.enqueue(async () => {
            this.mainLooping = false;
            this.mainUrl = null;
            if (this.mainPlayer) await this.mainPlayer.close();
          });
          break;
        case "cinematic_open":
          this.enqueue(async () => {
            const p = await this.ensureCinematicPlayer();
            if (!p) return;
            this.cinLooping = !!cmd.looping;
            this.cinUrl = new URL(cmd.url, window.location.href).href;
            p.setVolume(0);
            await p.open(this.cinUrl);
            if (cmd.start_secs > 0.01) await p.seek(cmd.start_secs);
            if (cmd.playback_rate && Math.abs(cmd.playback_rate - 1) > 0.02) {
              await p.setRate(Math.max(0.25, Math.min(4, cmd.playback_rate)));
            }
            await p.play();
          });
          break;
        case "cinematic_stop":
          this.enqueue(async () => {
            this.cinUrl = null;
            if (this.cinPlayer) await this.cinPlayer.close();
          });
          break;
      }
    }
  }

  applyLayout(layout, cinematicVisible, cinematicOpacity) {
    if (!layout || layout.mode === "hidden") {
      this.mainCanvas.style.opacity = "0";
      this.mainCanvas.style.left = "0";
      this.mainCanvas.style.top = "0";
      this.mainCanvas.style.width = "100%";
      this.mainCanvas.style.height = "100%";
    } else if (layout.mode === "fullscreen") {
      this.mainCanvas.style.left = "0";
      this.mainCanvas.style.top = "0";
      this.mainCanvas.style.width = "100%";
      this.mainCanvas.style.height = "100%";
      this.mainCanvas.style.opacity = "1";
    } else if (layout.mode === "rect" && Array.isArray(layout.rect)) {
      const [x, y, w, h] = layout.rect;
      this.mainCanvas.style.left = `${(x / VIRTUAL_W) * 100}%`;
      this.mainCanvas.style.top = `${(y / VIRTUAL_H) * 100}%`;
      this.mainCanvas.style.width = `${(w / VIRTUAL_W) * 100}%`;
      this.mainCanvas.style.height = `${(h / VIRTUAL_H) * 100}%`;
      this.mainCanvas.style.opacity = "1";
    }

    this.cinCanvas.style.opacity = cinematicVisible
      ? String(Math.max(0, Math.min(1, cinematicOpacity || 0)))
      : "0";
  }
}

// ─── 画布尺寸与输入坐标映射 ───

function syncCanvasResolution(runtime) {
  const rect = stageFrame.getBoundingClientRect();
  const dpr = Math.min(2, window.devicePixelRatio || 1);
  const pw = Math.max(1, Math.round(rect.width * dpr));
  const ph = Math.max(1, Math.round(rect.height * dpr));
  if (gameCanvas.width !== pw || gameCanvas.height !== ph) {
    gameCanvas.width = pw;
    gameCanvas.height = ph;
    if (runtime) runtime.on_resize(pw, ph);
  }
}

function eventToVirtual(ev) {
  const rect = gameCanvas.getBoundingClientRect();
  const vx = ((ev.clientX - rect.left) / Math.max(1, rect.width)) * VIRTUAL_W;
  const vy = ((ev.clientY - rect.top) / Math.max(1, rect.height)) * VIRTUAL_H;
  return [
    Math.max(0, Math.min(VIRTUAL_W, vx)),
    Math.max(0, Math.min(VIRTUAL_H, vy)),
  ];
}

// ─── 缩略图抓取（640x360 PNG 用于存档位封面） ───

const thumbCanvas = document.createElement("canvas");
thumbCanvas.width = 640;
thumbCanvas.height = 360;
const thumbCtx = thumbCanvas.getContext("2d");

function captureSceneThumbnail(runtime) {
  if (!thumbCtx) return;
  try {
    thumbCtx.drawImage(gameCanvas, 0, 0, 640, 360);
    thumbCanvas.toBlob((blob) => {
      if (!blob) return;
      blob.arrayBuffer().then((buf) => {
        runtime.set_cached_scene_thumbnail(new Uint8Array(buf));
      }).catch(() => {});
    }, "image/png");
  } catch {
    // WebGPU/WebGL 跨帧保护时静默忽略
  }
}

// ─── 主启动流程 ───

async function bootstrap() {
  try {
    setProgress(0.02, "正在读取资源清单...", "...");
    const manifestResp = await fetch("./web_manifest.json", { cache: "no-cache" });
    if (!manifestResp.ok) {
      throw new Error(`无法读取 web_manifest.json (HTTP ${manifestResp.status})`);
    }
    const manifest = await manifestResp.json();
    const title = manifest.display_name || manifest.game_name || "SakiEngine2 Game";
    document.title = title;
    loaderTitle.textContent = title;

    // 并行初始化引擎 WASM 模块、打开 IndexedDB 与预下载全部分块 `.sakipak`
    const wasmPromise = initWasm();
    const dbPromise = openSavesDb(manifest.game_name || "game").catch(() => null);
    const chunks = await downloadAllChunks(manifest);

    setProgress(1, "正在初始化游戏引擎...", "即将就绪");
    await wasmPromise;
    const savesDb = await dbPromise;
    const initialSaves = await readAllSaves(savesDb);

    syncCanvasResolution(null);
    const audioBridge = new WebAudioBridge();
    const videoBridge = new LiberikaVideoBridge(videoCanvas, cinematicCanvas);

    const urlParams = new URLSearchParams(window.location.search);
    const preferredBackend = urlParams.get("backend") || undefined;

    const runtime = await WebGameRuntime.create(
      gameCanvas,
      chunks,
      JSON.stringify(manifest.videos || []),
      JSON.stringify(initialSaves),
      audioBridge.sampleRate,
      preferredBackend,
    );

    await audioBridge.attach(runtime);
    await videoBridge.init(runtime);
    syncCanvasResolution(runtime);

    // 供自动化测试/调试读取运行时状态
    window.__sakiWebState = {
      ready: true,
      entered: false,
      backend: runtime.active_backend(),
      title,
      chunkCount: chunks.length,
    };

    const enterGame = () => {
      if (window.__sakiWebState.entered) return;
      window.__sakiWebState.entered = true;
      audioBridge.unlock();
      loaderOverlay.classList.add("hidden");
      gameCanvas.focus();
      startMainLoop(runtime, audioBridge, videoBridge, savesDb);
    };

    setProgress(1, `渲染后端就绪 · ${runtime.active_backend()}`, "100%");
    loaderEnterBtn.classList.add("visible");
    loaderEnterBtn.addEventListener("click", enterGame, { once: true });

    // 支持 URL 参数 `?autostart=1` 直接进入（用于自动验证或嵌入式预览）
    if (new URLSearchParams(window.location.search).get("autostart") === "1") {
      enterGame();
    }
  } catch (err) {
    showFatalError(err);
  }
}

function startMainLoop(runtime, audioBridge, videoBridge, savesDb) {
  const unlock = () => audioBridge.unlock();

  const activeTouchIds = new Set();
  let lastPointerVirtual = [640, 360];
  let safariGestureScale = 1.0;

  window.addEventListener("resize", () => syncCanvasResolution(runtime));
  window.addEventListener("blur", () => {
    activeTouchIds.clear();
    safariGestureScale = 1.0;
    runtime.on_focus(false);
  });
  window.addEventListener("focus", () => runtime.on_focus(true));

  gameCanvas.addEventListener("contextmenu", (e) => e.preventDefault());
  gameCanvas.addEventListener("pointermove", (e) => {
    const [vx, vy] = eventToVirtual(e);
    lastPointerVirtual = [vx, vy];
    if (e.pointerType === "touch") {
      if (!activeTouchIds.has(e.pointerId)) return;
      e.preventDefault();
      runtime.on_touch(e.pointerId >>> 0, 1, vx, vy);
      return;
    }
    runtime.on_pointer_move(vx, vy);
  });
  gameCanvas.addEventListener("pointerdown", (e) => {
    unlock();
    const [vx, vy] = eventToVirtual(e);
    lastPointerVirtual = [vx, vy];
    if (e.pointerType === "touch") {
      e.preventDefault();
      activeTouchIds.add(e.pointerId);
      try {
        gameCanvas.setPointerCapture?.(e.pointerId);
      } catch (_) {}
      runtime.on_touch(e.pointerId >>> 0, 0, vx, vy);
      return;
    }
    runtime.on_pointer_down(vx, vy, e.button);
  });
  gameCanvas.addEventListener("pointerup", (e) => {
    const [vx, vy] = eventToVirtual(e);
    lastPointerVirtual = [vx, vy];
    if (e.pointerType === "touch") {
      if (!activeTouchIds.delete(e.pointerId)) return;
      e.preventDefault();
      try {
        gameCanvas.releasePointerCapture?.(e.pointerId);
      } catch (_) {}
      runtime.on_touch(e.pointerId >>> 0, 2, vx, vy);
      return;
    }
    runtime.on_pointer_up(vx, vy, e.button);
  });
  gameCanvas.addEventListener("pointercancel", (e) => {
    if (e.pointerType === "touch") {
      if (!activeTouchIds.delete(e.pointerId)) return;
      const [vx, vy] = eventToVirtual(e);
      runtime.on_touch(e.pointerId >>> 0, 3, vx, vy);
      return;
    }
    runtime.on_pointer_cancel?.();
  });
  gameCanvas.addEventListener(
    "wheel",
    (e) => {
      e.preventDefault();
      const [vx, vy] = eventToVirtual(e);
      lastPointerVirtual = [vx, vy];
      if (e.ctrlKey) {
        // Chrome / Edge / Firefox 触控板双指捏合以 wheel + ctrlKey 派发
        const rawDelta = e.deltaMode === 1 ? e.deltaY * 36.0 : e.deltaY;
        const scaleFactor = Math.exp(-rawDelta * 0.01);
        runtime.on_pinch(vx, vy, scaleFactor, 0.0, 0.0);
        return;
      }
      const dy = e.deltaMode === 1 ? -e.deltaY : -e.deltaY / 36.0;
      runtime.on_scroll(dy);
    },
    { passive: false },
  );
  // macOS Safari 触控板双指捏合使用非标准 gesture* 事件；iPadOS/iOS 触屏由上方 pointer* 多指追踪处理，
  // 通过 activeTouchIds.size === 0 互斥避免触屏双重缩放。
  gameCanvas.addEventListener(
    "gesturestart",
    (e) => {
      e.preventDefault();
      safariGestureScale = Number.isFinite(e.scale) && e.scale > 1e-4 ? e.scale : 1.0;
    },
    { passive: false },
  );
  gameCanvas.addEventListener(
    "gesturechange",
    (e) => {
      e.preventDefault();
      const curScale = Number.isFinite(e.scale) && e.scale > 1e-4 ? e.scale : 1.0;
      const factor = safariGestureScale > 1e-4 ? curScale / safariGestureScale : 1.0;
      safariGestureScale = curScale;
      if (activeTouchIds.size > 0) return;
      const [vx, vy] =
        Number.isFinite(e.clientX) && Number.isFinite(e.clientY)
          ? eventToVirtual(e)
          : lastPointerVirtual;
      runtime.on_pinch(vx, vy, factor, 0.0, 0.0);
    },
    { passive: false },
  );
  gameCanvas.addEventListener(
    "gestureend",
    (e) => {
      e.preventDefault();
      safariGestureScale = 1.0;
    },
    { passive: false },
  );

  window.addEventListener("keydown", (e) => {
    unlock();
    if (["Space", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Tab", "PageUp"].includes(e.code)) {
      e.preventDefault();
    }
    runtime.on_key(e.key, true, e.ctrlKey, e.shiftKey, e.altKey, e.metaKey);
  });
  window.addEventListener("keyup", (e) => {
    runtime.on_key(e.key, false, e.ctrlKey, e.shiftKey, e.altKey, e.metaKey);
  });

  let lastTs = performance.now();
  const frame = (ts) => {
    const dt = Math.max(0.001, Math.min(0.05, (ts - lastTs) / 1000));
    lastTs = ts;
    syncCanvasResolution(runtime);

    try {
      const reportRaw = runtime.tick_and_render(dt);
      const rep = JSON.parse(reportRaw);

      gameCanvas.style.cursor = rep.cursor_pointer ? "pointer" : "default";

      if (rep.fullscreen === true && !document.fullscreenElement) {
        stageFrame.requestFullscreen?.().catch(() => {});
      } else if (rep.fullscreen === false && document.fullscreenElement) {
        document.exitFullscreen?.().catch(() => {});
      }

      if (rep.video_cmds && rep.video_cmds.length > 0) {
        videoBridge.applyCommands(rep.video_cmds);
      }
      videoBridge.applyLayout(rep.video_layout, rep.cinematic_visible, rep.cinematic_opacity);

      if (rep.save_mutations && rep.save_mutations.length > 0) {
        flushSaveMutations(savesDb, rep.save_mutations);
      }

      if (rep.capture_scene_thumb) {
        captureSceneThumbnail(runtime);
      }

      window.__sakiWebState.screen = rep.screen;
      window.__sakiWebState.in_game = rep.in_game;
    } catch (e) {
      console.error("[saki_web] 渲染帧异常:", e);
    }

    requestAnimationFrame(frame);
  };
  requestAnimationFrame(frame);
}

bootstrap();
