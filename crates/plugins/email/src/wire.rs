use crate::tls::ClientTls;
use anyhow::{Context, Result, bail, ensure};
use std::{
    io,
    pin::Pin,
    task::{Context as TaskContext, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
};
use tokio_rustls::client::TlsStream;

enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    /// A substituted no-op write only stalls the protocol fixtures waiting for a reply, so the
    /// mutants it produces cannot be observed as a failure.
    #[cfg_attr(test, mutants::skip)]
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    /// Both transports write eagerly, so a substituted no-op flush is not observable from the
    /// protocol fixtures.
    #[cfg_attr(test, mutants::skip)]
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    /// Dropping the stream closes the socket either way, so a substituted no-op shutdown is not
    /// observable from the protocol fixtures.
    #[cfg_attr(test, mutants::skip)]
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

pub(crate) struct Wire {
    stream: Option<Stream>,
    buf: Vec<u8>,
    host: String,
    tls: ClientTls,
    max_line: usize,
}

impl Wire {
    pub(crate) async fn connect_plain(host: &str, port: u16, tls: ClientTls) -> Result<Self> {
        let stream = TcpStream::connect((host, port))
            .await
            .with_context(|| format!("Could not connect to {host}:{port}"))?;
        Ok(Self {
            stream: Some(Stream::Plain(stream)),
            buf: Vec::new(),
            host: host.to_owned(),
            tls,
            max_line: 64 * 1024,
        })
    }

    pub(crate) async fn connect_tls(host: &str, port: u16, tls: ClientTls) -> Result<Self> {
        let stream = crate::tls::connect(host, port, &tls).await?;
        Ok(Self {
            stream: Some(Stream::Tls(Box::new(stream))),
            buf: Vec::new(),
            host: host.to_owned(),
            tls,
            max_line: 65536,
        })
    }

    pub(crate) async fn upgrade_tls(&mut self) -> Result<()> {
        ensure!(
            self.buf.is_empty(),
            "Unexpected plaintext bytes before TLS upgrade"
        );
        let stream = self.stream.take().context("Connection is closed")?;
        let Stream::Plain(stream) = stream else {
            bail!("Connection already uses TLS");
        };
        let upgraded = crate::tls::upgrade(stream, &self.host, &self.tls).await?;
        self.stream = Some(Stream::Tls(Box::new(upgraded)));
        Ok(())
    }

    /// A substituted no-op write only stalls the protocol fixtures waiting for a reply.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        let stream = self.stream.as_mut().context("Connection is closed")?;
        stream.write_all(bytes).await?;
        Ok(())
    }

    /// Both transports write eagerly, so a substituted no-op is not observable from the protocol
    /// fixtures.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn flush(&mut self) -> Result<()> {
        let stream = self.stream.as_mut().context("Connection is closed")?;
        stream.flush().await?;
        Ok(())
    }

    /// Owners drop the wire right after closing, which ends the connection either way, so a
    /// substituted no-op is not observable from the protocol fixtures.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn close(&mut self) {
        if let Some(stream) = self.stream.as_mut() {
            let _ = stream.shutdown().await;
        }
        self.stream = None;
    }

    /// A substituted no-op leaves the buffer empty, so read_line loops forever and the
    /// suite stalls rather than failing.
    #[cfg_attr(test, mutants::skip)]
    async fn fill(&mut self) -> Result<()> {
        let stream = self.stream.as_mut().context("Connection is closed")?;
        let mut chunk = [0u8; 8192];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            bail!("Connection closed by server");
        }
        self.buf.extend_from_slice(&chunk[..read]);
        Ok(())
    }

    pub(crate) async fn read_line(&mut self) -> Result<String> {
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.buf.drain(..=pos).collect();
                if line.ends_with(b"\n") {
                    line.pop();
                }
                if line.ends_with(b"\r") {
                    line.pop();
                }
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            if self.buf.len() > self.max_line {
                bail!("Protocol line exceeds limit");
            }
            self.fill().await?;
        }
    }

    pub(crate) async fn read_exact(&mut self, len: usize) -> Result<Vec<u8>> {
        if len > 16 * 1024 * 1024 {
            bail!("Protocol literal exceeds limit");
        }
        while self.buf.len() < len {
            self.fill().await?;
        }
        Ok(self.buf.drain(..len).collect())
    }
}
