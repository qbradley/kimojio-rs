use std::future::{pending, poll_fn};
use std::mem::MaybeUninit;
use std::rc::{Rc, Weak};
use std::task::Poll;
use std::{any, io, net};

use kimojio::operations::{self, RecvFlags, SendFlags};
use ntex_bytes::{BufMut, BytePage, BytePages, BytesMut};
use ntex_io::{Handle, IoContext, IoStream, IoTaskStatus, Readiness, types};
use ntex_util::future::{Either, select};
use rustix::io_uring::{MsgHdr, iovec};
use socket2::Socket;

const MAX_SEND_PAGES: usize = 16;
const MAX_GATHER_BYTES: usize = 64 * 1024;

pub(crate) struct Stream {
    socket: Option<Socket>,
    peer: Option<net::SocketAddr>,
    prepared: bool,
}

impl Stream {
    pub(crate) fn new(socket: Socket, peer: Option<net::SocketAddr>, prepared: bool) -> Self {
        Self {
            socket: Some(socket),
            peer,
            prepared,
        }
    }

    fn socket(&self) -> &Socket {
        self.socket.as_ref().unwrap()
    }

    fn close(&self, state: Readiness) -> io::Result<()> {
        let socket = self.socket();
        if state == Readiness::Terminate {
            let _ = socket.set_linger(Some(std::time::Duration::ZERO));
        } else {
            // Discard unread input so closing does not reset a response already sent.
            let mut input = [MaybeUninit::uninit(); 4096];
            for _ in 0..16 {
                match socket.recv_with_flags(&mut input, libc::MSG_DONTWAIT) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            match socket.shutdown(net::Shutdown::Both) {
                Err(error) if error.kind() == io::ErrorKind::NotConnected => {}
                result => return result,
            }
        }
        Ok(())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.prepared
            && self
                .socket()
                .linger()
                .is_ok_and(|t| t.is_some_and(|t| !t.is_zero()))
        {
            let socket = self.socket.take().unwrap();
            ntex_rt::spawn_blocking(move || drop(socket)).detach();
        }
    }
}

impl IoStream for Stream {
    fn start(self, ctx: IoContext) -> Box<dyn Handle> {
        let stream = Rc::new(self);
        let handle = StreamHandle(Rc::downgrade(&stream));
        ntex_rt::rt::spawn_detached(async move {
            // The writer knows when all output has drained. The reader can
            // remain parked during graceful shutdown.
            let reader = async {
                read(stream.socket(), &ctx).await;
                pending::<std::convert::Infallible>().await
            };
            let closing = match select(write(&stream, &ctx), reader).await {
                Either::Left(closing) => closing,
                Either::Right(never) => match never {},
            };
            let result = stream.close(closing);
            drop(stream);
            ctx.stopped(result.err());
        });
        Box::new(handle)
    }
}

struct StreamHandle(Weak<Stream>);

impl Handle for StreamHandle {
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<types::PeerAddr>() {
            let stream = self.0.upgrade()?;
            let peer = stream
                .peer
                .or_else(|| stream.socket().peer_addr().ok()?.as_socket())?;
            return Some(Box::new(types::PeerAddr(peer)));
        }
        None
    }
}

struct ReadBuffer<'a> {
    ctx: &'a IoContext,
    bytes: Option<BytesMut>,
}

impl Drop for ReadBuffer<'_> {
    fn drop(&mut self) {
        if let Some(bytes) = self.bytes.take() {
            self.ctx.release_read_buf(bytes, Poll::Pending);
        }
    }
}

async fn read(socket: &Socket, ctx: &IoContext) {
    while poll_fn(|cx| ctx.poll_read_ready(cx)).await == Readiness::Ready {
        let mut buf = ReadBuffer {
            ctx,
            bytes: Some(ctx.take_read_buf()),
        };
        let bytes = buf.bytes.as_mut().unwrap();
        // SAFETY: The task keeps the socket and buffer alive through
        // completion or cancellation and only writes to the spare capacity.
        let op = unsafe {
            operations::recv_uninit(
                socket,
                bytes.chunk_mut().as_uninit_slice_mut(),
                RecvFlags::empty(),
            )
        };
        let closing = poll_fn(|cx| match ctx.poll_read_ready(cx) {
            Poll::Ready(Readiness::Close | Readiness::Terminate) => Poll::Ready(()),
            _ => Poll::Pending,
        });
        let Either::Left(result) = select(op, closing).await else {
            return;
        };
        if let Ok(n) = result {
            // SAFETY: The receive initialized the first `n` bytes of the spare capacity.
            unsafe { bytes.advance_mut(n) };
        }
        if ctx.release_read_buf(
            buf.bytes.take().unwrap(),
            Poll::Ready(result.map_err(Into::into)),
        ) == IoTaskStatus::Stop
        {
            return;
        }
    }
}

async fn write(stream: &Stream, ctx: &IoContext) -> Readiness {
    let mut tail = Vec::new();
    loop {
        match poll_fn(|cx| ctx.poll_write_ready(cx)).await {
            Readiness::Ready => {
                if let Some((first, len)) =
                    ctx.with_write_dst(|out| take_send_batch(out, &mut tail))
                {
                    let op = send_pages(stream.socket(), &first, &tail);
                    let closing = poll_fn(|cx| match ctx.poll_write_ready(cx) {
                        Poll::Ready(state @ (Readiness::Close | Readiness::Terminate)) => {
                            Poll::Ready(state)
                        }
                        _ => Poll::Pending,
                    });
                    let result = match select(op, closing).await {
                        Either::Left(Ok(0)) => Err(io::ErrorKind::WriteZero.into()),
                        Either::Left(result) => result.map_err(Into::into),
                        Either::Right(state) => return state,
                    };
                    if let Ok(n) = result
                        && n < len
                    {
                        // Return unsent pages before accounting for the bytes sent.
                        ctx.with_write_dst(|out| restore_unsent(out, first, &mut tail, len - n));
                    } else {
                        tail.clear();
                    }
                    ctx.update_write_status(result);
                } else {
                    ctx.update_write_status(Ok(0));
                }
            }
            closing => return closing,
        }
    }
}

fn take_send_batch(out: &mut BytePages, tail: &mut Vec<BytePage>) -> Option<(BytePage, usize)> {
    let first = out.take()?;
    let mut len = first.len();
    while tail.len() + 1 < MAX_SEND_PAGES && len < MAX_GATHER_BYTES {
        let Some(page) = out.take() else { break };
        if page.len() > MAX_GATHER_BYTES - len {
            out.prepend(page);
            break;
        }
        len += page.len();
        tail.push(page);
    }
    Some((first, len))
}

fn restore_unsent(out: &mut BytePages, first: BytePage, tail: &mut Vec<BytePage>, mut len: usize) {
    for mut page in tail.drain(..).rev().chain(std::iter::once(first)) {
        if len == 0 {
            break;
        }
        let keep = len.min(page.len());
        if keep < page.len() {
            page.advance_to(page.len() - keep);
        }
        len -= keep;
        out.prepend(page);
    }
}

async fn send_pages(
    socket: &Socket,
    first: &BytePage,
    tail: &[BytePage],
) -> Result<usize, kimojio::Errno> {
    if tail.is_empty() {
        return operations::send(socket, first, SendFlags::NOSIGNAL, None).await;
    }

    let mut iovs = [const {
        iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        }
    }; MAX_SEND_PAGES];
    let iovs = &mut iovs[..tail.len() + 1];
    for (iov, page) in iovs.iter_mut().zip(std::iter::once(first).chain(tail)) {
        let bytes = page.as_ref();
        iov.iov_base = bytes.as_ptr().cast_mut().cast();
        iov.iov_len = bytes.len();
    }
    send_iovecs(socket, iovs).await
}

async fn send_iovecs(socket: &Socket, iovs: &mut [iovec]) -> Result<usize, kimojio::Errno> {
    // Keep the descriptor array borrowed while the kernel can read this header.
    let mut msg = MsgHdr {
        msg_name: std::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: iovs.as_mut_ptr(),
        msg_iovlen: iovs.len(),
        msg_control: std::ptr::null_mut(),
        msg_controllen: 0,
        msg_flags: operations::RecvFlags::empty(),
    };
    operations::sendmsg(socket, &mut msg, SendFlags::NOSIGNAL, None).await
}
