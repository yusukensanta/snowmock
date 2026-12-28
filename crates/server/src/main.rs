//! The `snowmock` binary.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use snowmock_core::stack;
use snowmock_server::Config;
use snowmock_server::config::LogFormat;

/// Minimal HTTP probe so distroless images can run a health check without curl.
fn healthcheck(port: u16) -> ExitCode {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let probe = || -> std::io::Result<bool> {
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response.starts_with("HTTP/1.0 200") || response.starts_with("HTTP/1.1 200"))
    };
    match probe() {
        Ok(true) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

fn main() -> anyhow::Result<ExitCode> {
    let config = Config::parse();
    if config.healthcheck {
        return Ok(healthcheck(config.port));
    }

    let filter = snowmock_server::log_filter(&config.log)?;
    match config.log_format {
        LogFormat::Json => tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init(),
        LogFormat::Pretty => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }

    // Its threads run ordinary statements themselves, without a thread for each.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(stack::ORDINARY)
        .on_thread_start(stack::this_is_ordinary)
        .build()?;
    let served = runtime.block_on(snowmock_server::serve(
        config.addr(),
        config.data_dir.as_deref(),
        Duration::from_secs(config.shutdown_wait),
        config.max_staged_file_size,
        Duration::from_secs(config.answer_within),
    ));
    // Dropping it would wait for the statements that are cut off.
    runtime.shutdown_background();
    served?;
    Ok(ExitCode::SUCCESS)
}
