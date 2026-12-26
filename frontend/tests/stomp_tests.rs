use frontend::stomp::*;
use uuid::Uuid;

#[test]
fn test_parse_connected() {
    let user_id = Uuid::new_v4();
    let frame = format!("CONNECTED\nversion:1.2\nuser_id:{}\nusername:alice\n\n\0", user_id);
    assert_eq!(parse_frame(&frame), Some(StompFrame::Connected { username: "alice".to_string(), user_id }));
}

#[test]
fn test_parse_message() {
    let frame = "MESSAGE\ndestination:/topic/general\nseq:42\n\n{\"id\":\"1\",\"user\":\"alice\",\"timestamp\":100,\"message\":\"hi\"}\0";
    assert_eq!(parse_frame(frame), Some(StompFrame::Message {
        destination: "/topic/general".to_string(),
        body: "{\"id\":\"1\",\"user\":\"alice\",\"timestamp\":100,\"message\":\"hi\"}".to_string(),
        seq: Some(42)
    }));
}

#[test]
fn test_create_subscribe() {
    assert_eq!(create_subscribe_frame("general", None, None), "SUBSCRIBE\nid:0\ndestination:/topic/general\nlast_seen_seq:\n\n\0");
}

#[test]
fn test_create_subscribe_with_spaces() {
    assert_eq!(create_subscribe_frame("My Channel", None, None), "SUBSCRIBE\nid:0\ndestination:/topic/My Channel\nlast_seen_seq:\n\n\0");
}

#[test]
fn test_parse_message_with_spaces() {
    let frame = "MESSAGE\ndestination:/topic/My Channel\nseq:100\n\nhi\0";
    assert_eq!(parse_frame(frame), Some(StompFrame::Message {
        destination: "/topic/My Channel".to_string(),
        body: "hi".to_string(),
        seq: Some(100)
    }));
}

#[test]
fn test_destination_format_and_parse_edge_cases() {
    for channel in ["team:alpha", "My Channel", "café", "a:b:c"] {
        let destination = format!("/topic/{channel}");
        assert!(create_subscribe_frame(channel, None, None)
            .contains(&format!("destination:{destination}\n")));
        assert!(create_send_frame(channel, "message-id", "hello")
            .contains(&format!("destination:{destination}\n")));
        assert!(create_read_marker_frame(channel, "message-id")
            .contains(&format!("destination:{destination}\n")));

        let frame = format!("MESSAGE\ndestination:{destination}\n\nbody\0");
        assert_eq!(
            parse_frame(&frame),
            Some(StompFrame::Message {
                destination,
                body: "body".to_string(),
                seq: None,
            })
        );
    }
}

#[test]
fn test_parse_error_with_headers() {
    let frame = "ERROR\nmessage:Subscription failed\ndestination:/topic/general\nreceipt-id:sub-1\n\n\0";
    assert_eq!(parse_frame(frame), Some(StompFrame::Error {
        message: "Subscription failed".to_string(),
        destination: Some("/topic/general".to_string()),
        receipt_id: Some("sub-1".to_string()),
        permanent: false
    }));
}

#[test]
fn test_parse_error_without_optional_headers() {
    let frame = "ERROR\nmessage:Connection lost\n\n\0";
    assert_eq!(parse_frame(frame), Some(StompFrame::Error {
        message: "Connection lost".to_string(),
        destination: None,
        receipt_id: None,
        permanent: false
    }));
}

#[test]
fn test_parse_permanent_error() {
    let frame = "ERROR\nmessage:User is not a member\ndestination:/topic/general\npermanent:true\n\n\0";
    assert_eq!(parse_frame(frame), Some(StompFrame::Error {
        message: "User is not a member".to_string(),
        destination: Some("/topic/general".to_string()),
        receipt_id: None,
        permanent: true
    }));
}

#[test]
fn test_parse_error_crlf_body_and_empty_optional_headers() {
    let frame = "ERROR\r\ndestination:/topic/general\r\nreceipt-id:\r\n\r\nSubscription failed\0";
    assert_eq!(parse_frame(frame), Some(StompFrame::Error {
        message: "Subscription failed".to_string(),
        destination: Some("/topic/general".to_string()),
        receipt_id: None,
        permanent: false
    }));
}

#[test]
fn test_parse_error_empty_message_uses_body() {
    let frame = "ERROR\nmessage:\n\nfirst line\nsecond line\0";
    assert_eq!(parse_frame(frame), Some(StompFrame::Error {
        message: "first line\nsecond line".to_string(),
        destination: None,
        receipt_id: None,
        permanent: false
    }));
}
