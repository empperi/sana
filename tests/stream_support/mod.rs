use async_nats::jetstream::Context as JetStreamContext;
use sana::config::Config;

pub const TEST_STREAM_MAX_BYTES: i64 = 16 * 1024 * 1024;

pub fn test_config() -> Config {
    let mut config = Config::load(None).unwrap();
    config.stream_max_bytes = TEST_STREAM_MAX_BYTES;
    config
}

pub struct TestStream {
    jetstream: JetStreamContext,
    name: String,
    cleanup_on_drop: bool,
}

impl TestStream {
    pub fn new(jetstream: &JetStreamContext, name: String) -> Self {
        Self {
            jetstream: jetstream.clone(),
            name,
            cleanup_on_drop: true,
        }
    }

    pub async fn cleanup(mut self) {
        self.jetstream.delete_stream(&self.name).await.unwrap();
        self.cleanup_on_drop = false;
    }
}

impl Drop for TestStream {
    fn drop(&mut self) {
        if !self.cleanup_on_drop {
            return;
        }
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime,
            Err(_) => return,
        };
        let jetstream = self.jetstream.clone();
        let name = self.name.clone();
        let _ = runtime.spawn(async move {
            if let Err(error) = jetstream.delete_stream(&name).await {
                eprintln!("failed to clean up test stream {name}: {error}");
            }
        });
    }
}
