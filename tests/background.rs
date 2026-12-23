#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use maxfetch::config::Config;
use maxfetch::db::Db;
use rustix::pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};

struct Console {
    child: Child,
    input: File,
    output: mpsc::Receiver<Vec<u8>>,
}

impl Console {
    fn open(home: &Path) -> Self {
        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let master = openpt(flags).unwrap();
        grantpt(&master).unwrap();
        unlockpt(&master).unwrap();
        let slave = File::from(ioctl_tiocgptpeer(&master, flags).unwrap());
        let size = Winsize {
            ws_row: 24,
            ws_col: 90,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        tcsetwinsize(&slave, size).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_maxfetch"))
            .env("XDG_CONFIG_HOME", home)
            .env("XDG_DATA_HOME", home)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave)
            .spawn()
            .unwrap();
        let input = File::from(master);
        let mut reader = input.try_clone().unwrap();
        let (tx, output) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            output,
        }
    }

    fn expect(&self, text: &str) {
        let end = Instant::now() + Duration::from_secs(6);
        let mut bytes = Vec::new();
        while let Ok(chunk) = self.output.recv_timeout(end.duration_since(Instant::now())) {
            bytes.extend(chunk);
            if String::from_utf8_lossy(&bytes).contains(text) {
                return;
            }
        }
        panic!("missing {text}: {}", String::from_utf8_lossy(&bytes));
    }

    fn exit(mut self, key: &[u8]) {
        self.input.write_all(key).unwrap();
        let end = Instant::now() + Duration::from_secs(4);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < end, "TUI did not exit for {key:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn scheduled_retry() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("maxfetch");
    let mut config = Config::default();
    config.sources.enabled.clear();
    config.library.path = home.path().canonicalize().unwrap();
    config.save_to(&data).unwrap();
    let db = Db::open(&data.join("state.db")).unwrap();
    let release =
        r#"{"source":"Archive","artist":"Test","title":"Night Train","source_item_id":"demo"}"#;
    db.conn()
        .execute(
            "INSERT INTO download_queue(library,release,policy,retries,retry_at)
             VALUES (?1,?2,'best',1,(unixepoch()+60)*1000)",
            [config.library.path.to_str().unwrap(), release],
        )
        .unwrap();
    home
}

#[test]
fn closing_the_terminal_keeps_only_explicit_background_work() {
    let home = scheduled_retry();
    let data = home.path().join("maxfetch");
    let mut first = Console::open(home.path());
    first.expect("Поиск");
    first.input.write_all(b"\t\t\t").unwrap();
    first.expect("Night Train");
    first.exit(b"B");
    let lock = File::open(data.join("state.queue.lock")).unwrap();
    assert!(lock.try_lock().is_err());
    let second = Console::open(home.path());
    second.expect("Night Train");
    second.exit(b"q");
    lock.try_lock().expect("q must release the queue");
}

#[test]
fn losing_the_client_does_not_enable_background_downloads() {
    let home = scheduled_retry();
    let client = Console::open(home.path());
    client.expect("Поиск");
    let lock = File::open(home.path().join("maxfetch/state.queue.lock")).unwrap();
    assert!(lock.try_lock().is_err());
    drop(client);
    let end = Instant::now() + Duration::from_secs(3);
    while lock.try_lock().is_err() {
        assert!(Instant::now() < end, "owner survived without permission");
        std::thread::sleep(Duration::from_millis(20));
    }
}
