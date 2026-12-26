use sana::config::Config;
use std::env;
use std::io::Write;
use tempfile::NamedTempFile;

use std::sync::Mutex;
#[test]
fn test_invalid_stream_retention_values_are_rejected() {
    let _lock = get_env_mutex().lock().unwrap();
    let cases = [
        ("STREAM_MAX_AGE_HOURS", "0"),
        ("STREAM_MAX_AGE_HOURS", "-1"),
        ("STREAM_MAX_AGE_HOURS", "not-a-number"),
        ("STREAM_MAX_BYTES", "0"),
        ("STREAM_MAX_BYTES", "-1"),
        ("STREAM_MAX_BYTES", "not-a-number"),
    ];

    for (name, value) in cases {
        env::remove_var("STREAM_MAX_AGE_HOURS");
        env::remove_var("STREAM_MAX_BYTES");
        env::set_var(name, value);

        let error = Config::load(None).unwrap_err();
        assert!(
            error.to_string().contains(name),
            "error for {name}={value} should name the setting: {error}"
        );
        env::remove_var(name);
    }
}

#[test]
fn test_stream_age_duration_overflow_is_rejected() {
    let _lock = get_env_mutex().lock().unwrap();
    env::remove_var("STREAM_MAX_AGE_HOURS");
    env::remove_var("STREAM_MAX_BYTES");
    env::set_var("STREAM_MAX_AGE_HOURS", u64::MAX.to_string());

    let error = Config::load(None).unwrap_err();
    assert!(error.to_string().contains("STREAM_MAX_AGE_HOURS"));
    assert!(error.to_string().contains("overflow"));
    env::remove_var("STREAM_MAX_AGE_HOURS");
}
#[test]
fn test_stream_age_nanosecond_overflow_is_rejected() {
    let _lock = get_env_mutex().lock().unwrap();
    env::remove_var("STREAM_MAX_AGE_HOURS");
    env::remove_var("STREAM_MAX_BYTES");
    let hours = i64::MAX as u64 / 1_000_000_000 / 3600 + 1;
    env::set_var("STREAM_MAX_AGE_HOURS", hours.to_string());

    let error = Config::load(None).unwrap_err();
    assert!(error.to_string().contains("STREAM_MAX_AGE_HOURS"));
    assert!(error.to_string().contains("overflow"));
    env::remove_var("STREAM_MAX_AGE_HOURS");
}

#[test]
fn test_stream_retention_defaults() {
    let _lock = get_env_mutex().lock().unwrap();
    env::remove_var("STREAM_MAX_AGE_HOURS");
    env::remove_var("STREAM_MAX_BYTES");

    let config = Config::load(None).unwrap();

    assert_eq!(config.stream_max_age_hours, 720);
    assert_eq!(config.stream_max_bytes, 8 * 1024 * 1024 * 1024);
    env::remove_var("STREAM_MAX_AGE_HOURS");
    env::remove_var("STREAM_MAX_BYTES");
}

#[test]
fn test_stream_retention_file_and_env_precedence() {
    let _lock = get_env_mutex().lock().unwrap();
    let mut file = NamedTempFile::new().unwrap();
    writeln!(
        file,
        r#"{{"stream_max_age_hours": 24, "stream_max_bytes": 1024}}"#
    )
    .unwrap();
    let path = file.path().to_str().unwrap();

    env::remove_var("STREAM_MAX_AGE_HOURS");
    env::remove_var("STREAM_MAX_BYTES");
    let config = Config::load(Some(path)).unwrap();
    assert_eq!(config.stream_max_age_hours, 24);
    assert_eq!(config.stream_max_bytes, 1024);

    env::set_var("STREAM_MAX_AGE_HOURS", "48");
    env::set_var("STREAM_MAX_BYTES", "2048");
    let config = Config::load(Some(path)).unwrap();
    assert_eq!(config.stream_max_age_hours, 48);
    assert_eq!(config.stream_max_bytes, 2048);

    env::remove_var("STREAM_MAX_AGE_HOURS");
    env::remove_var("STREAM_MAX_BYTES");
}

static ENV_MUTEX: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();

fn get_env_mutex() -> &'static Mutex<()> {
    ENV_MUTEX.get_or_init(|| Mutex::new(()))
}

#[test]
fn test_cors_origin_default() {
    let _lock = get_env_mutex().lock().unwrap();
    env::remove_var("CORS_ORIGIN");
    let config = Config::load(None).unwrap();
    assert_eq!(config.cors_origin, "http://localhost:8080");
}

#[test]
fn test_cors_origin_from_env() {
    let _lock = get_env_mutex().lock().unwrap();
    env::set_var("CORS_ORIGIN", "https://example.com");
    let config = Config::load(None).unwrap();
    assert_eq!(config.cors_origin, "https://example.com");
    env::remove_var("CORS_ORIGIN");
}

#[test]
fn test_cookie_secure_default_and_env() {
    let _lock = get_env_mutex().lock().unwrap();
    env::remove_var("COOKIE_SECURE");
    let config_default = Config::load(None).unwrap();
    assert!(!config_default.cookie_secure);

    env::set_var("COOKIE_SECURE", "true");
    let config_env = Config::load(None).unwrap();
    assert!(config_env.cookie_secure);
    env::remove_var("COOKIE_SECURE");
}

#[test]
fn test_config_loading() {
    let _lock = get_env_mutex().lock().unwrap();
    // 1. Test Defaults
    {
        env::remove_var("NATS_URL");
        env::remove_var("POSTGRES_USER");
        env::remove_var("DATABASE_URL");
        
        let config = Config::load(None).unwrap();
        
        assert_eq!(config.nats_url, "nats://127.0.0.1:4222");
        assert!(config.database_url.contains("sana_user"));
        assert!(config.database_url.contains("127.0.0.1:5432/sana_db"));
    }

    // 2. Test File Override
    {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, r#"{{"nats_url": "nats://file-host:4222", "postgres_user": "file_user"}}"#).unwrap();
        let path = file.path().to_str().unwrap();

        env::remove_var("NATS_URL");
        env::remove_var("POSTGRES_USER");
        env::remove_var("DATABASE_URL");

        let config = Config::load(Some(path)).unwrap();

        assert_eq!(config.nats_url, "nats://file-host:4222");
        assert!(config.database_url.contains("file_user"));
    }

    // 3. Test Precedence (Env Vars over File)
    {
        let mut file = NamedTempFile::new().unwrap();
        writeln!(file, r#"{{"nats_url": "nats://file-host:4222", "postgres_user": "file_user"}}"#).unwrap();
        let path = file.path().to_str().unwrap();

        env::set_var("NATS_URL", "nats://env-host:4222");
        env::set_var("POSTGRES_USER", "env_user");
        
        let config = Config::load(Some(path)).unwrap();
        
        assert_eq!(config.nats_url, "nats://env-host:4222");
        assert!(config.database_url.contains("env_user"));
        
        env::remove_var("NATS_URL");
        env::remove_var("POSTGRES_USER");
        env::remove_var("DATABASE_URL");
    }
}
