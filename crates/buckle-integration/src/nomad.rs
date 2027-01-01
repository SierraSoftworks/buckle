//! [`FakeNomad`] behind a real port, for the agents that run a cluster.

use buckle_nomad::testing::FakeNomad;
use buckle_nomad::transport::{Request, Transport};
use std::net::SocketAddr;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

/// Serves `nomad` on a free local port until the test ends.
pub async fn serve(nomad: FakeNomad) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a free port for the fake Nomad");
    let addr = listener.local_addr().expect("the fake Nomad's address");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let nomad = nomad.clone();
            tokio::spawn(async move { answer(stream, &nomad).await });
        }
    });
    addr
}

/// Answers one request and closes the connection.
async fn answer(stream: TcpStream, nomad: &FakeNomad) -> Option<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.ok()?;
    let mut first = line.split_whitespace();
    let method = match first.next()? {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        _ => return None,
    };
    let path = first.next()?.to_owned();
    let mut headers = Vec::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await.ok()?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().ok()?;
        }
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.ok()?;
    let request = Request {
        method,
        path,
        headers,
        body: (length > 0).then_some(body),
    };
    let response = nomad.send(request).await.ok()?;
    let mut head = format!("HTTP/1.1 {} Fake\r\nconnection: close\r\n", response.status);
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("content-length: {}\r\n\r\n", response.body.len()));
    stream.write_all(head.as_bytes()).await.ok()?;
    stream.write_all(&response.body).await.ok()?;
    stream.shutdown().await.ok()
}
