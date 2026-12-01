//! UDP client for the A2S query — the networking half of
//! `src/electron/a2s/a2s-client.ts`, over `std::net::UdpSocket`.
//!
//! Handles the challenge handshake modern Source servers require, split-reply
//! reassembly and per-call timeouts. Blocking on purpose: callers run it on a
//! thread, keeping this crate free of an async runtime.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use crate::a2s::{classify_reply, info_request, rules_request, A2sReply, SplitAssembler};

#[derive(Debug)]
pub enum QueryError {
    Io(io::Error),
    Decode(&'static str),
    Timeout,
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueryError::Io(e) => write!(f, "{e}"),
            QueryError::Decode(m) => f.write_str(m),
            QueryError::Timeout => f.write_str("query timed out"),
        }
    }
}

impl std::error::Error for QueryError {}

impl From<io::Error> for QueryError {
    fn from(e: io::Error) -> Self {
        QueryError::Io(e)
    }
}
use std::fmt;

/// One request leg: send, assemble the reply, report that leg's round trip.
fn query(socket: &UdpSocket, request: &[u8], timeout: Duration) -> Result<(Vec<u8>, Duration), QueryError> {
    let start = Instant::now();
    socket.send_to_wait(request, timeout)?;
    let deadline = start + timeout;
    let mut assembler = SplitAssembler::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(QueryError::Timeout);
        }
        match socket.recv_with_timeout(remaining) {
            Ok(datagram) => match assembler.push(&datagram) {
                Ok(Some(complete)) => return Ok((complete, start.elapsed())),
                Ok(None) => continue,
                Err(e) => return Err(QueryError::Decode(e.0)),
            },
            Err(QueryError::Timeout) => return Err(QueryError::Timeout),
            Err(e) => return Err(e),
        }
    }
}

/// A challenge-answered request: send, on a challenge reply resend with the
/// echoed number, then assemble the real reply. The returned duration is the
/// shortest leg round trip — the ping semantic GameDig reports (`shortestRTT`
/// across every request) — so a challenge round trip neither doubles the
/// number nor hides the pure-network minimum.
fn query_with_challenge(
    socket: &UdpSocket,
    build: impl Fn(Option<&[u8]>) -> Vec<u8>,
    timeout: Duration,
) -> Result<(Vec<u8>, Duration), QueryError> {
    let deadline = Instant::now() + timeout;
    let mut current = build(None);
    let mut shortest = Duration::MAX;
    // At most one challenge round-trip: a second challenge means the server is
    // not following the Source handshake and looping would just burn the budget.
    for _ in 0..2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (reply, leg_rtt) = query(socket, &current, remaining)?;
        shortest = shortest.min(leg_rtt);
        match classify_reply(&reply) {
            Some(A2sReply::Challenge(challenge)) => {
                current = build(Some(&challenge));
            }
            _ => return Ok((reply, shortest)),
        }
    }
    Err(QueryError::Decode("challenge handshake did not resolve"))
}

fn query_dayz(addr: SocketAddr) -> Result<UdpSocket, QueryError> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(addr)?;
    Ok(socket)
}

/// A2S_INFO reply body (the bytes after the 0x49 type byte) plus the round
/// trip of the answering request leg.
pub fn query_info(addr: SocketAddr, timeout: Duration) -> Result<(Vec<u8>, Duration), QueryError> {
    let socket = query_dayz(addr)?;
    let (reply, rtt) = query_with_challenge(&socket, info_request, timeout)?;
    match classify_reply(&reply) {
        Some(A2sReply::Info) => Ok((reply[5..].to_vec(), rtt)),
        _ => Err(QueryError::Decode("reply was not A2S_INFO")),
    }
}

/// A2S_RULES reply body (the bytes after the 0x45 type byte) plus the round
/// trip of the answering request leg.
pub fn query_rules(addr: SocketAddr, timeout: Duration) -> Result<(Vec<u8>, Duration), QueryError> {
    let socket = query_dayz(addr)?;
    let (reply, rtt) = query_with_challenge(&socket, rules_request, timeout)?;
    match classify_reply(&reply) {
        Some(A2sReply::Rules) => Ok((reply[5..].to_vec(), rtt)),
        _ => Err(QueryError::Decode("reply was not A2S_RULES")),
    }
}

/// Connect-latency probe: resolves the A2S_INFO handshake and reports the
/// round trip of the final request leg, which is what the UI shows as "ping".
pub fn ping(addr: SocketAddr, timeout: Duration) -> Result<Duration, QueryError> {
    let socket = query_dayz(addr)?;
    let (reply, rtt) = query_with_challenge(&socket, info_request, timeout)?;
    match classify_reply(&reply) {
        Some(_) => Ok(rtt),
        None => Err(QueryError::Decode("empty reply")),
    }
}

trait UdpExt {
    fn send_to_wait(&self, buf: &[u8], timeout: Duration) -> Result<(), QueryError>;
    fn recv_with_timeout(&self, timeout: Duration) -> Result<Vec<u8>, QueryError>;
}

impl UdpExt for UdpSocket {
    fn send_to_wait(&self, buf: &[u8], _timeout: Duration) -> Result<(), QueryError> {
        self.send(buf).map_err(QueryError::Io).map(|_| ())
    }

    fn recv_with_timeout(&self, timeout: Duration) -> Result<Vec<u8>, QueryError> {
        self.set_read_timeout(Some(timeout)).map_err(QueryError::Io)?;
        // Max UDP payload: an unfragmented reply bigger than this would be
        // truncated. (Real DayZ splits long RULES replies into <=MTU pieces.)
        let mut buf = vec![0u8; 65535];
        match self.recv(&mut buf) {
            Ok(n) => {
                buf.truncate(n);
                Ok(buf)
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut =>
            {
                Err(QueryError::Timeout)
            }
            Err(e) => Err(QueryError::Io(e)),
        }
    }
}
