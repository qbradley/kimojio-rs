# kimojio-uring

`kimojio-uring` is a safe Rust driver for Linux `io_uring`. One thread
owns the ring. You submit requests and collect results through receipts
or callbacks. The driver keeps buffers alive until Linux releases them.

## Why kimojio-uring?

You control batching and scheduling without tying your code to an async
runtime. One handler can process completions without a future, waker or
heap allocation per request.

See `GUIDE.md` for detailed usage and reproducible performance benchmarks.
See `DESIGN.md` for the design rationale.

## Read with a receipt

Use Rust 1.93 or later and Linux 6.6 or later with `io_uring` enabled.
Some containers and system policies disable the setup syscall.

Add `kimojio-uring` and `rustix` 1 with its `fs` feature to your dependencies.
This example opens `/dev/zero` and reads four bytes through the ring.

```rust
use kimojio_uring::{Ring, receipt};
use rustix::fs::{Mode, OFlags};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut ring = Ring::new(8)?;
    let (id, mut opened) = ring.submit_receipt(receipt::open(
        c"/dev/zero", OFlags::RDONLY, Mode::empty(),
    ));
    id?;
    while opened.get().is_none() {
        ring.wait(&mut ())?;
    }
    let file = opened.try_take().unwrap()?;

    let (id, mut result) = ring.submit_receipt(receipt::read(&file, [1u8; 4], None));
    id?;
    while result.get().is_none() {
        ring.wait(&mut ())?;
    }
    let (buffer, count) = result.try_take().unwrap();
    assert_eq!(count?, 4);
    assert_eq!(buffer, [0; 4]);
    Ok(())
}
```

`submit_receipt` queues a request. `wait` submits queued requests to Linux
and dispatches completions. Check your receipt after each wait because
another request may finish first. If the ring refuses a request, take
the error and any original buffer from the receipt before retrying.

| Interface | Descriptor | Read destination | Result |
| --- | --- | --- | --- |
| Receipt | `Rc<OwnedFd>` | `vec![0; n]` | Overwrites initialized bytes. Use only the returned count. |
| Callback | `File` from `attach` or `register` | `Vec::with_capacity(n)` | Appends into spare capacity. The handler gets the buffer back. |

A receipt read uses the buffer's length, not its capacity. With
`Vec::with_capacity(n)`, it requests zero bytes, so a zero count tells
you nothing about end of file. Use `()` as the handler only when you
need no callbacks. It ignores callback results.

## Drive the ring

On the thread that owns the ring, call `poll` to submit work and dispatch
completions without blocking. Use `wait` when you have no other work or
`wait_until` to limit how long you wait. The deadline does not cancel I/O.
Callbacks can queue more work through `Submitter`. Only the outer loop
can drive the ring.

For a custom scheduler, use `enter` to submit and optionally wait without
running callbacks. Call `dispatch_one` until it returns `None` or you
reach your budget. Dispatch remaining results before sleeping. If
`needs_enter()` is true, call `enter` even when the submission queue is
empty so Linux can run deferred work.

To wake the ring from another thread, queue the work before signaling
an `eventfd`. After each notification, drain the `eventfd` and rearm
`watch_readable`.

Store task IDs or wakers in one `executor::Contexts<C>` per ring. Insert
the context when the ring accepts a request. In `receipt_ready`, take
the context before submitting more work. The next request can reuse the
same slot. See `examples/driver.rs`.

## Retry and shut down

On `SubmitError::Full`, drive the ring and retry the returned request.
On `Invalid(BatchTooLarge)`, split the chain or increase the queue depth.
A timed request needs two entries.

If `cancel` returns `QueueFull`, drive the ring and retry cancellation.
Neither `Requested` nor `TooLate` releases a buffer. Keep driving the
ring for pending results. Canceling a linked request does not cancel its
predecessor. Cancel a blocked predecessor too if the chain must stop.

A linked timeout asks Linux to cancel the operation. If the timer expires
and Linux reports cancellation, you get `TimedOut` even if you also
requested cancellation. Success and other errors stand. The driver
rejects timed `splice` requests.

To shut down, stop submitting and rearming requests. Cancel outstanding
work, including accepts and wake polls. Drive the ring until `is_idle()`
returns true and collect the final results. `close` invalidates a file
handle immediately, but outstanding operations can still complete.
Drop ring descriptors normally. Never pass them to `receipt::close`.

Dropping a busy ring suppresses callbacks and can leave receipts pending.
The driver tries to cancel outstanding work and drains available results.
It may block while closing a socket, retain buffers or leave a descriptor
unclaimed if Linux installs it after the final drain.

## Tune CPU and memory use

| Workload | Try | Cost or limit |
| --- | --- | --- |
| Independent requests | Stage a batch before driving | Larger batches can delay the first result. |
| Repeated scalar transfers | Reuse `TransferTicket` or use callbacks | One outstanding transfer per ticket. Take its output and drop its notification before reuse. |
| Frequently used files or sockets | `register` or `promote` | Each descriptor uses one fixed file slot. |
| Frequently used buffers | `fixed_pool` | Registered memory counts against system limits. |
| Streaming receives | `recv_multishot` with `ReceiveMode::Whole` | Recycle chunks promptly. Rearm after `ReceiveEnd::Exhausted` when buffers are available. |
| Large TCP sends | `SendMode::ZeroCopy` with `report_usage(true)` | Linux may copy the data. Measure on the target network. |

Start with `Whole` on Linux 6.6. `Incremental` requires Linux 6.12 or
later and retains the whole buffer until you release its last chunk.
For `Bundle`, use Linux 6.18 or a kernel with the bundled receive retry
fixes. Check for registration errors on every kernel.

For zero-copy sends, `sent` reports how many bytes the socket accepted
or why the send failed. Wait for `released` or `released_with_usage`
before reusing the buffer. A receipt returns the buffer after release.
If the socket lacks zero-copy support, retry with `SendMode::Copy`.
The driver does not retry failed sends.

For tracing, record `Prepared::kind()` and `Prepared::fd()` before
submission. Enable the `raw` feature for direct queue access. Raw
submission and device-specific `uring_cmd` calls require unsafe code.

## Examples

Run `cargo run -p kimojio-uring --example NAME` from the workspace or crate directory.

| Name | What to look for |
| --- | --- |
| `driver` | Bound the number of callbacks before running ready tasks. |
| `tcp_send` | Handle short writes and wait for the kernel to release the buffer. |
| `echo` | Retry a full submission queue inside a callback or after dispatch. |
| `nvme` | Read and compare a fixture, then send it over TCP. Follow the QEMU setup in `examples/nvme.rs` and run only in a disposable guest. |

## How does it compare with other safe I/O crates?

| Crate | Who drives I/O? | How do you get results? |
| --- | --- | --- |
| `kimojio-uring` | You drive a Linux `io_uring` ring on one thread. | One handler can receive multiple events per request, or you can collect a typed result from a receipt. |
| [tokio-uring](https://docs.rs/tokio-uring/0.5.0/tokio_uring/) | The crate runs its driver on a current-thread Tokio runtime. | You await file and socket operations. |
| [a10](https://docs.rs/a10/0.4.3/a10/) | You poll the ring. | You poll a future for each file or socket operation. |
| [ringbahn](https://docs.rs/ringbahn/0.0.0-experimental.3/ringbahn/trait.Drive.html) | A driver decides when to submit requests. | You await a [`Submission` future](https://docs.rs/ringbahn/0.0.0-experimental.3/ringbahn/struct.Submission.html). |
| [compio-driver](https://docs.rs/compio-driver/0.12.8/compio_driver/struct.Proactor.html) | You drive a cross-platform `Proactor`. | You get an immediate result or a key to retrieve it later. |
