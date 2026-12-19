use anyhow::{bail, ensure, Result};
use serde_json::Value;
use std::io::{Read, Write};

pub const PORT: u16 = 10950;
pub const SLICE: u8 = 0;
pub const REQUEST: u8 = 1;
pub const ACK: u8 = 2;

pub fn send(stream: &mut impl Write, control: u8, command: u32, body: &[u8]) -> Result<()> {
    ensure!(body.len() <= 65536, "手机协议分片过大");
    let mut frame = Vec::with_capacity(10 + body.len());
    frame.extend([1, control]);
    frame.extend(command.to_be_bytes());
    frame.extend((body.len() as u32).to_be_bytes());
    frame.extend(body);
    stream.write_all(&frame)?;
    Ok(())
}

pub fn read(stream: &mut impl Read) -> Result<(u8, u32, Vec<u8>)> {
    let mut header = [0; 10];
    stream.read_exact(&mut header)?;
    let command = u32::from_be_bytes(header[2..6].try_into().unwrap());
    let size = u32::from_be_bytes(header[6..10].try_into().unwrap()) as usize;
    ensure!(header[0] == 1 && header[1] <= ACK && size <= 65536, "手机协议帧头无效");
    let mut body = vec![0; size];
    stream.read_exact(&mut body)?;
    Ok((header[1], command, body))
}

pub fn accept(stream: &mut impl Read, command: u32) -> Result<Value> {
    let (control, received, body) = read(stream)?;
    if control != ACK || received != command {
        bail!("仪表回执不符合协议，命令 0x{received:08x}，预期 0x{command:08x}");
    }
    let value: Value = serde_json::from_slice(&body)?;
    ensure!(value["code"] == "1", "仪表拒绝命令 0x{command:08x} · {value}");
    Ok(value)
}
