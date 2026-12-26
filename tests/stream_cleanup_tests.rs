mod stream_support;

use stream_support::{test_config, TestStream, TEST_STREAM_MAX_BYTES};
use uuid::Uuid;

#[test]
fn test_drop_cleans_up_stream_after_panic() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let jetstream = runtime.block_on(async {
        let config = test_config();
        let client = async_nats::connect(&config.nats_url).await.unwrap();
        async_nats::jetstream::new(client)
    });
    let stream_name = format!("test-stream-{}", Uuid::new_v4());
    let subject_prefix = format!("test-{}", Uuid::new_v4());
    runtime
        .block_on(jetstream.create_stream(async_nats::jetstream::stream::Config {
            name: stream_name.clone(),
            subjects: vec![format!("{subject_prefix}.>")],
            max_bytes: TEST_STREAM_MAX_BYTES,
            ..Default::default()
        }))
        .unwrap();

    let panic_jetstream = jetstream.clone();
    let panic_stream_name = stream_name.clone();
    let panic_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let _stream = TestStream::new(&panic_jetstream, panic_stream_name.clone());
            panic!("intentional panic");
        });
    });
    let panic = panic_thread.join().expect_err("test panic did not occur");
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"intentional panic"));

    let stream_exists = runtime.block_on(async {
        jetstream.get_stream(&stream_name).await.is_ok()
    });
    let _ = runtime.block_on(jetstream.delete_stream(&stream_name));
    assert!(!stream_exists, "stream survived TestStream::drop panic cleanup");
}
