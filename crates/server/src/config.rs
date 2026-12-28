//! Server configuration from flags and `SNOWMOCK_*` environment variables.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use clap::{Parser, ValueEnum};

/// Log output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogFormat {
    /// One JSON object per line (default; best for CI and containers).
    Json,
    /// Human-readable lines for local use.
    Pretty,
}

/// Command-line and environment configuration for the `snowmock` binary.
#[derive(Debug, Clone, Parser)]
#[command(name = "snowmock", version, about = "A local Snowflake emulator")]
pub struct Config {
    /// Address to listen on. Only this machine by default: the server checks
    /// no password, so `0.0.0.0` lets anyone who reaches the port read and
    /// change all data.
    #[arg(long, env = "SNOWMOCK_HOST", default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST))]
    pub host: IpAddr,

    /// Port to listen on.
    #[arg(long, env = "SNOWMOCK_PORT", default_value_t = 8080)]
    pub port: u16,

    /// Directory for persistent data; in-memory when unset.
    #[arg(long, env = "SNOWMOCK_DATA_DIR")]
    pub data_dir: Option<std::path::PathBuf>,

    /// Log filter, in `tracing` env-filter syntax (for example `info,snowmock_sql=debug`).
    #[arg(long, env = "SNOWMOCK_LOG", default_value = "info")]
    pub log: String,

    /// Log output format.
    #[arg(long, env = "SNOWMOCK_LOG_FORMAT", value_enum, default_value_t = LogFormat::Json)]
    pub log_format: LogFormat,

    /// Seconds to wait for open statements on Ctrl-C or SIGTERM. Those that run longer
    /// are cut off. An `INSERT`, `UPDATE`, `DELETE`, `MERGE` or `COPY INTO` on one table
    /// then changed nothing; one that writes in several steps can be half done: a script,
    /// an `INSERT` into several tables, `COPY INTO` a stage, the removal of files by
    /// `REMOVE` or `PURGE = TRUE`, or a `CLONE` of a database.
    #[arg(long, env = "SNOWMOCK_SHUTDOWN_WAIT", default_value_t = 8)]
    pub shutdown_wait: u64,

    /// The most bytes one compressed staged file, or one Parquet file, may give when read.
    #[arg(
        long,
        env = "SNOWMOCK_MAX_STAGED_FILE_SIZE",
        default_value_t = 1 << 30,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub max_staged_file_size: u64,

    /// Seconds after which a statement that still runs is answered as in progress, as
    /// Snowflake answers one after 45: its driver then asks for the result.
    #[arg(long, env = "SNOWMOCK_ANSWER_WITHIN", default_value_t = 45)]
    pub answer_within: u64,

    /// Probe `/healthz` on `--port` and exit 0 if healthy (for container health checks).
    #[arg(long)]
    pub healthcheck: bool,
}

impl Config {
    /// The socket address to bind.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::unwrap_used)]
    fn defaults_and_flags() {
        let cfg = Config::try_parse_from(["snowmock"]).unwrap();
        assert_eq!(cfg.port, 8080);
        // Not reachable from other machines unless asked for.
        assert_eq!(cfg.host, IpAddr::V4(Ipv4Addr::LOCALHOST));
        let cfg = Config::try_parse_from(["snowmock", "--host", "0.0.0.0"]).unwrap();
        assert!(cfg.addr().ip().is_unspecified());
        let cfg = Config::try_parse_from(["snowmock"]).unwrap();
        // Less than the 10 seconds after which `docker stop` kills a container.
        assert_eq!(cfg.shutdown_wait, 8);
        let cfg = Config::try_parse_from(["snowmock", "--port", "9999"]).unwrap();
        assert_eq!(cfg.addr().port(), 9999);
        // A flag that changed nothing (#856).
        assert!(Config::try_parse_from(["snowmock", "--strict", "false"]).is_err());
    }
}
