use super::{Message, Socket, HANG_GUARD};
use futures_util::StreamExt;

/// Messages from one socket, read in the background so it is always polled.
pub fn read_in_background(
    mut socket: futures_util::stream::SplitStream<Socket>,
) -> tokio::sync::mpsc::UnboundedReceiver<Message> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(message)) = socket.next().await {
            // Poll again to flush automatic heartbeat replies. Forward pongs:
            // a client ping can acknowledge all preceding input from this peer.
            if !matches!(message, Message::Ping(_)) && tx.send(message).is_err() {
                break;
            }
        }
    });
    rx
}

pub async fn next_reply(messages: &mut tokio::sync::mpsc::UnboundedReceiver<Message>) -> Message {
    tokio::time::timeout(HANG_GUARD, messages.recv())
        .await
        .expect("no message within the hang guard")
        .expect("socket ended")
}
