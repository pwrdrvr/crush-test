//! One in-flight HTTP/1.1 request per persistent TCP lane. Never follow redirects.
use crate::plan::{Fixture, Plan, Sequence, Variables, check};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
    time::{Instant, timeout},
};

pub struct Lane<S = TcpStream> {
    socket: S,
    request: Vec<u8>,
    response: Vec<u8>,
    expected: Vec<u8>,
}

const HEAD: usize = 4096;
const MAX_INFORMATIONAL: usize = 16;

#[derive(Debug, PartialEq, Eq)]
enum Header {
    Informational(usize),
    Final(usize),
}

fn header(data: &[u8], r: &Fixture, expected: usize, id: u64) -> io::Result<Option<Header>> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut message = httparse::Response::new(&mut headers);
    let n = match message.parse(data).map_err(io::Error::other)? {
        httparse::Status::Partial => return Ok(None),
        httparse::Status::Complete(n) => n,
    };
    let interim = matches!(message.code, Some(100 | 102..=199));
    check(
        message.version == Some(1) && (interim || message.code == Some(r.status())) && n <= HEAD,
        "HTTP status/version",
    )?;
    let mut length = None;
    let mut sequence = None;
    for h in message.headers {
        if h.name.eq_ignore_ascii_case("content-length") {
            check(length.is_none(), "duplicate length")?;
            length = Some(parse_number(h.value)?);
        } else if !interim
            && r.sequence == Sequence::Echo
            && h.name.eq_ignore_ascii_case("x-sequence")
        {
            check(sequence.is_none(), "duplicate sequence")?;
            sequence = Some(parse_number(h.value)?);
        } else if h.name.eq_ignore_ascii_case("transfer-encoding")
            || h.name.eq_ignore_ascii_case("content-encoding")
            || (h.name.eq_ignore_ascii_case("connection")
                && !h.value.eq_ignore_ascii_case(b"keep-alive"))
        {
            return Err(io::Error::other("unsupported framing"));
        }
    }
    if interim {
        check(length.is_none(), "length on informational response")?;
        return Ok(Some(Header::Informational(n)));
    }
    // HEAD and 304 can carry the length of the corresponding representation.
    // A 204 cannot have Content-Length. Persistent 205 needs explicit zero.
    let framed = if r.status() == 204 {
        length.is_none()
    } else {
        r.method() == "HEAD" || r.status() == 304 || length == Some(expected as u64)
    };
    check(
        framed && (r.sequence != Sequence::Echo || sequence == Some(id)),
        "wrong length or sequence",
    )?;
    Ok(Some(Header::Final(n)))
}

fn parse_number(value: &[u8]) -> io::Result<u64> {
    check(
        !value.is_empty() && value.iter().all(u8::is_ascii_digit),
        "unsigned decimal header",
    )?;
    std::str::from_utf8(value)
        .map_err(io::Error::other)?
        .parse()
        .map_err(io::Error::other)
}

fn warm_pause(now: Instant, until: Instant, spacing: Duration) -> Duration {
    if spacing < Duration::from_millis(1) {
        Duration::ZERO
    } else {
        spacing.min(until.saturating_duration_since(now))
    }
}

impl Lane {
    pub async fn open(
        source: Ipv4Addr,
        target: SocketAddrV4,
        max_response: usize,
    ) -> io::Result<Self> {
        let fd = TcpSocket::new_v4()?;
        fd.bind(SocketAddrV4::new(source, 0).into())?;
        let socket = timeout(Duration::from_secs(4), fd.connect(target.into())).await??;
        socket.set_nodelay(true)?;
        check(
            socket.peer_addr()? == target.into() && socket.local_addr()?.ip() == source,
            "wrong peer",
        )?;
        Ok(Self::new(socket, max_response))
    }

    pub fn port(&self) -> io::Result<u16> {
        Ok(self.socket.local_addr()?.port())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Lane<S> {
    fn new(socket: S, max_response: usize) -> Self {
        Self {
            socket,
            request: Vec::with_capacity(1024),
            response: vec![0; HEAD + max_response],
            expected: Vec::new(),
        }
    }

    pub fn prepare(&mut self, r: &Fixture, vars: Variables) {
        self.request.clear();
        let method = r.method();
        let host = r.host.as_deref().unwrap_or("benchmark");
        let size = r.request.len_at(vars);
        self.request
            .reserve_exact(size + 512 + r.path.len() + host.len());
        write!(
            &mut self.request,
            "{method} {} HTTP/1.1\r\nHost: {host}\r\n",
            r.path
        )
        .expect("Vec writer");
        if size != 0 || r.content_type.is_some() || matches!(method, "POST" | "PUT" | "PATCH") {
            let media = r.content_type.as_deref().unwrap_or("application/json");
            write!(
                &mut self.request,
                "Content-Type: {media}\r\nContent-Length: {size}\r\n"
            )
            .expect("Vec writer");
        }
        if r.sequence != Sequence::None {
            write!(&mut self.request, "X-Sequence: {}\r\n", vars.index).expect("Vec writer");
        }
        self.request.extend_from_slice(b"\r\n");
        r.request.append(&mut self.request, vars);
        if r.response.bytes().is_none() {
            self.expected.clear();
            self.expected.reserve_exact(r.response.bound());
            r.response.append(&mut self.expected, vars);
        }
    }

    pub async fn exchange(&mut self, r: &Fixture, id: u64, written: &mut bool) -> io::Result<()> {
        self.socket.write_all(&self.request).await?;
        *written = true;
        let expected = r.response.bytes().unwrap_or(&self.expected);
        let mut n = 0;
        let mut interim = 0;
        let offset = loop {
            let bytes = self.socket.read(&mut self.response[n..]).await?;
            check(bytes > 0, "early EOF")?;
            n += bytes;
            // Parse every complete header in this read before waiting for
            // another byte. A single read can include the entire final body.
            let mut used = 0;
            let mut final_len = None;
            while used < n {
                match header(&self.response[used..n], r, expected.len(), id)? {
                    Some(Header::Informational(len)) => {
                        interim += 1;
                        check(
                            interim <= MAX_INFORMATIONAL,
                            "too many informational responses",
                        )?;
                        used += len;
                    }
                    Some(Header::Final(len)) => {
                        final_len = Some(len);
                        break;
                    }
                    None => break,
                }
            }
            if used != 0 {
                self.response.copy_within(used..n, 0);
                n -= used;
            }
            if let Some(pos) = final_len {
                break pos;
            }
            check(n < HEAD, "oversized HTTP header")?;
        };
        let stop = offset + expected.len();
        check(n <= stop, "extra response bytes")?;
        self.socket.read_exact(&mut self.response[n..stop]).await?;
        check(
            &self.response[offset..stop] == expected,
            "response body mismatch",
        )
    }

    pub async fn warm(
        &mut self,
        plan: &Plan,
        lane: usize,
        until: Instant,
        spacing: Duration,
    ) -> io::Result<u64> {
        let mut n = 0;
        let vars = Variables::warm(lane);
        // Always validate the socket once, including for a zero-length warmup.
        while n == 0 || Instant::now() < until {
            // Mirror this lane's actual rotation, even if it is the only lane.
            let route = plan.route(lane as u64 + n * plan.lanes as u64);
            self.prepare(route, vars);
            let mut written = false;
            timeout(
                Duration::from_secs(4),
                self.exchange(route, vars.index, &mut written),
            )
            .await??;
            n += 1;
            let pause = warm_pause(Instant::now(), until, spacing);
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_generic_requests_use_exact_wire_bytes() -> io::Result<()> {
        let (stream, _) = tokio::io::duplex(128);
        let mut lane = Lane::new(stream, 128);
        let legacy = Fixture {
            path: "/echo".into(),
            request: "{}".into(),
            ..Fixture::default()
        };
        lane.prepare(&legacy, Variables::arrival(8, 2));
        assert_eq!(lane.request,b"POST /echo HTTP/1.1\r\nHost: benchmark\r\nContent-Type: application/json\r\nContent-Length: 2\r\nX-Sequence: 8\r\n\r\n{}");
        let mut p: Plan = serde_json::from_str(include_str!("../profiles/http.json"))?;
        lane.prepare(&p.routes[0], Variables::arrival(0, 32));
        assert_eq!(
            lane.request,
            b"GET /health HTTP/1.1\r\nHost: service.example\r\n\r\n"
        );
        p.routes[0].sequence = Sequence::Send;
        lane.prepare(&p.routes[0], Variables::arrival(2, 32));
        assert!(lane.request.ends_with(b"X-Sequence: 2\r\n\r\n"));
        assert!(
            header(
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n",
                &p.routes[0],
                3,
                2
            )?
            .is_some()
        );
        let head = Fixture {
            method: Some("HEAD".into()),
            sequence: Sequence::None,
            ..Fixture::default()
        };
        assert!(
            header(
                b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n",
                &head,
                0,
                0
            )?
            .is_some()
        );
        Ok(())
    }

    #[test]
    fn informational_replies_preserve_the_buffered_final_response() -> io::Result<()> {
        let p: Plan = serde_json::from_str(include_str!("../profiles/http.json"))?;
        let route = &p.routes[0];
        let hints = "HTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\n";
        let final_reply = "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nok\n";
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?
            .block_on(async {
                for size in [1, 17, HEAD] {
                    let (client, mut server) = tokio::io::duplex(size);
                    let mut lane = Lane::new(client, p.max_response());
                    for index in 0..2 {
                        lane.prepare(route, Variables::arrival(index, 1));
                        let request = lane.request.clone();
                        let response = format!("HTTP/1.1 100 Continue\r\n\r\n{hints}{final_reply}");
                        let peer = tokio::spawn(async move {
                            let mut buf = vec![0; request.len()];
                            server.read_exact(&mut buf).await.unwrap();
                            assert_eq!(buf, request);
                            server.write_all(response.as_bytes()).await.unwrap();
                            server
                        });
                        let mut written = false;
                        timeout(
                            Duration::from_secs(1),
                            lane.exchange(route, index, &mut written),
                        )
                        .await??;
                        assert!(written);
                        server = peer.await.unwrap();
                    }
                }
                for response in [
                    hints.to_owned(),
                    format!("HTTP/1.1 101 Switching Protocols\r\n\r\n{final_reply}"),
                    format!("HTTP/1.1 103 Hints\r\nContent-Length: 0\r\n\r\n{final_reply}"),
                    format!(
                        "HTTP/1.1 100 Continue\r\nTransfer-Encoding: chunked\r\n\r\n{final_reply}"
                    ),
                    format!("{hints}{}", final_reply.replace("200", "503")),
                    format!("{hints}{}", final_reply.replace("ok", "no")),
                    format!("{}{final_reply}", hints.repeat(MAX_INFORMATIONAL + 1)),
                    format!("HTTP/1.1 103 Hints\r\nX-Sequence: 7\r\n\r\n{final_reply}"),
                ] {
                    let (client, mut server) = tokio::io::duplex(HEAD);
                    let mut lane = Lane::new(client, p.max_response());
                    let mut route = route.clone();
                    if response.contains("X-Sequence") {
                        route.sequence = Sequence::Echo;
                    }
                    lane.prepare(&route, Variables::arrival(7, 1));
                    server.write_all(response.as_bytes()).await?;
                    server.shutdown().await?;
                    let mut written = false;
                    assert!(
                        lane.exchange(&route, 7, &mut written).await.is_err(),
                        "{response}"
                    );
                    assert!(written);
                }
                Ok(())
            })
    }

    #[test]
    fn persistent_fragmented_dynamic_and_binary_replies() -> io::Result<()> {
        let p: Plan = serde_json::from_str(include_str!("../profiles/mixed.json"))?;
        p.validate()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?
            .block_on(async {
                for fault in [None, Some(0), Some(1), Some(2)] {
                    let (left, mut right) = tokio::io::duplex(5);
                    let mut lane = Lane::new(left, p.max_response());
                    for step in 0..6 {
                        let index = step + 96;
                        let vars = Variables::arrival(index, p.lanes);
                        let route = p.route(index);
                        lane.prepare(route, vars);
                        let expected = lane.request.clone();
                        let mut body = match step % 3 {
                            0 => {
                                format!(r#"{{"lane":{},"seq":3,"id":{index}}}"#, step).into_bytes()
                            }
                            1 => vec![0, 255, 128],
                            _ => vec![],
                        };
                        assert!(expected.ends_with(&body));
                        if fault == Some(step) && !body.is_empty() {
                            body[0] ^= 1;
                        }
                        let status = match step % 3 {
                            0 => 200,
                            1 => 201,
                            _ if fault == Some(step) => 200,
                            _ => 204,
                        };
                        let mut response = format!("HTTP/1.1 {status} response\r\n");
                        if !body.is_empty() {
                            response.push_str(&format!("Content-Length: {}\r\n", body.len()));
                        }
                        response.push_str("\r\n");
                        let peer = tokio::spawn(async move {
                            let mut buf = vec![0; expected.len()];
                            right.read_exact(&mut buf).await.unwrap();
                            assert_eq!(buf, expected);
                            right.write_all(response.as_bytes()).await.unwrap();
                            right.write_all(&body).await.unwrap();
                            right
                        });
                        let mut written = false;
                        let ok = timeout(
                            Duration::from_secs(3),
                            lane.exchange(route, index, &mut written),
                        )
                        .await?
                        .is_ok();
                        right = peer.await.unwrap();
                        assert!(written);
                        assert_eq!(ok, fault != Some(step));
                        if !ok {
                            break;
                        }
                    }
                }
                Ok(())
            })
    }
    #[test]
    fn single_lane_warms_the_seeded_route_mix() -> io::Result<()> {
        let mut p: Plan = serde_json::from_str(include_str!("../profiles/http.json"))?;
        p.seed = 1;
        p.lanes = 1;
        p.routes = ["a", "b", "c"]
            .map(|name| Fixture {
                path: format!("/{name}"),
                name: Some(name.into()),
                ..p.routes[0].clone()
            })
            .into();
        p.validate()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?
            .block_on(async {
                let (left, mut right) = tokio::io::duplex(8);
                let mut lane = Lane::new(left, p.max_response());
                let peer = tokio::spawn(async move {
                    for path in ["b", "c", "a"] {
                        let request =
                            format!("GET /{path} HTTP/1.1\r\nHost: service.example\r\n\r\n");
                        let mut buf = vec![0; request.len()];
                        right.read_exact(&mut buf).await.unwrap();
                        assert_eq!(buf, request.as_bytes());
                        right
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nok\n")
                            .await
                            .unwrap();
                    }
                });
                let until = Instant::now() + Duration::from_millis(25);
                assert_eq!(lane.warm(&p, 0, until, Duration::from_millis(10)).await?, 3);
                peer.await.unwrap();
                Ok(())
            })
    }

    #[test]
    fn slow_lanes_never_sleep_past_warmup() {
        let now = Instant::now();
        let until = now + Duration::from_secs(1);
        let spacing = Duration::from_secs(120);
        assert_eq!(warm_pause(now, until, spacing), Duration::from_secs(1));
        assert_eq!(warm_pause(until, until, spacing), Duration::ZERO);
        assert_eq!(warm_pause(until + spacing, until, spacing), Duration::ZERO);
        assert_eq!(
            warm_pause(now, until, Duration::from_millis(8)),
            Duration::from_millis(8)
        );
    }

    #[test]
    fn incomplete_and_bad_headers() {
        let header = |bytes: &[u8], n, id| super::header(bytes, &Fixture::default(), n, id);
        let s = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nx-sequence: 98\r\n\r\n";
        for i in 0..s.len() {
            assert_eq!(header(&s.as_bytes()[..i], 2, 98).unwrap(), None);
        }
        assert_eq!(
            header(s.as_bytes(), 2, 98).unwrap(),
            Some(Header::Final(s.len()))
        );
        assert!(header(s.as_bytes(), 3, 98).is_err());
        assert!(header(s.as_bytes(), 2, 96).is_err());
        for bad in [
            s.replace("200", "503"),
            s.replace("Length: 2", "Length: +2"),
            s.replace("Length: 2", "Length: "),
            s.replace("sequence: 98", "sequence: +98"),
            s.replace("x-sequence", "Transfer-Encoding: chunked\r\nx-sequence"),
            s.replace("x-sequence", "Content-Length: 2\r\nx-sequence"),
        ] {
            assert!(header(bad.as_bytes(), 2, 98).is_err());
        }
    }
}
