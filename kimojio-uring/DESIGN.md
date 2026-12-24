We built `kimojio-uring` to expose the full power of Linux `io_uring`
through a safe Rust interface. Our goal is to minimize overhead and
give callers control over the costs they incur.

We target Linux `io_uring` exclusively so we can preserve its semantics
without emulation. We will not support other operating systems or I/O APIs.

We keep the driver independent of async runtimes so callers control
scheduling. We separate admission, kernel entry and completion dispatch
so callers can choose how much work to batch at each step.

One thread owns each ring so local I/O needs no locks or atomic reference
counts. Callbacks can stage work but cannot drive the ring, which prevents
recursive dispatch.

One statically dispatched handler can process many completions without a
future, waker or boxed callback per request. Typed receipts and executor
contexts are optional so only callers that use them incur their costs.

The driver owns or leases each buffer until Linux releases it. Memory
safety never depends on the caller waiting for completion, running a
destructor or successfully canceling a request.

We report send acceptance separately from buffer release so callers can
continue an ordered stream as soon as they know which bytes Linux accepted.
We combine a linked timer and its operation into one result so callers
can distinguish timeout from cancellation.

We return refused requests so callers can decide whether to retry.
Distinct errors tell them whether the queue is full or the request
is too large to fit.

We reuse operation slots and submission storage to avoid per-request
allocations. Each operation ID identifies the ring, slot and generation
so a stale cancellation cannot affect a new request. We track outstanding
operations per file so closing one file requires no scan of the ring.

We make registration and receipt reuse optional so callers decide which
files and buffers merit reserved storage. We expose receive modes so
callers can control how much memory a partial read retains.

We compare the driver with handwritten `io_uring` code to isolate the
cost of the safe interface. We measure instructions and allocations
separately from elapsed time so we can detect extra work even when
throughput stays the same.
