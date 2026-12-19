use anyhow::{anyhow, bail, ensure, Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::{
    ffi::OsStrExt,
    fs::{FileExt, OpenOptionsExt},
    net::{UnixDatagram, UnixListener},
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::{Builder, NamedTempFile, TempDir};

pub const WIDTH: i32 = 1024;
pub const HEIGHT: i32 = 600;
pub const FRAME_LEN: usize = (WIDTH * HEIGHT * 4) as usize;
pub const MAX_IMAGE: u64 = 160 * 1024 * 1024;
pub const PROJECT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
const VEHICLE_INFO2: u32 = 0x2170_951d;
const OTA_WRITE_TIMEOUT: Duration = Duration::from_secs(90);
/// 来宾 Launcher 在没有键盘事件时会不停打印 `Got EOF from the input device.`，
/// 不加限制时单个 launcher.log 几分钟就涨到 GB 级，把槽目录塞满。
/// 超过这个大小后只保留尾部，行为等价于持续 `tail -c`。
pub const LOG_LIMIT_BYTES: u64 = 8 * 1024 * 1024;
/// 截断后保留的尾部长度，够覆盖崩溃栈与初始化输出。
const LOG_KEEP_BYTES: u64 = 2 * 1024 * 1024;

type PreparedImage = (TempDir, String, bool);

pub fn runtime() -> PathBuf {
    Path::new(PROJECT).join(".runtime")
}

pub fn copy_image(input: impl Read, output: &mut File) -> Result<u64> {
    let length = io::copy(&mut input.take(MAX_IMAGE + 1), output)?;
    ensure!(
        length > 0 && length <= MAX_IMAGE,
        "固件文件为空或超过 160 MiB"
    );
    output.sync_all()?;
    Ok(length)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Vehicle {
    pub speed: u16,
    pub charge: u8,
    pub precise_range: bool,
    pub average_consumption: u16,
    pub power: u16,
    pub driving: bool,
    pub left: bool,
    pub right: bool,
    pub beam: bool,
}

impl Default for Vehicle {
    fn default() -> Self {
        Self {
            speed: 0,
            charge: 82,
            precise_range: false,
            average_consumption: 0,
            power: 0,
            driving: false,
            left: false,
            right: false,
            beam: false,
        }
    }
}

struct RangeCpu {
    child: Child,
    last_input: Option<[u8; 10]>,
    km: [u8; 4],
}

impl RangeCpu {
    fn start(records: &Path) -> Result<Option<Self>> {
        if !records.try_exists()? {
            return Ok(None);
        }
        let child = Command::new("python3")
            .env("PYTHONPATH", runtime().join("python"))
            .arg(Path::new(PROJECT).join("tools/ae5i-display/gd32_range.py"))
            .arg(records)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("启动 GD32 续航仿真失败")?;
        let mut range = Self { child, last_input: None, km: [0; 4] };
        let mut ready = [0];
        range.child.stdout.as_mut().unwrap().read_exact(&mut ready)
            .context("读取 GD32 续航仿真启动结果失败")?;
        match ready {
            [0] => Ok(None),
            [1] => Ok(Some(range)),
            _ => bail!("GD32 续航仿真返回未知的启动结果"),
        }
    }

    fn update(&mut self, path: &Path, state: Vehicle) -> Result<bool> {
        let mut input = *b"HB\0\0\0\0\0\0\0\0";
        match fs::read(path) {
            Ok(settings) if settings.len() == 6 => input[..6].copy_from_slice(&settings),
            Ok(_) => return Ok(false), // The first write may still be in progress.
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        input[6] = state.charge.min(100) * 2;
        input[7] = u8::from(state.precise_range);
        input[8..].copy_from_slice(&state.average_consumption.to_le_bytes());
        if self.last_input == Some(input) {
            return Ok(false);
        }
        self.child.stdin.as_mut().unwrap().write_all(&input)?;
        self.child.stdout.as_mut().unwrap().read_exact(&mut self.km)?;
        self.last_input = Some(input);
        Ok(true)
    }
}

impl Drop for RangeCpu {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Guest {
    child: Child,
    _session: TempDir,
    frame: File,
    keys: File,
    cfcp: UnixDatagram,
    cfcp_path: PathBuf,
    checksum: UnixListener,
    staged_bin: PathBuf,
    flash: PathBuf,
    ota_write_deadline: Option<Instant>,
    pub version: String,
    extended_wheel: bool,
    range: Option<RangeCpu>,
    pub log: PathBuf,
}

/// 把来宾的 stdout/stderr 接进一根管道，由后台线程带大小上限写入 launcher.log。
/// 直接把 `File::create` 交给 `Stdio` 会让来宾无限刷的日志把槽目录撑爆：
/// 实测单个 launcher.log 能涨到 262 GB，多次残留会占满整个 /vol1。
fn bounded_guest_log(log: &Path) -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    ensure!(
        unsafe { libc::pipe(fds.as_mut_ptr()) } == 0,
        "创建来宾日志管道失败"
    );
    let (read_fd, write_fd) = (fds[0], fds[1]);
    let dup = unsafe { libc::dup(write_fd) };
    ensure!(dup >= 0, "复制来宾日志管道失败");
    let reader = unsafe { File::from_raw_fd(read_fd) };
    let path = log.to_owned();
    thread::spawn(move || drain_guest_log(reader, path));
    Ok((
        unsafe { OwnedFd::from_raw_fd(write_fd) },
        unsafe { OwnedFd::from_raw_fd(dup) },
    ))
}

/// 消费管道里的来宾日志，超过上限后只保留尾部，行为等价于持续 `tail -c`。
fn drain_guest_log(mut reader: File, log: PathBuf) {
    let Ok(mut sink) = File::create(&log) else {
        return;
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => {
                kept.extend_from_slice(&buf[..count]);
                if (kept.len() as u64) <= LOG_LIMIT_BYTES {
                    if sink.write_all(&buf[..count]).is_err() {
                        break;
                    }
                    continue;
                }
                // 到量：丢弃最旧的部分并重写文件，让空间真正释放。
                let drop_to = kept.len().saturating_sub(LOG_KEEP_BYTES as usize);
                kept.drain(..drop_to);
                match File::create(&log) {
                    Ok(mut fresh) => {
                        if fresh.write_all(&kept).is_err() {
                            break;
                        }
                        sink = fresh;
                    }
                    Err(_) => break,
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = sink.flush();
}

fn check_command(command: &mut Command, stage: &str) -> Result<String> {
    let output = command.output().with_context(|| stage.to_owned())?;
    ensure!(
        output.status.success(),
        "{stage}，{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Guest {
    pub fn link_path(&self) -> &Path { self.cfcp_path.parent().unwrap() }
    pub fn has_range(&self) -> bool { self.range.is_some() }
    #[cfg(test)]
    pub fn firmware_root(&self) -> PathBuf {
        self._session.path().join("image/filesystems")
    }
    fn prepare(image: &Path, upgrade: bool, previous: Option<&Path>) -> Result<PreparedImage> {
        let base = runtime();
        let session = Builder::new().prefix("guest-").tempdir_in(&base)?;
        let prepared = session.path().join("image");
        fs::create_dir(&prepared)?;
        let mut command = Command::new("python3");
        command.arg(Path::new(PROJECT).join("tools/firmware_image.py"))
            .arg(image).arg(&prepared);
        if upgrade {
            command.arg("--upgrade").args(previous);
        }
        let version = check_command(&mut command, "固件校验、虚拟刷写或解包失败")?;
        let activity = fs::read(
            prepared.join("filesystems/spapp/lib/activity/default/libdashclustoractivity.so"),
        )?;
        let extended_wheel = activity.get(0xe77aa..0xe77b0)
            == Some(&[0x53, 0x4b, 0x7b, 0x44, 0x18, 0x47][..]);
        Ok((session, version, extended_wheel))
    }

    fn launch(
        (session, version, extended_wheel): PreparedImage,
        slot: &Path,
        profile: u8,
    ) -> Result<Self> {
        let debian = runtime().join("debian/usr");
        ensure!(
            debian.join("bin/qemu-arm").is_file(),
            "请先运行 tools/setup-runtime.sh"
        );
        let prepared = session.path().join("image");
        let filesystems = prepared.join("filesystems");
        let root = filesystems.join("rootfs");
        let shared = session.path().join("shared");
        fs::create_dir(&shared)?;
        fs::copy(
            Path::new(PROJECT).join("simulator/guest-start.sh"),
            shared.join("start.sh"),
        )?;
        #[cfg(test)]
        if let Some(program) = std::env::var_os("AE5_CARPLAY_SCREEN_TEST") {
            let library = fs::canonicalize(program)?.with_file_name("projection-audio-test.so");
            fs::copy(library, shared.join("projection-audio-test.so"))?;
        }
        for dir in ["host/lib", "deps", "sim"] {
            fs::create_dir_all(root.join(dir))?;
        }
        File::create(root.join("host/sh"))?;
        let storage = slot.join("settings");
        for dir in ["nvm", "userdata"] {
            fs::create_dir_all(storage.join(dir))?;
        }
        let cross = debian.join("arm-linux-gnueabihf");
        let mut gcc = Command::new(debian.join("bin/arm-linux-gnueabihf-gcc-12"));
        #[cfg(test)]
        let simulate_startup = slot.join("simulate-startup").is_file();
        #[cfg(test)]
        if simulate_startup {
            gcc.arg("-DAE5_TEST_STARTUP");
        }
        gcc.env("PATH", format!("{}/bin:/usr/bin:/bin", debian.display()))
            .env("LD_LIBRARY_PATH", debian.join("lib/x86_64-linux-gnu"))
            .arg(format!("-B{}/bin/", cross.display()))
            .arg("-isystem")
            .arg(cross.join("include"))
            .args([
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fPIC",
                "-shared",
                "-nostdlib",
                "-fno-stack-protector",
                "-Wl,-z,defs",
                "-o",
            ])
            .arg(shared.join("bridge.so"))
            .arg(Path::new(PROJECT).join("simulator/bridge.c"));
        for name in ["libc.so.6", "libdl.so.2", "libpthread.so.0"] {
            gcc.arg(root.join("lib").join(name));
        }
        check_command(&mut gcc, "编译仪表硬件适配失败")?;
        let pipe = shared.join("keys");
        let pipe_c = std::ffi::CString::new(pipe.as_os_str().as_bytes())?;
        // The pipe lives in this session's private directory.
        if unsafe { libc::mkfifo(pipe_c.as_ptr(), 0o600) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let keys = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(pipe)?;
        for (name, len) in [("frame", FRAME_LEN as u64), ("binder", 1024 * 1024)] {
            File::create(shared.join(name))?.set_len(len)?;
        }
        let frame = File::open(shared.join("frame"))?;
        let flash = shared.join("flash");
        File::create(&flash)?;
        let link = shared.join("link");
        fs::create_dir(&link)?;
        let checksum = UnixListener::bind(link.join("checksum"))?;
        checksum.set_nonblocking(true)?;
        let cfcp = UnixDatagram::unbound()?;
        cfcp.set_write_timeout(Some(Duration::from_millis(200)))?;
        let cfcp_path = link.join("cfcp");
        // NVM item 0x129 prefixes the native F042 configuration word with a status byte.
        let mut config = [0xff, 0, 0, 0x19, 0x10, 0, 0, 0x88, 0, 0x41, 0, 0xa0, 0, 0, 0, 0, 0, 0x42, 0x30, 0];
        config[4] = profile << 3;
        fs::write(shared.join("config-nvm"), config)?;
        // Qt's evdev plugin initializes libudev/DBus even for an explicit device path.
        fs::write(
            root.join("etc/machine-id"),
            b"ce5dd27884844cf392b964d966873a4a\n",
        )?;
        let log = slot.join("launcher.log");
        let (stdout, stderr) = bounded_guest_log(&log)?;
        let stdout = Stdio::from(stdout);
        let stderr = Stdio::from(stderr);
        // Load the vendor phone module without waiting on unrelated board services.
        let ota_module = filesystems.join("spapp/lib/module/libotamodule.so");
        let mut guest = Command::new("unshare");
        guest
            .args([
                "--user",
                "--map-root-user",
                "--net",
                "--kill-child=TERM",
                "--fork",
                "--",
                "/bin/sh",
            ])
            .arg(Path::new(PROJECT).join("simulator/guest-network.sh"))
            .arg(&link)
            .arg("bwrap")
            .args([
                "--die-with-parent",
                "--unshare-all",
                "--share-net",
                "--clearenv",
                "--ro-bind",
            ])
            .arg(&root)
            .arg("/")
            .args([
                "--ro-bind",
                "/usr/lib/x86_64-linux-gnu",
                "/host/lib",
                "--ro-bind",
            ])
            .arg(&debian)
            .args([
                "/deps", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--bind",
            ])
            .arg(shared.join("frame"))
            .args(["/dev/fb0", "--bind"])
            .arg(shared.join("binder"))
            .args(["/dev/binder", "--bind"])
            .arg(&flash)
            .args([
                "/dev/mtd-update",
                "--dev-bind",
                "/dev/null",
                "/dev/cfmoto_cfcp",
                "--dir",
                "/dev/input",
                "--ro-bind",
            ])
            .arg(shared.join("keys"))
            .args(["/dev/input/event0", "--ro-bind"])
            .arg(&shared)
            .args(["/sim", "--bind"])
            .arg(&link)
            .args(["/sim/link", "--ro-bind"])
            .arg(filesystems.join("spapp"))
            .args(["/tmp/sp/application", "--ro-bind"])
            .arg(filesystems.join("spsdk"))
            .args([
                "/tmp/sp/system",
                "--symlink",
                "/system",
                "/tmp/sp/usr/local",
                "--bind",
            ])
            .arg(storage.join("nvm"))
            .args(["/tmp/sp/media/flash/nvm", "--bind"])
            .arg(storage.join("userdata"))
            .args([
                "/tmp/sp/media/flash/userdata",
                "--dir",
                "/tmp/sp/home",
                "--dir",
                "/tmp/sp/mnt",
                "--dir",
                "/tmp/sp/var",
                "--perms",
                "0700",
                "--dir",
                "/tmp/runtime",
                "--chdir",
                "/application",
            ])
            .args(["--ro-bind", "/bin/dash", "/host/sh"]);
        if std::env::var_os("AE5_RIG_TRACE").is_some() {
            guest.args(["--setenv", "QEMU_STRACE", "1"]);
        }
        #[cfg(test)]
        if simulate_startup {
            let rc = fs::read_to_string(root.join("init.rc"))?;
            let (_, launcher) = rc.split_once("\nservice Launcher /application/bin/Launcher\n")
                .context("找不到固件的 Launcher 启动配置")?;
            for line in launcher.lines().take_while(|line| line.starts_with(' ')) {
                if let Some((key, value)) = line.strip_prefix("    setenv ")
                    .and_then(|env| env.split_once(' '))
                    .filter(|(key, _)| key.starts_with("SDK_"))
                {
                    guest.args(["--setenv", key, value.trim_matches('"')]);
                }
            }
        }
        if ota_module.is_file() {
            std::os::unix::fs::symlink("../libotamodule.so", filesystems.join("spapp/lib/module/default/libotamodule.so"))?;
        }
        let flash_image = slot.join("gd32.bin");
        let range = if flash_image.try_exists()? {
            RangeCpu::start(&flash_image)?
        } else {
            RangeCpu::start(&prepared.join("GD32_APP.srec"))?
        };
        let sdkinfo = fs::read_to_string(filesystems.join("spsdk/sdkinfo.rc"))?;
        let software_version = sdkinfo.lines()
            .find_map(|line| line.trim().strip_prefix("export SP_CONFIG_MODEL_CUSTOMER_VERSION "))
            .context("找不到固件的仪表软件版本")?.trim();
        let child = guest.args(["--ro-bind"])
            .arg(Path::new(PROJECT).join("simulator/guest-start.sh"))
            .arg("/sim/start.sh")
            .args(["--setenv", "SP_CONFIG_MODEL_CUSTOMER_VERSION", software_version,
                "--setenv", "SP_CONFIG_MODEL_GEMINI_PROJECT_CODE", "AE5I"])
            .args([
                "--setenv",
                "XDG_RUNTIME_DIR",
                "/tmp/runtime",
                "--setenv",
                "HOME",
                "/tmp/sp/home",
                "--setenv",
                "QT_QPA_FONTDIR",
                "/application/fonts",
                "--setenv",
                "QT_QPA_PLATFORM_PLUGIN_PATH",
                "/usr/local/qt/plugins",
                "--setenv",
                "QT_QPA_PLATFORM",
                "linuxfb",
                "--setenv",
                "QT_QPA_GENERIC_PLUGINS",
                "evdevkeyboard",
                "--setenv",
                "QT_QPA_EVDEV_KEYBOARD_PARAMETERS",
                "/dev/input/event0:keymap=/application/keymap/keymap.data",
                "--setenv",
                "QT_LOGGING_RULES",
                "*.debug=true",
                "--",
                "/host/lib/ld-linux-x86-64.so.2",
                "--library-path",
                "/host/lib",
                "/host/sh",
                "/sim/start.sh",
            ])
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .process_group(0)
            .spawn()
            .context("启动 QEMU 沙箱失败")?;
        Ok(Guest {
            child,
            _session: session,
            frame,
            keys,
            cfcp,
            cfcp_path,
            checksum,
            staged_bin: storage.join("userdata/GEMINI_PACK.BIN"),
            flash,
            ota_write_deadline: None,
            version,
            extended_wheel,
            range,
            log,
        })
    }

    pub fn board_requests(&mut self) -> Result<Option<PathBuf>> {
        match self.checksum.accept() {
            Ok((mut stream, _)) => {
                let valid = self.staged_bin.symlink_metadata().is_ok_and(|entry| entry.is_file())
                    && check_command(
                        Command::new("python3")
                            .arg(Path::new(PROJECT).join("tools/firmware_image.py"))
                            .arg(&self.staged_bin)
                            .arg("--verify-only"),
                        "校验虚拟闪存待写入包",
                    ).is_ok();
                stream.write_all(&[u8::from(valid)])?;
                if valid {
                    // The native updater can pause UI events while writing the verified BIN.
                    self.ota_write_deadline = Some(Instant::now() + OTA_WRITE_TIMEOUT);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
            Err(error) => return Err(error.into()),
        }
        match fs::remove_file(self.link_path().join("flash-request")) {
            Ok(()) => {
                ensure!(self.flash.metadata()?.len() > 0, "虚拟升级分区为空");
                Ok(Some(self.flash.clone()))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn ota_writing(&self) -> bool {
        self.ota_write_deadline.is_some_and(|deadline| Instant::now() < deadline)
    }

    fn wait_for_frame(&mut self) -> Result<()> {
        let end = Instant::now() + Duration::from_secs(18);
        let mut sample = [0; 100_000];
        while Instant::now() < end {
            ensure!(self.child.try_wait()?.is_none(), "仪表进程已退出");
            self.frame.read_exact_at(&mut sample, 0)?;
            if self.cfcp_path.exists() && sample.iter().step_by(16).any(|&byte| byte != 0) {
                thread::sleep(Duration::from_millis(500));
                ensure!(self.child.try_wait()?.is_none(), "仪表出图后退出");
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("等待固件出图超时")
    }

    pub fn read_frame(&mut self, output: &mut Vec<u8>) -> Result<()> {
        ensure!(
            self.child.try_wait()?.is_none(),
            "仪表进程已退出，{}",
            self.log.display()
        );
        output.resize(FRAME_LEN, 0);
        self.frame.read_exact_at(output, 0)?;
        Ok(())
    }

    #[cfg(test)]
    pub fn process_group(&self) -> u32 { self.child.id() }

    pub fn key(&mut self, code: u8, pressed: bool) -> Result<()> {
        // The guest's ARM input_event is 16 bytes. Its Qt evdev plugin loads the BIN's keymap.
        let mut events = [0; 32];
        events[8..10].copy_from_slice(&1u16.to_le_bytes()); // EV_KEY
        events[10..12].copy_from_slice(&u16::from(code).to_le_bytes());
        events[12..16].copy_from_slice(&i32::from(pressed).to_le_bytes());
        // The zeroed second record is EV_SYN / SYN_REPORT.
        self.keys.write_all(&events)?;
        Ok(())
    }

    pub fn set_vehicle(&mut self, state: Vehicle) -> Result<()> {
        let speed = if state.driving { state.speed } else { 0 };
        let mut wheels = [0; 20];
        wheels[..2].copy_from_slice(&speed.to_le_bytes());
        if self.extended_wheel {
            // WS carries the GD32 raw sample plus one in the upper half of wheel speed.
            wheels[2..4].copy_from_slice(&(speed + 1).to_le_bytes());
        }
        // AE5 (model 25) decodes raw * 0.1 - 30000, then plots that value * 10.
        // Vehicle.power uses 0.1 kW, so each step adds 100 W to the graph.
        let consumption = 300000 + u32::from(state.power) * 100;
        wheels[4..8].copy_from_slice(&consumption.to_le_bytes());
        let mut lamps = [0; 16];
        lamps[4] = u8::from(state.driving) << 6;
        lamps[9] = u8::from(!state.driving);
        lamps[11] = (u8::from(state.left) << 6) | (u8::from(state.right) << 4);
        let mut battery = [0; 16];
        lamps[12] = u8::from(state.beam);
        battery[2] = state.charge;
        self.refresh_range(state, true)?;
        self.report(0x2170_951e, &lamps)?;
        self.report(0x2170_9600, &battery)?;
        self.report(0x2170_7402, &wheels)?;
        self.report_power(state)?;
        Ok(())
    }

    pub fn report_power(&mut self, state: Vehicle) -> Result<()> {
        let mut info3 = [0; 20];
        info3[0] = u8::from(state.driving);
        info3[1] = info3[0];
        info3[2] = state.charge;
        info3[3] = 65;
        info3[6..8].copy_from_slice(&state.power.to_le_bytes());
        // U8 field is signed power percent offset by 100: 0..100 recovery, 100 neutral, 100..200 drive.
        let power_percent = ((u32::from(state.power) + 1) / 2).min(100) as u8;
        info3[8] = 100 + power_percent;
        info3[9..11].copy_from_slice(&650u16.to_le_bytes());
        info3[11..13].copy_from_slice(&720u16.to_le_bytes());
        // Keep current at the 0 A midpoint while isolating the power_100 effect.
        info3[13..15].copy_from_slice(&10000u16.to_le_bytes());
        info3[15..17].copy_from_slice(&0xffffu16.to_le_bytes());
        self.report(0x2170_952d, &info3)
    }

    pub fn refresh_range(&mut self, state: Vehicle, force: bool) -> Result<()> {
        let path = self.link_path().join("battery-config");
        let mut drive = [0; 24];
        drive[4] = if state.driving { 3 } else { 1 };
        if let Some(range) = &mut self.range {
            let updated = range.update(&path, state)?;
            if !updated && !force {
                return Ok(());
            }
            drive[8..12].copy_from_slice(&range.km);
        } else if !force {
            return Ok(());
        }
        self.report(VEHICLE_INFO2, &drive)
    }

    pub fn report(&self, property: u32, payload: &[u8]) -> Result<()> {
        const HEADER: usize = 68;
        let mut report = vec![0; HEADER + payload.len()];
        let length = report.len() as u16;
        report[..2].copy_from_slice(&length.to_le_bytes());
        report[2..4].copy_from_slice(&(length - 4).to_le_bytes());
        // The CFCP byte-vector length lives at offset 48.
        report[16..20].copy_from_slice(&property.to_le_bytes());
        report[48..52].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        report[HEADER..].copy_from_slice(payload);
        self.cfcp
            .send_to(&report, &self.cfcp_path)
            .context("发送 CFCP 车况报文失败")?;
        Ok(())
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        // The relay, its connections and the ARM processes share this private group.
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

pub struct Rig {
    volume: PathBuf,
    _lock: File,
    pub guest: Option<Guest>,
    slot: Option<PathBuf>,
    pub profile: u8,
}

impl Rig {
    pub fn open(volume: PathBuf) -> Result<Self> {
        fs::create_dir_all(&volume)?;
        let volume = volume.canonicalize()?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(volume.join("lock"))?;
        // Keep the exclusive flock until the rig and its guest have shut down.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error()).context("无法独占虚拟台架，可能已打开");
        }
        let mut rig = Self {
            volume,
            _lock: lock,
            guest: None,
            slot: None,
            profile: 2,
        };
        if rig.volume.join("active").try_exists()? {
            rig.slot = Some(rig.active()?);
        }
        Ok(rig)
    }

    fn prepare_slot(&self, image: &Path) -> Result<TempDir> {
        ensure!(image.is_file(), "请选择本地固件文件");
        let dir = Builder::new().prefix("slot-").tempdir_in(&self.volume)?;
        copy_image(File::open(image)?, &mut File::create(dir.path().join("flash.bin"))?)?;
        Ok(dir)
    }

    fn slot_path(&self, tag: &str) -> Result<PathBuf> {
        ensure!(
            tag.strip_prefix("slot-").is_some_and(|id| !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')),
            "虚拟闪存的活动记录无效"
        );
        Ok(self.volume.join(tag))
    }

    fn active(&self) -> Result<PathBuf> {
        let record = fs::read_to_string(self.volume.join("active"))?;
        let tags: Vec<_> = record.split_whitespace().collect();
        // 旧版试跑记录写成 "原厂槽 候选槽 次数"，取其中的候选槽。
        let tag = match tags.as_slice() {
            [current] => *current,
            [_, candidate, _] => *candidate,
            _ => bail!("虚拟闪存的活动记录无效"),
        };
        let slot = self.slot_path(tag)?;
        ensure!(slot.join("flash.bin").is_file(), "活动固件镜像不存在");
        Ok(slot)
    }

    fn save_active(&self, slot: &Path) -> Result<()> {
        let mut marker = NamedTempFile::new_in(&self.volume)?;
        writeln!(marker, "{}", slot.file_name().unwrap().to_string_lossy())?;
        marker.as_file().sync_all()?;
        marker.persist(self.volume.join("active"))?;
        File::open(&self.volume)?.sync_all()?;
        Ok(())
    }

    pub fn key(&mut self, code: u8, pressed: bool) -> Result<()> {
        if let Some(guest) = &mut self.guest {
            guest.key(code, pressed)?;
        }
        Ok(())
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.guest.take();
        Ok(())
    }

    pub fn install(
        &mut self,
        image: Option<&Path>,
        show_boot: impl FnOnce(&Path),
    ) -> Result<String> {
        let current = if self.volume.join("active").try_exists()? {
            Some(self.active()?)
        } else {
            None
        };

        let mut pending = None;
        let slot = if let Some(image) = image {
            let dir = self.prepare_slot(image)?;
            let slot = dir.path().to_owned();
            pending = Some(dir);
            slot
        } else {
            current.clone().context("请先选择本地固件 BIN")?
        };
        let prepared = Guest::prepare(&slot.join("flash.bin"), pending.is_some(), current.as_deref())?;
        if let Some(old) = &current {
            if old != &slot {
                Self::copy_settings(old, &slot)?;
            }
        }
        let was_running = self.guest.is_some();
        self.shutdown()?;
        let old_slot = self.slot.clone().filter(|old| old != &slot);
        match self.boot(prepared, &slot, pending, show_boot) {
            Ok(version) => Ok(version),
            Err(error) => {
                if was_running {
                    if let Some(old) = old_slot {
                        let restore = Guest::prepare(&old.join("flash.bin"), false, None)
                            .and_then(|prepared| {
                                let mut guest = Guest::launch(prepared, &old, self.profile)?;
                                guest.wait_for_frame()?;
                                self.guest = Some(guest);
                                Ok(())
                            });
                        if let Err(restore) = restore {
                            return Err(error.context(format!("恢复原活动镜像失败，{restore:#}")));
                        }
                    }
                }
                Err(error)
            }
        }
    }

    fn copy_settings(old: &Path, slot: &Path) -> Result<()> {
        if old.join("settings").try_exists()? {
            check_command(
                Command::new("cp")
                    .args(["-a", "--"])
                    .arg(old.join("settings"))
                    .arg(slot.join("settings")),
                "复制虚拟设置失败",
            )?;
            // The received update files are transient and should never be carried across slots.
            for name in ["GEMINI_PACK.BIN", "update.zip"] {
                if let Err(error) = fs::remove_file(slot.join("settings/userdata").join(name)) {
                    if error.kind() != io::ErrorKind::NotFound {
                        return Err(error.into());
                    }
                }
            }
        }
        Ok(())
    }

    fn boot(
        &mut self,
        prepared: PreparedImage,
        slot: &Path,
        pending: Option<TempDir>,
        show_boot: impl FnOnce(&Path),
    ) -> Result<String> {
        let mut guest = Guest::launch(prepared, slot, self.profile)?;
        show_boot(&guest._session.path().join("image/boot-logo.mkv"));
        if let Err(error) = guest.wait_for_frame() {
            let log = if pending.is_some() {
                self.volume.join("failed-launcher.log")
            } else {
                guest.log.clone()
            };
            if log != guest.log {
                let _ = fs::copy(&guest.log, &log);
            }
            return Err(anyhow!("{error}，{}", log.display()));
        }
        if let Some(dir) = pending {
            let _ = dir.keep();
        }
        self.save_active(slot)?;
        let version = guest.version.clone();
        self.guest = Some(guest);
        if let Some(old) = self.slot.replace(slot.to_owned()).filter(|old| old != slot) {
            let _ = fs::remove_dir_all(old);
        }
        Ok(version)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.guest.take();
    }
}

#[cfg(test)]
mod guest_log_tests {
    use super::*;

    /// 来宾把同样的字节无限重复时，日志也必须停在 LOG_LIMIT_BYTES 附近，
    /// 不能像 WS.2.38 那次一样涨到 262 GB 把 /vol1 塞满。
    #[test]
    fn runaway_guest_output_stays_within_the_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let log = dir.path().join("launcher.log");
        let (stdout, _stderr) = bounded_guest_log(&log)?;
        let mut writer = File::from(stdout);
        // 远超上限地重复写，模拟 evdev 输入循环刷 EOF 的行为。
        let chunk = b"[Launcher]: Got EOF from the input device.\n".repeat(512);
        let total = LOG_LIMIT_BYTES * 3;
        let mut written = 0u64;
        while written < total {
            writer.write_all(&chunk)?;
            written += chunk.len() as u64;
        }
        drop(writer);
        // 后台线程读完管道即可，给足时间。
        let mut size = 0u64;
        for _ in 0..200 {
            thread::sleep(Duration::from_millis(50));
            size = fs::metadata(&log)?.len();
            if size >= LOG_KEEP_BYTES {
                break;
            }
        }
        ensure!(
            size <= LOG_LIMIT_BYTES,
            "来宾日志未受限：{size} 字节，上限 {LOG_LIMIT_BYTES}"
        );
        ensure!(size > 0, "来宾日志没有写入任何内容");
        Ok(())
    }
}
