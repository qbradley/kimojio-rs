# Using kimojio-uring

Your application decides when to submit requests and process results.
The driver keeps each resource alive until Linux releases it. See the
[README](README.md) for a complete open and read example and
[DESIGN.md](DESIGN.md) for the reasons behind this division of work.

## Drive the ring on one thread

Only the owning thread submits work to Linux and dispatches completions.
Local operations can use ordinary mutable access and `Rc` rather than
locks or atomic reference counts. To submit work from another thread,
send it to the owner and [wake it](src/wake.rs).

The outer loop drives the [`Ring`](src/lib.rs). A handler receives a
`Submitter` so it can queue the next read while it owns the connection
state. It cannot drive the ring recursively and receive another callback
before it finishes updating that state.

The [scheduler example](examples/driver.rs) submits work with `enter`,
calls `dispatch_one` at most four times, then runs ready tasks. Adjust
that budget to balance batching efficiency against task latency. Dispatch
remaining completions before sleeping. If `needs_enter()` returns true,
call `enter` even with an empty submission queue so Linux can run
deferred work.

## Handle admission and retries

[`Ring::submit`](src/op.rs) stages a request without entering Linux.
It either accepts the whole request, including a linked chain, or returns
the error and the original request. No callback follows a refusal.

* On `Full`, drive the ring and retry the returned request.
* On `Invalid(BatchTooLarge)`, split the chain or increase the queue
  depth. Even an empty queue cannot fit the chain.

Use `submit_flushing` or `submit_batch` if you can submit earlier requests
to make room. Neither dispatches callbacks. An executor can record the
task that owns an accepted request before dispatch begins.

Atomic admission does not make execution transactional. Each member of
a chain has its own result. An earlier write can succeed even if a later
operation fails.

## Handle completions

One statically dispatched [`Handler`](src/lib.rs) can route results for
many connections. The driver stores outstanding operations in reusable
slots. It does not need a boxed callback, future or waker per request.
An `Id` identifies the ring, slot and generation. A late cancellation
cannot target the next operation to use the same slot.

Use callbacks to process results and recover resources during dispatch.
A receive appends into a `Vec`'s spare capacity. You can keep a partial
frame in place and receive the next bytes into the same allocation.

Use [receipts](src/receipt.rs) to keep a typed result with a task and
take it later. Receipt reads and receives overwrite initialized bytes.
Start with `vec![0; n]` and use only the returned byte count.

An executor can store a task index, enum or waker in
`executor::Contexts<C>`. Insert the context after successful admission.
The driver publishes the result before calling `receipt_ready`. Take
the context before staging new work in that callback because the slot
is already available for reuse.

Receipts use shared storage and type erasure to publish different result
types through one driver. The optional context table grows with the
highest slot index used. An application that processes results directly
needs neither.

## Track when Linux releases resources

Safe transfers give the driver ownership of the buffer or a lease on
its storage. Dropping or forgetting a receipt cannot invalidate a pointer
that Linux still uses. The [buffer contracts](src/receipt/buffer.rs)
describe what custom buffer implementations must guarantee.

Different resources in the same request can have different lifetimes.
On rings with `IORING_FEAT_SUBMIT_STABLE`, Linux imports an `iovec`
array during submission. The driver can reuse its
[scratch storage](src/scratch.rs) once Linux consumes the entire staged
queue. The payloads those vectors point to must remain valid until the
operation releases them.

For a [zero-copy TCP send](examples/tcp_send.rs), two events matter:

1. `sent` reports how many bytes the socket accepted or an error. Send
   any unsent suffix before sending new data.
2. `released` or `released_with_usage` returns the buffer. Linux may
   release it immediately or notify the driver later. Wait for release
   before overwriting the buffer.

A callback-based sender can use those events separately. A send receipt
waits for release so that taking the result also returns usable storage.
The [descriptor](src/files.rs) can retire after acceptance even if the
buffer is still in use.

## Cancel requests and shut down

`Requested` and `TooLate` describe the cancellation attempt, not the
operation's outcome. An operation can succeed while you try to cancel it.
If `cancel` returns `QueueFull`, drive the ring and retry cancellation.

For orderly shutdown, stop queuing work, cancel outstanding requests and
drive the ring until idle. Dropping a busy ring stops callbacks and can
leave receipts pending. The driver may retain memory or leave a late
descriptor unclaimed. The [teardown tests](tests/callbacks.rs) distinguish
staged work from results Linux has already produced.

## Reuse descriptors and buffers

* Attach an ordinary descriptor first. [Promote it](src/files.rs) to a
  registered slot if it becomes busy, without changing the file handle.
* Reuse a [transfer ticket](src/receipt/slot.rs) for sequential scalar
  operations. One ticket supports one transfer at a time. Take the result
  and drop the notification before reusing the ticket.
* Use [provided buffers](src/pool.rs) for multishot receives. A retained
  chunk can keep a larger allocation out of circulation. Choose the
  receive mode and buffer size based on how long the application holds
  data as well as how many bytes it usually reads.

Reuse can avoid per-operation allocation after warm-up. The driver still
allocates when it grows tables or prepares certain requests. Registration
consumes limited kernel resources. The [README](README.md) lists kernel
requirements for each receive mode.

## Run the benchmarks

Run `cargo bench -p kimojio-uring --bench NAME` with the default workload
or append `--` followed by the sample arguments. Each file in `benches/`
describes its inputs and output.

| Name | Sample arguments | What to compare |
| --- | --- | --- |
| [`files`](benches/files.rs) | `hot 32 100` | Descriptor tracking with shared, separate or registered files. |
| [`gather`](benches/gather.rs) | `send local gather 4096 128` | TCP sends from one buffer or several. Compare sender CPU and elapsed time. |
| [`links`](benches/links.rs) | `linked 32 100` | A write followed by an attribute lookup. Replace `linked` with `callback` to submit from the completion handler. |
| [`overhead`](benches/overhead.rs) | `time nop driver 32 100` | Driver versus raw submissions. Use `count nop` for instruction and allocation counts. |
| [`retention`](benches/retention.rs) | None | Memory held by short reads in three receive modes. Use Linux 6.18 or later. |

For performance comparisons, use a release build, pin the issuer to the
same CPU and alternate runs with the same payload, depth and allocator.
Check completed bytes and `statistics()` first. Report elapsed time,
issuer CPU, worker CPU, allocations and retained memory separately.

Use a real network to evaluate zero-copy sends. Loopback can verify
delivery even when Linux copies every buffer.

### Measure driver overhead

The `overhead` benchmark compares driver operations
with handwritten `io_uring` code where a raw baseline is available.

```sh
cargo bench -p kimojio-uring --bench overhead -- count nop read
cargo bench -p kimojio-uring --bench overhead -- time read driver 32 10000
cargo bench -p kimojio-uring --bench overhead -- time read raw 32 10000
```

The `count` mode uses batches of 1 and 32 to separate the fixed cost of a
turn from the cost of another operation. It counts user-mode instructions
and allocations, not kernel work or cache stalls. The raw timer cases do
less work than the driver, so they give a lower bound.
