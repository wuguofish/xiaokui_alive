use std::future::Future;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{sleep, Duration, Sleep};
use uds_windows::UnixStream as Socket;

type Retry = Option<Pin<Box<Sleep>>>;

pub(super) struct UnixStream {
    socket: Socket,
    read_retry: Retry,
    write_retry: Retry,
}

impl UnixStream {
    pub(super) async fn connect(path: &Path) -> io::Result<Self> {
        // Only connect is blocking. Return its worker to Tokio's pool once connected.
        let path = path.to_owned();
        let socket = tokio::task::spawn_blocking(move || Socket::connect(path)).await??;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            read_retry: None,
            write_retry: None,
        })
    }
}

// A WouldBlock arms a Tokio timer for this direction. The waiting task yields
// between attempts. An idle reader therefore wakes periodically, and newly
// available data or write capacity may wait one retry interval plus scheduling.
fn poll_io<T>(
    retry: &mut Retry,
    cx: &mut Context<'_>,
    mut attempt: impl FnMut() -> io::Result<T>,
) -> Poll<io::Result<T>> {
    loop {
        if let Some(timer) = retry {
            ready!(timer.as_mut().poll(cx));
            *retry = None;
        }
        match attempt() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                *retry = Some(Box::pin(sleep(Duration::from_millis(25))));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return Poll::Ready(result),
        }
    }
}

impl AsyncRead for UnixStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let stream = self.get_mut();
        if buf.remaining() > 0 {
            let size = ready!(poll_io(&mut stream.read_retry, cx, || {
                stream.socket.read(buf.initialize_unfilled())
            }))?;
            buf.advance(size);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for UnixStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let stream = self.get_mut();
        poll_io(&mut stream.write_retry, cx, || stream.socket.write(buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.socket.flush())
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.socket.shutdown(Shutdown::Write))
    }
}
