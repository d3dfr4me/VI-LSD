use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use victory_formats::offload::{self, Decode, ServerFrame, STATS};

struct Kill(Child);
impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn connect(port: u16) -> TcpStream {
    for _ in 0..50 {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", port)) {
            return s;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("server did not start");
}

fn http(port: u16, request: &str) -> String {
    let mut h = connect(port);
    h.write_all(request.as_bytes()).unwrap();
    let mut body = String::new();
    h.read_to_string(&mut body).unwrap();
    body
}

#[test]
fn settings_replies_and_json() {
    let dir = std::env::temp_dir();
    let csv = dir.join("lsd-offload-smoke.csv");
    let settings = dir.join("lsd-offload-smoke-settings.txt");
    let _ = std::fs::remove_file(&csv);
    let _ = std::fs::remove_file(&settings);
    let child = Command::new(env!("CARGO_BIN_EXE_lsd-offload"))
        .args(["--port", "47811", "--http", "127.0.0.1:18081", "--threads", "2", "--csv"])
        .arg(&csv)
        .arg("--settings")
        .arg(&settings)
        .spawn()
        .unwrap();
    let _guard = Kill(child);

    let mut s = connect(47811);
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    offload::hello(&mut s).unwrap();
    assert_eq!(offload::read_server_frame(&mut s).unwrap(), ServerFrame::Settings(offload::default_settings()));

    for id in [1, 2] {
        let d = Decode { id, bc: 99, zlib: false, intermediate: 0, destination: 16, source: 4 };
        offload::send_decode(&mut s, d, &[1, 2, 3, 4]).unwrap();
    }
    let mut ids = Vec::new();
    while ids.len() < 2 {
        match offload::read_server_frame(&mut s).unwrap() {
            ServerFrame::Reply { id, bytes, .. } => {
                assert_eq!(bytes, None);
                ids.push(id);
            }
            ServerFrame::Settings(_) => {}
        }
    }
    ids.sort_unstable();
    assert_eq!(ids, [1, 2]);

    offload::send_stats(&mut s, &vec![7; STATS.len()]).unwrap();

    let body = "cap_kb=4096";
    let post = format!(
        "POST /settings HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    assert!(http(18081, &post).contains("200"));

    let cap = offload::setting("cap_kb");
    let start = Instant::now();
    loop {
        assert!(start.elapsed() < Duration::from_secs(3), "no settings with cap_kb=4096");
        if let ServerFrame::Settings(v) = offload::read_server_frame(&mut s).unwrap()
            && v[cap] == 4096
        {
            break;
        }
    }

    let stats = http(18081, "GET /stats HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(stats.contains("cap_kb"), "{stats}");

    // Once the game is gone, its "now" values return to 0.
    let zeros = format!("\"c\":0,\"g\":[{}]}}]}}", vec!["0"; STATS.len()].join(","));
    let sevens = ",7,7,7,7,7]";
    let wait_for = |what: &str| {
        let start = Instant::now();
        loop {
            let stats = http(18081, "GET /stats HTTP/1.1\r\nHost: x\r\n\r\n");
            if stats.contains(what) {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(4), "no {what} in {stats}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    wait_for(sevens);
    drop(s);
    wait_for(&zeros);
}
