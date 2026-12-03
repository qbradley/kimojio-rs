# kimojio-ntex

Use Kimojio for ntex network I/O on Linux. Keep ntex's HTTP client, HTTP
server, scheduler, and worker APIs.

The adapter needs Rust 1.97 or later. It is separate from the Kimojio
workspace so that Kimojio can keep its lower Rust version requirement.
The adapter uses the Kimojio source in this checkout, which provides the
`operations::drive_io` hook.

## Use the reactor

Add `ntex` and the adapter to your application:

```toml
[dependencies]
ntex = "4.12"
kimojio-ntex = { path = "../kimojio-rs/kimojio-ntex" }
```

Select the reactor at your entry point:

```rust
#[ntex::main(rt = kimojio_ntex::Runtime)]
async fn main() -> std::io::Result<()> {
    use ntex::web::{App, HttpResponse, HttpServer};

    HttpServer::new(async |_| {
        App::new().route("/", ntex::web::get().to(async || {
            HttpResponse::Ok().body("hello\n")
        }))
    })
    .bind("127.0.0.1:8080", ntex::SharedCfg::default())?
    .run()
    .await
}
```

Do not enable ntex's `tokio` or `compio` features when you select this
runner. If Kimojio cannot initialize, the runner uses ntex's default reactor.
Kimojio uses the ntex server's shared accept loop. If your application needs
worker-local `SO_REUSEPORT` TCP listeners, select ntex's `neon-uring` reactor.

Run application tasks with `ntex::rt::spawn`. The adapter drives Kimojio I/O
completions, not the Kimojio task scheduler.

The adapter sends a single output page directly. It can gather up to 16
pages and 64 KiB of output into one socket send without merging the pages.
