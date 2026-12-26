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
    nats_url: String,
    cleanup_on_drop: bool,
}

impl TestStream {
    pub fn new(jetstream: &JetStreamContext, name: String) -> Self {
        let nats_url = Config::load(None)
            .map(|config| config.nats_url)
            .unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string());
        Self {
            jetstream: jetstream.clone(),
            name,
            nats_url,
            cleanup_on_drop: true,
        }
    }

    #[allow(dead_code)]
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
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let nats_url = self.nats_url.clone();
            let name = self.name.clone();
            let cleanup_name = name.clone();
            let thread = match std::thread::Builder::new()
                .name(format!("test-stream-cleanup-{name}"))
                .spawn(move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                        let runtime = match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime,
                            Err(error) => {
                                eprintln!("failed to build cleanup runtime for {cleanup_name}: {error}");
                                return;
                            }
                        };
                        runtime.block_on(async move {
                            let client = match async_nats::connect(&nats_url).await {
                                Ok(client) => client,
                                Err(error) => {
                                    eprintln!("failed to connect cleanup client for {cleanup_name}: {error}");
                                    return;
                                }
                            };
                            let jetstream = async_nats::jetstream::new(client);
                            if let Err(error) = jetstream.delete_stream(&cleanup_name).await {
                                eprintln!("failed to clean up test stream {cleanup_name}: {error}");
                            }
                        });
                    }));
                })
            {
                Ok(thread) => thread,
                Err(error) => {
                    eprintln!("failed to start cleanup thread for {name}: {error}");
                    return;
                }
            };
            let _ = thread.join();
        }));
    }
}
