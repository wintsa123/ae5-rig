use crate::rig::{copy_image, runtime, MAX_IMAGE};
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::fs::File;
use std::io::{self, Read};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

pub fn download_local(image: &Path) -> Result<NamedTempFile> {
    ensure!(image.is_file(), "请选择本地固件文件");
    let input = File::open(image)?;
    let size = input.metadata()?.len();
    ensure!(size > 0 && size <= MAX_IMAGE, "固件文件为空或超过 160 MiB");
    let mut temp = NamedTempFile::new_in(runtime())?;
    let route = format!(
        "/{}/firmware.bin",
        temp.path().file_name().unwrap().to_string_lossy()
    );
    let server = tiny_http::Server::http("127.0.0.1:0")
        .map_err(|error| anyhow!("无法创建本机下载接口，{error}"))?;
    let url = format!("http://{}{route}", server.server_addr());
    thread::scope(|scope| -> Result<()> {
        let receiver = scope.spawn(|| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(10);
            while let Some(request) =
                server.recv_timeout(deadline.saturating_duration_since(Instant::now()))?
            {
                if request.method() == &tiny_http::Method::Get && request.url() == route {
                    let content_type =
                        tiny_http::Header::from_bytes("Content-Type", "application/octet-stream")
                            .unwrap();
                    request.respond(tiny_http::Response::new(
                        200.into(),
                        vec![content_type],
                        input.take(size),
                        Some(size as usize),
                        None,
                    ))?;
                    return Ok(());
                }
                request.respond(tiny_http::Response::empty(404))?;
                if Instant::now() >= deadline {
                    break;
                }
            }
            bail!("本机 HTTP 下载请求超时")
        });
        let client: ureq::Agent = ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(15)))
            .build()
            .into();
        let mut response = client.get(&url).call().context("本机 HTTP 下载失败")?;
        ensure!(
            copy_image(response.body_mut().as_reader(), temp.as_file_mut())? == size,
            "本机 HTTP 下载不完整"
        );
        receiver
            .join()
            .map_err(|_| anyhow!("本机 HTTP 接口退出"))??;
        Ok(())
    })?;
    Ok(temp)
}

pub struct OtaServer {
    stop: Arc<AtomicBool>,
    active: Arc<Mutex<Option<(TcpStream, std::os::unix::net::UnixStream)>>>,
    worker: Option<JoinHandle<()>>,
    pub address: std::net::SocketAddr,
}

impl OtaServer {
    pub fn start(
        port: u16,
        endpoint: Arc<Mutex<Option<PathBuf>>>,
        notify: impl Fn(String) + Send + 'static,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let active = Arc::new(Mutex::new(None));
        let stop_worker = stop.clone();
        let active_worker = active.clone();
        let worker = thread::spawn(move || {
            // 仪表的 P2P 与 10086 服务由台架直接提供，这里只做转发。
            while !stop_worker.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let result = (|| -> Result<()> {
                            let mut active = active_worker.lock().unwrap();
                            if stop_worker.load(Ordering::Relaxed) {
                                return Ok(());
                            }
                            // The virtual board disconnects while U-Boot owns the flash.
                            let Some(link) = endpoint.lock().unwrap().clone() else { return Ok(()) };
                            let guest = crate::media::connect(&link, crate::phone::PORT)?;
                            // The guest owns every protocol reply. A long verification may send no data.
                            let timeout = Some(Duration::from_secs(600));
                            guest.set_read_timeout(timeout)?;
                            stream.set_read_timeout(timeout)?;
                            stream.set_write_timeout(timeout)?;
                            *active = Some((stream.try_clone()?, guest.try_clone()?));
                            drop(active);
                            let (mut from_phone, mut to_phone) = (stream.try_clone()?, stream);
                            let (mut to_guest, mut from_guest) = (guest.try_clone()?, guest);
                            thread::scope(|scope| {
                                let send = scope.spawn(|| {
                                    let result = io::copy(&mut from_phone, &mut to_guest);
                                    let _ = to_guest.shutdown(Shutdown::Write);
                                    result
                                });
                                let result = io::copy(&mut from_guest, &mut to_phone);
                                let _ = to_phone.shutdown(Shutdown::Both);
                                let _ = send.join();
                                result
                            })?;
                            Ok(())
                        })();
                        *active_worker.lock().unwrap() = None;
                        if let Err(error) = result {
                            if !stop_worker.load(Ordering::Relaxed) {
                                notify(format!("仪表网络连接结束 · {error}"));
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(error) => {
                        notify(format!("OTA 接收中断 · {error}"));
                        break;
                    }
                }
            }
        });
        Ok(Self { stop, active, worker: Some(worker), address })
    }
}

impl Drop for OtaServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some((phone, guest)) = self.active.lock().unwrap().as_ref() {
            let _ = phone.shutdown(Shutdown::Both);
            let _ = guest.shutdown(Shutdown::Both);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
