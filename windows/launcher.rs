#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
use std::env;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

fn configure(command: &mut Command, image: Option<&Path>, inherited: &OsStr) {
    command.args([
        "-d",
        "Debian",
        "--cd",
        "~",
        "--exec",
        "bash",
        "./ae5-rig/simulator/run",
    ]);
    command.env_remove("AE5_INPUT");
    if let Some(path) = image {
        // WSL translates the Windows path before Bash starts. Never interpolate it in shell code.
        let mut variables = std::ffi::OsString::from("AE5_INPUT/p");
        if !inherited.is_empty() {
            variables.push(":");
            variables.push(inherited);
        }
        command.env("WSLENV", variables).env("AE5_INPUT", path);
    }
}

#[cfg(windows)]
fn launch() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;

    let mut args = env::args_os().skip(1);
    let image = args.next().map(PathBuf::from);
    if args.next().is_some() {
        return Err("一次只能拖入一个固件 BIN。".into());
    }
    if let Some(path) = &image {
        if !path.is_file() {
            return Err(format!("找不到固件文件\n{}", path.display()));
        }
    }
    let image = image
        .map(std::path::absolute)
        .transpose()
        .map_err(|e| e.to_string())?;
    let root = env::var_os("SystemRoot").ok_or("找不到 Windows 系统目录")?;
    let mut command = Command::new(PathBuf::from(root).join(r"System32\wsl.exe"));
    configure(
        &mut command,
        image.as_deref(),
        &env::var_os("WSLENV").unwrap_or_default(),
    );
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    let status = command
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("无法启动 WSL 2，请检查 Windows 的 WSL 安装。\n{e}"))?;
    if !status.success() {
        return Err(format!(
            "台架启动或运行失败（{status}）。\n请检查 WSL 2、Debian 和 WSLg。\n\
             在 Debian 终端运行以下命令可查看详细错误：\ncd ~/ae5-rig && ./simulator/run\n\
             首次使用请先执行 ./tools/setup-runtime.sh。"
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn main() {
    use std::ptr;
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            owner: *mut std::ffi::c_void,
            text: *const u16,
            title: *const u16,
            flags: u32,
        ) -> i32;
    }
    if let Err(error) = launch() {
        let title: Vec<u16> = "AE5i 仪表台架\0".encode_utf16().collect();
        let message: Vec<u16> = error.encode_utf16().chain([0]).collect();
        // Both buffers are NUL-terminated and live until the dialog closes.
        unsafe {
            MessageBoxW(ptr::null_mut(), message.as_ptr(), title.as_ptr(), 0x10);
        }
        std::process::exit(1);
    }
}

#[test]
fn file_path_is_data_and_existing_wsl_variables_survive() {
    let path = std::path::Path::new(r"C:\仪表 测试\A&B (37).BIN");
    let mut command = std::process::Command::new("wsl.exe");
    configure(&mut command, Some(path), std::ffi::OsStr::new("OTHER/u"));
    let variables: std::collections::HashMap<_, _> = command.get_envs().collect();
    assert_eq!(variables[OsStr::new("AE5_INPUT")], Some(path.as_os_str()));
    assert_eq!(
        variables[OsStr::new("WSLENV")],
        Some(OsStr::new("AE5_INPUT/p:OTHER/u"))
    );
    assert_eq!(
        command.get_args().last().unwrap(),
        "./ae5-rig/simulator/run"
    );
    assert!(!command.get_args().any(|v| v == path));
}

#[test]
fn plain_launch_clears_old_image() {
    let mut command = Command::new("wsl.exe");
    configure(&mut command, None, OsStr::new(""));
    assert!(command
        .get_envs()
        .any(|(key, value)| key == "AE5_INPUT" && value.is_none()));
}
