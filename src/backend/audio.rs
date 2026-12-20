//! LFM2.5 Audio's engine cannot open a private socket. It listens on a loopback port that any
//! program on this computer can take first, so nothing is sent on a connection until the kernel
//! says that the engine's own process accepted it.
use super::peer;
use anyhow::{Context, Result, ensure};
use http_body_util::{BodyExt, Full};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    client::conn::http1,
    header::{CONTENT_TYPE, HOST},
};
use hyper_util::rt::TokioIo;
use std::{
    io::{self, Read},
    net::{SocketAddr, SocketAddrV4},
    process::Child,
    sync::{Mutex, Weak},
    time::Duration,
};
use tokio::{
    net::TcpStream,
    runtime::Runtime,
    time::{sleep, timeout},
};

/// How long the engine may take to accept a request's connection.
const ACCEPT: Duration = Duration::from_secs(5);
/// How long the engine may stay silent, before its reply and in the middle of it.
const SILENCE: Duration = Duration::from_secs(120);

/// Outlives no engine: a request after the engine has stopped fails.
#[derive(Clone)]
pub struct AudioChannel {
    pub(super) address: SocketAddrV4,
    pub(super) child: Weak<Mutex<Child>>,
}

impl AudioChannel {
    /// Connects, then waits until the engine has accepted the connection. Callers limit the wait.
    async fn connect(&self) -> Result<TcpStream> {
        let stream = TcpStream::connect(self.address).await?;
        let SocketAddr::V4(client) = stream.local_addr()? else {
            unreachable!("An IPv4 connection has an IPv4 address")
        };
        // A port that nobody listens on can be given to our own end.
        ensure!(client != self.address, "Liquid backend is not listening");
        stream.set_nodelay(true)?;
        loop {
            let child = self.child.upgrade().context("Liquid backend has stopped")?;
            let held = {
                let mut child = child.lock().unwrap();
                // Its PID can be reused only after it is reaped.
                ensure!(child.try_wait()?.is_none(), "Liquid backend has exited");
                peer::holds(child.id(), self.address, client)?
            };
            drop(child);
            if held {
                return Ok(stream);
            }
            sleep(Duration::from_millis(5)).await;
        }
    }

    async fn send(
        &self,
        stream: TcpStream,
        request: hyper::http::request::Builder,
        body: String,
    ) -> Result<Response<Incoming>> {
        let (mut client, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(connection);
        let request = request
            .header(HOST, self.address.to_string())
            .body(Full::new(Bytes::from(body)))?;
        Ok(client.send_request(request).await?)
    }

    /// The engine listens only once it has loaded, and has no /health route.
    pub(super) fn ready(&self) -> bool {
        let probe = async {
            let stream = self.connect().await?;
            self.send(stream, Request::get("/health"), String::new())
                .await
        };
        let response = super::Channel::runtime().map(|runtime| {
            runtime.block_on(async { timeout(Duration::from_secs(1), probe).await })
        });
        matches!(response, Ok(Ok(Ok(response)))
            if response.status().is_success() || response.status() == StatusCode::NOT_FOUND)
    }

    #[cfg(test)]
    pub fn address(&self) -> SocketAddrV4 {
        self.address
    }

    pub fn post(&self, path: &str, body: String) -> Result<Response<Reply>> {
        let runtime = super::Channel::runtime()?;
        let response = runtime.block_on(async {
            let stream = timeout(ACCEPT, self.connect())
                .await
                .context("The Liquid Audio engine did not accept the connection")??;
            let request = Request::post(path).header(CONTENT_TYPE, "application/json");
            timeout(SILENCE, self.send(stream, request, body)).await?
        })?;
        Ok(response.map(|body| Reply {
            runtime,
            body,
            chunk: Bytes::new(),
        }))
    }
}

/// The body of a response, as it arrives.
pub struct Reply {
    runtime: Runtime,
    body: Incoming,
    chunk: Bytes,
}

impl Read for Reply {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            let frame = async { timeout(SILENCE, self.body.frame()).await };
            let Some(frame) = self.runtime.block_on(frame)? else {
                return Ok(0);
            };
            if let Ok(data) = frame.map_err(io::Error::other)?.into_data() {
                self.chunk = data;
            }
        }
        let count = buffer.len().min(self.chunk.len());
        buffer[..count].copy_from_slice(&self.chunk.split_to(count));
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        net::TcpListener,
        process::Command,
        sync::{Arc, mpsc},
        thread,
    };

    /// The engine runs, but another program has its port.
    #[test]
    fn neither_a_probe_nor_speech_goes_to_another_process() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let child = Arc::new(Mutex::new(child));
        let channel = AudioChannel {
            address,
            child: Arc::downgrade(&child),
        };
        let (received, bytes) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut data = Vec::new();
                let _ = stream.unwrap().read_to_end(&mut data);
                if received.send(data).is_err() {
                    break;
                }
            }
        });
        assert!(!channel.ready());
        let error = channel.post("/", "speech".into()).err().unwrap();
        assert!(error.to_string().contains("did not accept"), "{error:#}");
        for _ in 0..2 {
            let data = bytes.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(data.is_empty(), "{data:?}");
        }

        child.lock().unwrap().kill().unwrap();
        child.lock().unwrap().wait().unwrap();
        let error = channel.post("/", "speech".into()).err().unwrap();
        assert!(error.to_string().contains("has exited"), "{error:#}");
        let data = bytes.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(data.is_empty(), "{data:?}");
    }
}
