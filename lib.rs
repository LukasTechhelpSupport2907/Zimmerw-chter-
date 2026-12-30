use android_activity::{AndroidApp, WindowManagerFlags};
use eframe::egui::{self, Color32, RichText};
use jni::objects::{GlobalRef, JObject, JValue};
use jni::JavaVM;
use ndk::media::image_reader::{AcquireResult, ImageFormat, ImageReader};
use std::ffi::{c_char, c_void};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// HIER deine eigene Adresse eintragen (nur https):
const SERVER: &str = "https://joystream-fm.de/wache/live.php";

fn view_url(link: &str) -> String {
    format!("{SERVER}?k={}", link.rsplit('/').next().unwrap_or(""))
}

/// Lädt immer nur das neueste Bild hoch. Bei langsamem Netz werden Bilder übersprungen, nichts staut sich.
/// Zustand, den sich App und Upload teilen. Befehl: 0 = keiner, 1 = an, 2 = aus.
#[derive(Default)]
struct Remote { armed: AtomicBool, command: AtomicU32, events: AtomicU32 }

#[derive(Default)]
struct Feed { frame: Option<Vec<u8>>, armed: bool, age: u32, events: Option<u32>, online: bool }

/// Holt dauerhaft Bild und Status. Endet erst, wenn die App den Feed verwirft (Abmelden).
fn watch(url: String) -> Arc<Mutex<Feed>> {
    let feed = Arc::new(Mutex::new(Feed::default()));
    let shared = feed.clone();
    std::thread::spawn(move || {
        use std::io::Read;
        while Arc::strong_count(&shared) > 1 {
            let res = ureq::get(&format!("{url}&img=1")).timeout(Duration::from_secs(15)).call();
            let mut ok = false;
            if let Ok(res) = res {
                let num = |name: &str| res.header(name).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
                let (armed, age, events) = (num("X-Armed") == 1, num("X-Age"), num("X-Events"));
                let mut jpg = Vec::new();
                if res.into_reader().take(200_000).read_to_end(&mut jpg).is_ok() {
                    let mut f = shared.lock().unwrap();
                    (f.frame, f.armed, f.age, f.events) = (Some(jpg), armed, age, Some(events));
                    ok = true;
                }
            }
            shared.lock().unwrap().online = ok;
            std::thread::sleep(Duration::from_millis(1500));
        }
    });
    feed
}

/// 320x240 (quer) um 90 Grad drehen.
fn decode(jpg: &[u8]) -> Option<egui::ColorImage> {
    let mut d = jpeg_decoder::Decoder::new(jpg);
    let p = d.decode().ok()?;
    if p.len() != 320 * 240 { return None; }
    let turned: Vec<u8> = (0..320).flat_map(|y| (0..240).map(move |x| (y, x))).map(|(y, x)| p[(239 - x) * 320 + y]).collect();
    Some(egui::ColorImage::from_gray([240, 320], &turned))
}

fn uploader(url: String, remote: Arc<Remote>) -> SyncSender<Vec<u8>> {
    let (tx, rx) = sync_channel::<Vec<u8>>(1);
    std::thread::spawn(move || {
        for jpg in rx {
            let full = format!("{url}&a={}", u8::from(remote.armed.load(Ordering::Relaxed)));
            let full = format!("{full}&e={}", remote.events.load(Ordering::Relaxed));
            if let Ok(res) = ureq::post(&full).set("Content-Type", "image/jpeg").timeout(Duration::from_secs(20)).send_bytes(&jpg) {
                if let Ok(c @ 1..=2) = res.into_string().unwrap_or_default().trim().parse::<u32>() {
                    remote.command.store(c, Ordering::Relaxed);
                }
            }
            std::thread::sleep(Duration::from_millis(1500));
        }
    });
    tx
}

// Setzt der GitHub-Workflow beim Bauen.
const REPO: Option<&str> = option_env!("REPO");
const BUILD: Option<&str> = option_env!("BUILD");

/// Fragt im Hintergrund nach der Nummer des neuesten Releases.
fn check_update() -> Arc<AtomicU32> {
    let latest = Arc::new(AtomicU32::new(0));
    let result = latest.clone();
    std::thread::spawn(move || {
        let Some(repo) = REPO else { return };
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let Ok(res) = ureq::get(&url).set("User-Agent", "zimmerwaechter").timeout(Duration::from_secs(20)).call() else { return };
        let Ok(json) = res.into_string() else { return };
        if let Some(n) = json.split("\"tag_name\"").nth(1).and_then(|s| s.split('"').nth(1))
            .and_then(|tag| tag.trim_start_matches('v').parse().ok()) {
            result.store(n, Ordering::Relaxed);
        }
    });
    latest
}

type P = *mut c_void;
#[repr(C)]
struct IdList { n: i32, ids: *const *const c_char }
#[repr(C)]
struct DeviceCb { ctx: P, disconnected: extern "C" fn(P, P), error: extern "C" fn(P, P, i32) }
#[repr(C)]
struct SessionCb { ctx: P, closed: extern "C" fn(P, P), ready: extern "C" fn(P, P), active: extern "C" fn(P, P) }
extern "C" fn noop(_: P, _: P) {}
extern "C" fn on_error(_: P, _: P, _: i32) {}

struct Cam { session: P, dev: P, reader: ImageReader }
impl Drop for Cam {
    fn drop(&mut self) {
        unsafe { ACameraCaptureSession_close(self.session); ACameraDevice_close(self.dev); }
    }
}

#[link(name = "camera2ndk")]
extern "C" {
    fn ACameraCaptureSession_close(s: P);
    fn ACameraDevice_close(d: P) -> i32;
    fn ACameraManager_create() -> P;
    fn ACameraManager_getCameraIdList(m: P, l: *mut *mut IdList) -> i32;
    fn ACameraManager_openCamera(m: P, id: *const c_char, cb: *mut DeviceCb, d: *mut P) -> i32;
    fn ACameraDevice_createCaptureRequest(d: P, template: i32, r: *mut P) -> i32;
    fn ACameraOutputTarget_create(w: P, t: *mut P) -> i32;
    fn ACaptureRequest_addTarget(r: P, t: P) -> i32;
    fn ACaptureSessionOutputContainer_create(c: *mut P) -> i32;
    fn ACaptureSessionOutput_create(w: P, o: *mut P) -> i32;
    fn ACaptureSessionOutputContainer_add(c: P, o: P) -> i32;
    fn ACameraDevice_createCaptureSession(d: P, c: P, cb: *const SessionCb, s: *mut P) -> i32;
    fn ACameraCaptureSession_setRepeatingRequest(s: P, cb: P, n: i32, r: *mut P, seq: *mut i32) -> i32;
}

/// Öffnet Front- oder Rückkamera und liefert ihre Bilder an den ImageReader.
unsafe fn start_camera(front: bool) -> Option<Cam> {
    let reader = ImageReader::new(640, 480, ImageFormat::YUV_420_888, 3).ok()?;
    let window = reader.window().ok()?;
    let w = window.ptr().as_ptr() as P;
    let m = ACameraManager_create();
    let mut list = null_mut();
    if ACameraManager_getCameraIdList(m, &mut list) != 0 || (*list).n == 0 { return None; }
    let dcb = Box::leak(Box::new(DeviceCb { ctx: null_mut(), disconnected: noop, error: on_error }));
    let (mut dev, mut req, mut target, mut outs, mut out, mut session) =
        (null_mut(), null_mut(), null_mut(), null_mut(), null_mut(), null_mut());
    if ACameraManager_openCamera(m, *(*list).ids.add(usize::from(front && (*list).n > 1)), dcb, &mut dev) != 0 { return None; }
    if ACameraDevice_createCaptureRequest(dev, 1, &mut req) != 0 { return None; }
    ACameraOutputTarget_create(w, &mut target);
    ACaptureRequest_addTarget(req, target);
    ACaptureSessionOutputContainer_create(&mut outs);
    ACaptureSessionOutput_create(w, &mut out);
    ACaptureSessionOutputContainer_add(outs, out);
    let scb = Box::leak(Box::new(SessionCb { ctx: null_mut(), closed: noop, ready: noop, active: noop }));
    if ACameraDevice_createCaptureSession(dev, outs, scb, &mut session) != 0 { return None; }
    if ACameraCaptureSession_setRepeatingRequest(session, null::<c_void>() as P, 1, &mut req, null_mut()) != 0 { return None; }
    Some(Cam { session, dev, reader })
}

struct App {
    vm: JavaVM,
    activity: JObject<'static>,
    tone: Option<GlobalRef>,
    camera: Option<Cam>,
    front: bool,
    last: Vec<i32>,
    armed: Option<Instant>,
    motion: Option<Instant>,
    hits: u8,
    level: f32,
    sensitivity: f32,
    sound: bool,
    events: u32,
    asked: bool,
    latest: Arc<AtomicU32>,
    job: Option<i64>,
    installer_shown: bool,
    polled: Instant,
    link: String,
    upload: SyncSender<Vec<u8>>,
    remote: Arc<Remote>,
    dir: Option<std::path::PathBuf>,
    viewer: Option<(String, Arc<Mutex<Feed>>)>,
    texture: Option<egui::TextureHandle>,
    seen: Option<u32>,
    scanning: bool,
}

/// Fester, zufälliger Kanal: bleibt nach Neustarts gleich, damit nur einmal gekoppelt werden muss.
fn pairing_link(dir: Option<std::path::PathBuf>) -> String {
    use std::io::Read;
    let file = dir.map(|d| d.join("kanal"));
    if let Some(s) = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()) { return s; }
    let mut b = [0u8; 12];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("Zufall");
    let link = format!("https://ntfy.sh/zw-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>());
    if let Some(f) = file { let _ = std::fs::write(f, &link); }
    link
}

/// Versucht es bei Netzausfall rund eine halbe Stunde lang weiter.
fn notify(link: String) {
    std::thread::spawn(move || {
        let time = Instant::now();
        for attempt in 0..60u64 {
            let text = format!("Jemand ist im Zimmer! (vor {} s erkannt)", time.elapsed().as_secs());
            let sent = ureq::post(&link).set("Title", "Zimmerwaechter").set("Priority", "urgent")
                .set("Click", &view_url(&link)).timeout(Duration::from_secs(20)).send_string(&text);
            if sent.is_ok() { break; }
            std::thread::sleep(Duration::from_secs((2 + attempt * 2).min(30)));
        }
    });
}

fn draw_qr(ui: &mut egui::Ui, text: &str) {
    let Ok(code) = qrcode::QrCode::new(text) else { return };
    let n = code.width();
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(260.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 8.0, Color32::WHITE);
    let cell = rect.width() / (n + 8) as f32;
    for (i, c) in code.to_colors().iter().enumerate() {
        if *c == qrcode::Color::Dark {
            let pos = rect.min + egui::vec2(((i % n) + 4) as f32, ((i / n) + 4) as f32) * cell;
            ui.painter().rect_filled(egui::Rect::from_min_size(pos, egui::Vec2::splat(cell + 0.5)), 0.0, Color32::BLACK);
        }
    }
}

impl App {
    fn permitted(&mut self) -> bool {
        let Ok(mut env) = self.vm.attach_current_thread_permanently() else { return false };
        let Ok(name) = env.new_string("android.permission.CAMERA") else { return false };
        let granted = env.call_method(&self.activity, "checkSelfPermission", "(Ljava/lang/String;)I", &[JValue::Object(&name)])
            .and_then(|v| v.i()).map_or(false, |v| v == 0);
        if !granted && !self.asked {
            self.asked = true;
            if let Ok(arr) = env.new_object_array(1, "java/lang/String", &name) {
                let _ = env.call_method(&self.activity, "requestPermissions", "([Ljava/lang/String;I)V",
                    &[JValue::Object(&arr), JValue::Int(1)]);
            }
        }
        granted
    }

    fn beep(&mut self) {
        let Ok(mut env) = self.vm.attach_current_thread_permanently() else { return };
        if self.tone.is_none() {
            self.tone = env.new_object("android/media/ToneGenerator", "(II)V", &[JValue::Int(4), JValue::Int(100)])
                .and_then(|o| env.new_global_ref(o)).ok();
        }
        if let Some(t) = &self.tone {
            let _ = env.call_method(t.as_obj(), "startTone", "(II)Z", &[JValue::Int(93), JValue::Int(1500)]);
        }
        let _ = env.exception_clear();
    }

    /// Lädt die neue APK mit dem DownloadManager und öffnet danach die Installation.
    fn download(&mut self, version: u32) {
        let Ok(mut env) = self.vm.attach_current_thread_permanently() else { return };
        let Some(repo) = REPO else { return };
        let url = format!("https://github.com/{repo}/releases/download/v{version}/zimmerwaechter.apk");
        let (activity, id) = (&self.activity, self.job);
        let result = env.with_local_frame(16, |env| -> jni::errors::Result<(Option<i64>, bool)> {
            let name = env.new_string("download")?;
            let manager = env.call_method(activity, "getSystemService", "(Ljava/lang/String;)Ljava/lang/Object;", &[JValue::Object(&name)])?.l()?;
            let Some(id) = id else {
                let text = env.new_string(&url)?;
                let uri = env.call_static_method("android/net/Uri", "parse", "(Ljava/lang/String;)Landroid/net/Uri;", &[JValue::Object(&text)])?.l()?;
                let request = env.new_object("android/app/DownloadManager$Request", "(Landroid/net/Uri;)V", &[JValue::Object(&uri)])?;
                env.call_method(&request, "setNotificationVisibility", "(I)Landroid/app/DownloadManager$Request;", &[JValue::Int(1)])?;
                let new_id = env.call_method(&manager, "enqueue", "(Landroid/app/DownloadManager$Request;)J", &[JValue::Object(&request)])?.j()?;
                return Ok((Some(new_id), false));
            };
            let uri = env.call_method(&manager, "getUriForDownloadedFile", "(J)Landroid/net/Uri;", &[JValue::Long(id)])?.l()?;
            if uri.is_null() { return Ok((Some(id), false)); }
            let action = env.new_string("android.intent.action.VIEW")?;
            let intent = env.new_object("android/content/Intent", "(Ljava/lang/String;)V", &[JValue::Object(&action)])?;
            let mime = env.new_string("application/vnd.android.package-archive")?;
            env.call_method(&intent, "setDataAndType", "(Landroid/net/Uri;Ljava/lang/String;)Landroid/content/Intent;", &[JValue::Object(&uri), JValue::Object(&mime)])?;
            env.call_method(&intent, "addFlags", "(I)Landroid/content/Intent;", &[JValue::Int(0x1000_0001)])?;
            env.call_method(activity, "startActivity", "(Landroid/content/Intent;)V", &[JValue::Object(&intent)])?;
            Ok((Some(id), true))
        });
        match result {
            Ok((job, done)) => { self.job = job; self.installer_shown = done; }
            Err(_) => { let _ = env.exception_clear(); }
        }
    }

    /// Sucht im Kamerabild nach dem QR-Code eines Zimmerwächters.
    fn scan(&mut self) {
        let Some(Cam { reader, .. }) = &self.camera else { return };
        let Ok(AcquireResult::Image(img)) = reader.acquire_latest_image() else { return };
        let (Ok(data), Ok(stride)) = (img.plane_data(0), img.plane_row_stride(0)) else { return };
        let mut pic = rqrr::PreparedImage::prepare_from_greyscale(640, 480, |x, y| data.get(y * stride as usize + x).copied().unwrap_or(0));
        let prefix = format!("{SERVER}?k=zw-");
        let found = pic.detect_grids().into_iter().filter_map(|g| g.decode().ok()).map(|(_, text)| text).find(|t| t.starts_with(&prefix));
        if let Some(url) = found {
            if let Some(d) = &self.dir { let _ = std::fs::write(d.join("gekoppelt"), &url); }
            self.viewer = Some((url.clone(), watch(url)));
            self.scanning = false;
        }
    }

    fn scan_ui(&mut self, ctx: &egui::Context) {
        self.scan();
        if !self.scanning { self.camera = None; return; }
        egui::CentralPanel::default().show(ctx, |ui| ui.vertical_centered(|ui| {
            ui.add_space(80.0);
            ui.heading("QR-Code scannen");
            ui.label("Halte die Rückkamera auf den Code des anderen Handys.");
            if self.camera.is_none() { ui.label("Kamerazugriff erlauben …"); }
            ui.add_space(32.0);
            ui.spinner();
            ui.add_space(32.0);
            if ui.button("Abbrechen").clicked() { self.scanning = false; self.camera = None; }
        }));
    }

    fn viewer_ui(&mut self, ctx: &egui::Context) {
        let Some((url, feed)) = self.viewer.clone() else { return };
        let (frame, armed, age, events, online) = {
            let mut f = feed.lock().unwrap();
            (f.frame.take(), f.armed, f.age, f.events, f.online)
        };
        if let Some(image) = frame.and_then(|j| decode(&j)) {
            self.texture = Some(ctx.load_texture("live", image, egui::TextureOptions::LINEAR));
        }
        if let Some(n) = events {
            if self.seen.map_or(false, |s| n > s) { self.beep(); self.motion = Some(Instant::now()); }
            self.seen = Some(n);
        }
        let alarm = self.motion.map_or(false, |t| t.elapsed() < Duration::from_secs(8));
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| ui.vertical_centered(|ui| {
                ui.add_space(48.0);
                let (text, color) = if alarm { ("Jemand ist da!", Color32::from_rgb(210, 50, 60)) }
                    else if !online || age >= 10 { ("Keine Verbindung, versuche erneut …", Color32::from_rgb(200, 140, 30)) }
                    else { ("● Live", Color32::from_rgb(30, 140, 90)) };
                ui.label(RichText::new(text).size(24.0).color(color).strong());
                if let Some(t) = &self.texture {
                    let w = ui.available_width().min(360.0);
                    ui.add(egui::Image::new(t).fit_to_exact_size(egui::vec2(w, w * 4.0 / 3.0)));
                }
                ui.add_space(16.0);
                let label = if armed { "Sicherheitsmodus AN – ausschalten" } else { "Sicherheitsmodus AUS – einschalten" };
                if ui.add_sized([ui.available_width(), 60.0], egui::Button::new(RichText::new(label).size(18.0)).corner_radius(30.0)).clicked() {
                    let set = format!("{url}&set={}", u8::from(!armed));
                    std::thread::spawn(move || { let _ = ureq::post(&set).timeout(Duration::from_secs(20)).call(); });
                }
                ui.add_space(24.0);
                if ui.button("Abmelden").clicked() {
                    if let Some(d) = &self.dir { let _ = std::fs::remove_file(d.join("gekoppelt")); }
                    self.viewer = None;
                    self.texture = None;
                    self.seen = None;
                    self.motion = None;
                }
            }));
        });
    }

    /// Vergleicht das neue Bild mit dem letzten, Helligkeitssprünge werden herausgerechnet.
    fn detect(&mut self) {
        let Some(Cam { reader, .. }) = &self.camera else { return };
        let Ok(AcquireResult::Image(img)) = reader.acquire_latest_image() else { return };
        let (Ok(data), Ok(stride)) = (img.plane_data(0), img.plane_row_stride(0)) else { return };
        let now: Vec<i32> = (0..480).step_by(8)
            .flat_map(|y| (0..640).step_by(8).map(move |x| y * stride as usize + x))
            .map(|i| data.get(i).copied().unwrap_or(0) as i32)
            .collect();
        if now.len() == self.last.len() {
            let n = now.len() as i32;
            let shift = now.iter().zip(&self.last).map(|(a, b)| a - b).sum::<i32>() / n;
            let changed = now.iter().zip(&self.last).filter(|(a, b)| (**a - **b - shift).abs() > 22).count();
            self.level = changed as f32 / n as f32 * 100.0;
            // Ändert sich fast das ganze Bild, wurde das Handy bewegt.
            self.hits = if self.level > 11.0 - self.sensitivity && self.level < 60.0 { self.hits.saturating_add(1) } else { 0 };
        }
        self.last = now;
        {
            let mut small: Vec<u8> = (0..480).step_by(2)
                .flat_map(|y| (0..640).step_by(2).map(move |x| y * stride as usize + x))
                .map(|i| data.get(i).copied().unwrap_or(0))
                .collect();
            if self.front { small.reverse(); }
            let mut jpg = Vec::new();
            if jpeg_encoder::Encoder::new(&mut jpg, 50).encode(&small, 320, 240, jpeg_encoder::ColorType::Luma).is_ok() {
                let _ = self.upload.try_send(jpg);
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if self.viewer.is_some() {
            self.viewer_ui(ctx);
            ctx.request_repaint_after(Duration::from_millis(200));
            return;
        }
        if self.camera.is_none() && self.permitted() {
            self.camera = unsafe { start_camera(self.front && !self.scanning) };
        }
        if self.scanning {
            self.scan_ui(ctx);
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        match self.remote.command.swap(0, Ordering::Relaxed) {
            1 if self.armed.is_none() => { self.armed = Some(Instant::now()); self.motion = None; }
            2 => { self.armed = None; self.motion = None; }
            _ => {}
        }
        self.remote.armed.store(self.armed.is_some(), Ordering::Relaxed);
        self.detect();
        let latest = self.latest.load(Ordering::Relaxed);
        let newer = BUILD.and_then(|b| b.parse::<u32>().ok()).map_or(false, |b| latest > b);
        // Nur wenn nicht überwacht wird, damit die Installation nichts unterbricht.
        if newer && self.armed.is_none() && !self.installer_shown && self.polled.elapsed() > Duration::from_secs(2) {
            self.polled = Instant::now();
            self.download(latest);
        }
        let live = self.armed.map_or(false, |t| t.elapsed() > Duration::from_secs(10));
        let present = |m: Option<Instant>| m.map_or(false, |t| t.elapsed() < Duration::from_secs(8));
        if live && self.hits >= 2 {
            if !present(self.motion) {
                self.events += 1;
                self.remote.events.fetch_add(1, Ordering::Relaxed);
                if self.sound { self.beep(); }
                notify(self.link.clone());
            }
            self.motion = Some(Instant::now());
        }
        let (title, color) = if self.camera.is_none() {
            ("Kamera fehlt", Color32::from_rgb(90, 90, 100))
        } else if self.armed.is_none() {
            ("Bereit", Color32::from_rgb(70, 90, 200))
        } else if !live {
            ("Gleich aktiv …", Color32::from_rgb(200, 140, 30))
        } else if present(self.motion) {
            ("Jemand ist da!", Color32::from_rgb(210, 50, 60))
        } else {
            ("Alles ruhig", Color32::from_rgb(30, 140, 90))
        };
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| ui.vertical_centered(|ui| {
                ui.add_space(48.0);
                ui.label(RichText::new("Zimmerwächter").size(26.0).strong());
                ui.add_space(24.0);
                egui::Frame::new().fill(color).corner_radius(28.0).inner_margin(40.0).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(title).size(34.0).color(Color32::WHITE).strong());
                });
                ui.add_space(24.0);
                ui.label(format!("Bewegung: {:.0} %   ·   Meldungen: {}", self.level, self.events));
                ui.add(egui::ProgressBar::new(self.level / 30.0));
                ui.add_space(16.0);
                ui.add(egui::Slider::new(&mut self.sensitivity, 1.0..=10.0).text("Empfindlichkeit"));
                ui.checkbox(&mut self.sound, "Alarmton");
                if ui.checkbox(&mut self.front, "Frontkamera (Display zum Raum)").changed() {
                    self.camera = None;
                    self.last.clear();
                    self.hits = 0;
                }
                if newer {
                    ui.label(format!("Update v{latest} verfügbar"));
                    if self.installer_shown && ui.button("Jetzt installieren").clicked() { self.installer_shown = false; }
                }
                ui.add_space(24.0);
                let text = if self.armed.is_some() { "Stoppen" } else { "Überwachung starten" };
                if ui.add_sized([ui.available_width(), 60.0], egui::Button::new(RichText::new(text).size(20.0)).corner_radius(30.0)).clicked() {
                    self.armed = if self.armed.is_some() { None } else { Some(Instant::now()) };
                    self.motion = None;
                }
                ui.add_space(16.0);
                if ui.button("Dieses Handy als Zuschauer koppeln (QR scannen)").clicked() {
                    self.scanning = true;
                    self.armed = None;
                    self.camera = None;
                }
                ui.add_space(8.0);
                ui.collapsing("Zweites Handy verbinden", |ui| {
                    draw_qr(ui, &view_url(&self.link));
                    ui.label("Mit dem zweiten Handy scannen");
                    if ui.button("Testmeldung senden").clicked() { notify(self.link.clone()); }
                });
            }));
        });
        ctx.request_repaint_after(Duration::from_millis(100));
    }
}

#[no_mangle]
fn android_main(app: AndroidApp) {
    app.set_window_flags(WindowManagerFlags::KEEP_SCREEN_ON, WindowManagerFlags::empty());
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }.expect("JavaVM");
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    let link = pairing_link(app.internal_data_path());
    let remote = Arc::new(Remote::default());
    let upload = uploader(view_url(&link), remote.clone());
    let dir = app.internal_data_path();
    let viewer = dir.as_ref().and_then(|d| std::fs::read_to_string(d.join("gekoppelt")).ok()).map(|url| (url.clone(), watch(url)));
    let options = eframe::NativeOptions { android_app: Some(app), ..Default::default() };
    let state = App {
        vm, activity, tone: None, camera: None, front: true, last: Vec::new(), armed: None, motion: None,
        hits: 0, level: 0.0, sensitivity: 6.0, sound: true, events: 0, asked: false, link, upload, remote, dir, viewer, texture: None, seen: None, scanning: false, latest: check_update(), job: None, installer_shown: false, polled: Instant::now(),
    };
    let _ = eframe::run_native("Zimmerwächter", options, Box::new(|_| Ok(Box::new(state))));
}
