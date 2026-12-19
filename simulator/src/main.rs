mod media;
mod media_ui;
mod ota;
mod phone;
mod rig;
#[cfg(test)]
mod tests;

use anyhow::{anyhow, bail, Context, Result};
use gtk::{cairo, gdk, glib, prelude::*};
use ota::OtaServer;
use rig::{runtime, Guest, Rig, Vehicle, FRAME_LEN, HEIGHT, PROJECT, WIDTH};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

type InstallReply = mpsc::SyncSender<Result<String>>;

struct Install {
    image: Option<PathBuf>,
    from_phone: bool,
    reply: Option<InstallReply>,
}

enum Command {
    Install(Install),
    Key(u8, bool),
    Vehicle(Vehicle),
    Report(u32, Vec<u8>),
    Stop,
}

enum Event {
    Status(String),
    Booted(String),
    RangeAvailable(bool),
    Error(String),
    OtaClosed,
}

#[derive(Clone)]
struct Engine {
    commands: mpsc::Sender<Command>,
    events: mpsc::Sender<Event>,
    busy: Arc<AtomicBool>,
    local_transfer: Arc<AtomicBool>,
    local_install: Arc<Mutex<Option<InstallReply>>>,
    version: Arc<Mutex<String>>,
    latest: Arc<Mutex<(u64, Vec<u8>)>>,
    endpoint: Arc<Mutex<Option<PathBuf>>>,
}

impl Engine {
    fn start(rig: Rig) -> (Self, mpsc::Receiver<Event>, thread::JoinHandle<()>) {
        let (commands, input) = mpsc::channel();
        let (events, output) = mpsc::channel();
        let engine = Self {
            commands,
            events,
            busy: Default::default(),
            local_transfer: Default::default(),
            local_install: Default::default(),
            version: Default::default(),
            latest: Default::default(),
            endpoint: Default::default(),
        };
        let worker = engine.clone();
        // Keep the thread that spawns bubblewrap alive for the guest's lifetime.
        let join = thread::spawn(move || worker.run(rig, input));
        (engine, output, join)
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn install(
        &self,
        image: Option<PathBuf>,
        from_phone: bool,
        reply: Option<InstallReply>,
    ) -> Result<()> {
        if self.busy.swap(true, Ordering::AcqRel) {
            bail!("已有固件操作进行中");
        }
        let status = match (&image, from_phone) {
            (_, true) => "OTA · 执行原厂 U-Boot 升级脚本和 GD32 虚拟刷写".into(),
            (Some(path), false) => format!(
                "校验并启动 {}",
                path.file_name().unwrap_or(path.as_os_str()).to_string_lossy()
            ),
            (None, false) => "正在从虚拟闪存启动".into(),
        };
        self.emit(Event::Status(status));
        if self.commands.send(Command::Install(Install { image, from_phone, reply })).is_err() {
            self.busy.store(false, Ordering::Release);
            bail!("台架已关闭");
        }
        Ok(())
    }

    fn flash_local(&self, image: PathBuf) -> Result<()> {
        if self.endpoint.lock().unwrap().is_none() {
            bail!("请先启动仪表固件");
        }
        if self.busy.load(Ordering::Acquire) || self.local_transfer.swap(true, Ordering::AcqRel) {
            bail!("已有固件操作进行中");
        }
        self.emit(Event::Status("正在从本机 HTTP 接口下载固件".into()));
        let worker = self.clone();
        thread::spawn(move || {
            let result = (|| -> Result<()> {
                let downloaded = ota::download_local(&image)?;
                let server = OtaServer::start(0, worker.endpoint.clone(), |_| {})?;
                let (reply, installed) = mpsc::sync_channel(1);
                *worker.local_install.lock().unwrap() = Some(reply);
                worker.emit(Event::Status("正在通过虚拟 10950 端口发送固件".into()));
                let output = Process::new("python3")
                    .arg(Path::new(PROJECT).join("tools/push_dash.py"))
                    .arg("--send-only")
                    .args(["--port", &server.address.port().to_string()])
                    .arg(downloaded.path())
                    .output()?;
                if !output.status.success() {
                    if let Ok(Err(error)) = installed.try_recv() {
                        return Err(error);
                    }
                    bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
                }
                // The install result includes U-Boot, MCU readback and the new guest's first frame.
                installed.recv_timeout(Duration::from_secs(90))
                    .context("未收到虚拟闪存刷写后的启动结果")??;
                Ok(())
            })();
            worker.local_install.lock().unwrap().take();
            if let Err(error) = result {
                let name = image.file_name().unwrap_or(image.as_os_str()).to_string_lossy();
                worker.emit(Event::Error(format!("本地刷写失败，{name}，{error:#}")));
            }
            worker.local_transfer.store(false, Ordering::Release);
        });
        Ok(())
    }

    fn run(&self, mut rig: Rig, input: mpsc::Receiver<Command>) {
        let mut vehicle = Vehicle::default();
        let mut pixels = Vec::new();
        let mut exited = false;
        let mut last_power = Instant::now();
        loop {
            match input.recv_timeout(Duration::from_millis(65)) {
                Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(Command::Install(job)) => {
                    if job.from_phone {
                        self.endpoint.lock().unwrap().take();
                    }
                    let result = self.apply(&mut rig, &job);
                    let mut endpoint = self.endpoint.lock().unwrap();
                    let current_link = rig.guest.as_ref().map(|guest| guest.link_path().to_owned());
                    if *endpoint != current_link {
                        *endpoint = current_link;
                        exited = false;
                        if let Some(guest) = &mut rig.guest {
                            if let Err(error) = guest.set_vehicle(vehicle) {
                                self.emit(Event::Error(format!("写入模拟车况失败，{error:#}")));
                            }
                        }
                    }
                    drop(endpoint);
                    self.emit(Event::RangeAvailable(rig.guest.as_ref().is_some_and(Guest::has_range)));
                    if let Ok(version) = &result {
                        *self.version.lock().unwrap() = version.clone();
                        self.emit(Event::Booted(version.clone()));
                        let message = if job.from_phone {
                            format!("OTA 刷写成功 · {version} 已启动")
                        } else {
                            format!("{version} 已启动")
                        };
                        self.emit(Event::Status(message));
                    }
                    self.busy.store(false, Ordering::Release);
                    if let Some(reply) = job.reply {
                        let _ = reply.send(result);
                    } else if let Err(error) = result {
                        self.emit(Event::Error(format!("{error:#}")));
                    }
                }
                Ok(Command::Key(key, pressed)) => {
                    if let Err(error) = rig.key(key, pressed) {
                        self.emit(Event::Status(format!("发送仪表按键失败，{error:#}")));
                    }
                }
                Ok(Command::Vehicle(next)) => {
                    vehicle = next;
                    if let Some(guest) = &mut rig.guest {
                        if let Err(error) = guest.set_vehicle(vehicle) {
                            self.emit(Event::Status(format!("写入模拟车况失败，{error:#}")));
                        }
                    }
                }
                Ok(Command::Report(property, payload)) => {
                    let result = rig.guest.as_ref().context("请先启动仪表固件")
                        .and_then(|guest| guest.report(property, &payload));
                    match result {
                        Ok(()) => self.emit(Event::Status(format!("已发送原始报文 0x{property:08x} · {} 字节", payload.len()))),
                        Err(error) => self.emit(Event::Status(format!("发送原始报文失败，{error:#}"))),
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
            if let Some(guest) = rig.guest.as_mut().filter(|_| !exited) {
                match guest.board_requests() {
                    Ok(Some(path)) => {
                        let reply = self.local_install.lock().unwrap().take();
                        match self.install(Some(path), true, reply) {
                            Ok(()) => continue,
                            Err(error) => self.emit(Event::Error(error.to_string())),
                        }
                    }
                    Err(error) => self.emit(Event::Error(format!("虚拟闪存请求失败，{error:#}"))),
                    Ok(None) => (),
                }
            }
            if let Some(guest) = rig.guest.as_mut().filter(|_| !exited) {
                if last_power.elapsed() >= Duration::from_millis(200) {
                    if let Err(error) = guest.report_power(vehicle) {
                        self.emit(Event::Status(format!("刷新模拟功率失败，{error:#}")));
                    }
                    last_power = Instant::now();
                }
                if let Err(error) = guest.refresh_range(vehicle, false) {
                    self.emit(Event::Status(format!("刷新模拟续航失败，{error:#}")));
                }
                match guest.read_frame(&mut pixels) {
                    Ok(()) => {
                        let mut latest = self.latest.lock().unwrap();
                        if latest.1 != pixels {
                            latest.0 += 1;
                            std::mem::swap(&mut latest.1, &mut pixels);
                        }
                    }
                    Err(error) if !guest.ota_writing() => {
                        exited = true;
                        *self.endpoint.lock().unwrap() = None;
                        self.emit(Event::RangeAvailable(false));
                        self.emit(Event::Status(error.to_string()));
                    }
                    Err(_) => (),
                }
            }
        }
        if let Err(error) = rig.shutdown() {
            eprintln!("台架正常关机记录失败，{error:#}");
        }
    }

    fn apply(&self, rig: &mut Rig, job: &Install) -> Result<String> {
        let mut animation = None;
        let show_boot = |logo: &Path| {
            if logo.is_file() {
                self.emit(Event::Status("正在播放固件开机动画".into()));
                let logo = logo.to_owned();
                let engine = self.clone();
                animation = Some(thread::spawn(move || {
                    if let Err(error) = engine.play_boot_logo(&logo) {
                        eprintln!("播放固件开机动画失败，{error:#}");
                    }
                }));
            }
        };
        let result = rig.install(job.image.as_deref(), show_boot);
        if let Some(animation) = animation {
            let _ = animation.join();
        }
        if result.is_err() && rig.guest.is_none() {
            let mut latest = self.latest.lock().unwrap();
            latest.0 += 1;
            latest.1.clear();
        }
        result
    }

    fn play_boot_logo(&self, logo: &Path) -> Result<()> {
        let mut decoder = Process::new("ffmpeg")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-re",
                "-threads",
                "1",
                "-protocol_whitelist",
                "file",
                "-f",
                "matroska",
                "-i",
            ])
            .arg(logo)
            .args([
                "-map",
                "0:v:0",
                "-vf",
                "scale=1024:600",
                "-t",
                "8",
                "-threads",
                "1",
                "-pix_fmt",
                "bgr0",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .context("无法启动 FFmpeg")?;
        let mut frames = decoder.stdout.take().unwrap();
        let mut pixels = vec![0; FRAME_LEN];
        while frames.read_exact(&mut pixels).is_ok() {
            let mut latest = self.latest.lock().unwrap();
            latest.0 += 1;
            std::mem::swap(&mut latest.1, &mut pixels);
            pixels.resize(FRAME_LEN, 0);
        }
        if !decoder.wait()?.success() {
            bail!("无法解码开机动画");
        }
        Ok(())
    }
}

fn select_image(window: &gtk::Window, title: &str) -> Option<PathBuf> {
    let dialog = gtk::FileChooserNative::new(
        Some(title),
        Some(window),
        gtk::FileChooserAction::Open,
        Some("打开"),
        Some("取消"),
    );
    dialog.set_current_folder(Path::new(PROJECT).join("images"));
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("AE5i 固件 BIN"));
    filter.add_pattern("*.bin");
    filter.add_pattern("*.BIN");
    dialog.add_filter(filter);
    let any = gtk::FileFilter::new();
    any.set_name(Some("所有文件"));
    any.add_pattern("*");
    dialog.add_filter(any);
    if dialog.run() == gtk::ResponseType::Accept {
        dialog.filename()
    } else {
        None
    }
}

fn show_error(window: &gtk::Window, message: &str) {
    eprintln!("{message}");
    let dialog = gtk::MessageDialog::new(
        Some(window),
        gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Error,
        gtk::ButtonsType::Close,
        message,
    );
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.show_all();
}

type KeyMap = [u32; 5];

fn default_key_map() -> KeyMap {
    use gdk::keys::constants as keyval;
    [*keyval::Up, *keyval::Down, *keyval::Return, *keyval::Escape, *keyval::f]
}

fn key_code(key: gdk::keys::Key, mapping: &KeyMap) -> Option<u8> {
    use gdk::keys::constants as keyval;
    if mapping == &default_key_map() {
        return Some(match key {
            keyval::Up | keyval::w | keyval::W => 0xd2,
            keyval::Down | keyval::s | keyval::S => 0xd3,
            keyval::Right | keyval::d | keyval::D | keyval::Return | keyval::KP_Enter => 0xd4,
            keyval::Left | keyval::a | keyval::A | keyval::Escape => 0xd5,
            keyval::f | keyval::F => 0xd8,
            _ => return None,
        });
    }
    mapping.iter().position(|&binding| binding == *key)
        .map(|index| [0xd2, 0xd3, 0xd4, 0xd5, 0xd8][index])
}

fn load_key_map(path: &Path) -> KeyMap {
    fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice::<KeyMap>(&data).ok())
        .filter(|mapping| mapping.iter().all(|key| *key != 0)
            && mapping.iter().collect::<HashSet<_>>().len() == mapping.len())
        .unwrap_or_else(default_key_map)
}

fn save_key_map(path: &Path, mapping: &KeyMap) -> Result<()> {
    fs::create_dir_all(path.parent().context("按键配置路径没有父目录")?)?;
    fs::write(path, serde_json::to_vec(mapping)?)?;
    Ok(())
}

fn connect_keys(window: &gtk::Window, canvas: &gtk::DrawingArea, engine: &Engine, mapping: Rc<RefCell<KeyMap>>) -> Rc<RefCell<HashMap<u16, u8>>> {
    let held = Rc::new(RefCell::new(HashMap::new()));
    canvas.set_can_focus(true);
    canvas.add_events(
        gdk::EventMask::BUTTON_PRESS_MASK
            | gdk::EventMask::KEY_PRESS_MASK
            | gdk::EventMask::KEY_RELEASE_MASK
            | gdk::EventMask::FOCUS_CHANGE_MASK,
    );
    canvas.connect_button_press_event(|canvas, _| {
        canvas.grab_focus();
        glib::Propagation::Stop
    });
    let press = held.clone();
    let worker = engine.clone();
    let press_mapping = mapping.clone();
    let keyboard_canvas = canvas.clone();
    window.connect_key_press_event(move |_, event| {
        let Some(key) = key_code(event.keyval(), &press_mapping.borrow()) else {
            return glib::Propagation::Proceed;
        };
        // FN remains available while the vehicle controls have keyboard focus.
        if key != 0xd8 && !keyboard_canvas.has_focus() {
            return glib::Propagation::Proceed;
        }
        let mut held = press.borrow_mut();
        let already_held = held.values().any(|&other| other == key);
        if let std::collections::hash_map::Entry::Vacant(entry) =
            held.entry(event.hardware_keycode())
        {
            entry.insert(key);
            if !already_held {
                worker.send(Command::Key(key, true));
            }
        }
        glib::Propagation::Stop
    });
    let release = held.clone();
    let worker = engine.clone();
    window.connect_key_release_event(move |_, event| {
        let mut held = release.borrow_mut();
        if let Some(key) = held.remove(&event.hardware_keycode()) {
            if !held.values().any(|&other| other == key) {
                worker.send(Command::Key(key, false));
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    let focus = held.clone();
    let worker = engine.clone();
    window.connect_focus_out_event(move |_, _| {
        let keys: HashSet<_> = focus.borrow_mut().drain().map(|(_, key)| key).collect();
        for key in keys {
            worker.send(Command::Key(key, false));
        }
        glib::Propagation::Proceed
    });
    held
}

fn key_name(key: u32) -> String {
    gdk::keys::Key::from(key).name().map(|name| name.to_string()).unwrap_or_else(|| format!("0x{key:x}"))
}

fn show_key_map_dialog(parent: &gtk::Window, mapping: Rc<RefCell<KeyMap>>, path: PathBuf) {
    let dialog = gtk::Dialog::with_buttons(Some("自定义按键"), Some(parent), gtk::DialogFlags::MODAL,
        &[("关闭", gtk::ResponseType::Close)]);
    let body = gtk::Grid::new();
    body.set_row_spacing(8);
    body.set_column_spacing(12);
    body.set_border_width(12);
    let current = Rc::new(RefCell::new(*mapping.borrow()));
    let actions = ["上移 / 切换", "下移 / 切换", "确认 / SET", "返回 / BACK", "FN"];
    let mut key_buttons = Vec::new();
    for (index, title) in actions.into_iter().enumerate() {
        body.attach(&label(title, "rig-field"), 0, index as i32, 1, 1);
        let button = gtk::Button::with_label(&key_name(current.borrow()[index]));
        button.set_tooltip_text(Some("点击后按下要绑定的电脑按键"));
        let value = current.clone();
        button.connect_key_press_event(move |button, event| {
            let key = *event.keyval();
            value.borrow_mut()[index] = key;
            button.set_label(&key_name(key));
            glib::Propagation::Stop
        });
        key_buttons.push(button.clone());
        body.attach(&button, 1, index as i32, 1, 1);
    }
    dialog.content_area().add(&body);
    let status = label("点击按键框后录入新键", "rig-muted");
    dialog.content_area().add(&status);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let reset = gtk::Button::with_label("恢复默认");
    let reset_current = current.clone();
    let reset_buttons = key_buttons.clone();
    reset.connect_clicked(move |_| {
        let defaults = default_key_map();
        *reset_current.borrow_mut() = defaults;
        for (button, key) in reset_buttons.iter().zip(defaults) { button.set_label(&key_name(key)); }
    });
    buttons.pack_start(&reset, false, false, 0);
    let save = gtk::Button::with_label("保存");
    let save_mapping = mapping.clone();
    let save_current = current.clone();
    let save_status = status.clone();
    let save_path = path;
    let save_dialog = dialog.downgrade();
    save.connect_clicked(move |_| {
        let value = *save_current.borrow();
        if value.iter().collect::<HashSet<_>>().len() != value.len() {
            save_status.set_text("每个操作需要绑定不同的按键");
            return;
        }
        match save_key_map(&save_path, &value) {
            Ok(()) => {
                *save_mapping.borrow_mut() = value;
                if let Some(dialog) = save_dialog.upgrade() { dialog.response(gtk::ResponseType::Accept); }
            }
            Err(error) => save_status.set_text(&format!("保存失败：{error}")),
        }
    });
    buttons.pack_start(&save, false, false, 0);
    dialog.content_area().pack_end(&buttons, false, false, 0);
    dialog.show_all();
    dialog.run();
    dialog.close();
}

fn label(text: &str, class: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.style_context().add_class(class);
    label
}

fn card() -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 9);
    card.style_context().add_class("rig-card");
    card
}

struct Desktop {
    timer: glib::SourceId,
    server: Rc<RefCell<Option<OtaServer>>>,
    stopping: Rc<RefCell<Option<thread::JoinHandle<()>>>>,
}

fn display(engine: Engine, events: mpsc::Receiver<Event>, profile: u8, mapping: Rc<RefCell<KeyMap>>) -> Result<Desktop> {
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(true);
    }
    let theme = gtk::CssProvider::new();
    theme.load_from_data(include_bytes!("style.css"))?;
    gtk::StyleContext::add_provider_for_screen(
        &gdk::Screen::default().context("没有可用的桌面屏幕")?,
        &theme,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title("AE5i 固件台架");
    window.set_default_size(1140, 498);
    window.style_context().add_class("rig-window");

    let header = gtk::HeaderBar::new();
    header.set_title(Some("AE5i 固件台架"));
    header.set_show_close_button(true);
    header.style_context().add_class("rig-header");
    let version = label("等待启动", "rig-version");
    header.pack_end(&version);
    window.set_titlebar(Some(&header));

    let column = gtk::Box::new(gtk::Orientation::Vertical, 14);
    column.set_border_width(14);
    window.add(&column);
    let body = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    column.pack_start(&body, true, true, 0);

    let monitor = card();
    body.pack_start(&monitor, true, true, 0);
    let screen_heading = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    screen_heading.pack_start(&label("仪表画面", "rig-heading"), false, false, 0);
    screen_heading.pack_end(&label("1024 × 600", "rig-muted"), false, false, 0);
    monitor.pack_start(&screen_heading, false, false, 0);
    let glass = gtk::Frame::new(None);
    glass.style_context().add_class("rig-glass");
    let canvas = gtk::DrawingArea::new();
    canvas.set_size_request(510, 300);
    glass.add(&canvas);
    monitor.pack_start(&glass, true, true, 0);
    let picture = Rc::new(RefCell::new(None::<cairo::ImageSurface>));
    let drawing = picture.clone();
    canvas.connect_draw(move |area, context| {
        let (width, height) = (
            area.allocated_width() as f64,
            area.allocated_height() as f64,
        );
        context.set_source_rgb(0.0, 0.0, 0.0);
        let _ = context.paint();
        if let Some(image) = drawing.borrow().as_ref() {
            let scale = (width / WIDTH as f64).min(height / HEIGHT as f64);
            context.translate(
                (width - WIDTH as f64 * scale) / 2.0,
                (height - HEIGHT as f64 * scale) / 2.0,
            );
            context.scale(scale, scale);
            if context.set_source_surface(image, 0.0, 0.0).is_ok() {
                let _ = context.paint();
            }
        }
        glib::Propagation::Proceed
    });
    let keys = connect_keys(&window, &canvas, &engine, mapping.clone());

    let shortcuts = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    for (key, caption) in [
        ("↑ ↓ / W S", "切换"),
        ("→ / D / Enter", "确认"),
        ("← / A / Esc", "返回"),
        ("F", "FN"),
    ] {
        shortcuts.pack_start(&label(key, "rig-key"), false, false, 0);
        shortcuts.pack_start(&label(caption, "rig-muted"), false, false, 0);
    }
    let configure_keys = gtk::Button::with_label("自定义按键");
    let configure_mapping = mapping;
    configure_keys.connect_clicked({
        let window = window.clone();
        move |_| show_key_map_dialog(&window, configure_mapping.clone(), runtime().join("keymap.json"))
    });
    shortcuts.pack_end(&configure_keys, false, false, 0);
    monitor.pack_start(&shortcuts, false, false, 0);

    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 14);
    sidebar.set_size_request(306, -1);
    body.pack_start(&sidebar, false, false, 0);
    let telemetry = card();
    sidebar.pack_start(&telemetry, false, false, 0);
    let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    heading.pack_start(&label("车况模拟", "rig-heading"), false, false, 0);
    heading.pack_end(
        &label(
            &format!("表显 {} km/h 档", if profile == 3 { 50 } else { 25 }),
            "rig-muted",
        ),
        false,
        false,
        0,
    );
    telemetry.pack_start(&heading, false, false, 0);
    let speed = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 120.0, 1.0);
    let charge = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
    charge.set_value(f64::from(Vehicle::default().charge));
    for (caption, unit, scale) in [("模拟轮速", "km/h", &speed), ("电池电量", "%", &charge)]
    {
        let field = gtk::Box::new(gtk::Orientation::Vertical, 3);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let readout = label(&format!("{:.0} {unit}", scale.value()), "rig-readout");
        row.pack_start(&label(caption, "rig-field"), false, false, 0);
        row.pack_end(&readout, false, false, 0);
        scale.set_draw_value(false);
        if let Some(accessible) = scale.accessible() {
            use gtk::atk::prelude::AtkObjectExt;
            accessible.set_name(caption);
        }
        scale.connect_value_changed(move |scale| {
            readout.set_text(&format!("{:.0} {unit}", scale.value()))
        });
        field.pack_start(&row, false, false, 0);
        field.pack_start(scale, false, false, 0);
        telemetry.pack_start(&field, false, false, 0);
    }
    let drive = gtk::CheckButton::with_label("行驶");
    let left = gtk::CheckButton::with_label("左转灯");
    let right = gtk::CheckButton::with_label("右转灯");
    let beam = gtk::CheckButton::with_label("远光灯");
    let switches = gtk::Grid::new();
    switches.set_column_homogeneous(true);
    switches.set_row_spacing(7);
    switches.set_column_spacing(8);
    for (i, button) in [&drive, &beam, &left, &right].into_iter().enumerate() {
        button.style_context().add_class("rig-toggle");
        switches.attach(button, (i % 2) as i32, (i / 2) as i32, 1, 1);
    }
    telemetry.pack_start(&switches, false, false, 0);

    let precise_range = gtk::CheckButton::with_label("精准续航");
    precise_range.style_context().add_class("rig-toggle");
    precise_range.set_sensitive(false);
    telemetry.pack_start(&precise_range, false, false, 0);
    let consumption = gtk::SpinButton::with_range(0.0, 999.9, 0.1);
    consumption.set_digits(1);
    let consumption_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let consumption_label = label("平均耗电量 (Ah/100 km)", "rig-field");
    consumption_label.set_mnemonic_widget(Some(&consumption));
    consumption_row.pack_start(&consumption_label, false, false, 0);
    consumption_row.pack_end(&consumption, false, false, 0);
    consumption_row.set_sensitive(false);
    telemetry.pack_start(&consumption_row, false, false, 0);
    {
        let row = consumption_row.clone();
        precise_range.connect_toggled(move |toggle| row.set_sensitive(toggle.is_sensitive() && toggle.is_active()));
    }
    // The unsigned 16-bit field uses 0.1 kW, with 0xffff reserved for unavailable.
    let power = gtk::SpinButton::with_range(0.0, f64::from(u16::MAX - 1) / 10.0, 0.1);
    power.set_digits(1);
    let power_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let power_label = label("实时功率 (kW)", "rig-field");
    power_label.set_mnemonic_widget(Some(&power));
    power_row.pack_start(&power_label, false, false, 0);
    power_row.pack_end(&power, false, false, 0);
    telemetry.pack_start(&power_row, false, false, 0);

    let firmware = card();
    sidebar.pack_start(&firmware, false, false, 0);
    firmware.pack_start(&label("固件与刷写", "rig-heading"), false, false, 0);
    let open = gtk::Button::with_label("打开固件 BIN…");
    open.style_context().add_class("rig-primary");
    let flash = gtk::Button::with_label("本地文件刷写…");
    let reboot = gtk::Button::with_label("重新启动");
    let ota = gtk::Button::with_label("开启 OTA 接收");
    let actions = gtk::Grid::new();
    actions.set_column_homogeneous(true);
    actions.set_row_spacing(8);
    actions.set_column_spacing(8);
    actions.attach(&open, 0, 0, 2, 1);
    actions.attach(&flash, 0, 1, 1, 1);
    actions.attach(&reboot, 1, 1, 1, 1);
    actions.attach(&ota, 0, 2, 1, 1);
    let media_button = gtk::Button::with_label("ZeehoMB 离线…");
    actions.attach(&media_button, 1, 2, 1, 1);
    {
        let (window, worker) = (window.downgrade(), engine.clone());
        media_button.connect_clicked(move |_| {
            let link = worker.endpoint.lock().unwrap().clone();
            if let (Some(window), Some(link)) = (window.upgrade(), link) {
                media_ui::show(&window, link);
            }
        });
    }
    let report = gtk::Button::with_label("发送原始报文…");
    actions.attach(&report, 0, 3, 2, 1);
    {
        let (window, engine) = (window.downgrade(), engine.clone());
        report.connect_clicked(move |_| {
            let Some(window) = window.upgrade() else { return };
            let dialog = gtk::Dialog::with_buttons(Some("发送 CFCP 字节报文"), Some(&window),
                gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
                &[("取消", gtk::ResponseType::Cancel), ("发送", gtk::ResponseType::Accept)]);
            let property = gtk::Entry::new();
            property.set_max_length(10);
            property.set_placeholder_text(Some("报文 ID（十六进制）"));
            let payload = gtk::Entry::new();
            payload.set_max_length(512);
            payload.set_placeholder_text(Some("负载（十六进制，最多 128 字节）"));
            let body = dialog.content_area();
            body.pack_start(&property, false, false, 4);
            body.pack_start(&payload, false, false, 4);
            let engine = engine.clone();
            dialog.connect_response(move |dialog, response| {
                if response == gtk::ResponseType::Accept {
                    let id = property.text();
                    let id = id.trim().trim_start_matches("0x");
                    let hex: Vec<_> = payload.text().bytes().filter(|b| !b.is_ascii_whitespace()).collect();
                    let parsed = (|| -> Option<_> {
                        if hex.is_empty() || hex.len() > 256 || hex.len() % 2 != 0 { return None; }
                        let bytes = hex.chunks_exact(2).map(|pair| {
                            u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()
                        }).collect::<Option<Vec<_>>>()?;
                        Some((u32::from_str_radix(id, 16).ok()?, bytes))
                    })();
                    if let Some((id, bytes)) = parsed {
                        engine.send(Command::Report(id, bytes));
                    } else {
                        payload.set_icon_from_icon_name(gtk::EntryIconPosition::Secondary, Some("dialog-error"));
                        return;
                    }
                }
                dialog.close();
            });
            dialog.show_all();
        });
    }
    firmware.pack_start(&actions, false, false, 0);

    let vehicle_changed = {
        let (speed, charge, drive, left, right, beam, precise_range, consumption, power, engine) = (
            speed.clone(),
            charge.clone(),
            drive.clone(),
            left.clone(),
            right.clone(),
            beam.clone(),
            precise_range.clone(),
            consumption.clone(),
            power.clone(),
            engine.clone(),
        );
        Rc::new(move || {
            engine.send(Command::Vehicle(Vehicle {
                speed: (speed.value() * 10.0).round() as u16,
                charge: charge.value().round() as u8,
                precise_range: precise_range.is_active(),
                average_consumption: (consumption.value() * 10.0).round() as u16,
                power: (power.value() * 10.0).round() as u16,
                driving: drive.is_active(),
                left: left.is_active(),
                right: right.is_active(),
                beam: beam.is_active(),
            }))
        })
    };
    for scale in [&speed, &charge] {
        let send = vehicle_changed.clone();
        scale.connect_value_changed(move |_| send());
    }
    for button in [&drive, &left, &right, &beam, &precise_range] {
        let send = vehicle_changed.clone();
        button.connect_toggled(move |_| send());
    }
    let consumption_changed = vehicle_changed.clone();
    consumption.connect_value_changed(move |_| consumption_changed());
    power.connect_value_changed(move |_| vehicle_changed());
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    footer.style_context().add_class("rig-footer");
    let activity = gtk::Spinner::new();
    footer.pack_start(&activity, false, false, 0);
    let status = label("准备启动", "rig-field");
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    footer.pack_start(&status, true, true, 0);
    let endpoint = label("OTA 未监听", "rig-muted");
    footer.pack_end(&endpoint, false, false, 0);
    column.pack_start(&footer, false, false, 0);

    for (button, via_http) in [(&open, false), (&flash, true), (&reboot, false)] {
        let (window, engine, canvas) = (window.downgrade(), engine.clone(), canvas.clone());
        let drive = drive.clone();
        let rebooting = button == &reboot;
        button.connect_clicked(move |_| {
            let Some(window) = window.upgrade() else {
                return;
            };
            if via_http && drive.is_active() {
                show_error(&window, "仪表处于行驶状态，请取消勾选「行驶」进入驻车后再刷写。");
                return;
            }
            let image = if rebooting {
                None
            } else {
                let title = if via_http {
                    "选择通过本机 HTTP 刷写的 BIN"
                } else {
                    "打开 AE5i 固件 BIN"
                };
                let Some(path) = select_image(&window, title) else {
                    return;
                };
                Some(path)
            };
            let result = if via_http {
                engine.flash_local(image.unwrap())
            } else {
                engine.install(image, false, None)
            };
            if let Err(error) = result {
                show_error(&window, &error.to_string());
            }
            canvas.grab_focus();
        });
    }

    let server = Rc::new(RefCell::new(None::<OtaServer>));
    let stopping = Rc::new(RefCell::new(None::<thread::JoinHandle<()>>));
    {
        let (server, stopping, worker, window, canvas) = (
            server.clone(),
            stopping.clone(),
            engine.clone(),
            window.downgrade(),
            canvas.clone(),
        );
        ota.connect_clicked(move |button| {
            let old = server.borrow_mut().take();
            if let Some(old) = old {
                button.set_sensitive(false);
                let events = worker.events.clone();
                *stopping.borrow_mut() = Some(thread::spawn(move || {
                    drop(old);
                    let _ = events.send(Event::OtaClosed);
                }));
            } else {
                let worker = worker.clone();
                let result = OtaServer::start(
                    phone::PORT,
                    worker.endpoint.clone(),
                    move |message| worker.emit(Event::Status(message)),
                );
                match result {
                    Ok(receiver) => {
                        *server.borrow_mut() = Some(receiver);
                        button.set_label("关闭 OTA 接收");
                        let _ = engine
                            .events
                            .send(Event::Status("等待 OTA 推送 · 127.0.0.1:10950".into()));
                    }
                    Err(error) => {
                        if let Some(window) = window.upgrade() {
                            show_error(&window, &format!("OTA 监听失败，{error:#}"));
                        }
                    }
                }
            }
            canvas.grab_focus();
        });
    }
    let initial_focus = canvas.clone();
    let render_id = Cell::new(0);
    let stopping_ui = stopping.clone();
    let server_ui = server.clone();
    let timer_window = window.downgrade();
    let mut last_tone = None;
    let timer = glib::timeout_add_local(Duration::from_millis(24), move || {
        let tone = engine.endpoint.lock().unwrap().as_ref().map(|link| {
            (link.clone(), fs::metadata(link.join("key-tones")).map(|file| file.len()).unwrap_or(0))
        });
        if tone != last_tone {
            if tone.as_ref().is_some_and(|(_, bytes)| *bytes > 0) {
                if let Some(window) = timer_window.upgrade() {
                    window.display().beep();
                }
            }
            last_tone = tone;
        }
        for event in events.try_iter() {
            match event {
                Event::Status(message) => status.set_text(&message),
                Event::Booted(label) => {
                    keys.borrow_mut().clear();
                    version.set_text(&label);
                }
                Event::RangeAvailable(available) => {
                    precise_range.set_sensitive(available);
                    consumption_row.set_sensitive(available && precise_range.is_active());
                }
                Event::Error(message) => {
                    status.set_text("固件操作失败");
                    if let Some(window) = timer_window.upgrade() {
                        show_error(&window, &message);
                    }
                }
                Event::OtaClosed => {
                    if let Some(worker) = stopping_ui.borrow_mut().take() {
                        let _ = worker.join();
                    }
                    ota.set_label("开启 OTA 接收");
                    ota.set_sensitive(true);
                    status.set_text("OTA 接收已关闭");
                }
            }
        }
        let ready = !engine.busy.load(Ordering::Acquire) && !engine.local_transfer.load(Ordering::Acquire);
        activity.set_active(!ready);
        let endpoint_text = if server_ui.borrow().is_some() {
            "OTA · 127.0.0.1:10950"
        } else {
            "OTA 未监听"
        };
        if endpoint.text() != endpoint_text {
            endpoint.set_text(endpoint_text);
        }
        open.set_sensitive(ready);
        media_button.set_sensitive(ready && engine.endpoint.lock().unwrap().is_some());
        flash.set_sensitive(ready && engine.endpoint.lock().unwrap().is_some());
        reboot.set_sensitive(ready && !engine.version.lock().unwrap().is_empty());
        let snapshot = engine.latest.lock().unwrap();
        if snapshot.0 != render_id.replace(snapshot.0) {
            *picture.borrow_mut() = if snapshot.1.len() == FRAME_LEN {
                cairo::ImageSurface::create_for_data(
                    snapshot.1.clone(),
                    cairo::Format::Rgb24,
                    WIDTH,
                    HEIGHT,
                    WIDTH * 4,
                )
                .ok()
            } else {
                None
            };
            canvas.queue_draw();
        }
        glib::ControlFlow::Continue
    });
    window.connect_delete_event(|_, _| {
        gtk::main_quit();
        glib::Propagation::Proceed
    });
    window.show_all();
    initial_focus.grab_focus();
    Ok(Desktop {
        timer,
        server,
        stopping,
    })
}

/// 从桌面条目启动时进程通常没有 LANG/LC_ALL，glib 会退回 C/POSIX 字符集。
/// 这时 GTK 的窗口标题工具栏按钮标签会渲染成
/// 「(failure in conversion from UTF8_STRING to ANSI_X3.4-1968)」这样的英文错误串。
/// 从终端启动会继承 zh_CN.UTF-8，所以这个现象只在点图标时出现。
/// 这里在 gtk::init 之前补齐 UTF-8 locale，调用方已经设好的值不动。
fn ensure_utf8_locale() {
    let configured = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| value.len() > 0));
    if configured {
        return;
    }
    for candidate in ["zh_CN.UTF-8", "C.UTF-8", "en_US.UTF-8"] {
        if locale_is_installed(candidate) {
            std::env::set_var("LANG", candidate);
            return;
        }
    }
    // 一个 UTF-8 locale 都没有时也要退化到 UTF-8，否则中文全部渲染失败。
    std::env::set_var("LANG", "C.UTF-8");
}

/// 用 `locale -a` 判断候选 locale 是否真的装在这台机器上，避免设成无效值。
fn locale_is_installed(candidate: &str) -> bool {
    Process::new("locale")
        .arg("-a")
        .stderr(Stdio::null())
        .output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line.trim() == candidate)
        })
        .unwrap_or(false)
}

fn main() -> Result<()> {
    let mut image = None;
    let mut volume = runtime().join("flash");
    let mut profile = 2;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--volume" {
            volume = args.next().context("请为 --volume 指定目录")?.into();
        } else if arg == "--profile" {
            profile = match args.next().as_deref().and_then(|value| value.to_str()) {
                Some("25") => 2,
                Some("50") => 3,
                _ => bail!("--profile 仅支持 25 或 50"),
            };
        } else if arg == "--help" || arg == "-h" {
            println!("AE5i 固件台架\n用法：ae5i-firmware-rig [固件.BIN] [--volume 虚拟闪存目录] [--profile 25|50]");
            return Ok(());
        } else if image.is_none() {
            image = Some(PathBuf::from(arg));
        } else {
            bail!("只能打开一个固件 BIN");
        }
    }
    let has_slot = volume.join("active").exists();
    if image.is_none() && !has_slot {
        let default = Path::new(PROJECT).join("images/GEMINI_PACK_WS.2.32.BIN");
        if default.is_file() {
            image = Some(default);
        }
    }
    if std::env::var_os("DISPLAY").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && Path::new("/tmp/.X11-unix/X10").exists()
    {
        std::env::set_var("DISPLAY", ":10");
    }
    ensure_utf8_locale();
    let mut rig = Rig::open(volume)?;
    rig.profile = profile;
    gtk::init().map_err(|e| anyhow!("无法打开桌面窗口，{e}"))?;
    let (engine, events, worker) = Engine::start(rig);
    let Desktop {
        timer,
        server,
        stopping,
    } = display(engine.clone(), events, profile, Rc::new(RefCell::new(load_key_map(&runtime().join("keymap.json")))))?;
    if image.is_some() || has_slot {
        engine.install(image, false, None)?;
    } else {
        engine.emit(Event::Status("请点击「打开固件 BIN…」选择本地 AE5i 固件".into()));
    }
    gtk::main();
    timer.remove();
    server.borrow_mut().take();
    if let Some(worker) = stopping.borrow_mut().take() {
        let _ = worker.join();
    }
    engine.send(Command::Stop);
    worker.join().map_err(|_| anyhow!("台架线程异常退出"))?;
    Ok(())
}
