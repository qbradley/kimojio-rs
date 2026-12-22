// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![forbid(unsafe_code)]

use std::fmt::Display;

/// The operation a prepared receipt requests, independent of the kernel opcode.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum Kind {
    Read,
    Write,
    Recv,
    Send,
    Accept,
    Connect,
    Close,
    FAdvise,
    FAllocate,
    Fsync,
    Link,
    MAdvise,
    Mkdir,
    Open,
    Rename,
    Shutdown,
    Stat,
    Symlink,
    SyncFileRange,
    Unlink,
    UringCmd,
    Socket,
    Timeout,
    Nop,
    Unknown,
    GetXattr,
}

impl Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Kind::Read => f.write_str("read"),
            Kind::Write => f.write_str("write"),
            Kind::Recv => f.write_str("recv"),
            Kind::Send => f.write_str("send"),
            Kind::Accept => f.write_str("accept"),
            Kind::Connect => f.write_str("connect"),
            Kind::Unknown => f.write_str("unknown"),
            Kind::GetXattr => f.write_str("getxattr"),
            Kind::Close => f.write_str("close"),
            Kind::FAdvise => f.write_str("fadvise"),
            Kind::FAllocate => f.write_str("fallocate"),
            Kind::Fsync => f.write_str("fsync"),
            Kind::Link => f.write_str("link"),
            Kind::MAdvise => f.write_str("madvise"),
            Kind::Mkdir => f.write_str("mkdir"),
            Kind::Open => f.write_str("open"),
            Kind::Rename => f.write_str("rename"),
            Kind::Shutdown => f.write_str("shutdown"),
            Kind::Stat => f.write_str("stat"),
            Kind::Symlink => f.write_str("symlink"),
            Kind::SyncFileRange => f.write_str("sync_file_range"),
            Kind::Unlink => f.write_str("unlink"),
            Kind::UringCmd => f.write_str("uring_cmd"),
            Kind::Socket => f.write_str("socket"),
            Kind::Nop => f.write_str("nop"),
            Kind::Timeout => f.write_str("timeout"),
        }
    }
}

#[cfg(test)]
mod test {
    #[test]
    fn test_io_type_display() {
        assert_eq!(format!("{}", super::Kind::Read), "read");
        assert_eq!(format!("{}", super::Kind::Write), "write");
        assert_eq!(format!("{}", super::Kind::Recv), "recv");
        assert_eq!(format!("{}", super::Kind::Send), "send");
        assert_eq!(format!("{}", super::Kind::Accept), "accept");
        assert_eq!(format!("{}", super::Kind::Connect), "connect");
        assert_eq!(format!("{}", super::Kind::Unknown), "unknown");
        assert_eq!(format!("{}", super::Kind::Close), "close");
        assert_eq!(format!("{}", super::Kind::FAdvise), "fadvise");
        assert_eq!(format!("{}", super::Kind::FAllocate), "fallocate");
        assert_eq!(format!("{}", super::Kind::Fsync), "fsync");
        assert_eq!(format!("{}", super::Kind::Link), "link");
        assert_eq!(format!("{}", super::Kind::MAdvise), "madvise");
        assert_eq!(format!("{}", super::Kind::Mkdir), "mkdir");
        assert_eq!(format!("{}", super::Kind::Open), "open");
        assert_eq!(format!("{}", super::Kind::Rename), "rename");
        assert_eq!(format!("{}", super::Kind::Shutdown), "shutdown");
        assert_eq!(format!("{}", super::Kind::Stat), "stat");
        assert_eq!(format!("{}", super::Kind::Symlink), "symlink");
        assert_eq!(format!("{}", super::Kind::SyncFileRange), "sync_file_range");
        assert_eq!(format!("{}", super::Kind::Unlink), "unlink");
        assert_eq!(format!("{}", super::Kind::UringCmd), "uring_cmd");
        assert_eq!(format!("{}", super::Kind::Socket), "socket");
        assert_eq!(format!("{}", super::Kind::Nop), "nop");
        assert_eq!(format!("{}", super::Kind::Timeout), "timeout");
    }
}
