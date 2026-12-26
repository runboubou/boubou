use super::*;
use boubou_runtime::{models::catalog::Speech, tts::SpeechError};

// A live WAV has no final size. Its HTTP chunk terminator is the receipt.
fn wave(bytes: Option<usize>) -> [u8; 44] {
    let mut header =
        *b"RIFF....WAVEfmt \x10\0\0\0\x01\0\x01\0\xc0\x5d\0\0\x80\xbb\0\0\x02\0\x10\0data....";
    header[4..8].copy_from_slice(&bytes.map_or(u32::MAX, |n| n as u32 + 36).to_le_bytes());
    header[40..].copy_from_slice(&bytes.map_or(u32::MAX, |n| n as u32).to_le_bytes());
    header
}

fn chunk(client: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    write!(client, "{:x}\r\n", bytes.len())?;
    client.write_all(bytes)?;
    client.write_all(b"\r\n")?;
    client.flush()
}

impl Request<'_, '_> {
    pub(super) fn native_speech(
        &self,
        client: &mut impl Stream,
        binding: &'static Speech,
        text: &str,
        wav: bool,
        streaming: bool,
    ) -> Result<()> {
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(client, self.cors, false);
        };
        let client = RefCell::new(client);
        let check = |stop| {
            crate::check_cancel(stop)?;
            // Read through TLS as well as TCP. This service accepts one request per connection.
            self.socket.set_nonblocking(true)?;
            let connected = matches!(
                receive(&mut *client.borrow_mut(), &mut [0; 256]),
                Ok(Some(_))
            );
            self.socket.set_nonblocking(false)?;
            ensure!(connected, boubou_runtime::Cancelled);
            Ok(())
        };
        let mut started = false;
        let transfer = (|| -> Result<()> {
            let mut reading = self
                .runtime
                .speak(binding, text, &|| check(&self.desk.closing))?;
            let mut buffered = Vec::new();
            let head = |client: &mut dyn Write| -> io::Result<()> {
                let format = if wav { "wav" } else { "pcm" };
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/{format}\r\n\
                     Cache-Control: no-store\r\n{}Boubou-Backend: {}\r\n\
                     Boubou-Voice: {}\r\nConnection: close\r\n",
                    self.cors, binding.backend, binding.voice,
                )
            };
            while let Some(frame) = reading.next_pcm(&|| check(&self.desk.cancelled))? {
                if streaming {
                    let mut client = client.borrow_mut();
                    if !started {
                        started = true;
                        head(&mut *client)?;
                        client.write_all(b"Transfer-Encoding: chunked\r\n\r\n")?;
                        if wav {
                            chunk(&mut *client, &wave(None))?;
                        }
                    }
                    chunk(&mut *client, frame)?;
                } else {
                    buffered.extend_from_slice(frame);
                }
            }
            let mut client = client.borrow_mut();
            if streaming {
                chunk(&mut *client, &[])?;
            } else {
                started = true;
                head(&mut *client)?;
                let size = buffered.len();
                let length = size + if wav { 44 } else { 0 };
                write!(client, "Content-Length: {length}\r\n\r\n")?;
                if wav {
                    client.write_all(&wave(Some(size)))?;
                }
                client.write_all(&buffered)?;
                client.flush()?;
            }
            Ok(())
        })();
        let Err(error) = transfer else { return Ok(()) };
        // Once committed, closing without the final chunk signals truncation.
        if started || (error.is::<boubou_runtime::Cancelled>() && !self.desk.closing()) {
            return Ok(());
        }
        let client = client.into_inner();
        let (status, code) = match error.downcast_ref::<SpeechError>() {
            Some(SpeechError::InvalidInput) => {
                return self.bad(client, "input", &error.to_string());
            }
            Some(SpeechError::MissingFiles) => ("503 Service Unavailable", "missing_files"),
            Some(SpeechError::Timeout) => ("504 Gateway Timeout", "runner_timeout"),
            Some(SpeechError::Failed) => ("500 Internal Server Error", "inference_failed"),
            None => return self.failure(client, error),
        };
        self.send(
            client,
            status,
            json!({"error": {
                "message": error.to_string(), "type": "server_error", "code": code, "param": null
            }}),
        )
    }
}
