//! Local RUSQL server: newline JSON agent protocol over TCP and an optional
//! HTTP endpoint used by the bundled browser GUI.
//!
//! Usage: rusql-server DATABASE [--listen 127.0.0.1:7878] [--http]
//!        [--read-only | --preview-only | --allow-write] [--token TOKEN]
//! When `RUSQL_SERVER_TOKEN` or `--token` is set, TCP clients must send
//! `AUTH <token>` as their first line and HTTP clients must send
//! `Authorization: Bearer <token>`.
use rusql::agent::{Access, Policy, Session};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

const GUI: &str = include_str!("../../gui/index.html");

struct Config {
    path: String,
    listen: String,
    http: bool,
    access: Access,
    token: Option<String>,
    tables: Vec<String>,
}

fn parse_args() -> Result<Config, String> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("DATABASE path is required")?;
    let mut config = Config {
        path,
        listen: "127.0.0.1:7878".into(),
        http: false,
        access: Access::ReadOnly,
        token: std::env::var("RUSQL_SERVER_TOKEN")
            .ok()
            .filter(|v| !v.is_empty()),
        tables: Vec::new(),
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--listen" => config.listen = args.next().ok_or("--listen requires ADDR")?,
            "--http" => config.http = true,
            "--read-only" => config.access = Access::ReadOnly,
            "--preview-only" => config.access = Access::PreviewOnly,
            "--allow-write" => config.access = Access::Write,
            "--token" => config.token = args.next(),
            "--table" => config
                .tables
                .push(args.next().ok_or("--table requires NAME")?),
            "-h" | "--help" => {
                println!("rusql-server DATABASE [--listen ADDR] [--http] [--read-only|--preview-only|--allow-write] [--token TOKEN] [--table NAME]");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(config)
}

fn session_for(config: &Config) -> Result<Session, String> {
    let policy = Policy {
        access: config.access,
        tables: config.tables.clone(),
        ..Policy::default()
    };
    Session::open(&config.path, policy).map_err(|error| error.to_string())
}

fn authorized(config: &Config, provided: Option<&str>) -> bool {
    match &config.token {
        None => true,
        Some(expected) => provided.is_some_and(|value| value.trim() == expected),
    }
}

fn handle_tcp(config: Arc<Config>, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);
    let mut writer = stream;
    let mut session = match session_for(&config) {
        Ok(session) => session,
        Err(error) => {
            let _ = writeln!(
                writer,
                "{{\"ok\":false,\"error\":{{\"code\":\"open_failed\",\"message\":\"{error}\"}}}}"
            );
            return;
        }
    };
    let mut line = String::new();
    let mut authenticated = config.token.is_none();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !authenticated {
            let provided = trimmed.strip_prefix("AUTH ").map(str::trim);
            if authorized(&config, provided) {
                authenticated = true;
                let _ = writeln!(
                    writer,
                    "{{\"ok\":true,\"result\":{{\"authenticated\":true}}}}"
                );
                let _ = writer.flush();
            } else {
                let _ = writeln!(writer, "{{\"ok\":false,\"error\":{{\"code\":\"not_allowed\",\"message\":\"authentication required\"}}}}");
                let _ = writer.flush();
                break;
            }
            continue;
        }
        let reply = session.handle(trimmed);
        if writeln!(writer, "{reply}").is_err() || writer.flush().is_err() {
            break;
        }
    }
}

fn read_http_request(
    stream: &mut TcpStream,
) -> Result<(String, String, Vec<String>, Vec<u8>), String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).map_err(|error| error.to_string())?;
        if n == 0 {
            return Err("connection closed".into());
        }
        buffer.extend_from_slice(&chunk[..n]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return Err("request headers too large".into());
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or("missing request line")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).map_err(|error| error.to_string())?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    let headers = head
        .split("\r\n")
        .skip(1)
        .map(str::to_string)
        .collect::<Vec<_>>();
    Ok((method, path, headers, body))
}

fn http_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn handle_http(config: Arc<Config>, mut stream: TcpStream) {
    let (method, path, headers, body) = match read_http_request(&mut stream) {
        Ok(request) => request,
        Err(error) => {
            http_response(&mut stream, "400 Bad Request", "text/plain", &error);
            return;
        }
    };
    if method == "OPTIONS" {
        http_response(&mut stream, "204 No Content", "text/plain", "");
        return;
    }
    let bearer = headers.iter().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("authorization") {
            value.trim().strip_prefix("Bearer ").map(str::to_string)
        } else {
            None
        }
    });
    if !authorized(&config, bearer.as_deref()) {
        http_response(
            &mut stream,
            "401 Unauthorized",
            "application/json",
            "{\"ok\":false,\"error\":{\"code\":\"not_allowed\",\"message\":\"authentication required\"}}",
        );
        return;
    }
    if method == "GET" && (path == "/" || path == "/index.html") {
        http_response(&mut stream, "200 OK", "text/html; charset=utf-8", GUI);
        return;
    }
    let mut session = match session_for(&config) {
        Ok(session) => session,
        Err(error) => {
            http_response(
                &mut stream,
                "500 Internal Server Error",
                "application/json",
                &format!("{{\"ok\":false,\"error\":{{\"code\":\"open_failed\",\"message\":\"{error}\"}}}}"),
            );
            return;
        }
    };
    let request = if method == "GET" && path == "/schema" {
        "{\"op\":\"schema\"}".to_string()
    } else if method == "POST" && path == "/call" {
        String::from_utf8_lossy(&body).into_owned()
    } else {
        http_response(&mut stream, "404 Not Found", "text/plain", "not found");
        return;
    };
    let reply = session.handle(&request);
    http_response(&mut stream, "200 OK", "application/json", &reply);
}

fn main() {
    let config = match parse_args() {
        Ok(config) => Arc::new(config),
        Err(error) => {
            eprintln!("rusql-server: {error}");
            std::process::exit(2);
        }
    };
    let expected = PathCheck::check(&config.path);
    if let Err(error) = expected {
        eprintln!("rusql-server: {error}");
        std::process::exit(1);
    }
    let listener = match TcpListener::bind(&config.listen) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("rusql-server: bind {}: {error}", config.listen);
            std::process::exit(1);
        }
    };
    println!(
        "rusql-server listening on {} ({})",
        config.listen,
        if config.http { "http" } else { "tcp-agent" }
    );
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let config = config.clone();
        std::thread::spawn(move || {
            if config.http {
                handle_http(config, stream);
            } else {
                handle_tcp(config, stream);
            }
        });
    }
}

struct PathCheck;
impl PathCheck {
    fn check(path: &str) -> Result<(), String> {
        if path.trim().is_empty() {
            return Err("empty database path".into());
        }
        Ok(())
    }
}
