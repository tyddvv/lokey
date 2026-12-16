//! Parser and writer for `$PGDATA/postgresql.conf`.

use std::fs;
use std::path::Path;

use crate::error::StorageError;

/// Core storage and server settings stored in `$PGDATA/postgresql.conf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgConfig {
    pub port: u16,
    pub max_connections: u32,
    pub shared_buffers_bytes: usize,
    pub wal_buffers_bytes: usize,
    pub work_mem_bytes: usize,
    pub fsync: bool,
    pub data_checksums: bool,
    pub max_open_segments: usize,
}

impl Default for PgConfig {
    fn default() -> Self {
        Self {
            port: 5432,
            max_connections: 100,
            shared_buffers_bytes: 128 * 1024 * 1024,
            wal_buffers_bytes: 16 * 1024 * 1024,
            work_mem_bytes: 64 * 1024 * 1024,
            fsync: true,
            data_checksums: true,
            max_open_segments: 256,
        }
    }
}

impl PgConfig {
    /// Serializes configuration in standard `postgresql.conf` syntax.
    pub fn to_conf_string(&self) -> String {
        let on_off = |b: bool| if b { "on" } else { "off" };
        let fmt_bytes = |bytes: usize| {
            if bytes.is_multiple_of(1024 * 1024 * 1024) {
                format!("{}GB", bytes / (1024 * 1024 * 1024))
            } else if bytes.is_multiple_of(1024 * 1024) {
                format!("{}MB", bytes / (1024 * 1024))
            } else if bytes.is_multiple_of(1024) {
                format!("{}kB", bytes / 1024)
            } else {
                format!("{bytes}B")
            }
        };

        format!(
            "# -----------------------------
# Lokey PostgreSQL Configuration
# -----------------------------

port = {}
max_connections = {}

# Memory & Buffer Pool
shared_buffers = {}
wal_buffers = {}
work_mem = {}

# Durability & Storage Integrity
fsync = {}
data_checksums = {}
max_open_segments = {}
",
            self.port,
            self.max_connections,
            fmt_bytes(self.shared_buffers_bytes),
            fmt_bytes(self.wal_buffers_bytes),
            fmt_bytes(self.work_mem_bytes),
            on_off(self.fsync),
            on_off(self.data_checksums),
            self.max_open_segments,
        )
    }

    /// Parses `postgresql.conf` contents, overriding default fields.
    pub fn parse_str(contents: &str) -> Result<Self, StorageError> {
        let mut cfg = Self::default();

        for (idx, raw_line) in contents.lines().enumerate() {
            let line_no = idx + 1;
            let without_comment = match raw_line.find('#') {
                Some(pos) => &raw_line[..pos],
                None => raw_line,
            };
            let line = without_comment.trim();
            if line.is_empty() {
                continue;
            }

            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(StorageError::ConfigParse {
                    line: line_no,
                    message: "expected `key = value` directive".to_owned(),
                });
            };

            let key = raw_key.trim();
            let val = raw_val.trim().trim_matches('\'').trim_matches('"');

            match key {
                "port" => {
                    cfg.port = val.parse::<u16>().map_err(|e| StorageError::ConfigParse {
                        line: line_no,
                        message: format!("invalid port `{val}`: {e}"),
                    })?;
                }
                "max_connections" => {
                    cfg.max_connections =
                        val.parse::<u32>().map_err(|e| StorageError::ConfigParse {
                            line: line_no,
                            message: format!("invalid max_connections `{val}`: {e}"),
                        })?;
                }
                "shared_buffers" => {
                    cfg.shared_buffers_bytes = parse_byte_size(val, line_no)?;
                }
                "wal_buffers" => {
                    cfg.wal_buffers_bytes = parse_byte_size(val, line_no)?;
                }
                "work_mem" => {
                    cfg.work_mem_bytes = parse_byte_size(val, line_no)?;
                }
                "fsync" => {
                    cfg.fsync = parse_bool(val, line_no)?;
                }
                "data_checksums" => {
                    cfg.data_checksums = parse_bool(val, line_no)?;
                }
                "max_open_segments" => {
                    cfg.max_open_segments =
                        val.parse::<usize>()
                            .map_err(|e| StorageError::ConfigParse {
                                line: line_no,
                                message: format!("invalid max_open_segments `{val}`: {e}"),
                            })?;
                }
                unknown => {
                    return Err(StorageError::ConfigParse {
                        line: line_no,
                        message: format!("unknown configuration parameter `{unknown}`"),
                    });
                }
            }
        }

        Ok(cfg)
    }

    pub fn write_to_file(&self, path: &Path) -> Result<(), StorageError> {
        fs::write(path, self.to_conf_string())?;
        Ok(())
    }

    pub fn load_from_file(path: &Path) -> Result<Self, StorageError> {
        let text = fs::read_to_string(path)?;
        Self::parse_str(&text)
    }
}

fn parse_bool(val: &str, line: usize) -> Result<bool, StorageError> {
    if val.eq_ignore_ascii_case("on") || val.eq_ignore_ascii_case("true") || val == "1" {
        Ok(true)
    } else if val.eq_ignore_ascii_case("off") || val.eq_ignore_ascii_case("false") || val == "0" {
        Ok(false)
    } else {
        Err(StorageError::ConfigParse {
            line,
            message: format!("expected boolean (`on`/`off`/`true`/`false`), got `{val}`"),
        })
    }
}

fn parse_byte_size(val: &str, line: usize) -> Result<usize, StorageError> {
    let trimmed = val.trim();
    let split_at = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (num_str, unit_str) = trimmed.split_at(split_at);
    let base = num_str
        .parse::<usize>()
        .map_err(|e| StorageError::ConfigParse {
            line,
            message: format!("invalid byte quantity `{val}`: {e}"),
        })?;

    let mult = match unit_str.trim() {
        "" | "B" | "b" => 1usize,
        "kB" | "KB" | "kb" => 1024,
        "MB" | "mb" => 1024 * 1024,
        "GB" | "gb" => 1024 * 1024 * 1024,
        other => {
            return Err(StorageError::ConfigParse {
                line,
                message: format!("unsupported size unit `{other}` (use B, kB, MB, or GB)"),
            });
        }
    };

    base.checked_mul(mult).ok_or(StorageError::ConfigParse {
        line,
        message: format!("byte size overflow in `{val}`"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trips_and_parses_units() {
        let cfg = PgConfig {
            port: 5433,
            shared_buffers_bytes: 4 * 1024 * 1024 * 1024,
            fsync: false,
            ..PgConfig::default()
        };
        let text = cfg.to_conf_string();
        let parsed = PgConfig::parse_str(&text).expect("parse ok");
        assert_eq!(parsed, cfg);
    }
}
