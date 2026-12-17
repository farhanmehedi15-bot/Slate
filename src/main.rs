#![windows_subsystem = "windows"]
use eframe::egui::{self, Color32 as C, Key, RichText, TextureOptions, ViewportCommand};
use std::{fs, io::{self, BufReader, Read, Result, Write}, net::TcpStream, path::PathBuf, process::{Child, Command, Stdio}, sync::{Arc, Mutex}, thread, time::{Duration, Instant}};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

const URL: &str = "https://ia801403.us.archive.org/9/items/android-x86-4.0-eeepc-20120101-v20250728/android-x86_64-15.0-20250810.iso";
const TOOLS: &str = "https://dl.google.com/android/repository/platform-tools-latest-windows.zip";
const ICON: &[u8] = include_bytes!("../assets/icon.rgba");
const ACCENT: C = C::from_rgb(37, 99, 235);
const CARD: C = C::from_rgb(43, 43, 43);
const LINE: C = C::from_rgb(58, 58, 58);
const MINT: C = C::from_rgb(61, 220, 132);

/// The Android framebuffer, already converted to egui's pixel type by the VNC thread.
/// `dirty` is the bounding box (x0, y0, x1, y1) of everything changed since the UI last looked,
/// so the UI uploads only that part to the GPU.
#[derive(Default)]
struct Screen { w: usize, h: usize, px: Vec<C>, dirty: Option<[usize; 4]> }
impl Screen {
    fn mark(&mut self, x0: usize, y0: usize, x1: usize, y1: usize) {
        self.dirty = Some(match self.dirty { None => [x0, y0, x1, y1], Some([a, b, c, d]) => [a.min(x0), b.min(y0), c.max(x1), d.max(y1)] });
    }
}
type Link = Arc<Mutex<Option<TcpStream>>>;

fn cmd(p: impl AsRef<std::ffi::OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(p);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000);
    c
}
fn config() -> PathBuf { PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("slate.txt") }
fn send(link: &Link, b: &[u8]) { if let Some(s) = link.lock().unwrap().as_mut() { let _ = s.write_all(b); } }
fn km(sym: u32, down: bool) -> [u8; 8] { let mut m = [4, down as u8, 0, 0, 0, 0, 0, 0]; m[4..].copy_from_slice(&sym.to_be_bytes()); m }
fn key(link: &Link, sym: u32, down: bool) { send(link, &km(sym, down)); }
fn get<const N: usize>(s: &mut impl Read) -> Result<[u8; N]> { let mut b = [0; N]; s.read_exact(&mut b)?; Ok(b) }
fn be16(s: &mut impl Read) -> Result<usize> { Ok(u16::from_be_bytes(get(s)?) as usize) }
fn skip(s: &mut impl Read, n: u64) -> Result<()> { io::copy(&mut s.take(n), &mut io::sink()).map(drop) }

/// Minimal VNC client: QEMU sends the Android screen here, so no QEMU window exists.
///
/// QEMU samples the guest at most every 30 ms (about 33 FPS), so this client's job is to add
/// nothing on top of that: no Nagle delay, no sleeping after a frame, no per-frame allocation,
/// and no pixel conversion on the QEMU side.
fn vnc(link: Link, screen: Arc<Mutex<Screen>>, ctx: egui::Context) -> Result<()> {
    let s = (0..100).find_map(|_| { thread::sleep(Duration::from_millis(200)); TcpStream::connect("127.0.0.1:5917").ok() })
        .ok_or(io::ErrorKind::TimedOut)?;
    s.set_nodelay(true)?; // otherwise small mouse and key packets wait on Nagle + delayed ACK (up to ~40 ms on Windows)
    let mut rd = BufReader::with_capacity(1 << 20, s.try_clone()?);
    let mut s = s;
    get::<12>(&mut rd)?; s.write_all(b"RFB 003.008\n")?;
    let n = get::<1>(&mut rd)?[0]; skip(&mut rd, n as u64)?;
    s.write_all(&[1])?; get::<4>(&mut rd)?; s.write_all(&[1])?;
    let (mut w, mut h) = (be16(&mut rd)?, be16(&mut rd)?);
    get::<16>(&mut rd)?; let len = u32::from_be_bytes(get(&mut rd)?); skip(&mut rd, len as u64)?;
    // 32 bpp, red<<16 green<<8 blue: byte order B,G,R,X. This is QEMU's own framebuffer format, so it sends
    // pixels with a plain copy instead of converting every one. We swizzle to RGBA below, off QEMU's thread.
    s.write_all(&[0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])?;
    s.write_all(&[2, 0, 0, 2, 0, 0, 0, 0, 255, 255, 255, 33])?; // raw + resize
    *link.lock().unwrap() = Some(s.try_clone()?);

    // QEMU's refresh timer backs off from 30 ms to 3 s while the screen is idle, and only any
    // message of type 4 or higher snaps it back. Without this, the first frames after an idle
    // spell (a notification, a video starting) can arrive late. An empty ClientCutText is harmless.
    let session = SESSION.fetch_add(1, Relaxed) + 1;
    let keep = link.clone();
    thread::spawn(move || while SESSION.load(Relaxed) == session && keep.lock().unwrap().is_some() {
        send(&keep, &[6, 0, 0, 0, 0, 0, 0, 0]);
        thread::sleep(Duration::from_millis(100));
    });

    let (mut raw, mut px): (Vec<u8>, Vec<C>) = (Vec::new(), Vec::new());
    let (mut full, mut asked) = (true, Instant::now());
    loop {
        // The FPS limit only matters below QEMU's own ~33 FPS ceiling. Above it, throttling would just
        // make our requests beat against QEMU's 30 ms timer and halve the frame rate.
        let fps = FPS.load(Relaxed).max(1);
        if fps < 30 { if let Some(wait) = Duration::from_millis(1000 / fps as u64).checked_sub(asked.elapsed()) { thread::sleep(wait); } }
        let mut req = [3, !full as u8, 0, 0, 0, 0, 0, 0, 0, 0];
        req[6..8].copy_from_slice(&(w as u16).to_be_bytes()); req[8..].copy_from_slice(&(h as u16).to_be_bytes());
        send(&link, &req); full = false; asked = Instant::now();
        loop {
            match get::<1>(&mut rd)?[0] {
                0 => break,
                3 => { get::<3>(&mut rd)?; let n = u32::from_be_bytes(get(&mut rd)?); skip(&mut rd, n as u64)?; }
                _ => {}
            }
        }
        get::<1>(&mut rd)?;
        for _ in 0..be16(&mut rd)? {
            let (x, y, rw, rh) = (be16(&mut rd)?, be16(&mut rd)?, be16(&mut rd)?, be16(&mut rd)?);
            match i32::from_be_bytes(get(&mut rd)?) {
                -223 => { w = rw; h = rh; full = true; continue; }
                0 => {}
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
            raw.resize(rw * rh * 4, 0); rd.read_exact(&mut raw)?;
            // Convert outside the lock so the UI thread is never kept waiting on pixel work.
            px.clear(); px.extend(raw.chunks_exact(4).map(|p| C::from_rgb(p[2], p[1], p[0])));
            let mut f = screen.lock().unwrap();
            if f.w != w || f.h != h { *f = Screen { w, h, px: vec![C::BLACK; w * h], dirty: None }; f.mark(0, 0, w, h); }
            if rw == 0 || rh == 0 || x + rw > w || y + rh > h { continue; }
            for row in 0..rh {
                let at = (y + row) * w + x;
                f.px[at..at + rw].copy_from_slice(&px[row * rw..(row + 1) * rw]);
            }
            f.mark(x, y, x + rw, y + rh);
        }
        ctx.request_repaint();
        FRAMES.fetch_add(1, Relaxed);
    }
}

static SESSION: AtomicU32 = AtomicU32::new(0);

static FPS: AtomicU32 = AtomicU32::new(30);
static FRAMES: AtomicU32 = AtomicU32::new(0);
const ENGINE_SETUP: &str = r#"$ErrorActionPreference='Stop'
$f = Join-Path $env:SLATE_DIR 'engine-setup.exe'
curl.exe -sS -L --fail -o $f https://qemu.weilnetz.de/w64/2026/qemu-w64-setup-20260811.exe
if ($LASTEXITCODE) { curl.exe -sS -L --fail -o $f https://qemu.weilnetz.de/w64/qemu-w64-setup-20260811.exe }
if ($LASTEXITCODE) { exit 1 }
$p = Start-Process -FilePath $f -ArgumentList '/S', "/D=$env:SLATE_DIR\engine" -Verb RunAs -Wait -PassThru
exit $p.ExitCode"#;
const DEV: &str = "127.0.0.1:5555";

#[cfg(not(windows))]
fn total_ram() -> u32 { 8 }
#[cfg(windows)]
fn total_ram() -> u32 {
    #[repr(C)] struct M { len: u32, load: u32, total: u64, rest: [u64; 6] }
    #[link(name = "kernel32")] extern "system" { fn GlobalMemoryStatusEx(m: *mut M) -> i32; }
    let mut m = M { len: 64, load: 0, total: 8 << 30, rest: [0; 6] };
    unsafe { GlobalMemoryStatusEx(&mut m) };
    ((m.total + (1 << 29)) >> 30) as u32
}

/// Sends an Android key through adb: 4 Back, 3 Home, 187 Recents. VNC keyboard codes are not reliable for these.
fn android_key(adb: PathBuf, code: u32) { thread::spawn(move || { let _ = cmd(adb).args(["-s", DEV, "shell", "input", "keyevent", &code.to_string()]).output(); }); }

/// Waits for Android to boot, skips first-run screens, then reveals the screen.
fn prepare(adb: PathBuf, dpi: u32, perf: bool, hide_nav: bool, ready: Arc<AtomicBool>) {
    let _ = cmd(&adb).arg("start-server").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let run = |a: &[&str]| cmd(&adb).args(a).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    while Arc::strong_count(&ready) > 1 {
        thread::sleep(Duration::from_secs(3));
        run(&["connect", DEV]);
        if run(&["-s", DEV, "shell", "getprop sys.boot_completed"]) != "1" { continue; }
        if hide_nav && run(&["-s", DEV, "shell", "getprop qemu.hw.mainkeys"]) != "1" {
            // The property is read when the window manager starts, so restart the framework once.
            run(&["-s", DEV, "root"]); thread::sleep(Duration::from_secs(2)); run(&["connect", DEV]);
            run(&["-s", DEV, "shell", "setprop qemu.hw.mainkeys 1; setprop sys.boot_completed 0; stop; start"]);
            if run(&["-s", DEV, "shell", "getprop qemu.hw.mainkeys"]) == "1" { continue; }
        }
        let a = if perf { 0 } else { 1 };
        run(&["-s", DEV, "shell", &format!("settings put global device_provisioned 1; settings put secure user_setup_complete 1; settings put system screen_off_timeout 2147483647; settings put global stay_on_while_plugged_in 7; settings put global package_verifier_enable 0; settings put global verifier_verify_adb_installs 0; pm disable-user --user 0 com.google.android.setupwizard; pm disable-user --user 0 com.farmerbb.taskbar.androidx86; wm density {dpi}; for k in window_animation_scale transition_animation_scale animator_duration_scale; do settings put global $k {a}; done; input keyevent 3")]);
        thread::sleep(Duration::from_secs(3));
        ready.store(true, Relaxed);
        return;
    }
}

struct App { dir: PathBuf, pick: String, ram: u32, cpus: u32, dpi: u32, fps: u32, w: u32, h: u32, perf: bool, safe: bool, pc: (u32, u32),
    installing: bool, job: Option<Child>, vm: Option<Child>, apk: Option<thread::JoinHandle<bool>>, ready: Arc<AtomicBool>, started: Instant,
    note: String, log: Vec<String>, settings: bool, shown: u32, tick: Instant,
    link: Link, screen: Arc<Mutex<Screen>>, tex: Option<egui::TextureHandle>, mouse: (u8, u16, u16), full: bool, logo: Option<egui::TextureHandle>,
    irq_off: bool, hide_nav: bool, gpu: bool, closing: Option<Instant>, checked: bool }

/// Logical processors left for Windows, QEMU's own threads and this window. Giving the guest every
/// thread starves the host side and makes the picture stutter.
fn spare(threads: u32) -> u32 { threads.saturating_sub(if threads >= 8 { 2 } else if threads >= 4 { 1 } else { 0 }).max(1) }

impl App {
    fn iso(&self) -> PathBuf { if self.pick.is_empty() { self.dir.join("android-x86_64-15.0-20250810.iso") } else { PathBuf::from(&self.pick) } }
    fn sys(&self) -> PathBuf { let i = self.iso(); i.with_file_name(format!("{}-files", i.file_stem().unwrap_or_default().to_string_lossy())) }
    fn adb(&self) -> PathBuf { self.dir.join("platform-tools").join("adb.exe") }
    fn engine(&self) -> Option<PathBuf> {
        [self.dir.join("engine"), self.dir.join("qemu"), PathBuf::from(r"C:\Program Files\qemu")].into_iter().chain((b'C'..=b'Z').map(|d| PathBuf::from(format!("{}:\\DroidDeck\\qemu", d as char)))).map(|p| p.join("qemu-system-x86_64.exe")).find(|p| p.exists())
    }
    fn winq(&self) -> Option<PathBuf> { [r"C:\WINQ-EMU\bin", r"C:\WINQ-EMU"].iter().map(|d| PathBuf::from(d).join("qemu-system-x86_64w.exe")).find(|p| p.exists()) }
    fn installed(&self) -> bool { self.iso().exists() && self.sys().join("kernel").exists() && self.sys().join("initrd.img").exists() && self.engine().is_some() && self.adb().exists() }
    fn persist(&self) {
        let _ = fs::write(config(), format!("{}\n{}\n{} {} {} {} {} {} {} {} {} {} {}", self.dir.display(), self.pick, self.ram, self.cpus, self.dpi, self.fps, self.w, self.h, self.perf as u32, self.safe as u32, self.irq_off as u32, self.hide_nav as u32, self.gpu as u32));
    }
    fn advance(&mut self) {
        let sys = self.sys();
        if let Err(e) = fs::create_dir_all(&self.dir) { self.installing = false; self.note = format!("Cannot use this folder: {e}"); return; }
        let zip = self.dir.join("platform-tools.zip");
        let (note, run) = if !self.iso().exists() {
            ("Downloading Android", cmd("curl.exe").args(["-L", "--fail", "--retry", "5", "-C", "-", "-D"]).arg(self.dir.join("headers.txt")).arg("-o").arg(self.iso().with_extension("part")).arg(URL).spawn())
        } else if self.engine().is_none() {
            ("Downloading and installing the virtualization engine. Approve the Windows prompt", cmd("powershell.exe").args(["-NoProfile", "-Command", ENGINE_SETUP]).env("SLATE_DIR", &self.dir)
                .stderr(fs::File::create(self.dir.join("engine-setup.log")).map(Stdio::from).unwrap_or_else(|_| Stdio::null())).spawn())
        } else if !self.adb().exists() && !zip.exists() {
            ("Downloading Android tools", cmd("curl.exe").args(["-L", "--fail", "-o"]).arg(&zip).arg(TOOLS).spawn())
        } else if !self.adb().exists() {
            ("Unpacking Android tools", cmd("tar.exe").arg("-xf").arg(&zip).arg("-C").arg(&self.dir).spawn())
        } else if !self.installed() {
            let _ = fs::create_dir_all(&sys);
            ("Unpacking Android", cmd("tar.exe").arg("-xf").arg(self.iso()).arg("-C").arg(&sys).args(["kernel", "initrd.img"]).stderr(fs::File::create(sys.join("unpack.log")).map(Stdio::from).unwrap_or_else(|_| Stdio::null())).spawn())
        } else { self.installing = false; self.note = "Installed. Press Launch.".into(); return; };
        match run { Ok(c) => { self.job = Some(c); self.note = note.into(); }
                    Err(e) => { self.installing = false; self.note = format!("{note} could not start: {e}"); } }
    }
    fn progress(&self) -> (u64, f32) {
        let have = fs::metadata(self.iso().with_extension("part")).map(|m| m.len()).unwrap_or(0);
        let head = fs::read_to_string(self.dir.join("headers.txt")).unwrap_or_default().to_lowercase();
        let total = head.lines().rev().find_map(|l| l.strip_prefix("content-range:").and_then(|v| v.rsplit('/').next())
            .or_else(|| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| *n > 1_000_000));
        (have, total.map(|t| have as f32 / t as f32).unwrap_or(0.0))
    }
    fn boot(&mut self, ctx: &egui::Context) {
        let sys = self.sys();
        let data = sys.join("data.qcow2");
        if !data.exists() && fs::write(&data, include_bytes!("../data.qcow2")).is_err() { self.note = "Could not create the data disk.".into(); return; }
        let res = format!("{}x{}", self.w, self.h);
        let mut append = format!("root=/dev/ram0 androidboot.selinux=permissive SRC= DATA=sda SETUPWIZARD=0 HWACCEL=0 DPI={} video={res}", self.dpi);
        if self.perf { append += " mitigations=off nowatchdog quiet no_timer_check"; }
        if self.safe { append += &format!(" nomodeset xforcevesa UVESA_MODE={res}"); }
        FPS.store(self.fps, Relaxed);
        self.checked = false; self.closing = None;
        let cpus = self.cpus.min(spare(self.pc.1));
        // Let QEMU choose WHPX's interrupt handling: on current Windows it uses Hyper-V's own APIC, which
        // is much cheaper than emulating one in user space. Compatibility mode forces the old path.
        let whpx = if self.irq_off { "whpx,kernel-irqchip=off" } else { "whpx" };
        let winq = if self.gpu { self.winq() } else { None };
        if self.gpu && winq.is_none() { self.note = "WINQ-EMU is not in C:\\WINQ-EMU. Install it or turn GPU mode off.".into(); return; }
        let gpu = winq.is_some();
        let mut c = cmd(winq.or_else(|| self.engine()).unwrap_or_default());
        // GPU mode draws in QEMU's own window, so it is not limited by the VNC feed.
        if gpu { c.args(["-device", "virtio-vga-gl", "-display", "sdl,gl=on"]); } else { c.args(["-vga", "std", "-display", "none", "-vnc", "127.0.0.1:17"]); }
        c.args(["-accel", whpx, "-accel", "tcg", "-cpu", "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt",
                "-usb", "-device", "usb-tablet",
                "-nic", "user,model=e1000,hostfwd=tcp:127.0.0.1:5555-:5555",
                "-audiodev", "dsound,id=a", "-device", "intel-hda", "-device", "hda-duplex,audiodev=a"])
            .args(["-m", &format!("{}G", self.ram), "-smp", &cpus.to_string(), "-append", &append])
            // cache=unsafe: Android fsyncs constantly and each one would otherwise stall the guest on a
            // host disk flush. Writes still reach Windows' file cache; Android is shut down cleanly (see shutdown()).
            .arg("-drive").arg(format!("file={},format=qcow2,if=ide,cache=unsafe", data.to_string_lossy().replace(',', ",,")))
            .arg("-cdrom").arg(self.iso()).arg("-kernel").arg(sys.join("kernel")).arg("-initrd").arg(sys.join("initrd.img"));
        if let Ok(log) = fs::File::create(sys.join("engine.log")) { c.stderr(log); }
        match c.spawn() {
            Ok(child) => {
                self.vm = Some(child); self.note = "Starting Android".into(); self.started = Instant::now();
                let (l, s, x) = (self.link.clone(), self.screen.clone(), ctx.clone());
                if !gpu { thread::spawn(move || vnc(l, s, x)); }
                let (a, d, p, n, r) = (self.adb(), self.dpi, self.perf, self.hide_nav, self.ready.clone());
                thread::spawn(move || prepare(a, d, p, n, r));
            }
            Err(e) => self.note = format!("Android could not start: {e}"),
        }
    }
    /// Asks Android to power itself off so the data disk is unmounted cleanly (which also makes the next
    /// boot faster). The update loop kills QEMU if it has not exited after 8 seconds.
    fn shutdown(&mut self) {
        if self.vm.is_none() || self.closing.is_some() { return; }
        if !self.ready.load(Relaxed) { return self.stop(); }
        self.closing = Some(Instant::now());
        self.note = "Shutting down Android".into();
        let adb = self.adb();
        thread::spawn(move || { let _ = cmd(adb).args(["-s", DEV, "shell", "reboot -p"]).stdin(Stdio::null()).output(); });
    }
    fn stop(&mut self) {
        if let Some(mut c) = self.vm.take() { let _ = c.kill(); let _ = c.wait(); }
        self.closing = None;
        self.ready = Default::default();
        *self.link.lock().unwrap() = None; *self.screen.lock().unwrap() = Screen::default(); self.tex = None;
    }
    fn screenshot(&mut self) {
        let f = self.screen.lock().unwrap();
        let mut b = vec![0u8; 54];
        b[..2].copy_from_slice(b"BM");
        for (at, v) in [(2, 54 + f.px.len() as u32 * 4), (10, 54), (14, 40), (18, f.w as u32), (22, (-(f.h as i32)) as u32), (26, 0x0020_0001)] { b[at..at + 4].copy_from_slice(&v.to_le_bytes()); }
        b.reserve(f.px.len() * 4);
        f.px.iter().for_each(|p| b.extend([p.b(), p.g(), p.r(), 255]));
        let t = std::time::UNIX_EPOCH.elapsed().map(|d| d.as_secs()).unwrap_or(0);
        let path = self.dir.join(format!("screenshot-{t}.bmp"));
        self.note = if fs::write(&path, b).is_ok() { format!("Saved {}", path.display()) } else { "Screenshot failed.".into() };
    }
    fn typing(&self, ctx: &egui::Context) {
        for e in ctx.input(|i| i.events.clone()) {
            match e {
                egui::Event::Text(t) => {
                    // One write for the whole string, so a paste is not hundreds of tiny packets.
                    let mut out = Vec::with_capacity(t.len() * 32);
                    for ch in t.chars() {
                        let shift = ch.is_uppercase() || "~!@#$%^&*()_+{}|:\"<>?".contains(ch);
                        if shift { out.extend(km(0xffe1, true)); }
                        out.extend(km(ch as u32, true)); out.extend(km(ch as u32, false));
                        if shift { out.extend(km(0xffe1, false)); }
                    }
                    send(&self.link, &out);
                }
                egui::Event::Key { key: Key::Escape, pressed: true, repeat: false, .. } => android_key(self.adb(), 4),
                egui::Event::Key { key: k, pressed, .. } => {
                    let sym = match k { Key::Enter => 0xff0d, Key::Backspace => 0xff08, Key::Tab => 0xff09, Key::Delete => 0xffff,
                        Key::ArrowLeft => 0xff51, Key::ArrowUp => 0xff52, Key::ArrowRight => 0xff53, Key::ArrowDown => 0xff54, _ => continue };
                    key(&self.link, sym, pressed);
                }
                _ => {}
            }
        }
    }
    fn view(&mut self, ui: &mut egui::Ui) {
        { let mut f = self.screen.lock().unwrap();
          if let Some([x0, y0, x1, y1]) = f.dirty.take() {
              let size = [f.w, f.h];
              match self.tex.as_mut().filter(|t| t.size() == size) {
                  // Same size: upload only the changed rectangle into the existing GPU texture.
                  Some(t) => {
                      let mut pixels = Vec::with_capacity((x1 - x0) * (y1 - y0));
                      for row in y0..y1 { pixels.extend_from_slice(&f.px[row * f.w + x0..row * f.w + x1]); }
                      t.set_partial([x0, y0], egui::ColorImage { size: [x1 - x0, y1 - y0], pixels }, TextureOptions::LINEAR);
                  }
                  None => self.tex = Some(ui.ctx().load_texture("android", egui::ColorImage { size, pixels: f.px.clone() }, TextureOptions::LINEAR)),
              } } }
        let Some(t) = &self.tex else { ui.centered_and_justified(|ui| ui.spinner()); return };
        let (tid, size) = (t.id(), t.size_vec2());
        let area = ui.available_rect_before_wrap();
        let fit = (area.width() / size.x).min(area.height() / size.y);
        let r = egui::Rect::from_center_size(area.center(), size * fit);
        let resp = ui.allocate_rect(r, egui::Sense::click_and_drag());
        ui.painter().image(tid, r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), C::WHITE);
        if let Some(p) = ui.input(|i| i.pointer.latest_pos()) {
            if resp.hovered() || resp.dragged() {
                let (down, wheel) = ui.input(|i| (i.pointer.primary_down(), i.raw_scroll_delta.y));
                if resp.secondary_clicked() { android_key(self.adb(), 4); }
                let x = ((p.x - r.min.x) / fit).clamp(0.0, size.x - 1.0) as u16;
                let y = ((p.y - r.min.y) / fit).clamp(0.0, size.y - 1.0) as u16;
                let now = (down as u8, x, y);
                let point = |mask: u8| { let (x, y) = (x.to_be_bytes(), y.to_be_bytes()); send(&self.link, &[5, mask, x[0], x[1], y[0], y[1]]); };
                if wheel != 0.0 { point(if wheel > 0.0 { 8 } else { 16 }); point(now.0); }
                if now != self.mouse { point(now.0); self.mouse = now; }
            }
        }
    }
}

fn panel(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none().fill(CARD).stroke((1.0, LINE)).rounding(8.0).inner_margin(14.0).show(ui, |ui| { ui.set_width(ui.available_width()); body(ui); });
}
fn row(ui: &mut egui::Ui, a: &str, b: &str) { ui.horizontal(|ui| { ui.label(a); ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(RichText::new(b).weak())); }); }

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(400));
        if let Some(Ok(Some(st))) = self.job.as_mut().map(|c| c.try_wait()) {
            self.job = None;
            let mut ok = st.success();
            if ok && !self.iso().exists() { ok = fs::rename(self.iso().with_extension("part"), self.iso()).is_ok(); }
            if !ok { self.installing = false; let _ = fs::remove_file(self.dir.join("platform-tools.zip")); self.note = "That step failed or was cancelled. Press Install to retry (see engine-setup.log or unpack.log).".into(); }
        }
        if self.installing && self.job.is_none() { self.advance(); }
        if let Some(Ok(Some(st))) = self.vm.as_mut().map(|c| c.try_wait()) {
            // A crash right after start is most likely the faster interrupt path not suiting this PC: retry once the old way.
            let retry = !st.success() && !self.irq_off && self.closing.is_none() && self.started.elapsed() < Duration::from_secs(90);
            self.stop();
            if retry { self.irq_off = true; self.persist(); self.boot(ctx); self.note = "Android stopped early. Retrying in compatibility mode.".into(); }
            else { self.note = if st.success() { "Android closed." } else { "Android stopped with an error. See engine.log." }.into(); }
        }
        if self.closing.is_some_and(|t| t.elapsed() > Duration::from_secs(8)) { self.stop(); self.note = "Android did not shut down in time and was stopped.".into(); }
        if self.vm.is_some() && !self.checked && self.started.elapsed() >= Duration::from_secs(3) {
            // If WHPX failed to start, QEMU quietly falls back to software emulation, which is many times slower.
            self.checked = true;
            let log = String::from_utf8_lossy(&fs::read(self.sys().join("engine.log")).unwrap_or_default()).to_lowercase();
            if log.contains("failed to initialize whpx") || log.contains("whpx: failed") {
                if self.irq_off { self.note = "Hardware acceleration is not available, so Android will be very slow. Turn on Windows Hypervisor Platform in Windows Features, then restart.".into(); }
                else { self.irq_off = true; self.persist(); self.stop(); self.boot(ctx); self.note = "Hardware acceleration failed to start. Retrying in compatibility mode.".into(); }
            }
        }
        if self.apk.as_ref().is_some_and(|a| a.is_finished()) {
            let ok = self.apk.take().and_then(|a| a.join().ok()).unwrap_or(false);
            self.note = if ok { "App installed." } else { "App install failed." }.into();
        }
        if self.tick.elapsed() >= Duration::from_secs(1) { self.shown = FRAMES.swap(0, Relaxed); self.tick = Instant::now(); }
        let (running, ready) = (self.vm.is_some(), self.ready.load(Relaxed));
        let dropped = ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()));
        let mut apk = dropped.filter(|p: &PathBuf| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("apk")));

        if running && ready && self.closing.is_none() {
            egui::TopBottomPanel::top("title").frame(egui::Frame::none().fill(CARD).inner_margin(4.0)).show(ctx, |ui| ui.horizontal(|ui| {
                let b = |ui: &mut egui::Ui, icon: &str, name: &str| ui.add_sized([36.0, 28.0], egui::Button::new(RichText::new(icon).size(16.0)).frame(false)).on_hover_text(name).clicked();
                if b(ui, "⬅", "Back (Esc or right click)") { android_key(self.adb(), 4); }
                if b(ui, "🏠", "Home") { android_key(self.adb(), 3); }
                if b(ui, "🗗", "Recent apps") { android_key(self.adb(), 187); }
                ui.label("Slate");
                if !self.gpu { ui.label(RichText::new(format!("{} FPS", self.shown)).small().color(MINT)); }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if b(ui, "🗙", "Power off") { self.shutdown(); }
                    if b(ui, "⚙", "Settings") { self.settings = true; }
                    if b(ui, "⛶", "Full screen (F11)") || ctx.input(|i| i.key_pressed(Key::F11)) { self.full = !self.full; ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.full)); }
                    if !self.gpu && b(ui, "📷", "Screenshot") { self.screenshot(); }
                    if b(ui, "📦", "Install APK") { apk = rfd::FileDialog::new().add_filter("Android app", &["apk"]).pick_file(); }
                });
            }));
            egui::CentralPanel::default().frame(egui::Frame::none().fill(C::BLACK)).show(ctx, |ui| {
                if self.gpu { ui.centered_and_justified(|ui| ui.label("Android is running in the QEMU window. Use the buttons above to control it.")); } else { self.view(ui); }
            });
            if !self.settings { self.typing(ctx); }
        } else if running {
            egui::CentralPanel::default().show(ctx, |ui| ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() * 0.35);
                ui.add(egui::Spinner::new().size(48.0).color(ACCENT));
                ui.add_space(16.0);
                let closing = self.closing.is_some();
                ui.heading(if closing { "Shutting down Android" } else { "Starting Android" });
                ui.label(if closing { "Saving your data first.".to_string() } else { format!("{} s. The first start takes the longest.", self.started.elapsed().as_secs()) });
                ui.add_space(24.0);
                if ui.button(if closing { "Force quit" } else { "Cancel" }).clicked() { self.stop(); }
                if !closing && self.started.elapsed().as_secs() > 120 && ui.button("Show the screen anyway").clicked() { self.ready.store(true, Relaxed); }
            }));
        } else {
            egui::SidePanel::left("nav").exact_width(190.0).resizable(false).frame(egui::Frame::none().fill(CARD).inner_margin(12.0)).show(ctx, |ui| {
                let logo = self.logo.get_or_insert_with(|| ui.ctx().load_texture("logo", egui::ColorImage::from_rgba_unmultiplied([256, 256], ICON), TextureOptions::LINEAR)).id();
                ui.horizontal(|ui| { ui.image((logo, egui::vec2(32.0, 32.0))); ui.label(RichText::new("Slate").size(20.0).strong()); });
                ui.add_space(16.0);
                let w = [ui.available_width(), 32.0];
                let _ = ui.add_sized(w, egui::SelectableLabel::new(true, "🏠  System"));
                if ui.add_sized(w, egui::SelectableLabel::new(false, "⚙  Settings")).clicked() { self.settings = true; }
                if ui.add_sized(w, egui::SelectableLabel::new(false, "📁  Files")).clicked() { let _ = Command::new("explorer").arg(&self.dir).spawn(); }
            });
            egui::CentralPanel::default().show(ctx, |ui| egui::ScrollArea::vertical().show(ui, |ui| ui.vertical_centered(|ui| {
                ui.set_max_width(760.0);
                ui.add_space(14.0);
                let (done, busy) = (self.installed(), self.installing);
                panel(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Android 15").size(34.0).strong());
                        ui.label(RichText::new("x86_64 build of 10 August 2025").weak());
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.strong("Image");
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.add_enabled_ui(!busy, |ui| ui.menu_button("Change", |ui| {
                                if ui.button("Download Android 15").clicked() { self.pick.clear(); self.persist(); ui.close_menu(); }
                                if ui.button("Use my own ISO file").clicked() { if let Some(p) = rfd::FileDialog::new().add_filter("ISO", &["iso"]).pick_file() { self.pick = p.display().to_string(); self.persist(); } ui.close_menu(); }
                            })));
                        });
                        ui.label(if self.pick.is_empty() { "Downloaded from archive.org" } else { &self.pick });
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.strong("Install location");
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add_enabled(!busy, egui::Button::new("Change")).clicked() { if let Some(d) = rfd::FileDialog::new().pick_folder() { self.dir = d.join("Slate"); self.persist(); } }
                            });
                        });
                        ui.label(self.dir.display().to_string());
                    });
                });
                ui.add_space(14.0);
                let label = if busy { "Cancel" } else if done { "▶  Launch Android" } else { "⬇  Install Android" };
                let main = egui::Button::new(RichText::new(label).size(22.0).strong().color(C::WHITE)).fill(ACCENT).rounding(12.0);
                if ui.add_sized([ui.available_width(), 58.0], main).clicked() {
                    if busy { self.installing = false; if let Some(c) = &mut self.job { let _ = c.kill(); } }
                    else if done { self.boot(ctx); } else { self.installing = true; }
                }
                if busy && !self.iso().exists() {
                    let (bytes, f) = self.progress();
                    ui.add(egui::ProgressBar::new(f).fill(ACCENT).text(format!("{} MB, {:.0}%", bytes >> 20, f * 100.0)));
                }
                ui.label(&self.note);
                ui.add_space(8.0);
                ui.columns(2, |c| {
                    panel(&mut c[0], |ui| { ui.strong("This PC");
                        row(ui, "Memory", &format!("{} GB", self.pc.0)); row(ui, "Processor threads", &self.pc.1.to_string());
                        row(ui, "Given to Android", &format!("{} GB, {} cores", self.ram, self.cpus)); });
                    panel(&mut c[1], |ui| { ui.strong("Components");
                        let s = |b: bool| if b { "ready" } else { "needed" };
                        row(ui, "Android image", s(self.iso().exists())); row(ui, "Virtualization engine", s(self.engine().is_some()));
                        row(ui, "Android tools", s(self.adb().exists())); });
                });
                ui.collapsing(format!("Log ({})", self.log.len()), |ui| for l in &self.log { ui.label(l); });
            })));
        }
        let mut open = self.settings;
        egui::Window::new("Settings").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            let mut c = false;
            c |= ui.add(egui::Slider::new(&mut self.ram, 2..=self.pc.0.saturating_sub(2).max(2)).text("GB memory")).changed();
            c |= ui.add(egui::Slider::new(&mut self.cpus, 1..=spare(self.pc.1)).text("cores")).changed();
            c |= ui.add(egui::Slider::new(&mut self.fps, 10..=400).text("FPS limit")).changed();
            ui.label(RichText::new("The built-in screen tops out near 33 FPS whatever the limit. GPU mode ignores this and follows your monitor.").weak().small());
            c |= ui.add(egui::Slider::new(&mut self.dpi, 120..=480).text("DPI")).changed();
            ui.horizontal(|ui| { c |= ui.add(egui::DragValue::new(&mut self.w).range(640..=3840)).changed(); ui.label("x"); c |= ui.add(egui::DragValue::new(&mut self.h).range(480..=2160)).changed(); ui.label("resolution"); });
            ui.horizontal(|ui| for (w, h) in [(1280, 720), (1600, 900), (1920, 1080)] { if ui.button(format!("{w}x{h}")).clicked() { self.w = w; self.h = h; c = true; } });
            c |= ui.checkbox(&mut self.perf, "Performance mode (no animations, fewer guest protections)").changed();
            c |= ui.checkbox(&mut self.safe, "Safe graphics (for a black screen)").changed();
            c |= ui.checkbox(&mut self.irq_off, "Compatibility mode (slower; use if Android crashes at start)").changed();
            c |= ui.checkbox(&mut self.hide_nav, "Hide Android navigation bar").changed();
            c |= ui.checkbox(&mut self.gpu, "GPU mode with WINQ-EMU (experimental)").changed();
            if running { ui.label("FPS applies now. Other changes apply at the next launch."); }
            if c { FPS.store(self.fps, Relaxed); self.persist(); }
        });
        self.settings = open;
        if let Some(p) = apk { if running && self.apk.is_none() {
            let adb = self.adb();
            self.apk = Some(thread::spawn(move || cmd(adb).args(["-s", DEV, "install", "-r"]).arg(p).status().is_ok_and(|s| s.success())));
            self.note = "Installing app".into();
        } }
        if !self.note.is_empty() && self.log.last() != Some(&self.note) { self.log.push(self.note.clone()); }
    }
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        // Closing the window: give Android up to 5 seconds to power off cleanly before stopping it.
        if self.ready.load(Relaxed) && self.closing.is_none() {
            let _ = cmd(self.adb()).args(["-s", DEV, "shell", "reboot -p"]).stdin(Stdio::null()).output();
            if let Some(c) = self.vm.as_mut() { for _ in 0..50 { if c.try_wait().ok().flatten().is_some() { break; } thread::sleep(Duration::from_millis(100)); } }
        }
        self.stop();
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions { viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 800.0]).with_maximized(true).with_icon(egui::IconData { rgba: ICON.to_vec(), width: 256, height: 256 }), ..Default::default() };
    eframe::run_native("Slate", options, Box::new(|cc| {
        let mut v = egui::Visuals::dark();
        v.panel_fill = C::from_rgb(32, 32, 32); v.window_fill = CARD; v.selection.bg_fill = C::from_rgb(29, 78, 216);
        v.widgets.inactive.weak_bg_fill = C::from_rgb(55, 55, 55); v.widgets.inactive.bg_fill = C::from_rgb(55, 55, 55);
        v.widgets.hovered.weak_bg_fill = C::from_rgb(69, 69, 69); v.extreme_bg_color = C::BLACK;
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active] { w.rounding = 8.0.into(); }
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        cc.egui_ctx.set_visuals_of(egui::Theme::Dark, v);
        cc.egui_ctx.set_zoom_factor(1.35);
        cc.egui_ctx.style_mut(|s| s.spacing.button_padding = egui::vec2(16.0, 6.0));
        if let Ok(bytes) = fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
            let mut f = egui::FontDefinitions::default();
            f.font_data.insert("ui".into(), egui::FontData::from_owned(bytes));
            f.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "ui".into());
            cc.egui_ctx.set_fonts(f);
        }
        let pc = (total_ram(), thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(4));
        let saved = fs::read_to_string(config()).unwrap_or_default();
        let mut l = saved.lines();
        let dir = PathBuf::from(l.next().unwrap_or(r"C:\Slate"));
        let pick = l.next().unwrap_or("").to_string();
        let n: Vec<u32> = l.next().unwrap_or("").split(' ').filter_map(|x| x.parse().ok()).collect();
        let at = |i: usize, d: u32| n.get(i).copied().unwrap_or(d);
        Ok(Box::new(App { dir, pick, ram: at(0, (pc.0 / 2).max(4).min(pc.0.saturating_sub(2).max(2))), cpus: at(1, spare(pc.1)).clamp(1, spare(pc.1)), dpi: at(2, 160), fps: at(3, 400).clamp(10, 400), w: at(4, 1280), h: at(5, 720), perf: at(6, 1) == 1, safe: at(7, 0) == 1, pc,
            installing: false, job: None, vm: None, apk: None, ready: Default::default(), started: Instant::now(), note: "Ready to install.".into(), log: vec![], settings: false, shown: 0, tick: Instant::now(),
            link: Default::default(), screen: Default::default(), tex: None, mouse: (0, 0, 0), full: false, logo: None,
            irq_off: at(8, 0) == 1, hide_nav: at(9, 1) == 1, gpu: at(10, 0) == 1, closing: None, checked: false }))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, sync::mpsc};

    fn wait(what: &str, mut ok: impl FnMut() -> bool) { for _ in 0..200 { if ok() { return; } thread::sleep(Duration::from_millis(25)); } panic!("timed out waiting for {what}"); }

    fn rect(out: &mut Vec<u8>, x: u16, y: u16, w: u16, h: u16, px: impl Fn(u16, u16) -> [u8; 4]) {
        for v in [x, y, w, h] { out.extend(v.to_be_bytes()); }
        out.extend(0i32.to_be_bytes());
        for r in 0..h { for c in 0..w { out.extend(px(x + c, y + r)); } }
    }
    // B, G, R, X in memory: what the client asked QEMU for.
    fn bgrx(r: u8, g: u8, b: u8) -> [u8; 4] { [b, g, r, 0] }

    /// Drives the VNC client against a mock RFB server: handshake, pixel format, full frame, partial
    /// rects with dirty-box union, a resize, keep-alives, and the request after a resize being non-incremental.
    #[test]
    fn vnc_client_against_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:5917").unwrap();
        let (go, wait_go) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.write_all(b"RFB 003.008\n").unwrap(); get::<12>(&mut s).unwrap();
            s.write_all(&[1, 1]).unwrap(); get::<1>(&mut s).unwrap(); // offer "None"; the client picks it
            s.write_all(&[0, 0, 0, 0]).unwrap(); get::<1>(&mut s).unwrap(); // security result, shared flag
            let mut init = vec![]; init.extend(64u16.to_be_bytes()); init.extend(32u16.to_be_bytes()); init.extend([0u8; 16]); init.extend(4u32.to_be_bytes()); init.extend(b"mock");
            s.write_all(&init).unwrap();
            let fmt = get::<20>(&mut s).unwrap(); get::<12>(&mut s).unwrap();
            let (mut keepalives, mut incremental) = (0, vec![]);
            for step in 0..4 {
                loop {
                    match get::<1>(&mut s).unwrap()[0] {
                        6 => { let m = get::<7>(&mut s).unwrap(); assert_eq!(m, [0; 7]); keepalives += 1; }
                        3 => { let m = get::<9>(&mut s).unwrap(); incremental.push(m[0]); break; }
                        t => panic!("unexpected client message {t}"),
                    }
                }
                if step > 0 { wait_go.recv().unwrap(); }
                let mut out = vec![0, 0];
                match step {
                    0 => { out.extend(1u16.to_be_bytes()); rect(&mut out, 0, 0, 64, 32, |x, y| bgrx(200, y as u8, x as u8)); }
                    1 => { out.extend(2u16.to_be_bytes()); rect(&mut out, 10, 5, 4, 3, |_, _| bgrx(1, 2, 3)); rect(&mut out, 20, 10, 2, 2, |_, _| bgrx(9, 8, 7)); }
                    2 => { out.extend(1u16.to_be_bytes()); for v in [0u16, 0, 48, 24] { out.extend(v.to_be_bytes()); } out.extend((-223i32).to_be_bytes()); }
                    _ => { out.extend(1u16.to_be_bytes()); rect(&mut out, 0, 0, 48, 24, |x, y| bgrx(x as u8, y as u8, 77)); }
                }
                s.write_all(&out).unwrap();
            }
            (fmt, keepalives, incremental)
        });

        let screen = Arc::new(Mutex::new(Screen::default()));
        let link: Link = Default::default();
        { let (s, l) = (screen.clone(), link.clone()); thread::spawn(move || { let _ = vnc(l, s, egui::Context::default()); }); }

        // Step 0: full frame, B,G,R -> RGBA swizzle, one dirty box covering everything.
        wait("first frame", || screen.lock().unwrap().w == 64 && screen.lock().unwrap().dirty.is_some());
        { let mut f = screen.lock().unwrap();
          assert_eq!((f.w, f.h, f.px.len()), (64, 32, 64 * 32));
          assert_eq!(f.px[3 * 64 + 7], C::from_rgb(200, 3, 7));
          assert_eq!(f.dirty.take(), Some([0, 0, 64, 32])); }
        thread::sleep(Duration::from_millis(350)); // let some keep-alives go out
        go.send(()).unwrap();

        // Step 1: two small rects; dirty box is their union; untouched pixels stay as they were.
        wait("partial update", || screen.lock().unwrap().dirty.is_some());
        { let mut f = screen.lock().unwrap();
          assert_eq!(f.px[5 * 64 + 10], C::from_rgb(1, 2, 3));
          assert_eq!(f.px[11 * 64 + 21], C::from_rgb(9, 8, 7));
          assert_eq!(f.px[0], C::from_rgb(200, 0, 0));
          assert_eq!(f.dirty.take(), Some([10, 5, 22, 12])); }
        go.send(()).unwrap(); go.send(()).unwrap(); // let the server send the resize, then the full frame at the new size

        // Steps 2-3: resize, then the client asks for (and gets) a full frame at the new size.
        wait("resized frame", || { let f = screen.lock().unwrap(); f.w == 48 && f.dirty.is_some() && f.px[24 * 0 + 5] == C::from_rgb(5, 0, 77) });
        { let mut f = screen.lock().unwrap();
          assert_eq!((f.w, f.h, f.px.len()), (48, 24, 48 * 24));
          assert_eq!(f.dirty.take(), Some([0, 0, 48, 24])); }

        let (fmt, keepalives, incremental) = server.join().unwrap();
        assert_eq!(fmt, [0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0], "pixel format must be QEMU's native BGRX");
        assert_eq!(incremental, vec![0, 1, 1, 0], "first and post-resize requests are full, the rest incremental");
        assert!(keepalives >= 2, "expected keep-alives, got {keepalives}");
    }
}
