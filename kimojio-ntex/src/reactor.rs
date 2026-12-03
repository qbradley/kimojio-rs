use std::{io, net, os::unix::net::UnixStream, path::PathBuf, time::Duration};

use kimojio::operations;
use ntex_io::{Io, IoConfig};
use ntex_net::channel::{self, Receiver};
use ntex_service::cfg::SharedCfg;
use socket2::{Domain, Protocol, Socket, Type};

use crate::{runtime::Reactor, stream::Stream};

impl ntex_net::Reactor for Reactor {
    fn tcp_connect(&self, addr: net::SocketAddr, cfg: SharedCfg) -> Receiver<Io> {
        let domain = if addr.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP)).and_then(|socket| {
            socket.set_tcp_nodelay(true)?;
            Ok(socket)
        });
        connect(socket, Some(addr), cfg, async move |socket, timeout| {
            operations::connect_with_timeout(socket, &addr, timeout).await
        })
    }

    fn unix_connect(&self, addr: PathBuf, cfg: SharedCfg) -> Receiver<Io> {
        let addr = match operations::SocketAddrUnix::new(&addr) {
            Ok(addr) => addr,
            Err(error) => return Receiver::new(Err(error.into())),
        };
        connect(
            Socket::new(Domain::UNIX, Type::STREAM, None),
            None,
            cfg,
            async move |socket, timeout| {
                operations::connect_unix_with_timeout(socket, &addr, timeout).await
            },
        )
    }

    fn from_tcp_stream(&self, stream: net::TcpStream, cfg: SharedCfg) -> io::Result<Io> {
        Ok(Io::new(Stream::new(stream.into(), None, false), cfg))
    }

    fn from_prepared_tcp_stream(
        &self,
        stream: net::TcpStream,
        peer: Option<net::SocketAddr>,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        Ok(Io::new(Stream::new(stream.into(), peer, true), cfg))
    }

    fn from_unix_stream(&self, stream: UnixStream, cfg: SharedCfg) -> io::Result<Io> {
        Ok(Io::new(Stream::new(stream.into(), None, false), cfg))
    }

    fn from_prepared_unix_stream(&self, stream: UnixStream, cfg: SharedCfg) -> io::Result<Io> {
        Ok(Io::new(Stream::new(stream.into(), None, true), cfg))
    }
}

fn connect(
    socket: io::Result<Socket>,
    peer: Option<net::SocketAddr>,
    cfg: SharedCfg,
    operation: impl AsyncFnOnce(&Socket, Option<Duration>) -> Result<(), kimojio::Errno> + 'static,
) -> Receiver<Io> {
    let socket = match socket {
        Ok(socket) => socket,
        Err(error) => return Receiver::new(Err(error)),
    };
    let timeout = cfg.get::<IoConfig>().connect_timeout().0;
    let timeout = (timeout != 0).then(|| Duration::from_millis(timeout.into()));
    let (sender, receiver) = channel::create();
    ntex_rt::rt::spawn_detached(async move {
        if !sender.is_canceled() {
            let result = operation(&socket, timeout).await;
            if !sender.is_canceled() {
                let _ = sender.send(
                    result
                        .map_err(|error| {
                            if error == kimojio::Errno::TIME {
                                io::ErrorKind::TimedOut.into()
                            } else {
                                io::Error::from(error)
                            }
                        })
                        .map(|()| Io::new(Stream::new(socket, peer, true), cfg)),
                );
            }
        }
    });
    receiver
}
