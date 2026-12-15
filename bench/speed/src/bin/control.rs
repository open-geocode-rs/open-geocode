use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
};
fn main() {
    let mut body = String::from(r#"{"features":[{"properties":{"id":"control"}}]}"#);
    body.push_str(&" ".repeat(1200 - body.len()));
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1200\r\n\r\n{body}"
    );
    for s in TcpListener::bind("127.0.0.1:17105")
        .unwrap()
        .incoming()
        .flatten()
    {
        let resp = reply.clone();
        std::thread::spawn(move || {
            let mut r = BufReader::new(s);
            let mut line = String::new();
            loop {
                line.clear();
                if !matches!(r.read_line(&mut line),Ok(n) if n>0) {
                    break;
                }
                if line == "\r\n" && r.get_mut().write_all(resp.as_bytes()).is_err() {
                    break;
                }
            }
        });
    }
}
