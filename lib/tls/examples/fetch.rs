//! Host-side differential test: our TLS 1.3 client over a std TcpStream.
//!   cargo run -p tls --example fetch -- HOST PORT ROOTS.pem [PATH]
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (host, port, roots, path) = (&args[1], &args[2], &args[3], args.get(4).map_or("/", String::as_str));
    let roots = Arc::new(x509::RootStore::from_pem(&std::fs::read_to_string(roots).unwrap()));
    println!("{} trusted roots", roots.len());
    let mut seed = [0u8; 48];
    std::fs::File::open("/dev/urandom").unwrap().read_exact(&mut seed).unwrap();
    let mut rng = crypto::drbg::Drbg::new(&seed);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let mut sock = TcpStream::connect(format!("{host}:{port}")).unwrap();
    let mut tls = tls::Client::new(host, roots, now, &mut rng, Some("http/1.1"));
    let mut buf = [0u8; 16384];
    let mut sent_request = false;
    let mut response = Vec::new();
    loop {
        let out = tls.take_output();
        if !out.is_empty() {
            sock.write_all(&out).unwrap();
        }
        if tls.is_connected() && !sent_request {
            println!("handshake ok: {:?}, ALPN {:?}", tls.suite().unwrap().name(), tls.alpn);
            let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: atrium-tls-test\r\nConnection: close\r\n\r\n");
            tls.write(req.as_bytes()).unwrap();
            sent_request = true;
            continue;
        }
        let n = sock.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        if let Err(e) = tls.feed(&buf[..n]) {
            println!("tls error: {e:?}");
            std::process::exit(1);
        }
        response.extend_from_slice(&tls.take_plaintext());
        if tls.is_closed() {
            break;
        }
    }
    let text = String::from_utf8_lossy(&response);
    println!("{} bytes of response; status line: {:?}", response.len(), text.lines().next().unwrap_or(""));
}
