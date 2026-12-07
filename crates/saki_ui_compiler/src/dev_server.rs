//! 受控 UI 开发热更新预览服务器（`saki_cli ui-dev` 与启动器内置服务共用）。
//!
//! 职责：
//! 1. 启动时自动在 `<project>/ui_src/` 生成给 AI 阅读的 `UI_AUTHORING_SPEC.md`。
//! 2. 使用 `notify` 监听 `ui_src/` 文件变化，每次修改自动触发 `ui_check` 并通过 SSE `/events` 实时刷新浏览器。
//! 3. 绝不直接裸预览未经检查的 HTML：若存在原生无法翻译的写法，直接显示红屏编译器报错浮层；通过检查后才渲染受控 1280×720 预览画布 + Mock `UiState` + 界面切换器。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::thread;
use std::time::Duration;

use anyhow::{Result, anyhow};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use saki_vm::UiState;

use crate::baker::guess_mime;
use crate::checker::{CheckReport, ui_check};
use crate::spec_doc::{build_ai_handoff_prompt, generate_ui_authoring_spec};

#[derive(Debug, Clone, Serialize)]
pub struct DevServerStatus {
    pub running: bool,
    pub port: u16,
    pub preview_url: String,
    pub project_name: String,
    pub ui_src_dir: String,
    pub spec_path: String,
    pub revision: u64,
    pub ok: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub screens: Vec<String>,
    pub ai_prompt: String,
}

pub struct UiDevServerHandle {
    pub port: u16,
    pub preview_url: String,
    pub project_name: String,
    pub ui_src_dir: PathBuf,
    pub spec_path: PathBuf,
    pub ai_prompt: String,
    revision: Arc<AtomicU64>,
    last_report: Arc<Mutex<CheckReport>>,
    stop_flag: Arc<AtomicBool>,
    _watcher: Option<RecommendedWatcher>,
    _http_thread: Option<thread::JoinHandle<()>>,
}

impl UiDevServerHandle {
    pub fn start(
        project_name: &str,
        ui_src_dir: PathBuf,
        extra_asset_roots: Vec<PathBuf>,
        preferred_port: u16,
    ) -> Result<Self> {
        fs::create_dir_all(&ui_src_dir)?;

        // 先尝试绑定首选端口，被占用则自动顺延或分配空闲端口
        let (server, actual_port) = bind_http_server(preferred_port)?;
        let preview_url = format!("http://127.0.0.1:{actual_port}");

        // 启动时自动生成权威 AI 文档 `UI_AUTHORING_SPEC.md`
        let spec_path = generate_ui_authoring_spec(&ui_src_dir, project_name, &preview_url)?;
        let ai_prompt =
            build_ai_handoff_prompt(project_name, &ui_src_dir, &spec_path, &preview_url);

        let initial_report = ui_check(&ui_src_dir)?;
        let revision = Arc::new(AtomicU64::new(1));
        let last_report = Arc::new(Mutex::new(initial_report));
        let stop_flag = Arc::new(AtomicBool::new(false));

        // 启动文件监听器：AI 修改任何 HTML/CSS 后立即重新校验并推高 revision
        let rev_w = Arc::clone(&revision);
        let rep_w = Arc::clone(&last_report);
        let src_w = ui_src_dir.clone();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                let touches_ui = ev.paths.iter().any(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| !n.starts_with('.') && n != "UI_AUTHORING_SPEC.md")
                        .unwrap_or(false)
                });
                if touches_ui {
                    if let Ok(new_rep) = ui_check(&src_w) {
                        if let Ok(mut guard) = rep_w.lock() {
                            *guard = new_rep;
                        }
                    }
                    rev_w.fetch_add(1, Ordering::SeqCst);
                }
            }
        })
        .ok();
        if let Some(w) = watcher.as_mut() {
            let _ = w.watch(&ui_src_dir, RecursiveMode::Recursive);
        }

        // 启动 HTTP + SSE 服务线程
        let stop_t = Arc::clone(&stop_flag);
        let rev_t = Arc::clone(&revision);
        let rep_t = Arc::clone(&last_report);
        let ui_root = ui_src_dir.clone();
        let spec_t = spec_path.clone();
        let prompt_t = ai_prompt.clone();
        let pname_t = project_name.to_string();
        let url_t = preview_url.clone();

        let http_thread = thread::spawn(move || {
            while !stop_t.load(Ordering::Relaxed) {
                let Ok(Some(req)) = server.recv_timeout(Duration::from_millis(80)) else {
                    continue;
                };
                let url_raw = req.url().to_string();
                let path = url_raw.split('?').next().unwrap_or("/");

                // SSE 热更新事件流：单独起一个短线程推送变化
                if path == "/events" {
                    let rev_sse = Arc::clone(&rev_t);
                    let stop_sse = Arc::clone(&stop_t);
                    thread::spawn(move || {
                        let initial_rev = rev_sse.load(Ordering::SeqCst);
                        // tiny_http 使用 chunked 流或短轮询友好的 SSE 响应；这里发首包后等待变化即推并刷新
                        let deadline = std::time::Instant::now() + Duration::from_secs(25);
                        while !stop_sse.load(Ordering::Relaxed)
                            && std::time::Instant::now() < deadline
                        {
                            let cur = rev_sse.load(Ordering::SeqCst);
                            if cur != initial_rev {
                                let body = format!("event: reload\ndata: {cur}\n\n");
                                let resp = tiny_http::Response::from_string(body)
                                    .with_header(
                                        tiny_http::Header::from_bytes(
                                            &b"Content-Type"[..],
                                            &b"text/event-stream; charset=utf-8"[..],
                                        )
                                        .unwrap(),
                                    )
                                    .with_header(
                                        tiny_http::Header::from_bytes(
                                            &b"Cache-Control"[..],
                                            &b"no-cache"[..],
                                        )
                                        .unwrap(),
                                    );
                                let _ = req.respond(resp);
                                return;
                            }
                            thread::sleep(Duration::from_millis(60));
                        }
                        let resp = tiny_http::Response::from_string(": keepalive\n\n").with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Type"[..],
                                &b"text/event-stream; charset=utf-8"[..],
                            )
                            .unwrap(),
                        );
                        let _ = req.respond(resp);
                    });
                    continue;
                }

                if path == "/api/status" {
                    // 每次查询也实时复核一次，确保零延迟
                    if let Ok(fresh) = ui_check(&ui_root) {
                        if let Ok(mut g) = rep_t.lock() {
                            *g = fresh;
                        }
                    }
                    let rep = rep_t.lock().unwrap().clone();
                    let st = DevServerStatus {
                        running: true,
                        port: actual_port,
                        preview_url: url_t.clone(),
                        project_name: pname_t.clone(),
                        ui_src_dir: ui_root.display().to_string(),
                        spec_path: spec_t.display().to_string(),
                        revision: rev_t.load(Ordering::SeqCst),
                        ok: rep.ok,
                        error_count: rep.error_count(),
                        warning_count: rep.warning_count(),
                        screens: rep.screens,
                        ai_prompt: prompt_t.clone(),
                    };
                    respond_json(req, &st);
                    continue;
                }

                if path == "/api/check" {
                    let rep = ui_check(&ui_root).unwrap_or_else(|_| rep_t.lock().unwrap().clone());
                    if let Ok(mut g) = rep_t.lock() {
                        *g = rep.clone();
                    }
                    respond_json(req, &rep);
                    continue;
                }

                if path == "/api/mock-state" {
                    let mock = UiState::sample_mock();
                    respond_json(req, &mock);
                    continue;
                }

                if path == "/" || path == "/index.html" {
                    let rep = ui_check(&ui_root).unwrap_or_else(|_| rep_t.lock().unwrap().clone());
                    if let Ok(mut g) = rep_t.lock() {
                        *g = rep.clone();
                    }
                    let html = build_preview_page(
                        &pname_t,
                        &ui_root,
                        &url_t,
                        &prompt_t,
                        &rep,
                        rev_t.load(Ordering::SeqCst),
                    );
                    let resp = tiny_http::Response::from_string(html)
                        .with_header(
                            tiny_http::Header::from_bytes(
                                &b"Content-Type"[..],
                                &b"text/html; charset=utf-8"[..],
                            )
                            .unwrap(),
                        )
                        .with_header(
                            tiny_http::Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..])
                                .unwrap(),
                        );
                    let _ = req.respond(resp);
                    continue;
                }

                // 静态资源路由：/ui/* 与 /assets/*
                let rel = path
                    .strip_prefix("/ui/")
                    .or_else(|| path.strip_prefix("/assets/"))
                    .unwrap_or(path.trim_start_matches('/'));
                if let Some(fp) = resolve_preview_file(&ui_root, &extra_asset_roots, rel) {
                    if let Ok(bytes) = fs::read(&fp) {
                        let mime = guess_mime(&fp);
                        let resp = tiny_http::Response::from_data(bytes).with_header(
                            tiny_http::Header::from_bytes(&b"Content-Type"[..], mime.as_bytes())
                                .unwrap(),
                        );
                        let _ = req.respond(resp);
                        continue;
                    }
                }
                let _ = req.respond(
                    tiny_http::Response::from_string("Not found").with_status_code(404),
                );
            }
        });

        Ok(Self {
            port: actual_port,
            preview_url,
            project_name: project_name.to_string(),
            ui_src_dir,
            spec_path,
            ai_prompt,
            revision,
            last_report,
            stop_flag,
            _watcher: watcher,
            _http_thread: Some(http_thread),
        })
    }

    pub fn status(&self) -> DevServerStatus {
        let rep = self.last_report.lock().unwrap().clone();
        DevServerStatus {
            running: !self.stop_flag.load(Ordering::Relaxed),
            port: self.port,
            preview_url: self.preview_url.clone(),
            project_name: self.project_name.clone(),
            ui_src_dir: self.ui_src_dir.display().to_string(),
            spec_path: self.spec_path.display().to_string(),
            revision: self.revision.load(Ordering::SeqCst),
            ok: rep.ok,
            error_count: rep.error_count(),
            warning_count: rep.warning_count(),
            screens: rep.screens,
            ai_prompt: self.ai_prompt.clone(),
        }
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self._watcher = None;
        if let Some(th) = self._http_thread.take() {
            let _ = th.join();
        }
    }
}

impl Drop for UiDevServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn bind_http_server(preferred: u16) -> Result<(tiny_http::Server, u16)> {
    let mut ports = vec![preferred];
    for p in (preferred + 1)..=(preferred.saturating_add(16)) {
        ports.push(p);
    }
    ports.push(0);
    for p in ports {
        if let Ok(srv) = tiny_http::Server::http(("127.0.0.1", p)) {
            let actual = srv
                .server_addr()
                .to_ip()
                .map(|a| a.port())
                .unwrap_or(p);
            return Ok((srv, actual));
        }
    }
    Err(anyhow!("无法绑定本地 UI 预览端口"))
}

fn respond_json<T: Serialize>(req: tiny_http::Request, data: &T) {
    let body = serde_json::to_string_pretty(data).unwrap_or_else(|_| "{}".into());
    let resp = tiny_http::Response::from_string(body)
        .with_header(
            tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..])
                .unwrap(),
        )
        .with_header(
            tiny_http::Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap(),
        );
    let _ = req.respond(resp);
}

fn resolve_preview_file(
    ui_root: &Path,
    extra_roots: &[PathBuf],
    rel: &str,
) -> Option<PathBuf> {
    if rel.contains("..") {
        return None;
    }
    let p = ui_root.join(rel);
    if p.is_file() {
        return Some(p);
    }
    for er in extra_roots {
        for cand in [er.join(rel), er.join("assets").join(rel), er.join("assets/web_overlay").join(rel)] {
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn build_preview_page(
    project_name: &str,
    ui_root: &Path,
    preview_url: &str,
    ai_prompt: &str,
    report: &CheckReport,
    revision: u64,
) -> String {
    let prompt_json = serde_json::to_string(ai_prompt).unwrap_or_else(|_| "\"\"".into());

    if !report.ok {
        // 严格受控模式：校验不通过直接展示红屏编译错误，绝不渲染无法转译的页面
        let mut err_rows = String::new();
        for d in &report.diagnostics {
            err_rows.push_str(&format!(
                r#"<div class="err-card">
                    <div class="err-head"><span class="code">{}</span><span class="loc">{}:{}:{}</span></div>
                    <div class="err-msg">{}</div>
                    <div class="err-hint">建议：{}</div>
                </div>"#,
                html_escape(&d.code),
                html_escape(&d.file),
                d.line,
                d.col,
                html_escape(&d.message),
                html_escape(&d.hint),
            ));
        }
        return format!(
            r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<title>SakiEngine2 UI 编译器报错 — {project_name}</title>
<style>
  body {{ margin:0; background:#140c0f; color:#f8e8ea; font-family:-apple-system,BlinkMacSystemFont,"PingFang SC",sans-serif; padding:32px; }}
  .wrap {{ max-width:960px; margin:0 auto; }}
  h1 {{ color:#ff6b7a; font-size:24px; margin:0 0 8px; }}
  .sub {{ color:#c8a8ae; font-size:13px; margin-bottom:24px; }}
  .err-card {{ background:#221218; border:1px solid #6e2632; border-left:4px solid #ff4d63; border-radius:8px; padding:14px 18px; margin-bottom:12px; }}
  .err-head {{ display:flex; gap:12px; align-items:center; margin-bottom:6px; font-family:ui-monospace,monospace; font-size:12px; }}
  .code {{ background:#ff4d63; color:#18090c; font-weight:700; padding:2px 6px; border-radius:4px; }}
  .loc {{ color:#ff9aa6; }}
  .err-msg {{ font-size:15px; font-weight:600; margin-bottom:6px; }}
  .err-hint {{ font-size:13px; color:#d8bec3; }}
</style>
</head>
<body>
  <div class="wrap">
    <h1>UI 编译校验未通过（{} 个错误）</h1>
    <div class="sub">目录：{} · 端口：{preview_url} · 修改并保存文件后将自动重新编译刷新</div>
    {err_rows}
  </div>
  <script>
    const es = new EventSource('/events');
    es.addEventListener('reload', () => location.reload());
    es.onerror = () => setTimeout(() => location.reload(), 1200);
  </script>
</body>
</html>"#,
            report.error_count(),
            html_escape(&ui_root.display().to_string()),
        );
    }

    let mut css_links = String::new();
    for c in &report.css_files {
        css_links.push_str(&format!("<link rel=\"stylesheet\" href=\"/ui/{c}?v={revision}\">\n"));
    }
    let mut html_bodies = String::new();
    for h in &report.html_files {
        if let Ok(raw) = fs::read_to_string(ui_root.join(h)) {
            html_bodies.push_str(&raw);
            html_bodies.push('\n');
        }
    }
    let screens_json = serde_json::to_string(&report.screens).unwrap_or_else(|_| "[]".into());
    let mock_json = serde_json::to_string(&UiState::sample_mock()).unwrap_or_else(|_| "{}".into());

    format!(
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<title>SakiEngine2 UI 实时预览 — {project_name}</title>
<style>
  html, body {{ margin:0; padding:0; width:100%; height:100%; background:#141418; color:#eee; font-family:-apple-system,BlinkMacSystemFont,"PingFang SC",sans-serif; overflow:hidden; display:flex; flex-direction:column; }}
  .devbar {{ height:44px; background:#1e1e24; border-bottom:1px solid #32323d; display:flex; align-items:center; gap:10px; padding:0 16px; font-size:12px; z-index:9999; flex-shrink:0; }}
  .devbar .badge {{ background:#1d4e34; color:#8ef2b8; padding:3px 8px; border-radius:4px; font-weight:600; }}
  .devbar select, .devbar button {{ background:#2a2a34; color:#f0f0f5; border:1px solid #40404e; border-radius:5px; padding:4px 10px; font-size:12px; cursor:pointer; }}
  .devbar button.primary {{ background:#0078d4; border-color:#1c8ce0; color:#fff; }}
  .devbar .spacer {{ flex:1; }}
  .stage-outer {{ flex:1; display:flex; align-items:center; justify-content:center; overflow:hidden; position:relative; }}
  .stage-1280 {{ width:1280px; height:720px; position:relative; overflow:hidden; background:radial-gradient(circle at 30% 20%, #24213a, #0e0d15); box-shadow:0 16px 48px rgba(0,0,0,0.65); transform-origin:center center; }}
  [data-saki-screen] {{ position:absolute; inset:0; width:1280px; height:720px; display:none; }}
  [data-saki-screen].__preview_active {{ display:block; }}
</style>
{css_links}
</head>
<body>
  <div class="devbar">
    <span class="badge">PASS · 0 errors · rev {revision}</span>
    <strong>{project_name}</strong>
    <label>界面：<select id="__screenSel"></select></label>
    <button id="__copyAi" class="primary">复制给 AI</button>
    <span class="spacer"></span>
    <span style="color:#9a9aa8">端口实时热更新：{preview_url}</span>
  </div>
  <div class="stage-outer">
    <div class="stage-1280" id="__stage">
      {html_bodies}
    </div>
  </div>
  <script>
    const SCREENS = {screens_json};
    const MOCK = {mock_json};
    const AI_PROMPT = {prompt_json};
    const sel = document.getElementById('__screenSel');
    const stage = document.getElementById('__stage');
    function fitStage() {{
      const sw = window.innerWidth - 24;
      const sh = window.innerHeight - 64;
      const s = Math.min(sw / 1280, sh / 720, 1);
      stage.style.transform = 'scale(' + s + ')';
    }}
    window.addEventListener('resize', fitStage);
    fitStage();

    function resolveBind(path) {{
      const cps = Math.round(MOCK.settings.text_cps);
      const map = {{
        'game.title': MOCK.game_title,
        'game.chapter': MOCK.chapter_title,
        'dialogue.speaker': MOCK.dialogue.speaker,
        'dialogue.text': MOCK.dialogue.text,
        'save.page_label': '第 ' + MOCK.save_page + ' 页',
        'save.page_padded': String(MOCK.save_page).padStart(2, '0'),
        'save.total_pages_padded': String(MOCK.save_total_pages || 5).padStart(2, '0'),
        'save.page_counter': String(MOCK.save_page).padStart(2, '0') + ' / ' + String(MOCK.save_total_pages || 5).padStart(2, '0'),
        'save.mode_title': '保存存档 · SAVE',
        'history.entries_label': String((MOCK.history || []).length).padStart(2, '0') + ' ENTRIES',
        'history.macro_text': '#[cfg(filter = "all")]',
        'flowchart.active_macro_text': '#[cfg(arc = "prologue")]',
        'flowchart.progress_unlocked_padded': '01',
        'flowchart.progress_total_padded': '03',
        'flowchart.selected_code': '00-1',
        'flowchart.selected_state': 'CURRENT',
        'confirm.title': '确认',
        'confirm.detail': '',
        'settings.master_volume': Math.round(MOCK.settings.master_volume * 100) + '%',
        'settings.music_volume': Math.round(MOCK.settings.music_volume * 100) + '%',
        'settings.sound_volume': Math.round(MOCK.settings.sound_volume * 100) + '%',
        'settings.voice_volume': Math.round(MOCK.settings.voice_volume * 100) + '%',
        'settings.master_volume_num': String(Math.round(MOCK.settings.master_volume * 100)),
        'settings.music_volume_num': String(Math.round(MOCK.settings.music_volume * 100)),
        'settings.sound_volume_num': String(Math.round(MOCK.settings.sound_volume * 100)),
        'settings.voice_volume_num': String(Math.round(MOCK.settings.voice_volume * 100)),
        'settings.text_cps': cps + ' 字/秒',
        'settings.text_cps_short': cps + ' cps',
        'settings.text_speed_short': cps + ' cps',
        'settings.text_cps_num': cps <= 0 || cps >= 200 ? 'MAX' : String(cps),
        'settings.dialog_opacity_num': String(Math.round((MOCK.settings.dialog_opacity ?? 0.9) * 100)),
        'settings.punct_pause_label': MOCK.settings.punctuation_pause === false ? 'OFF' : 'ON',
        'settings.preview_telemetry': 'LIVE PREVIEW · ' + cps + ' CPS · PAUSE: ' + (MOCK.settings.punctuation_pause === false ? 'OFF' : 'ON'),
        'settings.audio_bus_status': MOCK.settings.all_muted ? 'MUTED' : 'ACTIVE',
        'settings.display_mode_short': MOCK.settings.fullscreen ? 'FULL' : 'WIN',
        'settings.display_mode_tag': MOCK.settings.fullscreen ? 'FULLSCREEN' : 'WINDOWED',
        'settings.auto_forward_time_short': '1.5 s',
        'settings.auto_speed_short': '1.5 s',
        'settings.auto_forward_num': Number(MOCK.settings.auto_forward_time || 1.5).toFixed(1),
        'settings.graphics_backend': 'Metal',
        'settings.active_backend_name': 'Metal',
        'settings.active_backend_upper': 'METAL',
        'settings.backend_tag': 'BACKEND: METAL',
        'settings.backend_active_label': 'ACTIVE :: AUTO (METAL)',
        'settings.aspect_ratio': MOCK.settings.aspect_ratio || '16:9',
        'settings.resolution_by_aspect': '1280 × 720',
        'settings.parallax_tag': MOCK.settings.mouse_parallax ? 'PARALLAX: ON' : 'PARALLAX: OFF',
        'settings.fps_hud_tag': MOCK.settings.show_fps ? 'FPS HUD: ON' : 'FPS HUD: OFF',
      }};
      return map[path] ?? '';
    }}
    document.querySelectorAll('[data-saki-bind]').forEach(el => {{
      const v = resolveBind(el.getAttribute('data-saki-bind'));
      if (v) el.textContent = v;
    }});

    function showScreen(id) {{
      document.querySelectorAll('[data-saki-screen]').forEach(el => {{
        el.classList.toggle('__preview_active', el.getAttribute('data-saki-screen') === id);
      }});
      sel.value = id;
      try {{ sessionStorage.setItem('saki_preview_screen', id); }} catch {{}}
    }}
    SCREENS.forEach(id => {{
      const opt = document.createElement('option');
      opt.value = id; opt.textContent = id;
      sel.appendChild(opt);
    }});
    sel.addEventListener('change', () => showScreen(sel.value));
    const saved = (() => {{ try {{ return sessionStorage.getItem('saki_preview_screen'); }} catch {{ return null; }} }})();
    if (SCREENS.length) showScreen(SCREENS.includes(saved) ? saved : SCREENS[0]);

    document.querySelectorAll('[data-saki-action]').forEach(el => {{
      el.addEventListener('click', () => {{
        const act = el.getAttribute('data-saki-action') || '';
        if (act.startsWith('open:')) showScreen(act.slice(5));
        else if (act === 'start_game' && SCREENS.includes('dialogue')) showScreen('dialogue');
        else if (act === 'close_overlay' && SCREENS.includes('dialogue')) showScreen('dialogue');
      }});
    }});

    document.getElementById('__copyAi').addEventListener('click', async () => {{
      try {{ await navigator.clipboard.writeText(AI_PROMPT); alert('已复制 AI 编写提示词（含规范文档路径与目录）'); }}
      catch {{ prompt('复制以下提示词给 AI：', AI_PROMPT); }}
    }});

    const es = new EventSource('/events');
    es.addEventListener('reload', () => location.reload());
    es.onerror = () => setTimeout(() => location.reload(), 1200);
  </script>
</body>
</html>"#
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
