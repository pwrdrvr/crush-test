//! One in-flight request per persistent TCP lane. Deliberately small protocol for
//! the benchmark fixtures. Reject ambiguous framing, compression and redirects.
use crate::plan::{Fixture, check};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, TcpStream},
    time::timeout,
};

pub struct Lane {
    socket: TcpStream,
    request: Vec<u8>,
    response: Vec<u8>,
}

const HEAD: usize = 4096;

fn header(data: &[u8], expected: usize, id: u64) -> io::Result<Option<usize>> {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut message = httparse::Response::new(&mut headers);
    let n = match message.parse(data).map_err(io::Error::other)? {
        httparse::Status::Partial => return Ok(None),
        httparse::Status::Complete(n) => n,
    };
    check(
        message.version == Some(1) && message.code == Some(200) && n <= HEAD,
        "HTTP status/version",
    )?;
    let mut length = None;
    let mut sequence = None;
    for h in message.headers {
        if h.name.eq_ignore_ascii_case("content-length") {
            check(length.is_none(), "duplicate length")?;
            length = Some(parse_number(h.value)?);
        } else if h.name.eq_ignore_ascii_case("x-sequence") {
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
    check(
        length == Some(expected as u64) && sequence == Some(id),
        "wrong length or sequence",
    )?;
    Ok(Some(n))
}

fn parse_number(value: &[u8]) -> io::Result<u64> {
    std::str::from_utf8(value)
        .map_err(io::Error::other)?
        .parse()
        .map_err(io::Error::other)
}

impl Lane {
    pub async fn open(source: Ipv4Addr, target: SocketAddrV4) -> io::Result<Self> {
        let fd = TcpSocket::new_v4()?;
        fd.bind(SocketAddrV4::new(source, 0).into())?;
        let socket = timeout(Duration::from_secs(4), fd.connect(target.into())).await??;
        socket.set_nodelay(true)?;
        check(
            socket.peer_addr()? == target.into() && socket.local_addr()?.ip() == source,
            "wrong peer",
        )?;
        Ok(Self {
            socket,
            request: Vec::with_capacity(1024),
            response: vec![0; HEAD + 65536],
        })
    }

    pub fn port(&self) -> io::Result<u16> {
        Ok(self.socket.local_addr()?.port())
    }

    pub fn prepare(&mut self, r: &Fixture, id: u64) {
        self.request.clear();
        write!(&mut self.request, "POST {} HTTP/1.1\r\nHost: benchmark\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Sequence: {}\r\n\r\n",
            r.path, r.request.len(), id).expect("Vec writer");
        self.request.extend_from_slice(r.request.as_bytes());
    }

    pub async fn exchange(&mut self, r: &Fixture, id: u64, written: &mut bool) -> io::Result<()> {
        self.socket.write_all(&self.request).await?;
        *written = true;
        let mut n = 0;
        let offset = loop {
            let bytes = self.socket.read(&mut self.response[n..]).await?;
            check(bytes > 0, "early EOF")?;
            n += bytes;
            if let Some(pos) = header(&self.response[..n], r.response.len(), id)? {
                break pos;
            }
            check(n < HEAD, "oversized HTTP header")?;
        };
        let stop = offset + r.response.len();
        check(n <= stop, "extra response bytes")?;
        self.socket.read_exact(&mut self.response[n..stop]).await?;
        check(
            &self.response[offset..stop] == r.response.as_bytes(),
            "response body mismatch",
        )
    }

    pub async fn warm(
        &mut self,
        route: &Fixture,
        id: u64,
        until: Instant,
        spacing: Duration,
    ) -> io::Result<u64> {
        let mut n = 0;
        loop {
            self.prepare(route, id);
            let mut written = false;
            timeout(
                Duration::from_secs(4),
                self.exchange(route, id, &mut written),
            )
            .await??;
            n += 1;
            if Instant::now() >= until {
                return Ok(n);
            }
            if spacing >= Duration::from_millis(1) {
                tokio::time::sleep(spacing).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incomplete_and_bad_headers() {
        let s = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nx-sequence: 98\r\n\r\n";
        for i in 0..s.len() {
            assert_eq!(header(&s.as_bytes()[..i], 2, 98).unwrap(), None);
        }
        assert_eq!(header(s.as_bytes(), 2, 98).unwrap(), Some(s.len()));
        assert!(header(s.as_bytes(), 3, 98).is_err());
        assert!(header(s.as_bytes(), 2, 96).is_err());
        for bad in [
            s.replace("200", "503"),
            s.replace("x-sequence", "Transfer-Encoding: chunked\r\nx-sequence"),
            s.replace("x-sequence", "Content-Length: 2\r\nx-sequence"),
        ] {
            assert!(header(bad.as_bytes(), 2, 98).is_err());
        }
    }
}
