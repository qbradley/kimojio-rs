# Kimojio with rustls and SymCrypt

`TlsStream` uses Kimojio's stream traits. A read and a write can wait on the
same socket at the same time. The adapter runs on the calling runtime thread.
It does not start a task per connection.

## Setup

Install [Microsoft SymCrypt 103.13](https://github.com/microsoft/SymCrypt/releases/tag/v103.13.0)
or a newer minor release of API 103
with both the `libsymcrypt.so` linker name and the runtime library available.
Set `SYMCRYPT_LIB_PATH` for a nonstandard link directory. The dynamic loader
must also be able to find the library at run time.

The adapter lives outside the root workspace so other builds do not need
SymCrypt. Disable Kimojio's default `tls` feature to omit its OpenSSL backend.
The adapter uses OpenSSL only in tests to generate a temporary certificate.

```toml
[dependencies]
kimojio = { path = "../kimojio", default-features = false }
kimojio-rustls = { path = "../kimojio-rustls" }
```

Build each config once with `ClientConfig::builder_with_provider(provider())`
or `ServerConfig::builder_with_provider(provider())`. `provider()` returns
the cached SymCrypt provider. No process-wide provider install is needed.
The adapter accepts caller-provided configs, so the caller controls trust
roots, certificates, ALPN, and protocol versions.

`TlsStream::client` and `TlsStream::server` take a connected socket and
finish the handshake before returning. Deadline expiry always returns
`HandshakeError::Timeout`, including during socket I/O. Cancellation returns
`HandshakeError::Canceled`. `HandshakeError::Transport` retains other socket
errors and `HandshakeError::Tls` retains the rustls error. Match other
variants with a fallback. The enum is non-exhaustive.

Leave `max_early_data_size` at zero on the server. If rustls accepts 0-RTT
data, the handshake fails with `HandshakeError::EarlyDataUnsupported`
instead of silently discarding the bytes. After the handshake, `split()`
lets each half run independently. Kimojio's stream traits report `Errno`.

## Buffer ownership

Each half starts with a 65 KiB wire buffer. The receive limit is fixed
independently of the write batch size. The unbuffered rustls API
processes incoming records in the buffer that io_uring filled. This skips
the copy into rustls's buffered input queue. A short application read
keeps the remaining plaintext for the next read.

Rustls can retain offsets into an incomplete handshake message, even
after the initial handshake. The driver saves the unfinished prefix so
the writer can use rustls while io_uring fills the reader's buffer.
Neither half holds a borrow of the connection across socket I/O.

Ordinary writes pass the caller's slice to rustls in batches of up to
64 KiB. Vectored writes gather short slices into reusable storage.
The output buffer can grow when a small configured fragment size adds
more record headers and tags than fit in the initial allocation.

`shutdown()` sends `close_notify` and leaves the read half open. A bare
transport EOF is an error. If rustls requests an explicit transmission,
the driver finishes the current write batch, sends the control records,
then acknowledges them to rustls before the next batch. Ordinary reads
do not wait for writes. Rustls queues a requested key update for the next
write. A fatal read error closes the connection without waiting to send an alert.

`read` fills the entire buffer or closes both halves. Any error is terminal,
including a timeout before the first byte or EOF before the buffer is full.
The buffer may contain a partial message. Do not retry the exact read.

For resumable reads, use `try_read` and track the number of bytes returned.
An idle timeout returns `Errno::TIMEDOUT`. Pass the unfilled suffix with
a new deadline to resume.
`Ok(0)` on a nonempty buffer means authenticated EOF and leaves output usable.
If a timeout or cancellation interrupts a control transmission, both
halves close and `try_read` returns `Errno::PIPE`. Do not retry.
Dropping a pending socket operation closes both halves because its byte
count is unknown.
A failed write also closes the connection once rustls has accepted data.
Do not assume a failed write delivered no bytes.

## Verification

Run these commands in `kimojio-rustls` on a Linux host with io_uring enabled.

```sh
cargo test --locked
cargo tree --locked --all-features --target all -i ring
cargo test --locked --release --test duplex loopback_throughput -- --ignored --nocapture
```

The inverse tree should print no dependents. Cargo records `ring` in
`Cargo.lock` because `rustls-webpki` declares it as an optional dependency.
The adapter does not enable it. Check the final application's feature graph
too, since Cargo combines features requested by different dependencies.

The loopback test times simultaneous transfers in both directions over one
established TLS 1.3 TCP connection. Both endpoints share a runtime thread.
The test checks the received bytes in every round. It excludes certificate
generation and the handshake. It measures neither WAN latency nor NIC offload.

## What rustls can offload

Rustls calls SymCrypt synchronously. io_uring overlaps socket operations,
not encryption with other work on the same core. SymCrypt's
[TLS 1.3 AES-GCM implementation](https://docs.rs/crate/rustls-symcrypt/0.3.0/source/src/tls13.rs)
allocates a record payload before it encrypts in place. Even the unbuffered
rustls API does not make that path allocation-free.

Rustls offers a [kernel handoff](https://docs.rs/rustls/0.23.49/rustls/kernel/)
for unbuffered connections. After the handshake and the last pending TLS
write, `dangerous_into_kernel_connection` can return traffic secrets and a
`KernelConnection` if the config enabled secret extraction. SymCrypt supports
AES-GCM export. `KernelConnection` can derive updated secrets and store
session tickets. It does not configure a socket.

This adapter keeps record protection in SymCrypt. A [Linux kTLS](https://docs.kernel.org/networking/tls.html)
backend would need to preserve unread records at handoff, configure each
direction, handle alerts and key updates, and enforce cipher usage limits.
[NIC offload](https://docs.kernel.org/networking/tls-offload.html) also
depends on the device and driver. Neither kernel nor NIC record protection
is covered by a requirement to use SymCrypt alone.
