//! End-to-end test of the UDP query path against a fake DayZ server running on
//! loopback: challenge handshake, split replies, timeout.

use std::net::UdpSocket;
use std::time::Duration;

use launcher_core::a2s::*;
use launcher_core::a2s_client::*;

/// Runs `responder` on a UDP socket bound to an ephemeral loopback port and
/// returns the address to query.
fn fake_server<F: Fn(&UdpSocket, &[u8], std::net::SocketAddr) + Send + 'static>(
    responder: F,
) -> std::net::SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while let Ok((n, from)) = socket.recv_from(&mut buf) {
            responder(&socket, &buf[..n], from);
        }
    });
    addr
}

fn info_body() -> Vec<u8> {
    let mut out = vec![17u8];
    for s in ["Fake DayZ", "chernarusplus", "dayz", "DayZ"] {
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    }
    out.extend_from_slice(&(221100u32 as u16).to_le_bytes()); // 16-bit field: truncated, as real servers send it
    out.extend_from_slice(&[42, 60, 0, 0x64, 0x77, 0, 0]);
    out.extend_from_slice(b"1.29.0\0");
    out
}

#[test]
fn query_info_handles_the_challenge_handshake() {
    let body = info_body();
    let addr = fake_server(move |socket, req, from| {
        if req[4] == 0x54 && req.len() == 5 + "Source Engine Query\0".len() {
            // No challenge echoed yet → answer with one.
            let mut reply = vec![0xff, 0xff, 0xff, 0xff, 0x41, 0xaa, 0xbb, 0xcc, 0xdd];
            socket.send_to(&reply, from).unwrap();
            reply.clear();
        } else if req[4] == 0x54 {
            let mut reply = vec![0xff, 0xff, 0xff, 0xff, 0x49];
            reply.extend_from_slice(&body);
            socket.send_to(&reply, from).unwrap();
        }
    });

    let (body, _rtt) = query_info(addr, Duration::from_secs(5)).unwrap();
    let info = parse_info(&body).unwrap();
    assert_eq!(info.name, "Fake DayZ");
    assert_eq!(info.players, 42);
    assert_eq!(info.max_players, 60);
}

#[test]
fn query_info_reassembles_a_split_reply() {
    let body = info_body();
    let addr = fake_server(move |socket, req, from| {
        if req[4] == 0x54 && req.len() > 5 + "Source Engine Query\0".len() {
            // Challenge echoed → split the INFO reply into two fragments.
            let mut reply = vec![0xff, 0xff, 0xff, 0xff, 0x49];
            reply.extend_from_slice(&body);
            let mid = reply.len() / 2;
            for (i, piece) in [reply[..mid].to_vec(), reply[mid..].to_vec()]
                .iter()
                .enumerate()
            {
                let mut frag = vec![0xfe, 0xff, 0xff, 0xff];
                frag.extend_from_slice(&7i32.to_le_bytes());
                frag.extend_from_slice(&[2, i as u8, 0xe0, 0x04]);
                frag.extend_from_slice(piece);
                socket.send_to(&frag, from).unwrap();
            }
        } else if req[4] == 0x54 {
            socket
                .send_to(&[0xff, 0xff, 0xff, 0xff, 0x41, 1, 2, 3, 4], from)
                .unwrap();
        }
    });

    let (reply, _rtt) = query_info(addr, Duration::from_secs(5)).unwrap();
    let info = parse_info(&reply).unwrap();
    assert_eq!(info.name, "Fake DayZ");
}

#[test]
fn query_times_out_when_nothing_answers() {
    // Bind and immediately drop a socket so the port answers nothing.
    let addr = "127.0.0.1:1".parse().unwrap(); // port 1: nothing listens, ICMP refused → timeout path
    let err = query_info(addr, Duration::from_millis(300)).unwrap_err();
    assert!(matches!(err, QueryError::Timeout | QueryError::Io(_)));
}
