//! Ctrl-C and SIGTERM end the server, also while a statement runs (#342), and a
//! statement that is cut off leaves the data directory as it was before it or as it is
//! after it. These start the binary, as only a process can be stopped.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::disallowed_methods)] // it measures real time

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A directory of its own that goes with the test.
struct Directory(PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("snowmock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Server {
    process: Child,
    port: u16,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn post(port: u16, path: &str, token: &str, body: &Value) -> std::io::Result<Value> {
    read(sent(port, path, token, body)?)
}

/// Sends the request, and doesn't wait for the answer.
fn sent(port: u16, path: &str, token: &str, body: &Value) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    let body = body.to_string();
    write!(
        stream,
        "POST {path} HTTP/1.0\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Authorization: Snowflake Token=\"{token}\"\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    Ok(stream)
}

fn read(mut stream: TcpStream) -> std::io::Result<Value> {
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    let (_, body) = answer.split_once("\r\n\r\n").ok_or_else(cut_off)?;
    serde_json::from_str(body).map_err(|_| cut_off())
}

fn cut_off() -> std::io::Error {
    std::io::ErrorKind::UnexpectedEof.into()
}

const QUERY: &str = "/queries/v1/query-request?requestId=1";

impl Server {
    fn start(directory: Option<&Path>, wait: u64) -> Self {
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let mut command = Command::new(env!("CARGO_BIN_EXE_snowmock"));
        command
            .args(["--host", "127.0.0.1", "--log", "warn"])
            .args(["--port", &port.to_string()])
            .args(["--shutdown-wait", &wait.to_string()])
            .stdout(Stdio::piped());
        if let Some(directory) = directory {
            command.arg("--data-dir").arg(directory);
        }
        let process = command.spawn().unwrap();
        let login = json!({ "data": { "LOGIN_NAME": "tester", "ACCOUNT_NAME": "snowmock" } });
        let mut server = Self {
            process,
            port,
            token: String::new(),
        };
        let started = Instant::now();
        loop {
            match post(port, "/session/v1/login-request", "", &login) {
                Ok(answer) => {
                    server.token = answer["data"]["token"].as_str().unwrap().to_string();
                    return server;
                }
                Err(e) => assert!(started.elapsed() < Duration::from_secs(30), "{e}"),
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The rows of `sql`, which has to succeed.
    fn run(&self, sql: &str) -> Value {
        let mut answer = read(self.send(sql)).unwrap();
        assert_eq!(answer["success"], json!(true), "{sql}: {answer}");
        answer["data"]["rowset"].take()
    }

    /// Sends `sql`, and doesn't wait for the answer.
    fn send(&self, sql: &str) -> TcpStream {
        sent(self.port, QUERY, &self.token, &json!({ "sqlText": sql })).unwrap()
    }

    /// Sends SIGTERM and waits for the end. The time that took, and the log.
    fn stop(mut self) -> (Duration, String) {
        let id = self.process.id().to_string();
        let asked = Instant::now();
        assert!(Command::new("kill").arg(&id).status().unwrap().success());
        let mut log = String::new();
        let mut output = self.process.stdout.take().unwrap();
        output.read_to_string(&mut log).unwrap();
        assert!(self.process.wait().unwrap().success(), "{log}");
        (asked.elapsed(), log)
    }
}

/// Runs for minutes.
const SLOW: &str = "select sum(a.n * b.n) from \
     (select seq4() n from table(generator(rowcount => 300000))) a, \
     (select seq4() n from table(generator(rowcount => 300000))) b";

#[test]
fn an_idle_server_stops_at_once() {
    let (took, log) = Server::start(None, 20).stop();
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(log, "");
}

#[test]
fn a_statement_that_ends_in_time_is_answered() {
    let server = Server::start(None, 60);
    let answer = server.send(
        "select count(*) from (select seq4() n from table(generator(rowcount => 4000))) a, \
         (select seq4() n from table(generator(rowcount => 4000))) b where a.n + b.n > 10",
    );
    // The server has taken the connection by then. The statement takes seconds.
    thread::sleep(Duration::from_millis(500));
    let (_, log) = server.stop();
    let answer = read(answer).unwrap();
    assert_eq!(answer["success"], json!(true), "{answer}");
    assert_eq!(log, "");
}

/// Also when its client has gone: the statement runs on then.
#[test]
fn a_statement_that_takes_longer_is_cut_off() {
    for client_waits in [true, false] {
        let server = Server::start(None, 1);
        let answer = server.send(SLOW);
        thread::sleep(Duration::from_secs(1));
        let answer = client_waits.then_some(answer);
        let (took, log) = server.stop();
        assert!(took >= Duration::from_secs(1), "{took:?}");
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert!(log.contains("statements cut off"), "{log}");
        assert!(log.contains("SELECT"), "{log}");
        if let Some(answer) = answer {
            assert!(read(answer).is_err());
        }
    }
}

/// A session's transaction is undone when it is closed, also if the client doesn't wait.
#[test]
fn the_rollback_of_a_closed_session_ends() {
    const TABLES: usize = 60;
    let directory = Directory::new("rollback");
    let server = Server::start(Some(&directory.0), 60);
    server.run("create database d");
    for table in 0..TABLES {
        server.run(&format!("create table d.public.t{table} (n int)"));
    }
    server.run("begin");
    for table in 0..TABLES {
        server.run(&format!("insert into d.public.t{table} values (1)"));
    }
    let path = "/session?delete=true";
    let closing = sent(server.port, path, &server.token, &json!({})).unwrap();
    // The server has taken the request by then, and the client goes away.
    thread::sleep(Duration::from_millis(50));
    drop(closing);
    server.stop();
    let server = Server::start(Some(&directory.0), 60);
    for table in 0..TABLES {
        let rows = server.run(&format!("select count(*) from d.public.t{table}"));
        assert_eq!(rows[0][0], json!("0"), "t{table}");
    }
}

/// Each round sends an `INSERT` or an `UPDATE` and stops the server a bit later than the
/// one before did. The next start finds all rows of the statement or none.
#[test]
fn a_write_that_is_cut_off_is_there_wholly_or_not_at_all() {
    const ROWS: i64 = 300_000;
    let directory = Directory::new("shutdown");
    let start = || Server::start(Some(&directory.0), 0);
    let insert = format!(
        "insert into d.public.t select 0, seq4(), repeat('x', 50) \
         from table(generator(rowcount => {ROWS}))"
    );
    let update = "update d.public.t set v = v + 1";
    let server = start();
    server.run("create database d");
    server.run("create table d.public.t (v int, n int, s varchar)");
    let time = |sql: &str| {
        let started = Instant::now();
        server.run(sql);
        started.elapsed()
    };
    let (insert_takes, update_takes) = (time(&insert), time(update));
    server.stop();

    // The rows, and the smallest and the largest `v`.
    let state = |server: &Server| -> [i64; 3] {
        let rows = server.run(
            "select count(*), min(v), max(v), count(distinct n), sum(length(s)) from d.public.t",
        );
        let of = |at: usize| rows[0][at].as_str().unwrap().parse::<i64>().unwrap();
        assert_eq!(of(3), ROWS);
        assert_eq!(of(4), 50 * of(0));
        [of(0), of(1), of(2)]
    };
    let files = || {
        let files = std::fs::read_dir(directory.0.join("partitions")).unwrap();
        files.count()
    };
    let mut before = state(&start());
    // The rounds that were undone after the statement had written files.
    let mut in_the_middle = 0;
    let rounds = 12;
    for round in 0..rounds + 30 {
        // How long a statement takes varies too much on a busy machine, so the times may all
        // miss the writes. Then the server ends as soon as there is a new file.
        let is_timed = round < rounds;
        if !is_timed && in_the_middle > 0 {
            break;
        }
        let is_insert = round % 2 == 0;
        let (sql, takes) = if is_insert {
            (insert.as_str(), insert_takes)
        } else {
            (update, update_takes)
        };
        let server = start();
        let files_before = files();
        let answer = server.send(sql);
        if is_timed {
            thread::sleep(takes * (round + 1) / rounds);
        } else {
            let sent = Instant::now();
            while files() == files_before && sent.elapsed() < Duration::from_secs(60) {
                thread::sleep(Duration::from_millis(1));
            }
        }
        server.stop();
        let answered = read(answer).is_ok();
        let now = state(&start());
        let after = if is_insert {
            [before[0] + ROWS, before[1].min(0), before[2]]
        } else {
            [before[0], before[1] + 1, before[2] + 1]
        };
        if now == before {
            assert!(!answered, "round {round}: it was answered and is gone");
            in_the_middle += usize::from(files() > files_before);
        } else {
            assert_eq!(now, after, "round {round}, before {before:?}");
        }
        before = now;
    }
    assert!(
        in_the_middle > 0,
        "none was cut off in the middle of a write"
    );
    // It can be written to as before.
    let server = start();
    server.run(update);
    assert_eq!(state(&server), [before[0], before[1] + 1, before[2] + 1]);
}
