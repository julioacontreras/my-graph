//! `mygraph-server start [--host HOST] [--port PORT] [--data DIR] [--threads N]
//! [--query-timeout SECONDS] [--query-max-rows N]`
//!
//! Without `--data` the instance is in-memory.

mod memory;

use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use mygraph::{Config, Database};

const USAGE: &str = "usage:
  mygraph-server start [--host HOST] [--port PORT] [--data DIR] [--threads N]
                       [--query-timeout SECONDS] [--query-max-rows N]

defaults: --host 127.0.0.1 --port 6660, in-memory without --data,
--threads (most threads that queries use) the number of processors,
no --query-timeout (longest a statement may run),
--query-max-rows (most rows each clause of a query may keep in memory) as many
as fit in half of the memory, about 2 million in 4 GiB; 0 for no limit";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("start") {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let mut config = Config::default();
    let mut max_rows = None;
    let (mut host, mut port, mut data) = ("127.0.0.1".to_string(), 6660u16, None::<String>);
    while let Some(a) = args.next() {
        let value = match a.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "--host" | "--port" | "--data" | "--threads" | "--query-timeout" | "--query-max-rows" => {
                match args.next() {
                    Some(v) => v,
                    None => {
                        eprintln!("{a} needs a value\n{USAGE}");
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                eprintln!("unknown argument `{other}`\n{USAGE}");
                return ExitCode::from(2);
            }
        };
        match a.as_str() {
            "--host" => host = value,
            "--port" => match value.parse() {
                Ok(p) => port = p,
                Err(_) => {
                    eprintln!("invalid port `{value}`");
                    return ExitCode::from(2);
                }
            },
            "--threads" => match value.parse() {
                Ok(n) if n > 0 => config = config.threads(n),
                _ => {
                    eprintln!("invalid number of threads `{value}`");
                    return ExitCode::from(2);
                }
            },
            "--query-timeout" => match value.parse().ok().and_then(|s| Duration::try_from_secs_f64(s).ok()) {
                Some(t) if !t.is_zero() => config = config.query_timeout(t),
                _ => {
                    eprintln!("invalid query timeout `{value}`");
                    return ExitCode::from(2);
                }
            },
            "--query-max-rows" => match value.parse() {
                Ok(n) => max_rows = Some(n),
                Err(_) => {
                    eprintln!("invalid number of rows `{value}`");
                    return ExitCode::from(2);
                }
            },
            _ => data = Some(value),
        }
    }

    let max_rows = max_rows.unwrap_or_else(memory::default_max_rows);
    if max_rows > 0 {
        config = config.query_max_rows(max_rows);
    }
    if let Some(dir) = &data {
        config = config.storage_path(dir);
    }
    let db = match Database::open(config) {
        Ok(db) => Arc::new(db),
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match TcpListener::bind((host.as_str(), port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: cannot listen on {host}:{port}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let addr = listener.local_addr().map(|a| a.to_string()).unwrap_or_default();
    // The Python test suite waits for this exact line to learn the port.
    println!(
        "MyGraph server v{} listening on {addr} ({})",
        env!("CARGO_PKG_VERSION"),
        data.as_deref().unwrap_or("in-memory")
    );
    match max_rows {
        0 => println!("Each clause of a query may keep any number of rows"),
        n => println!("Each clause of a query may keep {n} rows (--query-max-rows)"),
    }
    match mygraph_server::serve(listener, db) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
