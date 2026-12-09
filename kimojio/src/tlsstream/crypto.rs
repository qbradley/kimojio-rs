// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::{
    cell::{RefCell, UnsafeCell},
    num::NonZeroUsize,
    os::fd::AsRawFd,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    rc::Rc,
    sync::mpsc,
};

use kimojio_tls::Response;
use rustix::event::{EventfdFlags, eventfd};
use rustix::net::{SendFlags, send};
use rustix_uring::{opcode, types};

use super::{TlsStream, handle_tls_error, try_read, try_write};
use crate::{
    AsyncStreamRead, AsyncStreamWrite, CompletionResources, Errno, OwnedFd,
    io_type::IOType,
    operations,
    ring_future::UsizeFuture,
    runtime::cohort::{self, Placement},
    try_clone_owned_fd,
};
use kimojio_tls::TlsServer;
use std::time::Instant;

mod split;
pub use split::{TlsOffloadReadStream, TlsOffloadWriteStream};

/// Selects which TLS record jobs to offload to Rayon.
///
/// A byte limit applies to each job, not to the full transfer.
/// The job estimate cannot exceed the remaining plaintext length. For reads,
/// the estimate also depends on buffered ciphertext and plaintext. For writes,
/// it also depends on the space available for ciphertext.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsOffloadPolicy {
    /// Run all TLS record processing on the Kimojio thread.
    Never,
    /// Offload every record job in a nonempty transfer.
    Always,
    /// Offload jobs at or above the specified byte limit, even on a lone connection.
    MinBytes(NonZeroUsize),
    /// Let the event loop place jobs at or above the specified byte limit.
    ///
    /// The event loop collects eligible jobs while it polls ready tasks. If the
    /// loop has no other work to service, it dispatches the other jobs first
    /// and keeps one job on the Kimojio thread. Otherwise it dispatches all jobs.
    /// Jobs below the limit do not wait for this decision.
    ConcurrentMinBytes(NonZeroUsize),
}

impl TlsOffloadPolicy {
    fn allows(self, estimate_bytes: impl FnOnce() -> usize) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
            Self::MinBytes(min) | Self::ConcurrentMinBytes(min) => estimate_bytes() >= min.get(),
        }
    }
}

/// Runs selected TLS record jobs on a dedicated Rayon pool.
///
/// Create one pool for the connections on a Kimojio thread. Use [`Rc`] to
/// share the pool across tasks on that thread. The pool itself cannot move
/// to another thread.
///
/// The Kimojio thread handles handshakes, shutdown, and socket reads. After
/// encryption, a worker can try a nonblocking send. The Kimojio thread sends
/// any remaining ciphertext. OpenSSL callbacks run on the thread that calls
/// OpenSSL, including a worker during offload.
///
/// # Example
///
/// The example shares one pool between two connected streams.
/// The byte limit is an example, not a recommended default.
///
/// ```
/// use std::{num::NonZeroUsize, rc::Rc};
/// use kimojio::tlsstream::{TlsCryptoPool, TlsOffloadPolicy, TlsStream};
///
/// # fn example(first: TlsStream, second: TlsStream) -> Result<(), Box<dyn std::error::Error>> {
///     let pool = Rc::new(TlsCryptoPool::with_policies(
///         NonZeroUsize::new(2).unwrap(),
///         TlsOffloadPolicy::Never,
///         TlsOffloadPolicy::ConcurrentMinBytes(NonZeroUsize::new(64 * 1024).unwrap()),
///     )?);
///     let (first_reader, first_writer) = pool.split(first)?;
///     let (second_reader, second_writer) = pool.split(second)?;
/// #   Ok(())
/// # }
/// ```
pub struct TlsCryptoPool {
    workers: Rc<Workers>,
    read_policy: TlsOffloadPolicy,
    write_policy: TlsOffloadPolicy,
}

impl TlsCryptoPool {
    /// Creates a pool with `workers` Rayon threads.
    ///
    /// Both directions use [`TlsOffloadPolicy::ConcurrentMinBytes`] with
    /// `min_bytes`. The TLS ciphertext buffer must have enough capacity
    /// for a job to reach the limit.
    ///
    /// # Errors
    ///
    /// Returns an error if Rayon cannot start the pool.
    pub fn new(
        workers: NonZeroUsize,
        min_bytes: NonZeroUsize,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        let policy = TlsOffloadPolicy::ConcurrentMinBytes(min_bytes);
        Self::with_policies(workers, policy, policy)
    }

    /// Creates a pool with `workers` Rayon threads and a policy for each direction.
    ///
    /// The read policy applies to [`Self::read`]. Split readers stay on the
    /// Kimojio thread. The write policy applies to both write interfaces.
    ///
    /// # Errors
    ///
    /// Returns an error if Rayon cannot start the pool.
    pub fn with_policies(
        workers: NonZeroUsize,
        read_policy: TlsOffloadPolicy,
        write_policy: TlsOffloadPolicy,
    ) -> Result<Self, rayon::ThreadPoolBuildError> {
        Ok(Self {
            workers: Rc::new(Workers {
                pool: rayon::ThreadPoolBuilder::new()
                    .num_threads(workers.get())
                    .thread_name(|index| format!("kimojio-tls-{index}"))
                    .build()?,
                #[cfg(test)]
                jobs_started: Default::default(),
            }),
            read_policy,
            write_policy,
        })
    }

    /// Writes all plaintext and sends the resulting ciphertext.
    ///
    /// The operation returns the connected stream and the original buffer on
    /// success. If the operation fails or you cancel it, you cannot reuse the
    /// stream or the buffer. A worker can finish a send after cancellation.
    ///
    /// `AsRef` must return the same slice throughout the transfer.
    /// `Vec<u8>`, `Box<[u8]>`, and `Arc<[u8]>` satisfy this requirement.
    pub async fn write<B: AsRef<[u8]> + Send + 'static>(
        &self,
        mut stream: TlsStream,
        buffer: B,
        deadline: Option<Instant>,
    ) -> Result<(TlsStream, B), Errno> {
        let bytes = buffer.as_ref().len();
        if bytes == 0 || !self.write_policy.allows(|| bytes) {
            stream.write(buffer.as_ref(), deadline).await?;
            return Ok((stream, buffer));
        }

        // Box B before its first SSL call so even inline arrays do not move
        // between a WANT_WRITE response and a retry on another thread.
        let (mut buffer, mut ssl) = (Box::new(buffer), stream.ssl);
        let mut wakeup = stream.crypto_eventfd.take().map(Wakeup::Cached);
        let mut offset = 0;
        while offset < bytes {
            let response;
            if self
                .write_policy
                .allows(|| (bytes - offset).min(ssl.buffered_write_capacity()))
            {
                let socket = stream.socket.take();
                // A worker cannot read the runtime's virtual clock.
                #[cfg(feature = "virtual-clock")]
                let send_early =
                    deadline.is_none() || crate::task::TaskState::get().clock.is_none();
                #[cfg(not(feature = "virtual-clock"))]
                let send_early = true;
                let sent;
                (ssl, buffer, stream.socket, response, sent) = self
                    .run(&mut wakeup, deadline, self.write_policy, move |placement| {
                        let response = ssl.write(&buffer.as_ref().as_ref()[offset..]);
                        let sent = if matches!(placement, Placement::Worker)
                            && send_early
                            && matches!(response, Response::Success(_) | Response::WantWrite)
                            && deadline.is_none_or(|deadline| Instant::now() < deadline)
                        {
                            send_ciphertext(&ssl, &socket)
                        } else {
                            Ok(())
                        };
                        (ssl, buffer, socket, response, sent)
                    })
                    .await?;
                sent?;
            } else {
                response = ssl.write(&buffer.as_ref().as_ref()[offset..]);
            }
            match response {
                Response::Success(amount) => offset += amount,
                Response::WantRead => try_read(&mut ssl, &stream.socket, deadline).await?,
                Response::WantWrite => try_write(&mut ssl, &stream.socket, deadline).await?,
                Response::Fail(error) => {
                    handle_tls_error(&stream.socket, "tls pool write", error).await?
                }
                Response::Eof => return Err(Errno::PIPE),
            }
        }
        try_write(&mut ssl, &stream.socket, deadline).await?;
        stream.ssl = ssl;
        stream.crypto_eventfd = wakeup.map(Wakeup::into_fd);
        Ok((stream, *buffer))
    }

    /// Reads exactly `buffer.len()` plaintext bytes into an owned buffer.
    ///
    /// The buffer length, not its capacity, sets the read size. The operation
    /// returns the connected stream and the filled buffer on success. If the
    /// operation fails or you cancel it, you cannot reuse either value.
    pub async fn read(
        &self,
        mut stream: TlsStream,
        mut buffer: Vec<u8>,
        deadline: Option<Instant>,
    ) -> Result<(TlsStream, Vec<u8>), Errno> {
        if buffer.is_empty() || !self.read_policy.allows(|| buffer.len()) {
            stream.read(&mut buffer, deadline).await?;
            return Ok((stream, buffer));
        }

        let mut ssl = stream.ssl;
        let mut wakeup = stream.crypto_eventfd.take().map(Wakeup::Cached);
        let mut offset = 0;
        while offset < buffer.len() {
            let response;
            if self
                .read_policy
                .allows(|| (buffer.len() - offset).min(ssl.buffered_read_len()))
            {
                let amount;
                (ssl, buffer, amount, response) = self
                    .run(&mut wakeup, deadline, self.read_policy, move |_| {
                        let (amount, response) = read_records(&mut ssl, &mut buffer[offset..]);
                        (ssl, buffer, amount, response)
                    })
                    .await?;
                offset += amount;
            } else {
                response = ssl.read(&mut buffer[offset..]);
            }
            match response {
                Response::Success(amount) => offset += amount,
                Response::WantRead => try_read(&mut ssl, &stream.socket, deadline).await?,
                Response::WantWrite => try_write(&mut ssl, &stream.socket, deadline).await?,
                Response::Fail(error) => {
                    handle_tls_error(&stream.socket, "tls pool read", error).await?
                }
                Response::Eof => return Err(Errno::PIPE),
            }
        }
        stream.ssl = ssl;
        stream.crypto_eventfd = wakeup.map(Wakeup::into_fd);
        Ok((stream, buffer))
    }

    async fn run<T: Send + 'static>(
        &self,
        wakeup: &mut Option<Wakeup>,
        deadline: Option<Instant>,
        policy: TlsOffloadPolicy,
        job: impl FnOnce(Placement) -> T + Send + 'static,
    ) -> Result<T, Errno> {
        operations::timeout_from_deadline(deadline)?;
        let reusable = wakeup.take();
        let job = if matches!(policy, TlsOffloadPolicy::ConcurrentMinBytes(_)) {
            let workers = self.workers.clone();
            cohort::schedule(move |placement| {
                if matches!(placement, Placement::Worker)
                    && operations::timeout_from_deadline(deadline).is_ok()
                {
                    workers.start(reusable, job)
                } else {
                    Job::Inline(reusable, job)
                }
            })
            .await
            .map_err(|_| Errno::CANCELED)?
        } else {
            self.workers.start(reusable, job)
        };
        match job {
            Job::Inline(reusable, job) => {
                operations::timeout_from_deadline(deadline)?;
                *wakeup = reusable;
                Ok(job(Placement::Inline))
            }
            Job::Worker(signal, receive) => {
                // Reuse only after the I/O completes and consumes the worker's signal.
                signal.wait(deadline).await?;
                match receive.try_recv().map_err(|_| Errno::IO)? {
                    Ok(result) => {
                        *wakeup = Some(Wakeup::Active(signal));
                        Ok(result)
                    }
                    Err(panic) => resume_unwind(panic),
                }
            }
        }
    }
}

enum Job<F, T> {
    Inline(Option<Wakeup>, F),
    Worker(Rc<Signal>, mpsc::Receiver<std::thread::Result<T>>),
}

struct Workers {
    pool: rayon::ThreadPool,
    #[cfg(test)]
    jobs_started: std::cell::Cell<usize>,
}

impl Workers {
    fn start<F, T>(&self, wakeup: Option<Wakeup>, job: F) -> Job<F, T>
    where
        F: FnOnce(Placement) -> T + Send + 'static,
        T: Send + 'static,
    {
        let signal = match wakeup {
            Some(Wakeup::Active(signal)) => signal,
            Some(Wakeup::Cached(fd)) => Signal::new(fd),
            None => match eventfd(0, EventfdFlags::CLOEXEC) {
                Ok(fd) => Signal::new(fd),
                Err(_) => return Job::Inline(None, job),
            },
        };
        let Ok(fd) = try_clone_owned_fd(signal.fd.borrow().as_ref().unwrap()) else {
            return Job::Inline(Some(Wakeup::Active(signal)), job);
        };
        let (send, receive) = mpsc::channel();
        #[cfg(test)]
        self.jobs_started.set(self.jobs_started.get() + 1);
        self.pool.spawn(move || {
            // SSL_get_error uses the calling thread's OpenSSL error queue.
            drop(openssl::error::ErrorStack::get());
            let outcome = catch_unwind(AssertUnwindSafe(|| job(Placement::Worker)));
            let _ = send.send(outcome);
            while rustix::io::write(&fd, &1_u64.to_ne_bytes()) == Err(Errno::INTR) {}
        });
        Job::Worker(signal, receive)
    }
}

fn send_ciphertext(ssl: &TlsServer, socket: &Option<OwnedFd>) -> Result<(), Errno> {
    let Some(socket) = socket else {
        return Err(Errno::PIPE);
    };
    let Some(lease) = ssl.read_lease() else {
        return Ok(());
    };
    match send(
        socket,
        lease.as_ref(),
        SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
    ) {
        Ok(0) => Err(Errno::PIPE),
        Ok(amount) => {
            lease.consume(amount);
            Ok(())
        }
        // The runtime can wait for capacity and also supports non-socket FDs.
        Err(Errno::AGAIN | Errno::INTR | Errno::NOTSOCK) => Ok(()),
        Err(error) => Err(error),
    }
}

fn read_records(ssl: &mut TlsServer, mut buffer: &mut [u8]) -> (usize, Response) {
    let mut consumed = 0;
    while !buffer.is_empty() {
        match ssl.read(buffer) {
            Response::Success(amount) => {
                consumed += amount;
                buffer = &mut buffer[amount..];
            }
            response => return (consumed, response),
        }
    }
    (consumed, Response::Success(0))
}

enum Wakeup {
    Cached(OwnedFd),
    Active(Rc<Signal>),
}

impl Wakeup {
    fn into_fd(self) -> OwnedFd {
        match self {
            Self::Cached(fd) => fd,
            // The completion pool can still own the scratch space after the read.
            Self::Active(signal) => signal.fd.borrow_mut().take().unwrap(),
        }
    }
}

struct Signal {
    fd: RefCell<Option<OwnedFd>>,
    counter: UnsafeCell<u64>,
}

impl Signal {
    fn new(fd: OwnedFd) -> Rc<Self> {
        Rc::new(Self {
            fd: RefCell::new(Some(fd)),
            counter: UnsafeCell::new(0),
        })
    }

    async fn wait(self: &Rc<Self>, deadline: Option<Instant>) -> Result<(), Errno> {
        let timeout = operations::timeout_from_deadline(deadline)?;
        let fd = self.fd.borrow().as_ref().unwrap().as_raw_fd();
        // The completion retains the scratch space even if the transfer is forgotten.
        // Only one read is in flight, and Rust never reads the counter bytes.
        let entry = opcode::Read::new(types::Fd(fd), self.counter.get().cast(), 8)
            .offset(u64::MAX)
            .build();
        let bytes = UsizeFuture::with_polled(
            entry,
            fd,
            timeout,
            IOType::Read,
            false,
            CompletionResources::Rc(self.clone()),
        )
        .await?;
        if bytes != 8 {
            return Err(Errno::IO);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::join;
    use openssl::{
        asn1::Asn1Time,
        pkey::PKey,
        ssl::{SslContext, SslMethod},
        x509::{X509, X509Name},
    };
    use rustix::net::{RecvFlags, recv, sockopt};

    use super::*;
    use crate::{pipe::bipipe, tlscontext::TlsContext};

    async fn pair() -> (TlsStream, TlsStream) {
        let key = PKey::generate_ed25519().unwrap();
        let mut name = X509Name::builder().unwrap();
        name.append_entry_by_text("CN", "localhost").unwrap();
        let name = name.build();
        let mut cert = X509::builder().unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(&name).unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        cert.sign(&key, openssl::hash::MessageDigest::null())
            .unwrap();
        let mut server = SslContext::builder(SslMethod::tls_server()).unwrap();
        server.set_certificate(&cert.build()).unwrap();
        server.set_private_key(&key).unwrap();
        let server = TlsContext::from_openssl(server.build());
        let client = TlsContext::from_openssl(
            SslContext::builder(SslMethod::tls_client())
                .unwrap()
                .build(),
        );
        let (a, b) = bipipe();
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let server =
            operations::spawn_task(async move { server.server(8 * 1024, b, deadline).await });
        let mut client = client.client(8 * 1024, a, deadline).await.unwrap();
        client.write(b"", deadline).await.unwrap();
        (client, server.await.unwrap().unwrap())
    }

    fn pool() -> TlsCryptoPool {
        let min = TlsOffloadPolicy::MinBytes(4096.try_into().unwrap());
        TlsCryptoPool::with_policies(2.try_into().unwrap(), min, min).unwrap()
    }

    #[crate::test]
    async fn split_reader_waits_for_a_reply_while_writer_offloads() {
        let pool = Rc::new(pool());
        let (client, mut server) = pair().await;
        let (mut reader, mut writer) = pool.split(client).unwrap();
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let mut reply = [0; 5];
        let mut read = Box::pin(reader.read(&mut reply, deadline));
        assert!(futures::poll!(read.as_mut()).is_pending());

        let payload = vec![0x42; 8192];
        let peer = async {
            let mut received = vec![0; payload.len()];
            server.read(&mut received, deadline).await.unwrap();
            assert_eq!(received, payload);
            server.write(b"reply", deadline).await.unwrap();
        };
        let (read, written, ()) = join!(read, writer.write_owned(payload.clone(), deadline), peer);
        read.unwrap();
        assert_eq!(written.unwrap(), payload);
        assert_eq!(&reply, b"reply");
        assert!(pool.workers.jobs_started.get() > 0);
    }

    #[crate::test]
    async fn canceling_split_write_wakes_parked_reader() {
        let min = 4096.try_into().unwrap();
        let pool = Rc::new(TlsCryptoPool::new(1.try_into().unwrap(), min).unwrap());
        let (client, _server) = pair().await;
        let (mut reader, mut writer) = pool.split(client).unwrap();
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let mut reply = [0; 1];
        let mut read = Box::pin(reader.read(&mut reply, deadline));
        assert!(futures::poll!(read.as_mut()).is_pending());
        let mut write = Box::pin(writer.write_owned(vec![0x42; 4096], deadline));
        assert!(futures::poll!(write.as_mut()).is_pending());
        drop(write);
        assert_eq!(read.await, Err(Errno::PIPE));
        assert_eq!(pool.workers.jobs_started.get(), 0);
    }

    #[crate::test]
    async fn split_stream_traits_offload_eligible_borrowed_writes() {
        async fn write(
            writer: &mut impl AsyncStreamWrite,
            buffer: &[u8],
            deadline: Option<Instant>,
        ) {
            writer.write(buffer, deadline).await.unwrap();
        }

        let pool = Rc::new(pool());
        let (client, mut server) = pair().await;
        let (_reader, mut writer) = pool.split(client).unwrap();
        let deadline = Some(Instant::now() + Duration::from_secs(5));

        let small = vec![0x11; 1024];
        let mut received = vec![0; small.len()];
        write(&mut writer, &small, deadline).await;
        server.read(&mut received, deadline).await.unwrap();
        assert_eq!(received, small);
        assert_eq!(pool.workers.jobs_started.get(), 0);

        let first = vec![0x22; 2048];
        let second = vec![0x33; 2048];
        writer
            .writev(
                &mut [
                    std::io::IoSlice::new(&first),
                    std::io::IoSlice::new(&second),
                ],
                deadline,
            )
            .await
            .unwrap();
        received.resize(first.len() + second.len(), 0);
        server.read(&mut received, deadline).await.unwrap();
        assert_eq!(&received[..first.len()], first);
        assert_eq!(&received[first.len()..], second);
        let vector_jobs = pool.workers.jobs_started.get();
        assert!(vector_jobs > 0);

        let large = vec![0x44; 4096];
        write(&mut writer, &large, deadline).await;
        server.read(&mut received, deadline).await.unwrap();
        assert_eq!(received, large);
        assert!(pool.workers.jobs_started.get() > vector_jobs);
    }

    #[crate::test]
    async fn split_shutdown_sends_close_notify_without_stopping_reads() {
        let pool = Rc::new(pool());
        let (client, server) = pair().await;
        let (mut reader, mut writer) = pool.split(client).unwrap();
        let (mut server_reader, mut server_writer) = pool.split(server).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);

        operations::timeout_at(deadline, writer.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            writer.write(b"closed", Some(deadline)).await,
            Err(Errno::PIPE)
        );

        server_writer.write(b"reply", Some(deadline)).await.unwrap();
        let mut buffer = [0; 5];
        assert_eq!(
            server_reader
                .try_read(&mut buffer, Some(deadline))
                .await
                .unwrap(),
            0
        );
        reader.read(&mut buffer, Some(deadline)).await.unwrap();
        assert_eq!(&buffer, b"reply");
        server_writer.shutdown().await.unwrap();
        assert_eq!(
            reader.try_read(&mut buffer, Some(deadline)).await.unwrap(),
            0
        );
    }

    #[crate::test]
    async fn split_close_wakes_parked_reader() {
        let (client, _server) = pair().await;
        let (mut reader, mut writer) = Rc::new(pool()).split(client).unwrap();
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let mut buffer = [0; 1];
        let mut read = Box::pin(reader.try_read(&mut buffer, deadline));
        assert!(futures::poll!(read.as_mut()).is_pending());
        writer.close().await.unwrap();
        assert_eq!(read.await, Err(Errno::PIPE));
        assert_eq!(writer.write(b"closed", deadline).await, Err(Errno::PIPE));
    }

    #[crate::test]
    async fn offload_policies_apply_independently_on_a_lone_connection() {
        use TlsOffloadPolicy::{Always, MinBytes, Never};

        let min = MinBytes(4096.try_into().unwrap());
        for (read, write, bytes, offload_read, offload_write) in [
            (Never, Always, 1, false, true),
            (Always, Never, 1, true, false),
            (Never, Never, 4096, false, false),
            (min, min, 4095, false, false),
            (min, min, 4096, true, true),
        ] {
            let pool = TlsCryptoPool::with_policies(1.try_into().unwrap(), read, write).unwrap();
            let (client, server) = pair().await;
            let deadline = Some(Instant::now() + Duration::from_secs(5));
            let plaintext = vec![0x42; bytes];
            let (_client, sent) = pool.write(client, plaintext, deadline).await.unwrap();
            let write_jobs = pool.workers.jobs_started.get();
            assert_eq!(write_jobs > 0, offload_write, "{write:?}, {bytes} bytes");

            let (_, received) = pool.read(server, vec![0; bytes], deadline).await.unwrap();
            assert_eq!(received, sent);
            assert_eq!(
                pool.workers.jobs_started.get() > write_jobs,
                offload_read,
                "{read:?}, {bytes} bytes"
            );
        }
    }

    #[crate::test]
    async fn isolated_and_small_transfers_stay_inline() {
        let pool = TlsCryptoPool::new(2.try_into().unwrap(), 4096.try_into().unwrap()).unwrap();
        let (client, mut server) = pair().await;
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let data = vec![0x42; 4096];
        let (client, _) = pool.write(client, data.clone(), deadline).await.unwrap();
        // Fill the BIO first so the only work in the next cohort is decryption.
        try_read(&mut server.ssl, &server.socket, deadline)
            .await
            .unwrap();
        let (server, received) = pool
            .read(server, vec![0; data.len()], deadline)
            .await
            .unwrap();
        assert_eq!(received, data);
        assert_eq!(pool.workers.jobs_started.get(), 0);

        let (written, read, io) = join!(
            pool.write(client, b"small", deadline),
            pool.read(server, vec![0; 5], deadline),
            operations::nop(),
        );
        assert!(written.unwrap().0.crypto_eventfd.is_none());
        let (server, received) = read.unwrap();
        assert_eq!(received, b"small");
        assert!(server.crypto_eventfd.is_none());
        io.unwrap();
        assert_eq!(pool.workers.jobs_started.get(), 0);
    }

    #[crate::test]
    async fn concurrent_writes_offload_three_of_four_when_idle() {
        let pool = TlsCryptoPool::new(3.try_into().unwrap(), 4096.try_into().unwrap()).unwrap();
        let mut writers = Vec::new();
        let mut readers = Vec::new();
        for _ in 0..4 {
            let (client, server) = pair().await;
            writers.push(client);
            readers.push(server);
        }
        let data = vec![0x42; 4096];
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let written = futures::future::try_join_all(
            writers
                .into_iter()
                .map(|writer| pool.write(writer, data.clone(), deadline)),
        )
        .await
        .unwrap();
        assert_eq!(pool.workers.jobs_started.get(), 3);
        for mut reader in readers {
            let mut received = vec![0; data.len()];
            reader.read(&mut received, deadline).await.unwrap();
            assert_eq!(received, data);
        }
        drop(written);
    }

    #[crate::test]
    async fn parallel_transfer_preserves_records_across_bio_retries() {
        let pool = pool();
        let (client, server) = pair().await;
        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let plaintext: [u8; 19 * 1024] = std::array::from_fn(|i| (i % 251) as u8);
        let (sent, received) = join!(
            pool.write(client, plaintext, deadline),
            pool.read(server, vec![0; plaintext.len()], deadline)
        );
        let (client, payload) = sent.unwrap();
        let (server, received) = received.unwrap();
        assert_eq!(payload.as_slice(), received);
        let write_jobs = pool.workers.jobs_started.get();
        assert!(write_jobs > 1, "the write should span multiple worker jobs");
        let client_fd = client.crypto_eventfd.as_ref().unwrap().as_raw_fd();
        let server_fd = server.crypto_eventfd.as_ref().unwrap().as_raw_fd();

        let (sent, received) = join!(
            pool.write(server, payload, deadline),
            pool.read(client, vec![0; plaintext.len()], deadline)
        );
        let (server, _) = sent.unwrap();
        let (client, received) = received.unwrap();
        assert_eq!(received, plaintext);
        assert_eq!(client.crypto_eventfd.unwrap().as_raw_fd(), client_fd);
        assert_eq!(server.crypto_eventfd.unwrap().as_raw_fd(), server_fd);
        assert!(pool.workers.jobs_started.get() > write_jobs);
    }

    #[crate::test]
    async fn worker_sends_before_runtime_resumes_and_flushes_short_send() {
        let pool = pool();
        let (client, mut server) = pair().await;
        sockopt::set_socket_send_buffer_size(client.socket.as_ref().unwrap(), 1024).unwrap();
        let plaintext: Vec<u8> = (0..8 * 1024).map(|i| (i % 251) as u8).collect();
        let limit = Instant::now() + Duration::from_secs(5);
        let mut write = Box::pin(pool.write(client, plaintext.clone(), Some(limit)));
        assert!(futures::poll!(write.as_mut()).is_pending());
        assert_eq!(pool.workers.jobs_started.get(), 1);

        // Do not yield to Kimojio: only the worker can write to the socket here.
        let mut received = vec![0; plaintext.len()];
        let prefix = loop {
            match recv(
                server.socket.as_ref().unwrap(),
                received.as_mut_slice(),
                RecvFlags::DONTWAIT | RecvFlags::PEEK,
            ) {
                Ok((_, amount)) => break amount,
                Err(Errno::AGAIN) if Instant::now() < limit => {
                    std::thread::sleep(Duration::from_micros(100));
                }
                result => panic!("expected ciphertext from the worker, got {result:?}"),
            }
        };
        assert!((1..plaintext.len()).contains(&prefix));

        let deadline = Some(Instant::now() + Duration::from_secs(5));
        let (sent, read) = join!(write, server.read(&mut received, deadline));
        sent.unwrap();
        read.unwrap();
        assert_eq!(received, plaintext);
    }

    #[crate::test]
    async fn canceled_job_owns_its_input_until_it_finishes() {
        let pool = pool();
        let mut wakeup = None;
        pool.run(&mut wakeup, None, TlsOffloadPolicy::Always, |_| ())
            .await
            .unwrap();
        assert!(wakeup.is_some());
        let (release, proceed) = mpsc::channel();
        let (complete, completed) = mpsc::channel();
        let mut job = Box::pin(
            pool.run(&mut wakeup, None, TlsOffloadPolicy::Always, move |_| {
                let input = proceed.recv().unwrap();
                complete.send(input).unwrap();
            }),
        );
        assert!(futures::poll!(job.as_mut()).is_pending());
        drop(job);
        assert!(
            wakeup.is_none(),
            "a pending job must not return its eventfd"
        );
        release.send(vec![42]).unwrap();
        assert_eq!(
            completed.recv_timeout(Duration::from_secs(5)).unwrap(),
            [42]
        );
    }
}
