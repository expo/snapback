use std::{
    io::{self, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

use crate::server::{Exchange, Server};

const MAX_HEADERS: usize = 8 * 1024;
const IO_LIMIT: Duration = Duration::from_secs(3);

pub(super) fn serve(
    mut socket: TcpStream,
    server: &mut Server,
    max_request: usize,
) -> io::Result<()> {
    socket.set_write_timeout(Some(IO_LIMIT))?;
    let mut request = Request {
        socket: &mut socket,
        started: Instant::now(),
    };
    let headers = request.headers()?;
    let Ok(headers) = std::str::from_utf8(&headers) else {
        return send(&mut socket, "400 Bad Request", b"");
    };
    let mut lines = headers.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(path), Some("HTTP/1.1"), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return send(&mut socket, "400 Bad Request", b"");
    };
    if method != "POST" {
        return send(&mut socket, "405 Method Not Allowed", b"");
    }
    let bound = match path {
        "/v1/request" => max_request,
        "/v1/register" => 16,
        _ => return send(&mut socket, "404 Not Found", b""),
    };
    let Some(length) = content_length(lines) else {
        return send(&mut socket, "400 Bad Request", b"");
    };
    if length > bound {
        return send(&mut socket, "413 Content Too Large", b"");
    }
    if path == "/v1/register" && length != 16 {
        return send(&mut socket, "400 Bad Request", b"");
    }
    let mut body = Vec::new();
    (&mut request).take(length as u64).read_to_end(&mut body)?;
    if body.len() != length {
        return send(&mut socket, "400 Bad Request", b"");
    }
    if path == "/v1/register" {
        server
            .try_register(body.try_into().expect("registration length was checked"))
            .map_err(io::Error::other)?;
        send(&mut socket, "204 No Content", b"")
    } else {
        let reply = server
            .try_exchange(Exchange::Request(&body), true)
            .map_err(io::Error::other)?;
        send(&mut socket, "200 OK", &reply)
    }
}

struct Request<'a> {
    socket: &'a mut TcpStream,
    started: Instant,
}

impl Request<'_> {
    fn headers(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut byte = [0];
        // Read up to the empty line so a 413 never consumes the body.
        while bytes.len() < MAX_HEADERS {
            self.read_exact(&mut byte)?;
            bytes.push(byte[0]);
            if bytes.ends_with(b"\r\n\r\n") {
                bytes.truncate(bytes.len() - 4);
                return Ok(bytes);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request headers exceed 8 KiB",
        ))
    }
}

impl Read for Request<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let left = IO_LIMIT
            .checked_sub(self.started.elapsed())
            .filter(|left| !left.is_zero())
            .ok_or(io::ErrorKind::TimedOut)?;
        self.socket.set_read_timeout(Some(left))?;
        self.socket.read(bytes)
    }
}

fn content_length(lines: std::str::Split<'_, &str>) -> Option<usize> {
    let mut result = None;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("Transfer-Encoding") {
            return None;
        }
        if name.eq_ignore_ascii_case("Content-Length") {
            let value = value.trim_matches([' ', '\t']);
            if result.is_some() || value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // A valid decimal beyond usize also exceeds every configured bound.
            result = Some(value.parse().unwrap_or(usize::MAX));
        }
    }
    result
}

fn send(socket: &mut TcpStream, status: &str, body: &[u8]) -> io::Result<()> {
    write!(socket, "HTTP/1.1 {status}\r\nConnection: close\r\n")?;
    if status != "204 No Content" {
        write!(socket, "Content-Length: {}\r\n", body.len())?;
    }
    socket.write_all(b"\r\n")?;
    socket.write_all(body)
}
