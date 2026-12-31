//! TCP Transport
//!
//! This module defines the default transport method used by `monerod`: TCP Sockets.
//!
//! Since TCP Sockets can only connect to IP addresses, it's implementation is constrained
//! to `Z: NetworkZone<Addr = SocketAddr>`
//!

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use futures::Stream;
use socket2::SockRef;
use tokio::net::{
    tcp::{OwnedReadHalf, OwnedWriteHalf},
    TcpListener, TcpSocket, TcpStream,
};
use tokio_util::codec::{FramedRead, FramedWrite};

use cuprate_wire::MoneroWireCodec;

use crate::{NetworkZone, Transport};

/// Classic, TCP Socket based default transport.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tcp;

#[derive(Debug, Clone)]
/// Mandatory parameters for starting the TCP p2p inbound listener
pub struct TcpServerConfig {
    /// Listening IPv4 Address.
    pub ipv4: Option<Ipv4Addr>,
    /// Listening IPv6 Address.
    pub ipv6: Option<Ipv6Addr>,

    /// Listening IPv4 Port.
    pub port: u16,

    /// Number of milliseconds before timeout at TCP writing
    _send_timeout: Duration,
}

impl Default for TcpServerConfig {
    fn default() -> Self {
        Self {
            ipv4: Some(Ipv4Addr::UNSPECIFIED),
            ipv6: None,
            port: 18081,
            _send_timeout: Duration::from_secs(20),
        }
    }
}

/// A set of listener to which new peers can connect to
pub struct TcpInBoundStream {
    /// IPv4 TCP listener
    listener_v4: Option<TcpListener>,
    /// IPv6 TCP listener
    listener_v6: Option<TcpListener>,
}

impl Stream for TcpInBoundStream {
    type Item = Result<
        (
            Option<SocketAddr>,
            FramedRead<OwnedReadHalf, MoneroWireCodec>,
            FramedWrite<OwnedWriteHalf, MoneroWireCodec>,
        ),
        std::io::Error,
    >;

    /// SAFETY: Caller must ensure that at least one of the listener is `Some`, otherwise this function
    /// will always return `Poll::Pending`
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.listener_v4
            .as_ref()
            .and_then(|l| match l.poll_accept(cx) {
                Poll::Ready(r) => Some(Poll::Ready(r)),
                Poll::Pending => None,
            })
            // This must be lazy, otherwise an IPv6 connection accepted at the same time as an IPv4 one is dropped.
            .or_else(|| {
                self.listener_v6
                    .as_ref()
                    .and_then(|l| match l.poll_accept(cx) {
                        Poll::Ready(r) => Some(Poll::Ready(r)),
                        Poll::Pending => None,
                    })
            })
            .unwrap_or(Poll::Pending)
            .map_ok(|(stream, mut addr)| {
                let ip = addr.ip().to_canonical();
                addr.set_ip(ip);

                let (read, write) = stream.into_split();
                (
                    Some(addr),
                    FramedRead::new(read, MoneroWireCodec::default()),
                    FramedWrite::new(write, MoneroWireCodec::default()),
                )
            })
            .map(Some)
    }
}

/// Binds an IPv6 only TCP listener.
///
/// `IPV6_V6ONLY` is set so that listening on `::` does not conflict with the IPv4 listener on `0.0.0.0`,
/// the default value of this option depends on the OS.
fn bind_ipv6(ip: Ipv6Addr, port: u16) -> Result<TcpListener, std::io::Error> {
    let socket = TcpSocket::new_v6()?;
    SockRef::from(&socket).set_only_v6(true)?;

    // Same options as [`TcpListener::bind`].
    #[cfg(not(windows))]
    socket.set_reuseaddr(true)?;
    socket.bind(SocketAddr::new(ip.into(), port))?;
    socket.listen(1024)
}

#[async_trait::async_trait]
impl<Z: NetworkZone<Addr = SocketAddr>> Transport<Z> for Tcp {
    type ClientConfig = ();
    type ServerConfig = TcpServerConfig;

    type Stream = FramedRead<OwnedReadHalf, MoneroWireCodec>;
    type Sink = FramedWrite<OwnedWriteHalf, MoneroWireCodec>;
    type Listener = TcpInBoundStream;

    async fn connect_to_peer(
        addr: Z::Addr,
        _config: &Self::ClientConfig,
    ) -> Result<(Self::Stream, Self::Sink), std::io::Error> {
        let (read, write) = TcpStream::connect(addr).await?.into_split();
        Ok((
            FramedRead::new(read, MoneroWireCodec::default()),
            FramedWrite::new(write, MoneroWireCodec::default()),
        ))
    }

    async fn incoming_connection_listener(
        config: Self::ServerConfig,
    ) -> Result<Self::Listener, std::io::Error> {
        // Start up the IPv4/6 listeners
        let ipv4_listener = if let Some(ipv4) = config.ipv4 {
            Some(TcpListener::bind(SocketAddr::new(ipv4.into(), config.port)).await?)
        } else {
            None
        };

        let ipv6_listener = match config.ipv6.map(|ipv6| bind_ipv6(ipv6, config.port)) {
            Some(Ok(listener)) => Some(listener),
            // The host may not support IPv6, carry on if we are listening on IPv4.
            Some(Err(e)) if ipv4_listener.is_some() => {
                tracing::warn!("Failed to start IPv6 inbound listener, only using IPv4: {e}");
                None
            }
            Some(Err(e)) => return Err(e),
            None => None,
        };

        Ok(TcpInBoundStream {
            listener_v4: ipv4_listener,
            listener_v6: ipv6_listener,
        })
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use crate::ClearNet;

    use super::*;

    /// Starts a listener with the given addresses on a free port, returning the port.
    async fn listener(ipv4: Option<Ipv4Addr>, ipv6: Option<Ipv6Addr>) -> (TcpInBoundStream, u16) {
        let port = std::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();

        let config = TcpServerConfig {
            ipv4,
            ipv6,
            port,
            ..Default::default()
        };

        let listener = <Tcp as Transport<ClearNet>>::incoming_connection_listener(config)
            .await
            .unwrap();

        (listener, port)
    }

    /// Both IPv4 and IPv6 connections must be accepted when listening on both unspecified addresses,
    /// even if they are made at the same time.
    #[tokio::test]
    async fn unspecified_addresses_accept_ipv4_and_ipv6() {
        // Some CI environments do not have IPv6.
        if std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_err() {
            return;
        }

        let (mut listener, port) =
            listener(Some(Ipv4Addr::UNSPECIFIED), Some(Ipv6Addr::UNSPECIFIED)).await;

        // Connect with both before accepting either.
        let _v4 = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let _v6 = TcpStream::connect((Ipv6Addr::LOCALHOST, port))
            .await
            .unwrap();

        let mut ips = Vec::new();
        for _ in 0..2 {
            let (addr, _, _) = tokio::time::timeout(Duration::from_secs(5), listener.next())
                .await
                .expect("connection was not accepted")
                .unwrap()
                .unwrap();
            ips.push(addr.unwrap().ip());
        }

        assert!(ips.contains(&Ipv4Addr::LOCALHOST.into()));
        assert!(ips.contains(&Ipv6Addr::LOCALHOST.into()));
    }

    /// Failing to bind the IPv6 address must not stop the IPv4 listener.
    #[tokio::test]
    async fn ipv6_bind_failure_falls_back_to_ipv4() {
        // An address from the documentation range, which can't be assigned to this host.
        let ipv6 = "2001:db8::1".parse().unwrap();

        let (listener, _) = listener(Some(Ipv4Addr::LOCALHOST), Some(ipv6)).await;

        assert!(listener.listener_v4.is_some());
        assert!(listener.listener_v6.is_none());
    }
}
