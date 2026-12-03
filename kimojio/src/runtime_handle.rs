// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
use std::{any::Any, pin::pin, sync::Mutex};

use futures::future::{Either, select};
use uuid::Uuid;

use crate::{
    CrossThreadReceiver, CrossThreadSender, Errno, ReceiverOneshot, TaskHandleError,
    cross_thread_channel, operations, task::TaskState,
};

pub(crate) type RuntimeRequest = Box<dyn FnOnce() + Send>;

/// Opens typed request/reply channels to a Kimojio runtime on another thread.
#[derive(Clone)]
pub struct RuntimeHandle {
    requests: CrossThreadSender<RuntimeRequest>,
}

impl RuntimeHandle {
    pub(crate) fn new(requests: CrossThreadSender<RuntimeRequest>) -> Self {
        Self { requests }
    }

    /// Opens a channel from an async task. `f` runs on the target runtime.
    ///
    /// Calls on the resulting channel are serialized. Open multiple channels
    /// to execute calls in parallel. With the `tokio` feature, call
    /// `into_tokio` on the result to invoke it from Tokio.
    pub async fn open_channel<F, T, R>(&self, f: F) -> Result<RuntimeClientPipe<T, R>, Errno>
    where
        F: AsyncFnMut(T) -> R + 'static + Send + Clone,
        T: Send + 'static,
        R: Send + 'static,
    {
        Ok(RuntimeClientPipe {
            pipe: Some(self.open(f)?),
            pending: false,
        })
    }

    /// Opens a channel for a blocking thread. `f` runs on the target runtime.
    pub fn open_channel_sync<F, T, R>(&self, f: F) -> Result<RuntimeClientPipeSync<T, R>, Errno>
    where
        F: AsyncFnMut(T) -> R + 'static + Send + Clone,
        T: Send + 'static,
        R: Send + 'static,
    {
        Ok(RuntimeClientPipeSync {
            pipe: Mutex::new(self.open(f)?),
        })
    }

    fn open<F, T, R>(&self, f: F) -> Result<RequestPipe<T, R>, Errno>
    where
        F: AsyncFnMut(T) -> R + 'static + Send + Clone,
        T: Send + 'static,
        R: Send + 'static,
    {
        let (requests, incoming) = cross_thread_channel(1)?;
        let (outgoing, replies) = cross_thread_channel(1)?;
        self.requests
            .try_send(Box::new(move || {
                operations::spawn_task(serve(incoming, outgoing, f));
            }))
            .map_err(|_| Errno::PIPE)?;
        Ok(RequestPipe { requests, replies })
    }
}

type Reply<R> = Result<R, Box<dyn Any + Send>>;

struct RequestPipe<T, R> {
    requests: CrossThreadSender<T>,
    replies: CrossThreadReceiver<Reply<R>>,
}

/// An async channel for invoking a callable on another Kimojio runtime.
pub struct RuntimeClientPipe<T: Send, R: Send> {
    pipe: Option<RequestPipe<T, R>>,
    pending: bool,
}

impl<T: Send, R: Send> RuntimeClientPipe<T, R> {
    /// Calls the callable from a Kimojio task.
    ///
    /// If this future is canceled after sending the request, the target may
    /// still run it. The next invocation discards the old reply first.
    pub async fn invoke(&mut self, value: T) -> Result<R, Errno> {
        let pipe = self.pipe.as_ref().ok_or(Errno::PIPE)?;
        if self.pending {
            let _ = pipe.replies.recv().await?;
            self.pending = false;
        }
        pipe.requests.send(value).await?;
        self.pending = true;
        let reply = pipe.replies.recv().await?;
        self.pending = false;
        Ok(unwrap_reply(reply))
    }

    /// Attaches this client to the current Tokio reactor.
    #[cfg(feature = "tokio")]
    pub fn into_tokio(self) -> Result<RuntimeClientPipeTokio<T, R>, Errno> {
        let RequestPipe { requests, replies } = self.pipe.ok_or(Errno::PIPE)?;
        Ok(RuntimeClientPipeTokio {
            requests,
            replies: replies.into_tokio()?,
            pending: self.pending,
        })
    }

    /// Closes the channel without waiting for an invocation already in flight.
    pub async fn close(&mut self) -> Result<(), Errno> {
        self.pipe = None;
        self.pending = false;
        Ok(())
    }
}

/// A channel for invoking a Kimojio callable from a Tokio task.
#[cfg(feature = "tokio")]
pub struct RuntimeClientPipeTokio<T: Send, R: Send> {
    requests: CrossThreadSender<T>,
    replies: crate::TokioCrossThreadReceiver<Reply<R>>,
    pending: bool,
}

#[cfg(feature = "tokio")]
impl<T: Send, R: Send> RuntimeClientPipeTokio<T, R> {
    /// Invokes the callable on the target Kimojio runtime.
    pub async fn invoke(&mut self, value: T) -> Result<R, Errno> {
        if self.pending {
            let _ = self.replies.recv().await?;
            self.pending = false;
        }
        // The previous reply implies the server has already dequeued its request.
        self.requests.try_send(value).map_err(|_| Errno::PIPE)?;
        self.pending = true;
        let reply = self.replies.recv().await?;
        self.pending = false;
        Ok(unwrap_reply(reply))
    }
}

/// A blocking channel for invoking a callable on a Kimojio runtime.
pub struct RuntimeClientPipeSync<T: Send, R: Send> {
    pipe: Mutex<RequestPipe<T, R>>,
}

impl<T: Send, R: Send> RuntimeClientPipeSync<T, R> {
    /// Calls the callable from a blocking thread.
    pub fn invoke(&self, value: T) -> Result<R, Errno> {
        let reply = {
            let pipe = self.pipe.lock().unwrap();
            pipe.requests.send_blocking(value)?;
            pipe.replies.recv_blocking()?
        };
        Ok(unwrap_reply(reply))
    }
}

fn unwrap_reply<R>(reply: Reply<R>) -> R {
    match reply {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

async fn serve<F, T, R>(
    requests: CrossThreadReceiver<T>,
    replies: CrossThreadSender<Reply<R>>,
    f: F,
) where
    F: AsyncFnMut(T) -> R + 'static + Send + Clone,
    T: Send + 'static,
    R: Send + 'static,
{
    while let Ok(value) = requests.recv().await {
        let mut callable = f.clone();
        let reply = match operations::spawn_task(async move { callable(value).await }).await {
            Ok(result) => Ok(result),
            Err(TaskHandleError::Panic(panic)) => Err(panic),
            Err(TaskHandleError::Canceled) => return,
        };
        if replies.send(reply).await.is_err() {
            return;
        }
    }
}

pub(crate) fn schedule_runtime_server(
    requests: CrossThreadReceiver<RuntimeRequest>,
    stop: ReceiverOneshot<()>,
    task_state: &mut TaskState,
    activity_id: Uuid,
    tenant_id: Uuid,
) {
    task_state.schedule_new(
        async move {
            let mut stop = pin!(stop.recv());
            while let Either::Right((Ok(open), _)) =
                select(stop.as_mut(), pin!(requests.recv())).await
            {
                open();
            }
        },
        activity_id,
        tenant_id,
    );
}

#[cfg(test)]
mod tests {
    use std::{pin::pin, thread};

    use super::*;
    use crate::{Runtime, configuration::Configuration};

    #[test]
    fn runtime_handle_crosses_kimojio_threads() {
        let mut target = Runtime::new(0, Configuration::new());
        let handle = target.get_handle();
        let expected = thread::current().id();
        let (done, finished) = cross_thread_channel(1).unwrap();
        let worker = thread::spawn(move || {
            crate::run(1, async move {
                let mut client = handle
                    .open_channel(async |value: String| (thread::current().id(), value.len()))
                    .await
                    .unwrap();
                let result = client.invoke(String::from("abc")).await.unwrap();
                assert_eq!(result, (expected, 3));
                client.close().await.unwrap();
                done.send(()).await.unwrap();
            })
            .unwrap()
            .unwrap();
        });
        target
            .block_on(async move { finished.recv().await.unwrap() })
            .unwrap()
            .unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn blocking_client_can_invoke_again_after_a_remote_panic() {
        let mut target = Runtime::new(0, Configuration::new());
        let handle = target.get_handle();
        let (done, finished) = cross_thread_channel(1).unwrap();
        let worker = thread::spawn(move || {
            let blocking = handle
                .open_channel_sync(async |value: usize| {
                    assert_ne!(value, 0, "test callable panic");
                    value * 2
                })
                .unwrap();
            assert!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| blocking.invoke(0)))
                    .is_err()
            );
            assert_eq!(blocking.invoke(21).unwrap(), 42);
            drop(blocking);
            done.send_blocking(()).unwrap();
        });
        target
            .block_on(async move { finished.recv().await.unwrap() })
            .unwrap()
            .unwrap();
        worker.join().unwrap();
    }

    #[cfg(feature = "tokio")]
    #[test]
    fn runtime_handle_serves_tokio_clients() {
        let mut target = Runtime::new(0, Configuration::new());
        let handle = target.get_handle();
        let (done, finished) = cross_thread_channel(1).unwrap();
        let worker = thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
                .unwrap()
                .block_on(async move {
                    let done = done.into_tokio().unwrap();
                    tokio::spawn(async move {
                        let mut client = handle
                            .open_channel(async |value: usize| value + 1)
                            .await
                            .unwrap()
                            .into_tokio()
                            .unwrap();
                        assert_eq!(client.invoke(41).await.unwrap(), 42);
                        done.send(()).await.unwrap();
                    })
                    .await
                    .unwrap();
                });
        });
        target
            .block_on(async move { finished.recv().await.unwrap() })
            .unwrap()
            .unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn canceled_invocation_cannot_supply_the_next_callers_reply() {
        let mut runtime = Runtime::new(0, Configuration::new());
        let handle = runtime.get_handle();
        runtime
            .block_on(async move {
                let mut client = handle.open_channel(async |value| value).await.unwrap();
                {
                    let mut first = pin!(client.invoke(1));
                    assert!(futures::poll!(first.as_mut()).is_pending());
                }
                assert_eq!(client.invoke(2).await.unwrap(), 2);
            })
            .unwrap()
            .unwrap();
    }

    #[test]
    fn dropping_the_runtime_releases_queued_open_requests() {
        let runtime = Runtime::new(0, Configuration::new());
        let handle = runtime.get_handle();
        let client = handle.open_channel_sync(async |value: u8| value).unwrap();
        drop(runtime);
        assert_eq!(client.invoke(1), Err(Errno::PIPE));
        assert_eq!(
            handle.open_channel_sync(async |value: u8| value).err(),
            Some(Errno::PIPE)
        );
    }

    #[test]
    fn stopping_one_session_does_not_close_the_next_runtime_listener() {
        let config = Configuration::new()
            .set_exit_behavior(crate::configuration::ExitBehavior::WhenMainTaskCompletes);
        let mut runtime = Runtime::new(0, config);
        for value in [2, 4] {
            let handle = runtime.get_handle();
            let result = runtime
                .block_on(async move {
                    let mut pipe = handle.open_channel(async |value| value + 1).await.unwrap();
                    pipe.invoke(value).await.unwrap()
                })
                .unwrap()
                .unwrap();
            assert_eq!(result, value + 1);
        }
    }
}
