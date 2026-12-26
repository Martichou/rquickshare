use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

#[cfg(all(feature = "experimental", target_os = "linux"))]
use super::BluetoothSocket;

/// A connection to another device. The frames are the same on each.
#[derive(Debug)]
pub enum Socket {
    Tcp(TcpStream),
    #[cfg(all(feature = "experimental", target_os = "linux"))]
    Bluetooth(BluetoothSocket),
}

impl Socket {
    /// Waits for data, and leaves it there.
    pub async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.peek(buf).await,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            Self::Bluetooth(socket) => socket.stream.peek(buf).await,
        }
    }

    pub fn is_bluetooth(&self) -> bool {
        !matches!(self, Self::Tcp(_))
    }
}

impl From<TcpStream> for Socket {
    fn from(stream: TcpStream) -> Self {
        Self::Tcp(stream)
    }
}

macro_rules! each {
    ($self:ident, $stream:ident => $call:expr) => {
        match $self.get_mut() {
            Self::Tcp($stream) => $call,
            #[cfg(all(feature = "experimental", target_os = "linux"))]
            Self::Bluetooth(BluetoothSocket {
                stream: $stream, ..
            }) => $call,
        }
    };
}

impl AsyncRead for Socket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        each!(self, stream => Pin::new(stream).poll_read(cx, buf))
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        each!(self, stream => Pin::new(stream).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self, stream => Pin::new(stream).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self, stream => Pin::new(stream).poll_shutdown(cx))
    }
}
