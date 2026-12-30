mod onvif;

use axum::{extract::{Path, Request, State}, http::{header, StatusCode}, middleware::{self, Next},
    response::{IntoResponse, Response}, routing::{delete, get, post}, Json, Router};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashMap, path::PathBuf, process::Stdio, sync::Arc, time::{Duration, SystemTime}};
use tokio::{fs, process::Command, sync::Mutex, task::JoinHandle, time::sleep};
use tower_http::services::ServeDir;

#[derive(Clone, Serialize, Deserialize)]
struct Camera { id: String, name: String, user: String, pass: String, info: onvif::Info, #[serde(default)] det: Det }

/// mask: 9 bit untuk kotak 3x3 yang diabaikan.
#[derive(Clone, Serialize, Deserialize)]
struct Det { on: bool, sens: u8, mask: u16, #[serde(default)] follow: bool, #[serde(default)] face: bool, #[serde(default)] ai: bool }
impl Default for Det { fn default() -> Self { Det { on: true, sens: 5, mask: 0, follow: false, face: false, ai: false } } }

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings { armed: bool, from: u32, to: u32, token: String, chat: String, max_gb: u64 }
impl Default for Settings {
    fn default() -> Self { Settings { armed: true, from: 0, to: 0, token: String::new(), chat: String::new(), max_gb: 50 } }
}
impl Settings {
    fn active(&self) -> bool {
        let h = chrono::Timelike::hour(&chrono::Local::now());
        let in_time = if self.from == self.to { true }
            else if self.from < self.to { h >= self.from && h < self.to }
            else { h >= self.from || h < self.to };
        self.armed && in_time
    }
}

struct App {
    data: PathBuf,
    cams: Mutex<Vec<Camera>>,
    settings: Mutex<Settings>,
    jobs: Mutex<HashMap<String, JoinHandle<()>>>,
    night: Mutex<HashMap<String, bool>>,
}
type S = State<Arc<App>>;
type Api = Result<Json<Value>, (StatusCode, String)>;
fn bad<E: ToString>(e: E) -> (StatusCode, String) { (StatusCode::BAD_REQUEST, e.to_string()) }

/// Satu ffmpeg per kamera: rekam + HLS tanpa transcode. Restart jika putus.
async fn record(data: PathBuf, cam: Camera) {
    let rec = data.join("rec").join(&cam.id);
    let live = data.join("live").join(&cam.id);
    let _ = fs::create_dir_all(&rec).await;
    let _ = fs::create_dir_all(&live).await;
    loop {
        let status = Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-rtsp_transport", "tcp", "-timeout", "10000000", "-i", &cam.info.rtsp])
            .args(["-map", "0:v:0", "-map", "0:a:0?", "-c:v", "copy", "-c:a", "aac", "-b:a", "64k", "-f", "segment", "-segment_time", "600", "-reset_timestamps", "1",
                "-strftime", "1", "-segment_format", "mp4", "-segment_format_options", "movflags=+frag_keyframe+empty_moov"])
            .arg(rec.join("%Y%m%d-%H%M%S.mp4"))
            .args(["-map", "0:v:0", "-map", "0:a:0?", "-c:v", "copy", "-c:a", "aac", "-b:a", "64k", "-f", "hls", "-hls_time", "2", "-hls_list_size", "5", "-hls_flags", "delete_segments"])
            .arg(live.join("index.m3u8"))
            .stdin(Stdio::null()).kill_on_drop(true).status().await;
        eprintln!("[{}] ffmpeg berhenti: {status:?}, coba lagi 5 detik", cam.name);
        sleep(Duration::from_secs(5)).await;
    }
}

/// Deteksi mode IR: gambar inframerah hampir tanpa warna.
async fn is_night(playlist: PathBuf) -> Option<bool> {
    let out = Command::new("ffmpeg").args(["-loglevel", "error", "-i"]).arg(playlist)
        .args(["-frames:v", "1", "-vf", "scale=32:18", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .kill_on_drop(true).output();
    let px = tokio::time::timeout(Duration::from_secs(15), out).await.ok()?.ok()?.stdout;
    if px.is_empty() { return None; }
    let sum: u32 = px.chunks_exact(3)
        .map(|p| (p.iter().max().unwrap() - p.iter().min().unwrap()) as u32).sum();
    Some(sum / (px.len() as u32 / 3) < 4)
}

/// (label, skor, x, y, lebar, tinggi) pada gambar 416x416
type Found = (&'static str, f32, f32, f32, f32, f32);
type AiJob = (Vec<u8>, tokio::sync::oneshot::Sender<Vec<Found>>);

fn iou(a: &Found, b: &Found) -> f32 {
    let w = ((a.2 + a.4).min(b.2 + b.4) - a.2.max(b.2)).max(0.0);
    let h = ((a.3 + a.5).min(b.3 + b.5) - a.3.max(b.3)).max(0.0);
    w * h / (a.4 * a.5 + b.4 * b.5 - w * h).max(1.0)
}

/// Ubah keluaran YOLOX menjadi daftar kotak tanpa tumpang tindih.
fn decode(out: &[f32]) -> Vec<Found> {
    let mut all: Vec<Found> = vec![];
    let mut rows = out.chunks_exact(85);
    for stride in [8usize, 16, 32] {
        let n = 416 / stride;
        for i in 0..n * n {
            let Some(r) = rows.next() else { return vec![] };
            let groups: [(&'static str, &[usize]); 3] = [("Orang", &[0]), ("Kendaraan", &[1, 2, 3, 5, 7]), ("Hewan", &[15, 16])];
            for (label, ids) in groups {
                let score = ids.iter().map(|&c| r[4] * r[5 + c]).fold(0.0f32, f32::max);
                if score <= 0.4 { continue; }
                let s = stride as f32;
                let (cx, cy) = ((r[0] + (i % n) as f32) * s, (r[1] + (i / n) as f32) * s);
                let (w, h) = (r[2].exp() * s, r[3].exp() * s);
                all.push((label, score, (cx - w / 2.0).max(0.0), (cy - h / 2.0).max(0.0), w, h));
            }
        }
    }
    all.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut keep: Vec<Found> = vec![];
    for d in all {
        if !keep.iter().any(|k| k.0 == d.0 && iou(k, &d) > 0.45) { keep.push(d); }
    }
    keep.truncate(10);
    keep
}

/// YOLOX-nano di satu thread, hanya dipanggil saat ada gerakan.
fn ai_worker() -> &'static std::sync::mpsc::Sender<AiJob> {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<AiJob>> = std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<AiJob>();
        std::thread::spawn(move || {
            use tract_onnx::prelude::*;
            let load = || -> TractResult<_> {
                tract_onnx::onnx().model_for_path("/app/yolox.onnx")?
                    .with_input_fact(0, f32::fact([1, 3, 416, 416]).into())?
                    .into_optimized()?.into_runnable()
            };
            let model = match load() {
                Ok(m) => m,
                Err(e) => return eprintln!("Model AI gagal dimuat: {e}"),
            };
            for (bgr, reply) in rx {
                let input: Tensor = tract_ndarray::Array4::from_shape_fn((1, 3, 416, 416),
                    |(_, c, y, x)| bgr[(y * 416 + x) * 3 + c] as f32).into();
                let found = model.run(tvec!(input.into())).ok().and_then(|out| {
                    let flat: Vec<f32> = out[0].to_array_view::<f32>().ok()?.iter().copied().collect();
                    Some(decode(&flat))
                });
                let _ = reply.send(found.unwrap_or_default());
            }
        });
        tx
    })
}

async fn ffmpeg(args: &[&str]) -> Option<Vec<u8>> {
    let job = Command::new("ffmpeg").args(["-loglevel", "error", "-y"]).args(args).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(15), job).await.ok()?.ok()?;
    out.status.success().then_some(out.stdout)
}

/// Ambil satu frame, deteksi, lalu simpan foto berkotak. None jika tidak ada objek.
async fn detect_photo(data: &std::path::Path, id: &str) -> Option<(&'static str, PathBuf)> {
    let playlist = data.join("live").join(id).join("index.m3u8");
    let tmp = format!("/tmp/ai-{id}.jpg");
    ffmpeg(&["-i", playlist.to_str()?, "-frames:v", "1", &tmp]).await?;
    let frame = ffmpeg(&["-i", &tmp, "-vf", "scale=416:416:force_original_aspect_ratio=decrease,pad=416:416:0:0:color=0x727272",
        "-f", "rawvideo", "-pix_fmt", "bgr24", "-"]).await?;
    if frame.len() != 416 * 416 * 3 { return None; }
    let (reply, result) = tokio::sync::oneshot::channel();
    ai_worker().send((frame, reply)).ok()?;
    let found = result.await.ok()?;
    let label = ["Orang", "Kendaraan", "Hewan"].into_iter().find(|l| found.iter().any(|f| f.0 == *l))?;
    let filter = found.iter().map(|&(name, score, x, y, w, h)| {
        let color = match name { "Orang" => "0x2dd4bf", "Kendaraan" => "0xff5dd0", _ => "0xfbbf24" };
        // koordinat 416 dikembalikan ke ukuran asli
        format!("drawbox=x='{x:.0}*max(iw,ih)/416':y='{y:.0}*max(iw,ih)/416':w='{w:.0}*max(iw,ih)/416':h='{h:.0}*max(iw,ih)/416':color={color}:t=3,\
drawtext=fontfile=/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf:expansion=none:text='{name} {:.0}%':x='{x:.0}*max(w,h)/416':y='max({y:.0}*max(w,h)/416-th-6,0)':fontsize=22:fontcolor=black:box=1:boxcolor={color}:boxborderw=4", score * 100.0)
    }).collect::<Vec<_>>().join(",");
    let path = data.join("photos").join(format!("{}_gerak_{id}.jpg", chrono::Local::now().format("%Y%m%d-%H%M%S")));
    ffmpeg(&["-i", &tmp, "-vf", &filter, path.to_str()?]).await?;
    Some((label, path))
}

/// Video live dianggap basi jika playlist tidak diperbarui 30 detik.
fn fresh(data: &std::path::Path, id: &str) -> bool {
    std::fs::metadata(data.join("live").join(id).join("index.m3u8"))
        .and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a.as_secs() < 30)
}

/// Simpan satu foto dari video live. Nama: waktu_jenis_idkamera.jpg
async fn snap(data: &std::path::Path, id: &str, kind: &str) -> Option<PathBuf> {
    if !fresh(data, id) { return None; }
    let name = format!("{}_{kind}_{id}.jpg", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let job = Command::new("ffmpeg").args(["-loglevel", "error", "-i"])
        .arg(data.join("live").join(id).join("index.m3u8"))
        .args(["-frames:v", "1"]).arg(data.join("photos").join(&name))
        .kill_on_drop(true).status();
    let ok = matches!(tokio::time::timeout(Duration::from_secs(15), job).await, Ok(Ok(s)) if s.success());
    ok.then(|| data.join("photos").join(name))
}

async fn telegram(s: Settings, caption: String, path: PathBuf) {
    let Ok(bytes) = fs::read(path).await else { return };
    let part = reqwest::multipart::Part::bytes(bytes).file_name("gerak.jpg");
    let form = reqwest::multipart::Form::new().text("chat_id", s.chat).text("caption", caption).part("photo", part);
    let res = reqwest::Client::new().post(format!("https://api.telegram.org/bot{}/sendPhoto", s.token))
        .timeout(Duration::from_secs(20)).multipart(form).send().await;
    match res {
        Ok(r) if !r.status().is_success() => eprintln!("Telegram menolak: {}", r.status()),
        Err(e) => eprintln!("Telegram gagal: {}", e.without_url()),
        _ => {}
    }
}

/// Deteksi gerakan: bandingkan frame abu-abu kecil berjarak 1 detik.
async fn motion(app: Arc<App>) {
    let mut last: HashMap<String, std::time::Instant> = HashMap::new();
    loop {
        let cams = app.cams.lock().await.clone();
        let set = app.settings.lock().await.clone();
        for c in cams {
            if !set.active() || !c.det.on || !fresh(&app.data, &c.id) { continue; }
            if last.get(&c.id).is_some_and(|t| t.elapsed().as_secs() < 60) { continue; }
            let job = Command::new("ffmpeg").args(["-loglevel", "error", "-i"])
                .arg(app.data.join("live").join(&c.id).join("index.m3u8"))
                .args(["-vf", "fps=1,scale=64:36,format=gray", "-frames:v", "4", "-f", "rawvideo", "-"])
                .kill_on_drop(true).output();
            let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(15), job).await else { continue };
            let frames: Vec<&[u8]> = out.stdout.chunks_exact(64 * 36).collect();
            let moved = frames.windows(2).any(|w| {
                let (mut seen, mut changed) = (0usize, 0usize);
                for (i, (a, b)) in w[0].iter().zip(w[1]).enumerate() {
                    let cell = (i / 64 * 3 / 36) * 3 + (i % 64) * 3 / 64;
                    if c.det.mask & (1 << cell) != 0 { continue; }
                    seen += 1;
                    if a.abs_diff(*b) > 25 { changed += 1; }
                }
                changed > seen * (11 - c.det.sens.clamp(1, 10) as usize) / 250
            });
            if !moved { continue; }
            let mut label = "Gerakan";
            let shot = if c.det.ai {
                detect_photo(&app.data, &c.id).await.map(|(found, path)| { label = found; path })
            } else {
                snap(&app.data, &c.id, "gerak").await
            };
            if shot.is_none() {
                // AI tidak menemukan apa-apa: jeda 10 detik sebelum memeriksa lagi
                let now = std::time::Instant::now();
                last.insert(c.id.clone(), now.checked_sub(Duration::from_secs(50)).unwrap_or(now));
            }
            if let Some(path) = shot {
                last.insert(c.id.clone(), std::time::Instant::now());
                if !set.token.is_empty() {
                    tokio::spawn(telegram(set.clone(), format!("{label} di {}", c.name), path));
                }
            }
        }
        sleep(Duration::from_secs(4)).await;
    }
}

async fn snapshot(State(app): S, Path(id): Path<String>) -> Api {
    cam(&app, &id).await?;
    if snap(&app.data, &id, "manual").await.is_none() { return Err(bad("Video belum siap")); }
    Ok(Json(json!({"ok": true})))
}

async fn photos(State(app): S) -> Api {
    let mut names = vec![];
    if let Ok(mut dir) = fs::read_dir(app.data.join("photos")).await {
        while let Ok(Some(f)) = dir.next_entry().await { names.push(f.file_name().to_string_lossy().into_owned()); }
    }
    names.sort_by(|a, b| b.cmp(a));
    names.truncate(3000);
    Ok(Json(json!(names)))
}

/// Hapus file tertua sampai total di bawah batas. File baru (15 menit) dilewati.
async fn limit_storage(app: &App) {
    let max = app.settings.lock().await.max_gb.saturating_mul(1 << 30);
    if max == 0 { return; }
    let mut dirs = vec![app.data.join("photos")];
    for c in app.cams.lock().await.iter() { dirs.push(app.data.join("rec").join(&c.id)); }
    let (mut files, mut total) = (vec![], 0u64);
    for d in dirs {
        let Ok(mut dir) = fs::read_dir(d).await else { continue };
        while let Ok(Some(f)) = dir.next_entry().await {
            let Ok(m) = f.metadata().await else { continue };
            let Ok(t) = m.modified() else { continue };
            total += m.len();
            files.push((t, m.len(), f.path()));
        }
    }
    files.sort();
    for (t, len, path) in files {
        if total <= max || t.elapsed().map_or(true, |a| a.as_secs() < 900) { break; }
        if fs::remove_file(path).await.is_ok() { total -= len; }
    }
}

async fn get_settings(State(app): S) -> Api {
    let s = app.settings.lock().await;
    Ok(Json(json!({"armed": s.armed, "from": s.from, "to": s.to, "chat": s.chat,
        "max_gb": s.max_gb, "has_token": !s.token.is_empty()})))
}

async fn set_settings(State(app): S, Json(mut new): Json<Settings>) -> Api {
    let mut s = app.settings.lock().await;
    if new.token.is_empty() { new.token = s.token.clone(); }
    *s = new;
    fs::write(app.data.join("settings.json"), serde_json::to_vec_pretty(&*s).map_err(bad)?).await.map_err(bad)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct Edit { name: String, det: Det }
async fn update(State(app): S, Path(id): Path<String>, Json(e): Json<Edit>) -> Api {
    let mut cams = app.cams.lock().await;
    let c = cams.iter_mut().find(|c| c.id == id).ok_or_else(|| bad("Kamera tidak ada"))?;
    c.name = e.name;
    c.det = e.det;
    save(&app, &cams).await.map_err(bad)?;
    Ok(Json(json!({"ok": true})))
}

const FW: usize = 480;
const FH: usize = 270;
type FaceJob = (Vec<u8>, tokio::sync::oneshot::Sender<Option<(f32, f32)>>);

/// Satu thread detektor untuk semua kamera, supaya beban CPU terbatas.
fn face_worker() -> &'static std::sync::mpsc::Sender<FaceJob> {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<FaceJob>> = std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<FaceJob>();
        std::thread::spawn(move || {
            let mut det = match rustface::create_detector("/app/face.bin") {
                Ok(d) => d,
                Err(e) => return eprintln!("Model muka gagal dimuat: {e}"),
            };
            det.set_min_face_size(32);
            det.set_score_thresh(2.0);
            det.set_pyramid_scale_factor(0.8);
            det.set_slide_window_step(4, 4);
            for (gray, reply) in rx {
                let faces = det.detect(&rustface::ImageData::new(&gray, FW as u32, FH as u32));
                // muka terbesar, posisi -1..1 dari tengah gambar
                let pos = faces.iter().max_by_key(|f| f.bbox().width()).map(|f| {
                    let b = f.bbox();
                    ((b.x() as f32 + b.width() as f32 / 2.0) / (FW as f32 / 2.0) - 1.0,
                     (b.y() as f32 + b.height() as f32 / 2.0) / (FH as f32 / 2.0) - 1.0)
                });
                let _ = reply.send(pos);
            }
        });
        tx
    })
}

async fn follow_face(cam: Camera) {
    let url = cam.info.rtsp.replace("/Channels/101", "/Channels/102");
    loop {
        let child = Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-rtsp_transport", "tcp", "-timeout", "10000000", "-fflags", "nobuffer", "-i", &url])
            .args(["-an", "-vf", "fps=4,scale=480:270,format=gray", "-f", "rawvideo", "-"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).kill_on_drop(true).spawn();
        if let Ok(mut child) = child {
            if let Some(mut out) = child.stdout.take() {
                // pembaca terpisah: detektor selalu dapat frame terbaru
                let (tx, mut rx) = tokio::sync::watch::channel(Vec::new());
                tokio::spawn(async move {
                    let mut frame = vec![0u8; FW * FH];
                    while tokio::io::AsyncReadExt::read_exact(&mut out, &mut frame).await.is_ok() {
                        if tx.send(frame.clone()).is_err() { break; }
                    }
                });
                let mut moved = false;
                let mut seen = std::time::Instant::now();
                let mut wait = std::time::Instant::now();
                while rx.changed().await.is_ok() {
                    let frame = rx.borrow_and_update().clone();
                    if std::time::Instant::now() < wait { continue; }
                    let (reply, result) = tokio::sync::oneshot::channel();
                    if face_worker().send((frame, reply)).is_err() { return; }
                    let Ok(pos) = result.await else { return };
                    let Some((dx, dy)) = pos else {
                        if moved && seen.elapsed().as_secs() > 30 {
                            if let Err(e) = onvif::home(&cam.info, &cam.user, &cam.pass, false).await { eprintln!("[{}] posisi awal: {e}", cam.name); }
                            moved = false;
                            wait = std::time::Instant::now() + Duration::from_secs(5);
                        }
                        continue;
                    };
                    seen = std::time::Instant::now();
                    let x = if dx.abs() > 0.2 { 0.35 * dx.signum() } else { 0.0 };
                    let y = if dy.abs() > 0.25 { -0.3 * dy.signum() } else { 0.0 };
                    if x == 0.0 && y == 0.0 { continue; }
                    if let Err(e) = onvif::ptz(&cam.info, &cam.user, &cam.pass, x, y, 0.0).await { eprintln!("[{}] PTZ: {e}", cam.name); }
                    sleep(Duration::from_millis(400)).await;
                    let _ = onvif::ptz(&cam.info, &cam.user, &cam.pass, 0.0, 0.0, 0.0).await;
                    moved = true;
                    wait = std::time::Instant::now() + Duration::from_millis(1500);
                }
            }
        }
        sleep(Duration::from_secs(5)).await;
    }
}

/// Ikuti gerakan: baca substream, geser PTZ ke arah pusat gerakan.
async fn follow(cam: Camera) {
    const W: usize = 64;
    const H: usize = 36;
    if cam.det.face { return follow_face(cam).await; }
    let url = cam.info.rtsp.replace("/Channels/101", "/Channels/102");
    loop {
        let child = Command::new("ffmpeg")
            .args(["-nostdin", "-loglevel", "error", "-rtsp_transport", "tcp", "-timeout", "10000000", "-fflags", "nobuffer", "-i", &url])
            .args(["-an", "-vf", "fps=4,scale=64:36,format=gray", "-f", "rawvideo", "-"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).kill_on_drop(true).spawn();
        if let Ok(mut child) = child {
            if let Some(mut out) = child.stdout.take() {
                let mut frame = vec![0u8; W * H];
                let mut prev: Option<Vec<u8>> = None;
                let (mut hits, mut moved) = (0, false);
                let mut quiet = std::time::Instant::now();
                let mut wait = std::time::Instant::now();
                while tokio::io::AsyncReadExt::read_exact(&mut out, &mut frame).await.is_ok() {
                    // abaikan frame saat kamera baru saja bergerak
                    if std::time::Instant::now() < wait { prev = None; continue; }
                    let Some(old) = prev.replace(frame.clone()) else { continue };
                    let (mut n, mut sx, mut sy) = (0usize, 0usize, 0usize);
                    for (i, (a, b)) in old.iter().zip(&frame).enumerate() {
                        if a.abs_diff(*b) > 18 { n += 1; sx += i % W; sy += i / W; }
                    }
                    // terlalu kecil = noise, terlalu besar = perubahan cahaya
                    if n < W * H * (11 - cam.det.sens.clamp(1, 10) as usize) / 1500 + 4 || n > W * H / 2 {
                        hits = 0;
                        if moved && quiet.elapsed().as_secs() > 30 {
                            if let Err(e) = onvif::home(&cam.info, &cam.user, &cam.pass, false).await { eprintln!("[{}] posisi awal: {e}", cam.name); }
                            moved = false;
                            wait = std::time::Instant::now() + Duration::from_secs(5);
                        }
                        continue;
                    }
                    quiet = std::time::Instant::now();
                    hits += 1;
                    let dx = (sx as f32 / n as f32) / (W as f32 / 2.0) - 1.0;
                    let dy = (sy as f32 / n as f32) / (H as f32 / 2.0) - 1.0;
                    let x = if dx.abs() > 0.15 { 0.4 * dx.signum() } else { 0.0 };
                    let y = if dy.abs() > 0.25 { -0.35 * dy.signum() } else { 0.0 };
                    if hits < 1 || (x == 0.0 && y == 0.0) { continue; }
                    if let Err(e) = onvif::ptz(&cam.info, &cam.user, &cam.pass, x, y, 0.0).await { eprintln!("[{}] PTZ: {e}", cam.name); }
                    sleep(Duration::from_millis(500)).await;
                    let _ = onvif::ptz(&cam.info, &cam.user, &cam.pass, 0.0, 0.0, 0.0).await;
                    moved = true;
                    hits = 0;
                    // cukup lama untuk membuang frame antrean selama kamera bergerak
                    wait = std::time::Instant::now() + Duration::from_millis(1500);
                }
            }
        }
        sleep(Duration::from_secs(5)).await;
    }
}

/// Nyalakan atau matikan tugas "ikuti" sesuai setelan kamera.
async fn follow_manager(app: Arc<App>) {
    let mut jobs: HashMap<String, JoinHandle<()>> = HashMap::new();
    loop {
        let want: Vec<Camera> = app.cams.lock().await.iter()
            .filter(|c| c.det.follow && c.info.ptz.is_some()).cloned().collect();
        jobs.retain(|id, job| {
            let keep = want.iter().any(|c| &format!("{}:{}:{}", c.id, c.det.sens, c.det.face) == id);
            if !keep { job.abort(); }
            keep
        });
        for c in want {
            jobs.entry(format!("{}:{}:{}", c.id, c.det.sens, c.det.face)).or_insert_with(|| tokio::spawn(follow(c)));
        }
        sleep(Duration::from_secs(3)).await;
    }
}

async fn set_home(State(app): S, Path(id): Path<String>) -> Api {
    let c = cam(&app, &id).await?;
    onvif::home(&c.info, &c.user, &c.pass, true).await.map_err(bad)?;
    Ok(Json(json!({"ok": true})))
}

async fn housekeeping(app: Arc<App>, days: u64) {
    let mut tick = 0u64;
    loop {
        let cams = app.cams.lock().await.clone();
        for c in &cams {
            if let Some(n) = is_night(app.data.join("live").join(&c.id).join("index.m3u8")).await {
                app.night.lock().await.insert(c.id.clone(), n);
            }
            if tick % 60 == 0 {
                let Ok(mut dir) = fs::read_dir(app.data.join("rec").join(&c.id)).await else { continue };
                while let Ok(Some(f)) = dir.next_entry().await {
                    let old = f.metadata().await.and_then(|m| m.modified()).ok()
                        .and_then(|t| SystemTime::now().duration_since(t).ok())
                        .is_some_and(|a| a.as_secs() > days * 86400);
                    if old { let _ = fs::remove_file(f.path()).await; }
                }
            }
        }
        if tick % 60 == 0 {
            if let Ok(mut dir) = fs::read_dir(app.data.join("photos")).await {
                while let Ok(Some(f)) = dir.next_entry().await {
                    let old = f.metadata().await.and_then(|m| m.modified()).ok()
                        .and_then(|t| SystemTime::now().duration_since(t).ok())
                        .is_some_and(|a| a.as_secs() > days * 86400);
                    if old { let _ = fs::remove_file(f.path()).await; }
                }
            }
        }
        limit_storage(&app).await;
        tick += 1;
        sleep(Duration::from_secs(30)).await;
    }
}

async fn save(app: &App, cams: &[Camera]) -> std::io::Result<()> {
    fs::write(app.data.join("cameras.json"), serde_json::to_vec_pretty(cams)?).await
}
async fn start(app: &App, cam: Camera) {
    let id = cam.id.clone();
    let job = tokio::spawn(record(app.data.clone(), cam));
    app.jobs.lock().await.insert(id, job);
}
async fn cam(app: &App, id: &str) -> Result<Camera, (StatusCode, String)> {
    app.cams.lock().await.iter().find(|c| c.id == id).cloned()
        .ok_or((StatusCode::NOT_FOUND, "Kamera tidak ada".into()))
}

async fn scan(axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>) -> Api {
    let mut found = onvif::discover().await.unwrap_or_default();
    if let Some(net) = q.get("net").filter(|n| !n.is_empty()) {
        found.extend(onvif::sweep(net).await.map_err(bad)?);
    }
    found.sort();
    found.dedup();
    Ok(Json(json!(found)))
}

async fn list(State(app): S) -> Api {
    let night = app.night.lock().await;
    Ok(Json(app.cams.lock().await.iter().map(|c| json!({
        "id": c.id, "name": c.name, "det": c.det, "ptz": c.info.ptz.is_some(), "night": night.get(&c.id)
    })).collect()))
}

#[derive(Deserialize)]
struct Add { name: String, address: String, user: String, pass: String }

async fn add(State(app): S, Json(a): Json<Add>) -> Api {
    let info = onvif::probe(&a.address, &a.user, &a.pass).await.map_err(bad)?;
    let c = Camera { id: uuid::Uuid::new_v4().to_string(), name: a.name, user: a.user, pass: a.pass, info, det: Det::default() };
    let mut cams = app.cams.lock().await;
    cams.push(c.clone());
    save(&app, &cams).await.map_err(bad)?;
    start(&app, c).await;
    Ok(Json(json!({"ok": true})))
}

async fn remove(State(app): S, Path(id): Path<String>) -> Api {
    cam(&app, &id).await?;
    if let Some(j) = app.jobs.lock().await.remove(&id) { j.abort(); }
    let mut cams = app.cams.lock().await;
    cams.retain(|c| c.id != id);
    save(&app, &cams).await.map_err(bad)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct Move { x: f32, y: f32, z: f32 }
async fn ptz(State(app): S, Path(id): Path<String>, Json(m): Json<Move>) -> Api {
    let c = cam(&app, &id).await?;
    onvif::ptz(&c.info, &c.user, &c.pass, m.x, m.y, m.z).await.map_err(bad)?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct Ir { mode: String }
async fn ir(State(app): S, Path(id): Path<String>, Json(b): Json<Ir>) -> Api {
    let c = cam(&app, &id).await?;
    onvif::ir_cut(&c.info, &c.user, &c.pass, &b.mode).await.map_err(bad)?;
    Ok(Json(json!({"ok": true})))
}

async fn recordings(State(app): S, Path(id): Path<String>) -> Api {
    cam(&app, &id).await?;
    let mut names = vec![];
    if let Ok(mut dir) = fs::read_dir(app.data.join("rec").join(&id)).await {
        while let Ok(Some(f)) = dir.next_entry().await { names.push(f.file_name().to_string_lossy().into_owned()); }
    }
    names.sort_by(|a, b| b.cmp(a));
    Ok(Json(json!(names)))
}

struct Auth {
    admin: String,
    viewer: String,
    sessions: std::sync::Mutex<HashMap<String, (bool, std::time::Instant, String)>>,
    users: std::sync::Mutex<Vec<User>>,
    file: PathBuf,
    fails: std::sync::Mutex<HashMap<std::net::IpAddr, (u32, std::time::Instant)>>,
}
type Guard = Arc<Auth>;

/// Akun buatan admin; password disimpan sebagai hash bcrypt.
#[derive(Clone, Serialize, Deserialize)]
struct User { name: String, hash: String, admin: bool }

fn save_users(g: &Auth, users: &[User]) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(&g.file, serde_json::to_vec_pretty(users)?)?;
    std::fs::set_permissions(&g.file, std::fs::Permissions::from_mode(0o600))
}

async fn list_users(State(g): State<Guard>) -> Api {
    Ok(Json(g.users.lock().unwrap().iter().map(|u| json!({"name": u.name, "admin": u.admin})).collect()))
}

#[derive(Deserialize)]
struct NewUser { name: String, pass: String, admin: bool }

/// Buat akun baru, atau ganti password dan peran jika nama sudah ada.
async fn put_user(State(g): State<Guard>, Json(n): Json<NewUser>) -> Api {
    let name = n.name.trim().to_lowercase();
    if name.len() < 3 || name.len() > 32 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(bad("Nama 3-32 karakter: huruf, angka, - atau _"));
    }
    if name == "admin" || name == "viewer" { return Err(bad("Nama admin dan viewer diatur lewat environment")); }
    if n.pass.len() < 8 || n.pass.len() > 72 { return Err(bad("Password 8-72 karakter")); }
    let hash = bcrypt::hash(&n.pass, 10).map_err(bad)?;
    let mut users = g.users.lock().unwrap();
    users.retain(|u| u.name != name);
    users.push(User { name: name.clone(), hash, admin: n.admin });
    save_users(&g, &users).map_err(bad)?;
    g.sessions.lock().unwrap().retain(|_, s| s.2 != name);
    Ok(Json(json!({"ok": true})))
}

async fn delete_user(State(g): State<Guard>, Path(name): Path<String>) -> Api {
    let mut users = g.users.lock().unwrap();
    users.retain(|u| u.name != name);
    save_users(&g, &users).map_err(bad)?;
    g.sessions.lock().unwrap().retain(|_, s| s.2 != name);
    Ok(Json(json!({"ok": true})))
}
#[derive(Clone, Copy)]
struct Admin(bool);
const MONTH: u64 = 30 * 86400;

fn sid(h: &axum::http::HeaderMap) -> Option<String> {
    h.get(header::COOKIE)?.to_str().ok()?.split(';')
        .find_map(|p| p.trim().strip_prefix("sid=").map(str::to_string))
}

/// Viewer hanya boleh membaca video, rekaman, foto, dan status.
async fn auth(State(g): State<Guard>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if path == "/login.html" || path == "/api/login" { return next.run(req).await; }
    let role = sid(req.headers()).and_then(|t| g.sessions.lock().unwrap().get(&t)
        .filter(|s| s.1.elapsed().as_secs() < MONTH).map(|s| s.0));
    let Some(admin) = role else {
        if path == "/" || path == "/index.html" {
            return axum::response::Redirect::to("/login.html").into_response();
        }
        return (StatusCode::UNAUTHORIZED, "Silakan login").into_response();
    };
    let get = req.method() == axum::http::Method::GET || req.method() == axum::http::Method::HEAD;
    let allowed = admin || path == "/api/logout" || (get && (!path.starts_with("/api/")
        || ["/api/me", "/api/cameras", "/api/photos", "/api/system"].contains(&path.as_str())
        || (path.starts_with("/api/cameras/") && path.ends_with("/recordings"))));
    if !allowed { return (StatusCode::FORBIDDEN, "Akun viewer hanya bisa melihat").into_response(); }
    req.extensions_mut().insert(Admin(admin));
    next.run(req).await
}

#[derive(Deserialize)]
struct Login { user: String, pass: String }

/// 10 password salah dalam 5 menit memblokir IP tersebut.
async fn login(State(g): State<Guard>, axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>, Json(l): Json<Login>) -> Response {
    let ip = addr.ip();
    let role;
    {
        let mut fails = g.fails.lock().unwrap();
        fails.retain(|_, f| f.1.elapsed().as_secs() < 300);
        if fails.get(&ip).is_some_and(|f| f.0 >= 10) {
            return (StatusCode::TOO_MANY_REQUESTS, "Terlalu banyak percobaan. Tunggu 5 menit.").into_response();
        }
        role = if l.user == "admin" { (l.pass == g.admin).then_some(true) }
            else if l.user == "viewer" { (!g.viewer.is_empty() && l.pass == g.viewer).then_some(false) }
            else {
                let found = g.users.lock().unwrap().iter().find(|u| u.name == l.user).cloned();
                found.filter(|u| bcrypt::verify(&l.pass, &u.hash).unwrap_or(false)).map(|u| u.admin)
            };
        if role.is_none() {
            fails.entry(ip).or_insert((0, std::time::Instant::now())).0 += 1;
            eprintln!("Login gagal dari {ip}");
            return (StatusCode::UNAUTHORIZED, "User atau password salah").into_response();
        }
    }
    let token = B64.encode(rand::random::<[u8; 32]>());
    let mut sessions = g.sessions.lock().unwrap();
    sessions.retain(|_, s| s.1.elapsed().as_secs() < MONTH);
    sessions.insert(token.clone(), (role == Some(true), std::time::Instant::now(), l.user.clone()));
    let cookie = format!("sid={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={MONTH}");
    ([(header::SET_COOKIE, cookie)], Json(json!({"ok": true}))).into_response()
}

async fn logout(State(g): State<Guard>, headers: axum::http::HeaderMap) -> Response {
    if let Some(t) = sid(&headers) { g.sessions.lock().unwrap().remove(&t); }
    ([(header::SET_COOKIE, "sid=; Path=/; Max-Age=0")], Json(json!({"ok": true}))).into_response()
}

async fn me(State(app): S, axum::Extension(Admin(admin)): axum::Extension<Admin>) -> Api {
    let armed = app.settings.lock().await.armed;
    Ok(Json(json!({"role": if admin { "admin" } else { "viewer" }, "armed": armed})))
}

async fn notify(app: &App, text: String) {
    eprintln!("{text}");
    let s = app.settings.lock().await.clone();
    if s.token.is_empty() { return; }
    let res = reqwest::Client::new().post(format!("https://api.telegram.org/bot{}/sendMessage", s.token))
        .timeout(Duration::from_secs(20)).form(&[("chat_id", s.chat.as_str()), ("text", text.as_str())]).send().await;
    if let Err(e) = res { eprintln!("Telegram gagal: {}", e.without_url()); }
}

/// (sisa, total) dalam KB untuk folder data.
async fn disk(data: &std::path::Path) -> Option<(u64, u64)> {
    let out = Command::new("df").arg("-Pk").arg(data).output().await.ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let col: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    Some((col.get(3)?.parse().ok()?, col.get(1)?.parse().ok()?))
}

async fn system(State(app): S) -> Api {
    let (free, total) = disk(&app.data).await.ok_or_else(|| bad("Info disk tidak tersedia"))?;
    Ok(Json(json!({"free_gb": free >> 20, "total_gb": total >> 20})))
}

/// Peringatan kamera offline dan disk hampir penuh.
async fn health(app: Arc<App>) {
    let mut state: HashMap<String, (u32, bool)> = HashMap::new();
    let mut disk_low = false;
    loop {
        sleep(Duration::from_secs(20)).await;
        let cams = app.cams.lock().await.clone();
        for c in cams {
            let fresh = fs::metadata(app.data.join("live").join(&c.id).join("index.m3u8")).await
                .and_then(|m| m.modified()).ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|a| a.as_secs() < 30);
            let st = state.entry(c.id.clone()).or_default();
            if fresh {
                if st.1 { notify(&app, format!("Kamera {} kembali online", c.name)).await; }
                *st = (0, false);
            } else {
                st.0 += 1;
                if st.0 >= 3 && !st.1 {
                    st.1 = true;
                    notify(&app, format!("PERINGATAN: kamera {} offline", c.name)).await;
                }
            }
        }
        if let Some((free, total)) = disk(&app.data).await {
            let low = free < 5 << 20 || free < total / 20;
            if low && !disk_low { notify(&app, format!("PERINGATAN: disk hampir penuh, sisa {} GB", free >> 20)).await; }
            disk_low = low;
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.into());
    let password = env("NVR_PASSWORD", "");
    if password.is_empty() { return Err("Set NVR_PASSWORD dulu".into()); }
    let viewer = env("NVR_VIEWER_PASSWORD", "");
    let data = PathBuf::from(env("DATA_DIR", "/data"));
    fs::create_dir_all(data.join("rec")).await?;
    fs::create_dir_all(data.join("live")).await?;
    fs::create_dir_all(data.join("photos")).await?;
    let file = data.join("users.json");
    let users: Vec<User> = match fs::read(&file).await {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(_) => vec![],
    };
    let guard: Guard = Arc::new(Auth { admin: password, viewer, users: std::sync::Mutex::new(users), file,
        sessions: Default::default(), fails: Default::default() });
    let cams: Vec<Camera> = match fs::read(data.join("cameras.json")).await {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(_) => vec![],
    };
    let settings: Settings = match fs::read(data.join("settings.json")).await {
        Ok(b) => serde_json::from_slice(&b)?,
        Err(_) => Settings::default(),
    };
    let app = Arc::new(App { settings: Mutex::new(settings), data: data.clone(), cams: Mutex::new(cams.clone()), jobs: Default::default(), night: Default::default() });
    for c in cams { start(&app, c).await; }
    tokio::spawn(housekeeping(app.clone(), env("RETENTION_DAYS", "7").parse()?));

    tokio::spawn(motion(app.clone()));
    tokio::spawn(health(app.clone()));
    tokio::spawn(follow_manager(app.clone()));

    let router = Router::new()
        .route("/api/scan", get(scan))
        .route("/api/cameras", get(list).post(add))
        .route("/api/cameras/:id", delete(remove).put(update))
        .route("/api/settings", get(get_settings).post(set_settings))
        .route("/api/cameras/:id/ptz", post(ptz))
        .route("/api/cameras/:id/ir", post(ir))
        .route("/api/cameras/:id/recordings", get(recordings))
        .route("/api/cameras/:id/snapshot", post(snapshot))
        .route("/api/photos", get(photos))
        .route("/api/system", get(system))
        .route("/api/me", get(me))
        .route("/api/cameras/:id/home", post(set_home))
        .nest_service("/photo", ServeDir::new(data.join("photos")))
        .nest_service("/live", ServeDir::new(data.join("live")))
        .nest_service("/rec", ServeDir::new(data.join("rec")))
        .fallback_service(ServeDir::new("static"))
        .with_state(app)
        .merge(Router::new().route("/api/login", post(login)).route("/api/logout", post(logout))
            .route("/api/users", get(list_users).post(put_user)).route("/api/users/:name", delete(delete_user)).with_state(guard.clone()))
        .layer(middleware::from_fn_with_state(guard, auth));
    let port = env("PORT", "8095");
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    println!("RustCCTVWatch di port {port}");
    axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>()).await?;
    Ok(())
}
