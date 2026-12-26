use std::env;
use std::fs;
use std::time::Duration;
use anyhow::{anyhow, Result};
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct Config {
    pub nats_url: String,
    pub database_url: String,
    pub cors_origin: String,
    pub attachment_storage_dir: String,
    pub max_attachment_size_bytes: u64,
    pub stream_max_age_hours: u64,
    pub stream_max_bytes: i64,
    pub cookie_secure: bool,
}


impl Config {
    /// Creates a new Config by loading from defaults, then an optional config file, then environment variables.
    pub fn new() -> Result<Self> {
        let args: Vec<String> = env::args().collect();
        let config_path = args.get(1).map(|s| s.as_str());
        Self::load(config_path)
    }

    /// Loads configuration with specific precedence.
    pub fn load(config_path: Option<&str>) -> Result<Self> {
        let config_file = config_path
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|content| serde_json::from_str::<Value>(&content).ok());

        let nats_url = Self::get_value("nats_url", "nats://127.0.0.1:4222", &config_file);
        let cors_origin = Self::get_value("cors_origin", "http://localhost:8080", &config_file);
        
        let attachment_storage_dir = Self::get_value("attachment_storage_dir", "./data/attachments", &config_file);
        let max_attachment_size_bytes = Self::get_value("max_attachment_size_bytes", "52428800", &config_file)
            .parse::<u64>()
            .unwrap_or(52428800);
        let stream_max_age_hours = Self::parse_stream_max_age_hours(
            Self::get_value("stream_max_age_hours", "720", &config_file),
        )?;
        let stream_max_bytes = Self::parse_stream_max_bytes(
            Self::get_value("stream_max_bytes", "8589934592", &config_file),
        )?;
        let cookie_secure = Self::get_value("cookie_secure", "false", &config_file)
            .parse::<bool>()
            .unwrap_or(false);

        // Ensure attachment directory exists
        if let Err(e) = fs::create_dir_all(&attachment_storage_dir) {
            eprintln!("Warning: Failed to create attachment storage directory {}: {}", attachment_storage_dir, e);
        }

        // Prioritize a direct DATABASE_URL environment variable
        let database_url = if let Ok(url) = env::var("DATABASE_URL") {
            url
        } else {
            Self::init_database_url(&config_file)
        };

        Ok(Self {
            nats_url,
            database_url,
            cors_origin,
            attachment_storage_dir,
            max_attachment_size_bytes,
            stream_max_age_hours,
            stream_max_bytes,
            cookie_secure,
        })
    }

    /// Converts hours to the signed-nanosecond duration representation used by JetStream.
    pub fn stream_max_age_duration(hours: u64) -> Result<Duration> {
        if hours == 0 {
            return Err(anyhow!("STREAM_MAX_AGE_HOURS must be greater than zero"));
        }
        let seconds = hours
            .checked_mul(3600)
            .ok_or_else(|| anyhow!("STREAM_MAX_AGE_HOURS overflows the JetStream duration"))?;
        let nanoseconds = seconds
            .checked_mul(1_000_000_000)
            .ok_or_else(|| anyhow!("STREAM_MAX_AGE_HOURS overflows the JetStream duration"))?;
        if nanoseconds > i64::MAX as u64 {
            return Err(anyhow!("STREAM_MAX_AGE_HOURS overflows the JetStream duration"));
        }
        Ok(Duration::from_secs(seconds))
    }

    fn parse_stream_max_age_hours(value: String) -> Result<u64> {
        let hours = value.parse::<u64>().map_err(|_| {
            anyhow!("STREAM_MAX_AGE_HOURS must be a positive integer, got '{value}'")
        })?;
        Self::stream_max_age_duration(hours)?;
        Ok(hours)
    }

    fn parse_stream_max_bytes(value: String) -> Result<i64> {
        let bytes = value.parse::<i64>().map_err(|_| {
            anyhow!("STREAM_MAX_BYTES must be a positive integer, got '{value}'")
        })?;
        if bytes <= 0 {
            return Err(anyhow!("STREAM_MAX_BYTES must be greater than zero"));
        }
        Ok(bytes)
    }

    fn init_database_url(config_file: &Option<Value>) -> String {
        let user = Self::get_value("postgres_user", "sana_user", config_file);
        let password = Self::get_value("postgres_password", "sana_password", config_file);
        let host = Self::get_value("postgres_host", "127.0.0.1", config_file);
        let port = Self::get_value("postgres_port", "5432", config_file);
        let db = Self::get_value("postgres_db", "sana_db", config_file);

        format!("postgres://{}:{}@{}:{}/{}", user, password, host, port, db)
    }

    /// Generic utility to extract configuration value with precedence:
    /// 1. Environment variable (property_name converted to UPPER_CASE)
    /// 2. Configuration file (exact property_name)
    /// 3. Default value
    fn get_value(property_name: &str, default_value: &str, config_file: &Option<Value>) -> String {
        // 1. Environment Variable (Highest Precedence)
        let env_key = property_name.to_uppercase();
        if let Ok(val) = env::var(&env_key) {
            return val;
        }

        // 2. Configuration File
        if let Some(file_json) = config_file {
            if let Some(val) = file_json.get(property_name) {
                if let Some(b) = val.as_bool() {
                    return b.to_string();
                }
                if let Some(s) = val.as_str() {
                    return s.to_string();
                }
                if let Some(n) = val.as_i64() {
                    return n.to_string();
                }
                if let Some(n) = val.as_u64() {
                    return n.to_string();
                }
            }
        }

        // 3. Default Value
        default_value.to_string()
    }
}
