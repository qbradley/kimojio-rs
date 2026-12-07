# kimojio

A thread-per-core Linux io_uring async runtime for Rust optimized for latency.

[Documentation](https://docs.rs/crate/kimojio/latest)

Kimojio uses a single-threaded, cooperatively scheduled runtime. Task scheduling is fast and consistent because tasks do not migrate between threads. This design works well for I/O-bound workloads with fine-grained tasks and minimal CPU-bound work.

Disk I/O in Kimojio is handled through io_uring, allowing asynchronous operations without relying on additional background threads. In some cases, the kernel may introduce a helper thread, but this is not part of the runtime itself.

Because Kimojio does not include automatic load balancing, developers have full control over concurrency and task distribution. This reduces implicit synchronization overhead but requires manual handling if multi-threaded execution is needed.

Key characteristics:

- Single-threaded, cooperative scheduling.
- Consistent task scheduling overhead.
- Asynchronous disk I/O via io_uring.
- Explicit control over concurrency and load balancing.
- No locks, atomics, or other thread synchronization

## Getting Started

### Prerequisites

Kimojio requires Linux Kernel of at least version 5.15 for sufficient I/O uring support.

The default `tls` feature requires OpenSSL 3.0 or later and its development
headers. Builds without TLS do not require OpenSSL.

### Installing

1. Add kimojio to your project:

    ```sh
    cargo add kimojio
    ```

### Hello World

```rust
use kimojio::{
    Errno,
    configuration::Configuration,
    operations::{self, OFlags},
};

#[kimojio::main]
async fn main() -> Result<(), Errno> {
    let flags = OFlags::CREATE | OFlags::RDWR;
    let fd = operations::open(c"/tmp/example.txt", flags, 0o644.into()).await?;
    let written = operations::write(&fd, b"hello world").await?;
    assert_eq!(written, 11);
    operations::close(fd).await?;
    Ok(())
}
```

## Kernel TLS

The `tls` Cargo feature includes `KTlsContext` and `KTlsStream` for Linux TCP sockets.
`TlsContext` and `TlsStream` do not change.

```rust
use kimojio::ktlscontext::KTlsContext;

let ctx = KTlsContext::from_openssl(ssl_context);
let stream = ctx.client(connected_socket, deadline).await?;
let offload = stream.ktls_offload();
```

`KTlsContext::server` accepts an established TCP socket on the server side.
`KTlsStream` implements `AsyncStreamRead`, `AsyncStreamWrite`, and `SplittableStream`.

The handshake and record layer submit socket I/O through io_uring with
`IOSQE_ASYNC` enabled by default so encryption and decryption can run on
io_uring workers. Use `KTlsContext::with_async_read` and
`KTlsContext::with_async_write` to configure either direction independently.
When transmit offload is active and no TLS control work is pending,
`KTlsStream::write` sends up to 256 KiB of application plaintext per SQE.
Linux splits the data into TLS records. OpenSSL still handles control
records and writes that cannot use this path.

With receive offload, the BIO requests up to 64 KiB of plaintext per receive by
default. `KTlsContext::with_read_buffer_size` also accepts `KTlsReadBufferSize::KiB128`
or `KTlsReadBufferSize::KiB256`. Larger receives can reduce the number of worker
dispatches for bulk reads. A receive does not wait for the buffer to fill.

`KTlsContext` clears `O_NONBLOCK` so io_uring can wait in the kernel.
Deadlines use linked io_uring timeouts. Dropping a pending I/O future aborts
both halves of the connection.

OpenSSL handles record crypto in any direction Linux does not offload.
The BIO uses the same completion path in either case. `ktls_offload()`
reports which directions use kTLS.

Fallback applies to initial offload setup. A TLS 1.3 KeyUpdate on an offloaded
connection requires OpenSSL and Linux to support replacing the installed key.
If they cannot replace it, the connection can fail rather than fall back to
userspace. Some kernels can also mistake a fragment of another handshake
message for a KeyUpdate. `TlsContext` keeps TLS 1.3 in userspace and avoids
these kTLS limits.

The socket BIO acknowledges a KeyUpdate write only after io_uring completes the
whole record send. OpenSSL can then advance the transmit key.

To require kernel offload in the TLS 1.3 tests, run:

```sh
KIMOJIO_REQUIRE_KTLS=1 cargo test -p kimojio --features tls ktlsstream::tests
```

## Contributing

Please see [CONTRIBUTING.md](CONTRIBUTING.md) for more information on how to contribute to this project.

## Virtual Clock for Testing

Kimojio supports deterministic timing via a virtual clock, enabling tests
involving timeouts and sleeps to run instantly.

```rust
use kimojio::{Runtime, operations};
use kimojio::configuration::Configuration;
use std::time::Duration;

let mut runtime = Runtime::new(0, Configuration::new());
runtime.block_on(async {
    operations::virtual_clock_enable(true);
    operations::virtual_clock_set_idle_advance(|now, next| {
        next.map(|d| d.saturating_duration_since(now))
    });
    operations::sleep(Duration::from_secs(60)).await.unwrap(); // Instant!
});
```

Enable with `features = ["virtual-clock"]`. See the
[Virtual Clock Guide](docs/virtual-clock-guide.md) for detailed usage and the
[Design Document](docs/virtual-clock-design.md) for architecture details.

## License

This project is licensed under the [MIT License](LICENSE.txt).

## Trademarks

This project may contain trademarks or logos for projects, products, or services. Authorized use of Microsoft trademarks or logos is subject to and must follow [Microsoft’s Trademark & Brand Guidelines](https://www.microsoft.com/en-us/legal/intellectualproperty/trademarks). Use of Microsoft trademarks or logos in modified versions of this project must not cause confusion or imply Microsoft sponsorship. Any use of third-party trademarks or logos are subject to those third-party’s policies.
