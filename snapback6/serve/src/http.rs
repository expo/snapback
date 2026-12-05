use std::{
    io::{self, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

use crate::server::{Exchange, Server};

const MAX_HEADERS: usize = 8 * 1024;
const IO_LIMIT: Duration = Duration::from_secs(3);

pub(super) fn serve(
    socket: &mut TcpStream,
    server: &mut Server,
    max_request: usize,
) -> io::Result<()> {
    socket.set_write_timeout(Some(IO_LIMIT))?;
    let mut request = Request {
        socket,
        started: Instant::now(),
    };
    let headers = request.headers()?;
    let Ok(headers) = std::str::from_utf8(&headers) else {
        return send(socket, "400 Bad Request", b"");
    };
    let mut lines = headers.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(path), Some("HTTP/1.1"), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return send(socket, "400 Bad Request", b"");
    };
    if method != "POST" {
        return send(socket, "405 Method Not Allowed", b"");
    }
    let bound = match path {
        "/v1/request" => max_request,
        "/v1/register" => 16,
        _ => return send(socket, "404 Not Found", b""),
    };
    let Some(length) = content_length(lines) else {
        return send(socket, "400 Bad Request", b"");
    };
    if length > bound {
        return send(socket, "413 Content Too Large", b"");
    }
    if path == "/v1/register" && length != 16 {
        return send(socket, "400 Bad Request", b"");
    }
    let mut body = Vec::new();
    (&mut request).take(length as u64).read_to_end(&mut body)?;
    if body.len() != length {
        return send(socket, "400 Bad Request", b"");
    }
    if path == "/v1/register" {
        server
            .try_register(body.try_into().expect("registration length was checked"))
            .map_err(io::Error::other)?;
        send(socket, "204 No Content", b"")
    } else {
        let reply = server
            .try_exchange(Exchange::Request(&body), true)
            .map_err(io::Error::other)?;
        send(socket, "200 OK", &reply)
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
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&byte))
            || value
                .bytes()
                .any(|byte| byte.is_ascii_control() && byte != b'\t')
        {
            return None;
        }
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

#[cfg(all(test, unix))]
mod tests {
    use std::{
        io::{BufRead, BufReader},
        net::{Shutdown, TcpListener},
    };

    use super::*;
    use crate::{Limits, shipped_store};

    #[test]
    fn oversized_request_leaves_the_entire_body_unread() {
        const LIMIT: usize = 8545;
        const WAIT: Duration = Duration::from_secs(10);
        let directory = tempfile::tempdir().unwrap();
        let limits = Limits {
            run: 2,
            kept: 192,
            rows: 256,
            gone: 256,
        };
        let mut server =
            Server::open_persistent(directory.path(), shipped_store, 1, limits).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect_timeout(&listener.local_addr().unwrap(), WAIT).unwrap();
        client.set_read_timeout(Some(WAIT)).unwrap();
        client.set_write_timeout(Some(WAIT)).unwrap();
        let body = vec![b'x'; LIMIT + 1];
        write!(
            client,
            "POST /v1/request HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        client.write_all(&body).unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let (mut socket, _) = listener.accept().unwrap();
        serve(&mut socket, &mut server, LIMIT).unwrap();
        let mut status = String::new();
        BufReader::new(client).read_line(&mut status).unwrap();
        assert_eq!(status, "HTTP/1.1 413 Content Too Large\r\n");
        let mut remaining = Vec::new();
        socket.read_to_end(&mut remaining).unwrap();
        assert_eq!(remaining.len(), body.len(), "some request bytes were read");
        assert_eq!(remaining, body);
    }
}
