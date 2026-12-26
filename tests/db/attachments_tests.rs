use crate::db::common::{TestContext, create_test_user, create_test_channel};
use sana::db::{attachments, messages};
use sana::messages::{ChatMessage, MessageType};
use uuid::Uuid;
use chrono::Utc;

#[tokio::test]
async fn test_insert_and_get_attachment() {
    let ctx = TestContext::new("test_insert_attachment").await;
    let user = create_test_user(&ctx.pool, "testuser").await;
    
    let mut tx = ctx.pool.begin().await.unwrap();
    let meta = attachments::insert_attachment(
        &mut tx,
        "test.png",
        "uuid-test.png",
        1024,
        "image/png",
        user.id
    ).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(meta.original_filename, "test.png");
    assert_eq!(meta.file_size, 1024);
    assert_eq!(meta.mime_type, "image/png");

    let mut tx = ctx.pool.begin().await.unwrap();
    let retrieved = attachments::get_attachment_by_id(&mut tx, meta.id).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(retrieved, meta);
}

#[tokio::test]
async fn test_link_attachments_to_message() {
    let ctx = TestContext::new("test_link_attachments").await;
    let user = create_test_user(&ctx.pool, "sender").await;
    let channel = create_test_channel(&ctx.pool, "test-channel").await;
    
    // 1. Insert two orphan attachments
    let mut tx = ctx.pool.begin().await.unwrap();
    let a1 = attachments::insert_attachment(&mut tx, "f1.txt", "s1.txt", 10, "text/plain", user.id).await.unwrap();
    let a2 = attachments::insert_attachment(&mut tx, "f2.txt", "s2.txt", 20, "text/plain", user.id).await.unwrap();
    tx.commit().await.unwrap();

    // 2. Create a message
    let msg = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: channel.id,
        user_id: user.id,
        user: user.username.clone(),
        timestamp: Utc::now(),
        message: "hello".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let mut tx = ctx.pool.begin().await.unwrap();
    messages::insert_message(&mut tx, 1, &msg).await.unwrap();
    tx.commit().await.unwrap();

    // 3. Link them
    let mut tx = ctx.pool.begin().await.unwrap();
    let rejected = attachments::link_attachments_to_message(&mut tx, &[a1.id, a2.id], msg.id, user.id)
        .await
        .unwrap();
    assert!(rejected.is_empty());
    tx.commit().await.unwrap();

    // 4. Verify linking
    let mut tx = ctx.pool.begin().await.unwrap();
    let linked = attachments::get_attachments_by_message_id(&mut tx, msg.id).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(linked.len(), 2);
    assert!(linked.contains(&a1));
    assert!(linked.contains(&a2));
}

#[tokio::test]
async fn test_link_attachments_security() {
    let ctx = TestContext::new("test_link_security").await;
    let user1 = create_test_user(&ctx.pool, "user1").await;
    let user2 = create_test_user(&ctx.pool, "user2").await;
    let channel = create_test_channel(&ctx.pool, "test-channel").await;
    
    // User 1 uploads a file
    let mut tx = ctx.pool.begin().await.unwrap();
    let a1 = attachments::insert_attachment(&mut tx, "f1.txt", "s1.txt", 10, "text/plain", user1.id).await.unwrap();
    tx.commit().await.unwrap();

    // User 2 tries to link User 1's file to User 2's message
    let msg2 = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: channel.id,
        user_id: user2.id,
        user: user2.username.clone(),
        timestamp: Utc::now(),
        message: "hacker".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let mut tx = ctx.pool.begin().await.unwrap();
    messages::insert_message(&mut tx, 1, &msg2).await.unwrap();
    tx.commit().await.unwrap();

    // Link attempt by user2 for user1's attachment
    let mut tx = ctx.pool.begin().await.unwrap();
    let rejected = attachments::link_attachments_to_message(&mut tx, &[a1.id], msg2.id, user2.id)
        .await
        .unwrap();
    assert_eq!(rejected, vec![a1.id]);
    tx.commit().await.unwrap();

    // Verify it was NOT linked
    let mut tx = ctx.pool.begin().await.unwrap();
    let linked = attachments::get_attachments_by_message_id(&mut tx, msg2.id).await.unwrap();
    tx.commit().await.unwrap();

    assert!(linked.is_empty(), "User 2 should not be able to link User 1's attachment");
}

#[tokio::test]
async fn test_get_messages_populates_attachments() {
    let ctx = TestContext::new("test_get_msgs_attachments").await;
    let user = create_test_user(&ctx.pool, "sender").await;
    let channel = create_test_channel(&ctx.pool, "test-channel").await;
    
    // 1. Insert attachment
    let mut tx = ctx.pool.begin().await.unwrap();
    let a1 = attachments::insert_attachment(&mut tx, "f1.txt", "s1.txt", 10, "text/plain", user.id).await.unwrap();
    tx.commit().await.unwrap();

    // 2. Create message and link
    let msg = ChatMessage {
        id: Uuid::new_v4(),
        channel_id: channel.id,
        user_id: user.id,
        user: user.username.clone(),
        timestamp: Utc::now(),
        message: "hello".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    };
    let mut tx = ctx.pool.begin().await.unwrap();
    messages::insert_message(&mut tx, 1, &msg).await.unwrap();
    let rejected = attachments::link_attachments_to_message(&mut tx, &[a1.id], msg.id, user.id)
        .await
        .unwrap();
    assert!(rejected.is_empty());
    tx.commit().await.unwrap();

    // 3. Fetch messages and verify attachments
    let mut tx = ctx.pool.begin().await.unwrap();
    let msgs = messages::get_messages(&mut tx, channel.id, 10, None, true).await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].attachments.len(), 1);
    assert_eq!(msgs[0].attachments[0].id, a1.id);
    assert_eq!(msgs[0].attachments[0].original_filename, "f1.txt");
}

#[tokio::test]
async fn test_same_message_retry_is_idempotent() {
    let (ctx, user, attachment, first, _) = setup_link_case("test_attachment_retry").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let rejected = attachments::link_attachments_to_message(
        &mut tx,
        &[attachment.id],
        first.id,
        user.id,
    )
    .await
    .unwrap();
    assert!(rejected.is_empty());
    tx.commit().await.unwrap();

    let mut tx = ctx.pool.begin().await.unwrap();
    let rejected = attachments::link_attachments_to_message(
        &mut tx,
        &[attachment.id],
        first.id,
        user.id,
    )
    .await
    .unwrap();
    let selected = attachments::get_attachment_by_id_and_uploader(
        &mut tx,
        attachment.id,
        user.id,
        first.id,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    assert!(rejected.is_empty());
    assert_eq!(selected, Some(attachment));
}

#[tokio::test]
async fn test_attachment_linked_to_other_message_is_not_selected_or_reassigned() {
    let (ctx, user, attachment, first, second) = setup_link_case("test_attachment_reuse").await;
    let mut tx = ctx.pool.begin().await.unwrap();
    let rejected = attachments::link_attachments_to_message(
        &mut tx,
        &[attachment.id],
        first.id,
        user.id,
    )
    .await
    .unwrap();
    assert!(rejected.is_empty());
    tx.commit().await.unwrap();

    let mut tx = ctx.pool.begin().await.unwrap();
    let rejected = attachments::link_attachments_to_message(
        &mut tx,
        &[attachment.id],
        second.id,
        user.id,
    )
    .await
    .unwrap();
    let selected = attachments::get_attachment_by_id_and_uploader(
        &mut tx,
        attachment.id,
        user.id,
        second.id,
    )
    .await
    .unwrap();
    let first_linked = attachments::get_attachments_by_message_id(&mut tx, first.id)
        .await
        .unwrap();
    let second_linked = attachments::get_attachments_by_message_id(&mut tx, second.id)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    assert_eq!(rejected, vec![attachment.id]);
    assert_eq!(selected, None);
    assert_eq!(first_linked, vec![attachment]);
    assert!(second_linked.is_empty());
}

#[tokio::test]
async fn test_concurrent_linking_claims_attachment_once() {
    let (ctx, user, attachment, first, second) = setup_link_case("test_attachment_concurrent").await;
    let attachment_id = attachment.id;
    let user_id = user.id;
    let first_id = first.id;
    let second_id = second.id;
    let first_pool = ctx.pool.clone();
    let second_pool = ctx.pool.clone();

    let first_link = async move {
        let mut tx = first_pool.begin().await.unwrap();
        let rejected = attachments::link_attachments_to_message(
            &mut tx,
            &[attachment_id],
            first_id,
            user_id,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        rejected
    };
    let second_link = async move {
        let mut tx = second_pool.begin().await.unwrap();
        let rejected = attachments::link_attachments_to_message(
            &mut tx,
            &[attachment_id],
            second_id,
            user_id,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        rejected
    };

    let (first_rejected, second_rejected) = tokio::join!(first_link, second_link);
    assert!(first_rejected.is_empty() ^ second_rejected.is_empty());
    let rejected = if first_rejected.is_empty() {
        second_rejected
    } else {
        first_rejected
    };
    assert_eq!(rejected, vec![attachment_id]);

    let mut tx = ctx.pool.begin().await.unwrap();
    let first_linked = attachments::get_attachments_by_message_id(&mut tx, first_id)
        .await
        .unwrap();
    let second_linked = attachments::get_attachments_by_message_id(&mut tx, second_id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(first_linked.len() + second_linked.len(), 1);
}

async fn setup_link_case(
    db_name: &str,
) -> (
    TestContext,
    sana::db::users::User,
    sana::messages::AttachmentMeta,
    ChatMessage,
    ChatMessage,
) {
    let ctx = TestContext::new(db_name).await;
    let user = create_test_user(&ctx.pool, "link_sender").await;
    let channel = create_test_channel(&ctx.pool, "link-channel").await;
    let first = test_message(Uuid::new_v4(), channel.id, user.id, &user.username);
    let second = test_message(Uuid::new_v4(), channel.id, user.id, &user.username);
    let mut tx = ctx.pool.begin().await.unwrap();
    let attachment = attachments::insert_attachment(
        &mut tx,
        "link.txt",
        "stored-link.txt",
        10,
        "text/plain",
        user.id,
    )
    .await
    .unwrap();
    messages::insert_message(&mut tx, 1, &first).await.unwrap();
    messages::insert_message(&mut tx, 2, &second).await.unwrap();
    tx.commit().await.unwrap();
    (ctx, user, attachment, first, second)
}

fn test_message(id: Uuid, channel_id: Uuid, user_id: Uuid, username: &str) -> ChatMessage {
    ChatMessage {
        id,
        channel_id,
        user_id,
        user: username.to_string(),
        timestamp: Utc::now(),
        message: "test".to_string(),
        seq: None,
        msg_type: MessageType::Chat,
        attachments: Vec::new(),
    }
}
