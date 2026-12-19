use crate::phone::{self, REQUEST, SLICE};
use anyhow::{ensure, Context, Result};
use serde_json::json;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub enum Action {
    Speed(Option<bool>),
    CardRead,
    CardOpacity(u8),
    CardCount(u8),
    AudioRead,
    Audio(u8, PathBuf),
    Wallpaper(u8, PathBuf),
}

pub const BATTERY_VOLTAGES: [u8; 3] = [48, 60, 72];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatterySetting {
    Factory,
    Custom { volts: u8, ah: u16 },
}

pub fn connect(link: &Path, port: u16) -> Result<UnixStream> {
    let stream = UnixStream::connect(link.join(format!("tcp-{port}")))
        .with_context(|| format!("仪表虚拟网口 {port} 不可达"))?;
    let timeout = Some(Duration::from_secs(10));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    Ok(stream)
}

pub fn battery(link: &Path, setting: Option<BatterySetting>) -> Result<BatterySetting> {
    let action = match setting {
        None => "read".to_owned(),
        Some(BatterySetting::Factory) => "00000".to_owned(),
        Some(BatterySetting::Custom { volts, ah }) => {
            ensure!(BATTERY_VOLTAGES.contains(&volts) && (1..=999).contains(&ah), "电池电压或容量超出范围");
            format!("{volts:02}{ah:03}")
        }
    };
    let mut stream = connect(link, 10086)?;
    write!(stream,
        "POST /zeehomb-display/battery/{action} HTTP/1.1\r\nHost: 192.168.0.1:10086\r\n\
         Origin: https://zhb.xn--fiqz59cpva341l.top\r\nX-Zeehomb-Meter: 1\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.take(1025).read_to_string(&mut response)?;
    ensure!(response.len() <= 1024, "电池设置回执过长");
    let actual = battery_reply(&response)?;
    ensure!(setting.is_none_or(|expected| expected == actual), "仪表回读的电池设置与写入值不一致");
    Ok(actual)
}

fn battery_reply(response: &str) -> Result<BatterySetting> {
    let (header, body) = response.split_once("\r\n\r\n").context("仪表未返回电池设置 HTTP 回执")?;
    ensure!(header.lines().next() == Some("HTTP/1.1 200 OK"), "仪表未接受电池设置请求");
    let fields: Vec<_> = body.trim_end_matches('\n').split(' ').collect();
    let ["AE5I", version, "BATTERY", encoded] = fields.as_slice() else {
        anyhow::bail!("仪表未返回有效的电池设置");
    };
    let valid_version = version.strip_prefix("WS.").and_then(|number| number.split_once('.'))
        .is_some_and(|(major, minor)| [major, minor].iter().all(|part| {
            !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
        }));
    ensure!(valid_version && encoded.len() == 5 && encoded.bytes().all(|byte| byte.is_ascii_digit()),
        "仪表未返回有效的电池设置");
    if *encoded == "00000" {
        return Ok(BatterySetting::Factory);
    }
    let (volts, ah) = encoded.split_at(2);
    let (volts, ah) = (volts.parse()?, ah.parse()?);
    ensure!(BATTERY_VOLTAGES.contains(&volts) && (1..=999).contains(&ah), "仪表返回的电池电压或容量超出范围");
    Ok(BatterySetting::Custom { volts, ah })
}

fn file_bytes(path: &Path, min: usize, max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!((min..=max).contains(&bytes.len()), "文件长度须在 {min}–{max} 字节之间");
    Ok(bytes)
}

fn display(link: &Path, cmd: &str) -> Result<String> {
    let mut stream = connect(link, 10086)?;
    display_request(&mut stream, cmd)
}

/// 等待仪表通过 TCP 10086 回读自身固件版本。
pub fn check_display_version(link: &Path, version: &str) -> Result<()> {
    let mut stream = connect(link, 10086)?;
    let timeout = Some(Duration::from_millis(300));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let response = display_request(&mut stream, "ZHSPD1?\n")?;
    let version_prefix = format!("AE5I {version} ");
    ensure!(matches!(response.strip_prefix(&version_prefix), Some("0" | "1")),
        "10086 未回读仪表固件版本");
    Ok(())
}

fn display_request(stream: &mut UnixStream, cmd: &str) -> Result<String> {
    let mut packet = vec![0xac, 0xed];
    packet.extend(cmd.as_bytes());
    stream.write_all(&packet)?;
    let mut response = String::new();
    stream.take(256).read_to_string(&mut response)?;
    let fields: Vec<_> = response.split_whitespace().collect();
    let valid = match fields.as_slice() {
        ["AE5I", version, "0" | "1"] => cmd.starts_with("ZHSPD1") && version.starts_with("WS."),
        ["AE5I", version, "CARD", opacity, "1" | "2"] => {
            cmd.starts_with("ZHCAR1") && version.starts_with("WS.") && opacity.len() == 3
                && opacity.parse::<u8>().is_ok_and(|value| value <= 100)
        }
        _ => false,
    };
    ensure!(valid, "仪表没有返回有效设置 · {}", response.trim());
    Ok(response.trim().into())
}

fn audio(link: &Path, slot: Option<u8>, bytes: &[u8]) -> Result<String> {
    let action = slot.map_or_else(|| "read".to_owned(), |n| n.to_string());
    let mut stream = connect(link, 10086)?;
    let request = format!(
        "POST /zeehomb-display/audio/{action} HTTP/1.1\r\nHost: 192.168.0.1:10086\r\n\
         Origin: https://zhb.xn--fiqz59cpva341l.top\r\nX-Zeehomb-Meter: 1\r\n\
         Connection: close\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\n\r\n",
        bytes.len()
    );
    let mut packet = request.into_bytes();
    packet.extend(bytes);
    stream.write_all(&packet)?;
    let mut response = String::new();
    stream.take(8192).read_to_string(&mut response)?;
    let (header, body) = response.split_once("\r\n\r\n").context("仪表未返回离线音效 HTTP 回执")?;
    let expected = slot.map_or_else(|| "AUDIO READY".into(), |n| format!("AUDIO QUEUED {n}"));
    ensure!(header.lines().next().is_some_and(|line| line.starts_with("HTTP/1.1 200 "))
        && body.trim() == format!("AE5I WS.2.02 {expected}"),
        "仪表未接受音效请求 · {} {}", header.lines().next().unwrap_or_default(), body.trim());
    Ok(body.trim().to_owned())
}

fn wallpaper(link: &Path, slot: u8, path: &Path) -> Result<String> {
    let name = path.file_name().and_then(|name| name.to_str()).context("ZIP 文件名须为 UTF-8")?;
    ensure!(name.len() <= 255 && !name.contains('\\') && !name.chars().any(char::is_control), "ZIP 文件名无效");
    let bytes = file_bytes(path, 22, 16 * 1024 * 1024)?;
    ensure!(bytes.starts_with(b"PK\x03\x04"), "请选择仪表壁纸 ZIP 包");
    let mut stream = connect(link, phone::PORT)?;
    let metadata = json!({
        "fileName": name, "fileSize": bytes.len(), "md5": format!("{:x}", md5::compute(&bytes)),
        "wallpaperNum": slot.to_string(), "displayWallpaperSet": "1",
    });
    phone::send(&mut stream, REQUEST, 0x10000043, metadata.to_string().as_bytes())?;
    phone::accept(&mut stream, 0x80000043)?;
    for chunk in bytes.chunks(65536) {
        phone::send(&mut stream, SLICE, 0x10000044, chunk)?;
    }
    phone::send(&mut stream, REQUEST, 0x10000045, &[])?;
    phone::accept(&mut stream, 0x80000045)?;
    phone::accept(&mut stream, 0x10000046)?;
    Ok(format!("仪表已通过壁纸校验 · 编号 {slot}"))
}

impl Action {
    pub fn run(self, link: &Path) -> Result<String> {
        match self {
            Self::Speed(value) => display(link, match value { None => "ZHSPD1?\n", Some(false) => "ZHSPD10\n", Some(true) => "ZHSPD11\n" }),
            Self::CardRead => display(link, "ZHCAR1?---\n"),
            Self::CardOpacity(value) => display(link, &format!("ZHCAR1O{value:03}\n")),
            Self::CardCount(value) => display(link, &format!("ZHCAR1C{value:03}\n")),
            Self::AudioRead => audio(link, None, &[]),
            Self::Audio(slot, path) => audio(link, Some(slot), &file_bytes(&path, 4, 200_000)?),
            Self::Wallpaper(slot, path) => wallpaper(link, slot, &path),
        }
    }
}

#[cfg(test)]
#[test]
fn battery_capability_requires_a_valid_reply() -> Result<()> {
    let parse = |body| battery_reply(&format!("HTTP/1.1 200 OK\r\n\r\n{body}\n"));
    assert_eq!(parse("AE5I WS.2.09 BATTERY 00000")?, BatterySetting::Factory);
    assert_eq!(parse("AE5I WS.2.10 BATTERY 72999")?, BatterySetting::Custom { volts: 72, ah: 999 });
    for body in ["AE5I WS.2.07 0", "AE5I WS.2.09 BATTERY 72000", "AE5I WS.2.09 BATTERY 84120",
        "AE5I WS.2.09 BATTERY 72+20", "AE5I WS.2.09 BATTERY 7212", "AE5I WS.x BATTERY 72120"] {
        assert!(parse(body).is_err(), "{body}");
    }
    assert!(battery_reply("HTTP/1.1 404 Not Found\r\n\r\nAE5I WS.2.09 BATTERY 72120\n").is_err());
    Ok(())
}
