//! AWS Lambda custom runtime. Only the controller's private trial grant can arm a worker.
#[allow(dead_code)]
#[path = "../plan.rs"]
mod plan;
mod worker;

use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    env,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
};

const MAX_PAYLOAD: usize = 6 * 1024 * 1024;

struct Response {
    request_id: Option<String>,
    body: Vec<u8>,
}

fn read_response(mut stream: impl BufRead, expected: u16) -> Result<Response> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        ensure!(
            stream.by_ref().take(16385).read_until(b'\n', &mut head)? > 0 && head.len() <= 16384,
            "invalid runtime headers"
        );
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers);
    ensure!(
        response.parse(&head)?.is_complete() && response.code == Some(expected),
        "runtime request failed"
    );
    let field = |key: &str| {
        response
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(key))
            .and_then(|h| std::str::from_utf8(h.value).ok())
    };
    let request_id = field("Lambda-Runtime-Aws-Request-Id").map(str::to_owned);
    let mut body = Vec::new();
    if let Some(encoding) = field("Transfer-Encoding") {
        ensure!(
            encoding.eq_ignore_ascii_case("chunked"),
            "unsupported transfer encoding"
        );
        loop {
            let mut line = String::new();
            stream.by_ref().take(128).read_line(&mut line)?;
            ensure!(line.ends_with("\r\n"), "bad chunk");
            let length = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16)?;
            if length == 0 {
                break;
            }
            let start = body.len();
            ensure!(length <= MAX_PAYLOAD - start, "runtime payload too large");
            body.resize(start + length, 0);
            stream.read_exact(&mut body[start..])?;
            let mut crlf = [0; 2];
            stream.read_exact(&mut crlf)?;
            ensure!(crlf == *b"\r\n", "bad chunk terminator");
        }
    } else if let Some(length) = field("Content-Length") {
        let length: usize = length.parse()?;
        ensure!(length <= MAX_PAYLOAD, "runtime payload too large");
        body.resize(length, 0);
        stream.read_exact(&mut body)?;
    } else {
        stream.take(MAX_PAYLOAD as u64 + 1).read_to_end(&mut body)?;
        ensure!(body.len() <= MAX_PAYLOAD, "runtime payload too large");
    }
    Ok(Response { request_id, body })
}

// Each transaction uses a new connection. A lost response must never replay an invocation.
fn request(api: &str, path: &str, payload: Option<&[u8]>) -> Result<Response> {
    let mut stream = TcpStream::connect(api)?;
    let (method, status) = if payload.is_some() {
        ("POST", 202)
    } else {
        ("GET", 200)
    };
    let body = payload.unwrap_or_default();
    write!(
        stream,
        "{method} /2018-06-01/runtime/invocation/{path} HTTP/1.1\r\nHost: {api}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    read_response(BufReader::new(stream), status)
}

fn main() -> Result<()> {
    let api = env::var("AWS_LAMBDA_RUNTIME_API")?;
    loop {
        let event = request(&api, "next", None)?;
        let id = event.request_id.context("missing request ID")?;
        ensure!(
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid request ID"
        );
        let (action, body) = match worker::handle(&event.body, &id) {
            Ok(body) if body.len() <= MAX_PAYLOAD => ("response", body),
            _ => (
                "error",
                serde_json::to_vec(&json!({
                    "errorType":"WorkerError", "errorMessage":"rejected trial or incomplete driver"
                }))?,
            ),
        };
        request(&api, &format!("{id}/{action}"), Some(&body))?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_framing_and_failures() {
        let response = read_response(&b"HTTP/1.1 200 OK\r\nlambda-runtime-aws-request-id: req\r\nContent-Length: 2\r\n\r\n{}"[..],200).unwrap();
        assert_eq!(response.request_id.as_deref(), Some("req"));
        assert_eq!(response.body, b"{}");
        let response = read_response(
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n1\r\n}\r\n0\r\n\r\n"
                [..],
            200,
        )
        .unwrap();
        assert_eq!(response.body, b"{}");
        assert!(read_response(&b"HTTP/1.1 500 Error\r\n\r\n"[..], 202).is_err());
        assert!(
            read_response(&b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n{}"[..], 200).is_err()
        );
        assert!(
            read_response(
                &b"HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\n\r\n"[..],
                200
            )
            .is_err()
        );
    }
}
